//! Tier 5 parity for `mux.inject` (single external-app activation via shared `HostEffectExecutor`)
//! and `mux.capture` (unified capture staging/validation/promotion & fail-closed `--out` policy).

use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};

use owo_ctl::{CaptureRequest, InjectBatchParams};
use owo_mux::external_view::{ExternalAppViewState, EXTERNAL_VIEWPORT_HIT_ID};
use owo_mux::mux_controller::{HostEffect, MuxController, RecordingHostEffectExecutor};
use serde_json::{json, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, Entry,
    MuxControlFixture, Result,
};

const EXTERNAL_PID: u32 = 42_424;

fn spawn_docked_fixture(prefix: &str) -> Result<MuxControlFixture> {
    MuxControlFixture::builder(prefix)
        .clock_ms(5_000)
        .with_runtime_setup(|app| {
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
            let _ = MuxController::drain_host_effects_with(app, &mut warmup_sink);
            app.build_scene(1_440, 900, 1.0)?;
            Ok(())
        })
        .spawn()
}

fn inject_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let fixture = spawn_docked_fixture(&format!("mux-inj-{entry:?}"))?;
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
            let batch: InjectBatchParams = serde_json::from_value(click_input.clone())?;
            let bad_batch: InjectBatchParams = serde_json::from_value(invalid_input)?;
            let mut runtime = fixture.runtime().lock().map_err(|_| "Mux lock")?;
            let mut exec = fixture
                .host_effects_sink()
                .lock()
                .map_err(|_| "sink lock")?;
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
            let reply = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "inject",
                click_input.clone(),
            )?
            .ok_or("missing mux.inject reply")?;
            let count = usize::try_from(
                reply["dispatched_count"]
                    .as_u64()
                    .ok_or("missing dispatched_count")?,
            )?;
            let bad_reply = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "inject",
                invalid_input,
            )?
            .ok_or("missing rejected mux.inject reply")?;
            (count, bad_reply.is_string())
        }
        Entry::Keyboard | Entry::Simulator => {
            return Err("unsupported entry for mux.inject".into());
        }
    };

    if inject_duplicate_leaf {
        // REAL fixture-level duplicate click through `mux.inject`: active session & rejected state
        // remain identical while `RecordingHostEffectExecutor` records 2 real ActivateExternalApp
        // effects.
        let _ = fixture.click_target(EXTERNAL_VIEWPORT_HIT_ID)?;
    }

    assert!(rejected_ok, "invalid surface mux.inject must fail closed");
    let executed = fixture.host_effects();
    let activations: Vec<u32> = executed
        .iter()
        .filter_map(|e| match e {
            HostEffect::ActivateExternalApp { pid } => Some(*pid),
            _ => None,
        })
        .collect();
    if !inject_duplicate_leaf {
        assert_eq!(
            activations,
            vec![EXTERNAL_PID],
            "clicking docked external view must emit exactly 1 ActivateExternalApp effect"
        );
        assert_eq!(
            executed,
            vec![HostEffect::ActivateExternalApp { pid: EXTERNAL_PID }]
        );
    }

    // Subsequent drain must emit zero leftover effects.
    let mut extra_sink = RecordingHostEffectExecutor::new();
    {
        let mut runtime = fixture.runtime().lock().map_err(|_| "Mux lock")?;
        assert_eq!(
            MuxController::drain_host_effects_with(&mut runtime, &mut extra_sink),
            0
        );
    }

    let trace = json!({
        "dispatched_count": dispatched_count,
        "activations": activations,
        "rejected": rejected_ok,
    });
    fixture.shutdown()?;
    Ok(trace)
}

pub fn inject() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let trace = inject_trace(entry, false)?;
        println!("mux.inject {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "mux.inject")?;
    // Real fixture-level duplicate activation: final UI/rejection state matches while real
    // HostEffectExecutor records 2 ActivateExternalApp effects.
    let fault_trace = inject_trace(Entry::Cli, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault_trace,
        &["dispatched_count", "rejected"],
        "mux.inject",
    )?;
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

fn capture_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let fixture = spawn_docked_fixture(&format!("mux-cap-{entry:?}"))?;
    let root = fixture.root().to_path_buf();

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
            let mut runtime = fixture.runtime().lock().map_err(|_| "Mux lock")?;
            let cap = runtime.capture(&req)?;
            let mut rejected = true;
            for bad in bad_cases {
                let bad_req: CaptureRequest = serde_json::from_value(bad)?;
                rejected &= runtime.capture(&bad_req).is_err();
            }
            (cap.width, cap.height, cap.sha256, rejected)
        }
        Entry::Cli | Entry::Mcp => {
            let reply = invoke_frontend(entry, fixture.socket(), "mux", "capture", good_args)?
                .ok_or("missing mux.capture reply")?;
            let w = u32::try_from(reply["width"].as_u64().ok_or("missing width")?)?;
            let h = u32::try_from(reply["height"].as_u64().ok_or("missing height")?)?;
            let sha = reply["sha256"]
                .as_str()
                .ok_or("missing sha256")?
                .to_owned();
            let mut rejected = true;
            for bad in bad_cases {
                let bad_reply = invoke_frontend(entry, fixture.socket(), "mux", "capture", bad)?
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
    if inject_duplicate_leaf {
        // REAL fixture-level fault injection: leak an extra staging file in `global/captures/`
        // while keeping the promoted external PNG identical.
        fs::create_dir_all(&captures_dir)?;
        fs::write(captures_dir.join("leaked-staging.png"), &bytes)?;
    }
    let leftovers = if captures_dir.exists() {
        fs::read_dir(&captures_dir)?.count()
    } else {
        0
    };
    if !inject_duplicate_leaf {
        assert_eq!(
            leftovers, 0,
            "external --out promotion must leave zero staging files in global/captures/"
        );
    }
    assert_eq!(fs::read(&keep_file)?, b"sentinel");
    assert!(!world_out.exists());

    let trace = json!({
        "width": width,
        "height": height,
        "mode": 0o600u32,
        "leftovers": leftovers,
        "rejected": all_rejected,
    });
    fixture.shutdown()?;
    Ok(trace)
}

pub fn capture() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let trace = capture_trace(entry, false)?;
        println!("mux.capture {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "mux.capture")?;
    // Real fixture-level leaked staging file: promoted PNG matches identically while real
    // filesystem `leftovers == 1` is caught by the comparator.
    let fault_trace = capture_trace(Entry::Cli, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault_trace,
        &["width", "height", "mode", "rejected"],
        "mux.capture",
    )?;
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
