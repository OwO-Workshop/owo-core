//! Tier 5 parity for `mux.inject` (single external-app activation via shared `HostEffectExecutor`)
//! and `mux.capture` (unified capture staging/validation/promotion & fail-closed `--out` policy).

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_cli::rpc_client::RpcClient;
use owo_ctl::{CaptureRequest, InjectBatchParams};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::external_view::{EXTERNAL_VIEWPORT_HIT_ID, ExternalAppViewState};
use owo_mux::mux_controller::{HostEffect, MuxController, RecordingHostEffectExecutor};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{MuxRuntime, run_owod_mux_loop};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{Value, json};

use super::{Entry, LIMIT, Result, TempDirGuard, invoke_frontend, until};

const EXTERNAL_PID: u32 = 42_424;

type DockedMuxRuntime = Arc<Mutex<MuxRuntime<SceneRasterTarget, ManualClock, MockAudioBackend>>>;
type RecordedEffects = Arc<Mutex<RecordingHostEffectExecutor>>;

fn build_docked_runtime(root: &Path) -> Result<(DockedMuxRuntime, RecordedEffects)> {
    let mut app = MuxRuntime::new_live(
        ManualClock::new(5_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(root.to_owned()),
    )?;
    let running_payload = json!({
        "session_id": "osrs:main",
        "title": "Old School RuneScape",
        "service_id": "osrs",
        "pid": EXTERNAL_PID,
        "running": true,
        "bridge_connected": true,
        "state": "running",
        "subtitle": "World 330 - GE",
        "docked": true,
        "updated_at_unix_ms": 1_700_000_000_000u64,
    });
    let view = ExternalAppViewState::from_state_payload(
        "osrs",
        running_payload.as_object().ok_or("expected object")?,
    )
    .ok_or("expected valid external view")?;
    let rail_sub = view.rail_subtitle();
    let rail_state = view.rail_state_tag().to_owned();
    {
        let shell = app.shell_mut();
        shell.surfaces_mut().insert_external_view(view);
        shell.left_rail_mut().upsert_surface_tile(
            owo_mux::surface_registry::external_tile_from_rail_args(
                "osrs:main",
                "osrs",
                "Old School RuneScape",
                &rail_sub,
                &rail_state,
            ),
        );
        let _ = shell.left_rail_mut().select_session("osrs:main");
    }
    let mut warmup_sink = RecordingHostEffectExecutor::new();
    let _ = MuxController::drain_host_effects_with(&mut app, &mut warmup_sink);
    app.build_scene(1_440, 900, 1.0)?;

    let sink = Arc::new(Mutex::new(RecordingHostEffectExecutor::new()));
    let exec_trait: Arc<Mutex<dyn owo_mux::mux_controller::HostEffectExecutor + Send>> =
        sink.clone();
    app.set_host_effect_executor(Some(exec_trait));
    Ok((Arc::new(Mutex::new(app)), sink))
}

fn inject_trace(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let (rt, sink) = build_docked_runtime(root)?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = rt.clone();
        let path = socket.clone();
        let shutdown = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Default::default(), None)
                .is_ok())
        })?;

        let click_input = json!({
            "surface": "mux",
            "events": [{
                "kind": "pointer_click",
                "x": 0.0,
                "y": 0.0,
                "button": "left",
                "count": 1,
                "target_id": EXTERNAL_VIEWPORT_HIT_ID,
                "meta": false
            }]
        });
        let invalid_input = json!({
            "surface": "hw",
            "events": [{
                "kind": "pointer_click",
                "x": 0.0,
                "y": 0.0,
                "button": "left",
                "count": 1,
                "target_id": EXTERNAL_VIEWPORT_HIT_ID,
                "meta": false
            }]
        });

        let (dispatched_count, rejected_ok) = match entry {
            Entry::Settings => {
                let batch: InjectBatchParams = serde_json::from_value(click_input)?;
                let bad_batch: InjectBatchParams = serde_json::from_value(invalid_input)?;
                let mut runtime = rt.lock().map_err(|_| "Mux lock")?;
                let mut exec = sink.lock().map_err(|_| "sink lock")?;
                let outcome = MuxController::apply_window_input_with_executor(
                    &mut runtime,
                    &batch,
                    1_440,
                    900,
                    false,
                    &mut *exec,
                )?;
                let rejected = MuxController::apply_window_input_with_executor(
                    &mut runtime,
                    &bad_batch,
                    1_440,
                    900,
                    false,
                    &mut *exec,
                )
                .is_err();
                (outcome.dispatched.len(), rejected)
            }
            Entry::Cli | Entry::Mcp => {
                let reply = invoke_frontend(entry, &socket, "mux", "inject", click_input)?
                    .ok_or("missing mux.inject reply")?;
                let count = usize::try_from(
                    reply["dispatched_count"]
                        .as_u64()
                        .ok_or("missing dispatched_count")?,
                )?;
                let bad_reply = invoke_frontend(entry, &socket, "mux", "inject", invalid_input)?
                    .ok_or("missing rejected mux.inject reply")?;
                (count, bad_reply.is_string())
            }
            Entry::Keyboard | Entry::Simulator => return Err("unsupported entry for mux.inject".into()),
        };

        assert!(rejected_ok, "invalid surface mux.inject must fail closed");
        let executed = sink.lock().map_err(|_| "sink lock")?.clone();
        let activations = executed.external_activations();
        assert_eq!(
            activations,
            vec![EXTERNAL_PID],
            "clicking docked external view must emit exactly 1 ActivateExternalApp effect"
        );
        assert_eq!(
            executed.executed,
            vec![HostEffect::ActivateExternalApp { pid: EXTERNAL_PID }]
        );

        // Subsequent drain must emit zero leftover effects.
        let mut extra_sink = RecordingHostEffectExecutor::new();
        {
            let mut runtime = rt.lock().map_err(|_| "Mux lock")?;
            assert_eq!(
                MuxController::drain_host_effects_with(&mut runtime, &mut extra_sink),
                0
            );
        }

        Ok(json!({
            "dispatched_count": dispatched_count,
            "activations": activations,
            "rejected": rejected_ok,
        }))
    })();

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "Mux worker failed")??;
    result
}

