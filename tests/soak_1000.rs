//! 1,000-cycle soak test for `owo-core-v2` (`OwO-Workshop/owo-core-v2#12`, `CHARTER.md` §10.6):
//! exercises alternating minimal (`slate-dark`) <-> pixel (`deep-ocean`) biome flips, monotonic `pack_rev` reloads & `AtlasCache`
//! invalidation, `ShmRegion` seqlock slot frames, SQLite WAL checkpoint/truncate cycles across
//! `owo.db`, `owo-log.db`, and `buddy.db`, and asserts bounded RSS + zero FD/lock leaks.

use std::env;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use owo_buddyd::{create_minigame, BuddyDb, BuddyService, BuddyServiceConfig, BUDDY_DB_FILENAME};
use owo_ctl::{
    AbilityManifest, CaptureRequest, ClientIdentity, Clock, ConfigSetEntry, CtlClient, Envelope,
    HelloParams, PeerRole, RegisterParams, ShmRegion, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_hw_broker::{HwBroker, HwBrokerConfig, LeaseAcquireParams, DEFAULT_PSRAM_BUDGET_BYTES};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::render_target::{MetalOffscreenTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::slot_canvas::{CanvasQuadSpec, ShmSlotFrame};
use owo_mux::ChromeStyle;
use owo_packs::png_crc32;
use owod::config_store::{ConfigStore, ConfigWriteRequest};
use owod::db_migrations::wal_checkpoint_truncate;
use owod::log_store::{LogEmitInput, LogKind, LogStore, LogStoreConfig};
use serde_json::{json, Map};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SOAK_CYCLES: usize = 1_000;
const MAX_RSS_GROWTH_BYTES: u64 = 48 * 1024 * 1024;
const MAX_OPEN_FD_DELTA: isize = 2;

static SOAK_SEQ: AtomicU64 = AtomicU64::new(1);
/// Serializes tests inside `soak_1000` so process-wide RSS and `/dev/fd` leak checks
/// never cross-contaminate across concurrent test threads.
static SOAK_TEST_LOCK: Mutex<()> = Mutex::new(());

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
        // Measure Darwin `ri_phys_footprint` (dirty anonymous + non-purgeable Metal/IOKit pages),
        // excluding clean/purgeable OS file & GPU cache pages that vary across runs.
        // SAFETY: `rusage_info_v4` is a plain C POD struct where all-zero initialization is valid.
        let mut rinfo: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        if let Ok(pid) = libc::c_int::try_from(std::process::id()) {
            // SAFETY: `rinfo` is stack-allocated and matches `RUSAGE_INFO_V4`.
            let rc = unsafe {
                libc::proc_pid_rusage(
                    pid,
                    libc::RUSAGE_INFO_V4,
                    (&raw mut rinfo).cast::<libc::rusage_info_t>(),
                )
            };
            if rc == 0 && rinfo.ri_phys_footprint > 0 {
                return rinfo.ri_phys_footprint;
            }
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
    push_png_chunk(
        &mut out,
        *b"IDAT",
        &[0x78, 0x9C, 0x63, seed, 0, 0, 0, 2, 0, 1],
    );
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
    let _guard = SOAK_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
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
    let (mut buddy_svc, _) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root.clone()),
        Arc::clone(&clock_dyn),
    )?;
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
    )?
    .with_owo_home(captures_dir);
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/deep-ocean"),
        mux_rt.shell_mut().palette_registry_mut(),
    )?;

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
        let pixel_cycle = cycle % 2 == 1;
        let biome_str = if pixel_cycle { "deep-ocean" } else { "slate-dark" };

        let _ = mux_rt.apply_config_map(
            json!({
                "display.biome": biome_str,
                "display.audio": pixel_cycle
            })
            .as_object()
            .ok_or("config object")?,
        )?;
        let _ = buddy_svc.apply_config_map(
            json!({
                "display.biome": biome_str,
                "display.audio": pixel_cycle
            })
            .as_object()
            .ok_or("buddy config object")?,
        )?;

        if !pixel_cycle {
            assert_eq!(mux_rt.chrome_style(), ChromeStyle::Minimal);
            assert!(mux_rt.is_audio_disposed());
        } else {
            assert_eq!(mux_rt.chrome_style(), ChromeStyle::Pixel);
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

        // Render slot frame (0 SHM habitat quads in minimal biome, clamped habitat quads in pixel biome).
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
                    key: "display.biome".into(),
                    value: json!(biome_str),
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
    let (buddy_ckpt, _) = buddy_svc.shutdown_cleanly()?;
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

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn kill_and_wait(&mut self) -> io::Result<()> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait()?;
        }
        Ok(())
    }

    fn wait_exit_within(&mut self, timeout: Duration) -> Result<std::process::ExitStatus, String> {
        let Some(mut child) = self.child.take() else {
            return Err("child already exited".to_owned());
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "owod did not exit within {}ms",
                            timeout.as_millis()
                        ));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("try_wait owod failed: {err}"));
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn resolve_or_build_owod_bin() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(env_bin) = env::var_os("OWO_SOAK_OWOD_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(cargo_bin_exe) = option_env!("CARGO_BIN_EXE_owod").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(cargo_bin_exe);
        if p.is_file() {
            return Ok(p);
        }
    }

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("missing workspace root")?
        .to_path_buf();
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));

    // Build via cargo (incremental no-op when already up to date) rather than blindly picking a
    // potentially stale binary from `target/debug` or `target/release`.
    let cargo_bin = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build_args = vec!["build", "--locked", "-p", "owod", "--bin", "owod"];
    if !cfg!(debug_assertions) {
        build_args.push("--release");
    }
    build_args.push("--message-format=json");
    let output = Command::new(cargo_bin)
        .current_dir(&workspace_root)
        .args(&build_args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "failed to build owod binary for multi-process soak: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            if val.get("reason").and_then(serde_json::Value::as_str) == Some("compiler-artifact") {
                if let Some(exec) = val.get("executable").and_then(serde_json::Value::as_str) {
                    let p = PathBuf::from(exec);
                    if p.file_name().and_then(|n| n.to_str()) == Some("owod") && p.is_file() {
                        return Ok(p);
                    }
                }
            }
        }
    }
    let profile_dir = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let fallback = target_dir.join(profile_dir).join("owod");
    if fallback.is_file() {
        return Ok(fallback);
    }
    Err(format!(
        "owod binary not found after build in '{}'",
        target_dir.display()
    )
    .into())
}

