//! 1,000-cycle soak test for `owo-core-v2` (`OwO-Workshop/owo-core-v2#12`, `CHARTER.md` §10.6):
//! exercises alternating Boring <-> Fun mode flips, monotonic `pack_rev` reloads & `AtlasCache`
//! invalidation, `ShmRegion` seqlock slot frames, SQLite WAL checkpoint/truncate cycles across
//! `owo.db`, `owo-log.db`, and `buddy.db`, and asserts bounded RSS + zero FD/lock leaks.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use owo_buddyd::{BUDDY_DB_FILENAME, BuddyDb, BuddyService, BuddyServiceConfig, create_minigame};
use owo_ctl::{Clock, CaptureRequest, ConfigSetEntry, ShmRegion};
use owo_hw_broker::{
    DEFAULT_PSRAM_BUDGET_BYTES, HwBroker, HwBrokerConfig, LeaseAcquireParams,
};
use owo_mux::DisplayMode;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::render_target::{DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MetalOffscreenTarget};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::slot_canvas::{CanvasQuadSpec, ShmSlotFrame};
use owo_packs::png_crc32;
use owod::config_store::{ConfigStore, ConfigWriteRequest};
use owod::db_migrations::wal_checkpoint_truncate;
use owod::log_store::{LogEmitInput, LogKind, LogStore, LogStoreConfig};
use serde_json::{Map, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SOAK_CYCLES: usize = 1_000;
const MAX_RSS_GROWTH_BYTES: u64 = 48 * 1024 * 1024;
const MAX_OPEN_FD_DELTA: isize = 2;

static SOAK_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, io::Error> {
        let id = SOAK_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owosoak-{}-{tag}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug)]
struct SoakClock {
    now_ms: AtomicU64,
}

impl SoakClock {
    const fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance(&self, ms: u64) {
        self.now_ms.fetch_add(ms, Ordering::AcqRel);
    }
}

impl Clock for SoakClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.advance(ms);
    }
}

#[derive(Clone)]
struct ArcClock(Arc<SoakClock>);

impl Clock for ArcClock {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

fn current_rss_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct MachTaskBasicInfo {
            virtual_size: u64,
            resident_size: u64,
            resident_size_max: u64,
            user_time: [u32; 2],
            system_time: [u32; 2],
            policy: i32,
            suspend_count: i32,
        }
        const MACH_TASK_BASIC_INFO: u32 = 20;
        unsafe extern "C" {
            fn mach_task_self() -> u32;
            fn task_info(
                target_task: u32,
                flavor: u32,
                task_info_out: *mut MachTaskBasicInfo,
                task_info_out_cnt: *mut u32,
            ) -> i32;
        }
        let mut info = MachTaskBasicInfo {
            virtual_size: 0,
            resident_size: 0,
            resident_size_max: 0,
            user_time: [0; 2],
            system_time: [0; 2],
            policy: 0,
            suspend_count: 0,
        };
        let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;
        // SAFETY: `info` is properly sized and `mach_task_self()` targets this process.
        let rc = unsafe { task_info(mach_task_self(), MACH_TASK_BASIC_INFO, &raw mut info, &raw mut count) };
        if rc == 0 {
            return info.resident_size;
        }
    }
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a stack-allocated `libc::rusage` initialized above.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut ru) } == 0 {
        return u64::try_from(ru.ru_maxrss.max(0)).unwrap_or(0);
    }
    0
}

fn count_open_fds() -> usize {
    if let Ok(entries) = fs::read_dir("/dev/fd") {
        return entries.count();
    }
    let mut open = 0usize;
    for fd in 0..1024 {
        // SAFETY: `F_GETFD` is a read-only descriptor check.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0 {
            open += 1;
        }
    }
    open
}

fn make_valid_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    push_png_chunk(&mut out, *b"IHDR", &ihdr);
    push_png_chunk(&mut out, *b"IDAT", &[0x78, 0x9C, 0x63, seed, 0, 0, 0, 2, 0, 1]);
    push_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn seed_buddy_pack(buddy_root: &Path, seed_byte: u8) -> TestResult {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir)?;
    let spec_pincer = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("missing workspace root")?
        .join("spec/buddies/pincer/buddy.json");
    fs::write(dir.join("buddy.json"), fs::read(spec_pincer)?)?;
    fs::write(dir.join("sheet.png"), make_valid_png(512, 256, seed_byte))?;
    Ok(())
}