pub fn inject() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let dir = TempDirGuard::new(&format!("mux-inj-{entry:?}"))?;
        let trace = inject_trace(entry, dir.path())?;
        println!("mux.inject {entry:?} {trace}");
        traces.push(trace);
    }
    let equal = |items: &[Value]| items.windows(2).all(|pair| pair[0] == pair[1]);
    assert!(equal(&traces), "mux.inject parity mismatch: {traces:?}");
    // Prove comparator rejects a synthetic duplicate external activation.
    traces[0]["activations"] = json!([EXTERNAL_PID, EXTERNAL_PID]);
    assert!(!equal(&traces));
    println!(
        "{}",
        json!({
            "action": "mux.inject",
            "case": "docked external view single ActivateExternalApp effect",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

fn capture_trace(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let (rt, _sink) = build_docked_runtime(root)?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = rt.clone();
        let path = socket.clone();
        let shutdown = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let approved_dir = root.join("approved");
    fs::create_dir_all(&approved_dir)?;
    fs::set_permissions(&approved_dir, Permissions::from_mode(0o700))?;
    let ext_out = approved_dir.join("mux-ext.png");

    let world_dir = root.join("world");
    fs::create_dir_all(&world_dir)?;
    fs::set_permissions(&world_dir, Permissions::from_mode(0o777))?;
    let world_out = world_dir.join("bad.png");

    let keep_file = approved_dir.join("keep.png");
    fs::write(&keep_file, b"sentinel")?;
    let sym_out = approved_dir.join("sym.png");
    symlink(&keep_file, &sym_out)?;

    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Default::default(), None)
                .is_ok())
        })?;

        let good_args = json!({
            "surface": "mux",
            "out_path": ext_out.to_string_lossy(),
            "width": 1440,
            "height": 900,
            "scale": 1.0,
            "include_layout_rects": false
        });
        let bad_cases = [
            json!({"surface": "mux", "out_path": format!("{}/../escape.png", approved_dir.display())}),
            json!({"surface": "mux", "out_path": sym_out.to_string_lossy()}),
            json!({"surface": "mux", "out_path": world_out.to_string_lossy()}),
        ];

        let (width, height, sha256, all_rejected) = match entry {
            Entry::Settings => {
                let req: CaptureRequest = serde_json::from_value(good_args)?;
                let mut runtime = rt.lock().map_err(|_| "Mux lock")?;
                let cap = runtime.capture(&req)?;
                let mut rejected = true;
                for bad in bad_cases {
                    let bad_req: CaptureRequest = serde_json::from_value(bad)?;
                    rejected &= runtime.capture(&bad_req).is_err();
                }
                (cap.width, cap.height, cap.sha256, rejected)
            }
            Entry::Cli | Entry::Mcp => {
                let reply = invoke_frontend(entry, &socket, "mux", "capture", good_args)?
                    .ok_or("missing mux.capture reply")?;
                let w = u32::try_from(reply["width"].as_u64().ok_or("missing width")?)?;
                let h = u32::try_from(reply["height"].as_u64().ok_or("missing height")?)?;
                let sha = reply["sha256"]
                    .as_str()
                    .ok_or("missing sha256")?
                    .to_owned();
                let mut rejected = true;
                for bad in bad_cases {
                    let bad_reply = invoke_frontend(entry, &socket, "mux", "capture", bad)?
                        .ok_or("missing rejected capture reply")?;
                    rejected &= bad_reply.is_string();
                }
                (w, h, sha, rejected)
            }
            Entry::Keyboard | Entry::Simulator => {
                return Err("unsupported entry for mux.capture".into());
            }
        };

        assert!(all_rejected, "all unsafe capture --out paths must fail closed");
        let meta = fs::symlink_metadata(&ext_out)?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let bytes = fs::read(&ext_out)?;
        let validated = owo_ctl::validate_png_bytes(&bytes)?;
        assert_eq!(validated.width, width);
        assert_eq!(validated.height, height);
        assert_eq!(validated.sha256, sha256);

        let captures_dir = root.join("global/captures");
        let leftovers = if captures_dir.exists() {
            fs::read_dir(&captures_dir)?.count()
        } else {
            0
        };
        assert_eq!(
            leftovers, 0,
            "external --out promotion must leave zero staging files in global/captures/"
        );
        assert_eq!(fs::read(&keep_file)?, b"sentinel");
        assert!(!world_out.exists());

        Ok(json!({
            "width": width,
            "height": height,
            "mode": 0o600u32,
            "leftovers": leftovers,
            "rejected": all_rejected,
        }))
    })();

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "Mux worker failed")??;
    result
}

pub fn capture() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let dir = TempDirGuard::new(&format!("mux-cap-{entry:?}"))?;
        let trace = capture_trace(entry, dir.path())?;
        println!("mux.capture {entry:?} {trace}");
        traces.push(trace);
    }
    let equal = |items: &[Value]| items.windows(2).all(|pair| pair[0] == pair[1]);
    assert!(equal(&traces), "mux.capture parity mismatch: {traces:?}");
    // Prove comparator rejects leftover staging files or missing rejection.
    traces[0]["leftovers"] = json!(1);
    assert!(!equal(&traces));
    println!(
        "{}",
        json!({
            "action": "mux.capture",
            "case": "unified stage-validate-promote external --out and fail-closed unsafe paths",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