fn make_hello_params(role: PeerRole, service_id: Option<&str>, tag: &str) -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: u32::try_from(MAX_FRAME_BYTES).unwrap_or(u32::MAX),
        role,
        client: ClientIdentity {
            service_id: service_id.map(ToOwned::to_owned),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            instance_id: format!("soak-{tag}-{}", std::process::id()),
        },
        capabilities: Vec::new(),
        features: Vec::new(),
        required_features: Vec::new(),
    }
}

fn connect_with_retry(
    sock_path: &Path,
    role: PeerRole,
    service_id: Option<&str>,
    tag: &str,
    timeout: Duration,
) -> Result<(CtlClient<UnixStream>, owo_ctl::HelloResult), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        match CtlClient::connect(sock_path, Duration::from_secs(2)) {
            Ok(mut client) => {
                let hello = client.handshake(&make_hello_params(role, service_id, tag))?;
                return Ok((client, hello));
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "failed to connect to '{}' within {}ms: {err}",
                        sock_path.display(),
                        timeout.as_millis()
                    )
                    .into());
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn rpc_call(
    client: &mut CtlClient<UnixStream>,
    method: &str,
    params: Map<String, serde_json::Value>,
) -> Result<Map<String, serde_json::Value>, Box<dyn std::error::Error>> {
    let req_id = client.send_request(method, params)?;
    for _ in 0..64 {
        match client.recv_envelope()? {
            Envelope::ResOk { id, result } if id == req_id => return Ok(result),
            Envelope::ResErr { id, error } if id == req_id => {
                return Err(format!("RPC {method} error: {error:?}").into());
            }
            Envelope::Ping { ts_ms } => client.send_pong(ts_ms)?,
            Envelope::Notify { .. } | Envelope::Pong { .. } => {}
            other => {
                return Err(format!("unexpected envelope for {method}: {other:?}").into());
            }
        }
    }
    Err(format!("too many interleaved frames waiting for {method}").into())
}