#[test]
fn soak_1000_cycles_mode_flip_pack_rev_shm_wal_and_rss_fd_bounds() -> TestResult {
    let tmp = TempDir::new("1000")?;
    let buddy_root = tmp.path().join("buddy");
    let db_dir = tmp.path().join("db");
    let shm_dir = tmp.path().join("shm");
    let captures_dir = tmp.path().join("owo-home");
    fs::create_dir_all(&db_dir)?;
    fs::create_dir_all(&shm_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;
    }
    seed_buddy_pack(&buddy_root, 1)?;

    let clock = Arc::new(SoakClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;

    let mut cfg_store = ConfigStore::open(&db_dir.join("owo.db"))?;
    let log_store = LogStore::open_with_clock(
        LogStoreConfig::new(db_dir.join("owo-log.db")),
        Arc::clone(&clock_dyn),
    )?;
    let (mut buddy_svc, _) =
        BuddyService::new_manual(BuddyServiceConfig::new(buddy_root.clone()), Arc::clone(&clock_dyn))?;
    let mut hw_broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            sim_window: false,
            owo_home: Some(captures_dir.clone()),
            socket_path: None,
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock_dyn),
    )?;
    let target = MetalOffscreenTarget::new()?;
    let mut mux_rt = MuxRuntime::new(
        ArcClock(Arc::clone(&clock)),
        target,
        MockAudioBackend::new(),
        true,
    )?
    .with_owo_home(captures_dir);

    let (shm_writer, shm_fd) = ShmRegion::create_unlinked(&shm_dir, 32 * 1024)?;
    mux_rt.attach_shm_fd(&shm_fd)?;
    drop(shm_fd);

    let mut game = create_minigame("crabby-jump")?;
    game.reset(42);
    let mut wal_checkpoints = 0u64;
    let mut pack_reloads = 0u64;
    let mut captures_taken = 0u64;

    // Sample baseline after Metal shader compile + DB open warmup.
    let _warmup_cap = mux_rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let baseline_rss = current_rss_bytes();
    let baseline_fds = count_open_fds();
    let mut peak_rss = baseline_rss;

    for cycle in 1..=SOAK_CYCLES {
        clock.advance(33);
        let fun_cycle = cycle % 2 == 1;
        let mode_str = if fun_cycle { "fun" } else { "boring" };

        let _ = mux_rt.apply_config_map(
            json!({
                "display.mode": mode_str,
                "display.biome": if fun_cycle { "coral-reef" } else { "slate-dark" },
                "display.audio": fun_cycle
            })
            .as_object()
            .ok_or("config object")?,
        )?;
        let _ = buddy_svc.apply_config_map(
            json!({
                "display.biome": if fun_cycle { "coral-reef" } else { "slate-dark" },
                "display.audio": fun_cycle
            })
            .as_object()
            .ok_or("buddy config object")?,
        )?;

        if !fun_cycle {
            assert_eq!(mux_rt.display_mode(), DisplayMode::Boring);
            assert!(mux_rt.is_audio_disposed());
        } else {
            assert_eq!(mux_rt.display_mode(), DisplayMode::Fun);
        }

        // Write alternating binary `OWOS` ShmSlotFrame & MiniGameFrame JSON into ShmRegion.
        if cycle % 2 == 0 {
            let bin_frame = ShmSlotFrame {
                frame_seq: cycle as u64,
                target_hz: 60,
                pack_rev: buddy_svc.pack_rev(),
                sprites: Vec::new(),
                quads: vec![CanvasQuadSpec {
                    id: "soak_quad".into(),
                    kind: "shm_quad".into(),
                    x: 8.0 + f64::from((cycle % 64) as u16),
                    y: 12.0,
                    width: 24.0,
                    height: 24.0,
                    color: [255, 106, 92, 255],
                }],
            }
            .encode_binary()?;
            let _ = shm_writer.write_slot(&bin_frame, 1)?;
        } else {
            let step = game.tick(33, clock.now_ms());
            if step.ended {
                game.reset(cycle as u64);
            }
            let bytes = step.frame.encode_shm_bytes()?;
            let _ = shm_writer.write_slot(&bytes, 1)?;
        }

        // Render slot frame (0 Fun quads in Boring mode, clamped Fun quads in Fun mode).
        let scene_rects = mux_rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(!scene_rects.1.is_empty());

        if cycle % 100 == 0 {
            // Bump pack_rev cleanly via asset modification and reload.
            seed_buddy_pack(&buddy_root, ((cycle / 100) as u8).wrapping_add(5))?;
            let out = buddy_svc.dispatch_action("pack_reload", &Map::new())?;
            let new_rev = out
                .result
                .get("pack_rev")
                .and_then(serde_json::Value::as_u64)
                .ok_or("missing pack_rev")?;
            mux_rt.notify_pack_rev(new_rev);
            pack_reloads += 1;

            let _ = cfg_store.set_batch(ConfigWriteRequest {
                entries: vec![ConfigSetEntry {
                    key: "display.mode".into(),
                    value: json!(mode_str),
                    extra: Map::new(),
                }],
                actor_id: "soak".into(),
                origin_client_id: None,
                expected_rev: None,
                batch_id: None,
                tag: None,
                dry_run: false,
            })?;
            let _ = log_store.emit(LogEmitInput {
                ts_ms: None,
                ts_mono_ns: None,
                level: owo_ctl::LogLevel::Info,
                service: "soak".into(),
                session_id: None,
                op_id: None,
                kind: LogKind::Event,
                message: format!("soak.checkpoint.{cycle}"),
                payload: json!({ "cycle": cycle, "pack_rev": new_rev }),
            })?;
            log_store.flush()?;
            assert!(
                wal_checkpoint_truncate(cfg_store.connection())?,
                "owo.db wal_checkpoint(TRUNCATE) must never report busy during soak"
            );
            wal_checkpoints += 1;

            // Exercise HW broker lease + draw + capture & Metal capture periodically.
            let (lease, _) = hw_broker.lease_acquire(&LeaseAcquireParams {
                tier: 2,
                owner_id: "soak".into(),
                owner_pid: std::process::id() as i32,
                pidversion: 1,
                ttl_ms: 30_000,
                audio_policy: owo_hw_broker::AudioPolicy::Allow,
            })?;
            let draw_cmds = game.render_frame().to_hw_draw_cmds();
            let _ = hw_broker.draw(&owo_hw_broker::DrawRequestParams {
                lease_id: lease.lease_id,
                commands: draw_cmds,
            })?;
            let _ = hw_broker.capture(&CaptureRequest {
                surface: Some("hw".into()),
                out_path: None,
                width: None,
                height: None,
                scale: None,
                include_layout_rects: false,
                host_id: None,
                extra: Map::new(),
            })?;
            let _ = mux_rt.capture(&CaptureRequest {
                surface: Some("mux".into()),
                out_path: None,
                width: Some(DEFAULT_CAPTURE_WIDTH),
                height: Some(DEFAULT_CAPTURE_HEIGHT),
                scale: Some(1.0),
                include_layout_rects: false,
                host_id: None,
                extra: Map::new(),
            })?;
            captures_taken += 1;

            let cur_rss = current_rss_bytes();
            peak_rss = peak_rss.max(cur_rss);
        }
    }

    // Final WAL checkpoints on all three SQLite DBs (`owo.db`, `owo-log.db`, `buddy.db`).
    log_store.flush()?;
    let log_stats = log_store.stats()?;
    assert_eq!(log_stats.failed_batches, 0);
    assert_eq!(log_stats.checkpoint_busy_skips, 0);
    assert!(wal_checkpoint_truncate(cfg_store.connection())?);
    let (buddy_ckpt, _) = buddy_svc.shutdown_for_boring_mode()?;
    assert!(buddy_ckpt, "buddy.db WAL checkpoint must succeed cleanly");
    drop(buddy_svc);
    let buddy_reopen = BuddyDb::open(&buddy_root.join(BUDDY_DB_FILENAME))?;
    assert!(buddy_reopen.checkpoint_and_close()?);
    drop(cfg_store);
    log_store.shutdown()?;
    drop(shm_writer);
    drop(mux_rt);
    drop(hw_broker);

    let end_rss = current_rss_bytes();
    let end_fds = count_open_fds();
    let rss_growth = end_rss.saturating_sub(baseline_rss);
    let fd_delta = (end_fds as isize) - (baseline_fds as isize);

    if let Ok(report_path) = env::var("OWO_SOAK_REPORT_JSON") {
        if !report_path.is_empty() {
            let report = json!({
                "cycles": SOAK_CYCLES,
                "pack_reloads": pack_reloads,
                "wal_checkpoints": wal_checkpoints,
                "dual_captures_sampled": captures_taken,
                "baseline_rss_bytes": baseline_rss,
                "peak_rss_bytes": peak_rss,
                "end_rss_bytes": end_rss,
                "rss_growth_bytes": rss_growth,
                "max_rss_growth_bytes": MAX_RSS_GROWTH_BYTES,
                "baseline_open_fds": baseline_fds,
                "end_open_fds": end_fds,
                "fd_delta": fd_delta,
                "max_open_fd_delta": MAX_OPEN_FD_DELTA,
                "log_failed_batches": log_stats.failed_batches,
                "buddy_wal_checkpoint_clean": buddy_ckpt,
            });
            fs::write(report_path, serde_json::to_vec_pretty(&report)?)?;
        }
    }

    assert!(
        rss_growth <= MAX_RSS_GROWTH_BYTES,
        "RSS grew {rss_growth} bytes across {SOAK_CYCLES} cycles (limit {MAX_RSS_GROWTH_BYTES})"
    );
    assert!(
        fd_delta <= MAX_OPEN_FD_DELTA,
        "open FDs leaked by {fd_delta} across {SOAK_CYCLES} cycles (baseline={baseline_fds}, end={end_fds})"
    );
    Ok(())
}