fn json_map(
    v: serde_json::Value,
) -> Result<Map<String, serde_json::Value>, Box<dyn std::error::Error>> {
    v.as_object()
        .cloned()
        .ok_or_else(|| "expected JSON object".into())
}

#[test]
fn soak_multiprocess_owod_sigkill_cold_restart_wal_and_socket_recovery() -> TestResult {
    let _guard = SOAK_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let owod_bin = resolve_or_build_owod_bin()?;
    let tmp = TempDir::new("mp")?;
    let owo_home = tmp.path().join("h");
    for rel in ["global", "global/db", "global/run", "global/components"] {
        let dir = owo_home.join(rel);
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;
    }
    let sock_path = owo_home.join("global/run/owod.sock");

    let baseline_rss = current_rss_bytes();
    let baseline_fds = count_open_fds();

    let mut expected_biome: Option<&str> = None;
    let mut last_config_rev = 0u64;
    let mut prev_hub_epoch = 0u64;

    const CRASH_CYCLES: usize = 3;
    for cycle in 1..=CRASH_CYCLES {
        let mut child = ChildGuard::new(
            Command::new(&owod_bin)
                .args(["serve", "--socket"])
                .arg(&sock_path)
                .env("HOME", tmp.path())
                .env("OWO_HOME", &owo_home)
                .env("TMPDIR", tmp.path())
                .env("OWO_LAUNCHCTL", "forbid")
                .env_remove("HOMEBREW_PREFIX")
                .env_remove("OWO_PREFIX")
                .env_remove("OWO_CTL_SOCK")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );

        let (mut cli, hello) = connect_with_retry(
            &sock_path,
            PeerRole::Client,
            None,
            &format!("cli-{cycle}"),
            Duration::from_secs(5),
        )?;
        let hub_epoch = hello
            .hub_epoch
            .ok_or("missing hub_epoch in hello response")?;
        assert!(hub_epoch > 0, "hub_epoch must be non-zero");
        assert!(
            hub_epoch != prev_hub_epoch,
            "cold-restarted owod must mint a fresh hub_epoch (prev={prev_hub_epoch}, cur={hub_epoch})"
        );
        prev_hub_epoch = hub_epoch;

        // Verify health.get and WAL-persisted config continuity from the prior SIGKILLed run.
        let health = rpc_call(&mut cli, "health.get", Map::new())?;
        assert_eq!(
            health.get("service").and_then(serde_json::Value::as_str),
            Some("owod")
        );
        assert_eq!(
            health.get("draining").and_then(serde_json::Value::as_bool),
            Some(false)
        );

        if let Some(prev_biome) = expected_biome {
            assert!(
                hello.snapshot.config_rev >= last_config_rev,
                "config_rev regressed across SIGKILL restart: {} < {last_config_rev}",
                hello.snapshot.config_rev
            );
            let cfg_get = rpc_call(
                &mut cli,
                "config.get",
                json_map(json!({ "key": "display.biome" }))?,
            )?;
            assert_eq!(
                cfg_get.get("value").and_then(serde_json::Value::as_str),
                Some(prev_biome),
                "display.biome did not survive SIGKILL + WAL recovery on cycle {cycle}"
            );
        }

        // Write a new durable config revision & verify live state.publish -> state.get across two peers.
        let next_biome = if cycle % 2 == 1 {
            "ancient-temple"
        } else {
            "slate-dark"
        };
        let set_res = rpc_call(
            &mut cli,
            "config.set",
            json_map(json!({
                "entries": [{ "key": "display.biome", "value": next_biome }]
            }))?,
        )?;
        let new_rev = set_res
            .get("config_rev")
            .and_then(serde_json::Value::as_u64)
            .ok_or("missing config_rev in config.set response")?;
        assert!(
            new_rev > last_config_rev,
            "config_rev must advance monotonically across crash cycles ({new_rev} <= {last_config_rev})"
        );
        last_config_rev = new_rev;
        expected_biome = Some(next_biome);

        let (mut prod, _) = connect_with_retry(
            &sock_path,
            PeerRole::Product,
            Some("soakprod"),
            &format!("prod-{cycle}"),
            Duration::from_secs(2),
        )?;
        let reg_params = RegisterParams {
            service_id: "soakprod".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            host_id: None,
            capabilities: vec!["state".to_owned()],
            abilities: AbilityManifest::default(),
            extra: Map::new(),
        };
        let reg_res = rpc_call(
            &mut prod,
            "service.register",
            json_map(serde_json::to_value(reg_params)?)?,
        )?;
        assert_eq!(
            reg_res
                .get("registered")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        let _ = rpc_call(
            &mut prod,
            "state.publish",
            json_map(json!({
                "service_id": "soakprod",
                "key": "status",
                "summary_state": "working",
                "payload": { "cycle": cycle }
            }))?,
        )?;
        let state_get = rpc_call(
            &mut cli,
            "state.get",
            json_map(json!({ "service_id": "soakprod" }))?,
        )?;
        let entries = state_get
            .get("entries")
            .and_then(serde_json::Value::as_array)
            .ok_or("missing state.get entries")?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].get("key").and_then(serde_json::Value::as_str),
            Some("status")
        );

        if cycle < CRASH_CYCLES {
            // Hard SIGKILL mid-flight while sockets are open: leaves stale owod.sock & WAL files.
            child.kill_and_wait()?;
            drop(prod);
            drop(cli);
        } else {
            // Final cycle: clean SIGTERM drain and exit verification.
            drop(prod);
            drop(cli);
            let pid = child.pid().ok_or("missing owod child pid")?;
            let pid_i32 = libc::pid_t::try_from(pid)?;
            // SAFETY: `pid_i32` is our live child process owned by `child`.
            let rc = unsafe { libc::kill(pid_i32, libc::SIGTERM) };
            assert_eq!(rc, 0, "SIGTERM to owod child failed");
            let status = child
                .wait_exit_within(Duration::from_secs(5))
                .map_err(io::Error::other)?;
            assert!(
                status.success(),
                "owod did not exit cleanly on SIGTERM: {status:?}"
            );
        }
    }

    // Verify owo.db survived SIGKILL crash cycles with intact WAL checkpoint & final config value.
    let cfg_store = ConfigStore::open(&owo_home.join("global/db/owo.db"))?;
    assert!(
        wal_checkpoint_truncate(cfg_store.connection())?,
        "owo.db WAL checkpoint failed after multi-process SIGKILL cycles"
    );
    let persisted = cfg_store.get("display.biome")?;
    assert_eq!(
        persisted.as_ref().and_then(|entry| entry.value.as_str()),
        expected_biome
    );
    drop(cfg_store);

    let end_rss = current_rss_bytes();
    let end_fds = count_open_fds();
    let rss_growth = end_rss.saturating_sub(baseline_rss);
    let fd_delta = (end_fds as isize) - (baseline_fds as isize);
    assert!(
        rss_growth <= MAX_RSS_GROWTH_BYTES,
        "multi-process soak RSS grew {rss_growth} bytes (limit {MAX_RSS_GROWTH_BYTES})"
    );
    assert!(
        fd_delta <= MAX_OPEN_FD_DELTA,
        "multi-process soak leaked {fd_delta} FDs (baseline={baseline_fds}, end={end_fds})"
    );

    Ok(())
}
