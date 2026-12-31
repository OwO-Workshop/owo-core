//! Tier 5 Control parity replays for `mux.prompt_jump` and `mux.select_output`
//! (`OwO-Workshop/owo-core#353`).
//!
//! Exercises UI gestures (`Shift+Cmd+Up/Down`, `Shift+Cmd+A`, `Shift+Cmd+Click` routed strictly
//! through `SessionControl::Connected` -> `owod`), `owo` CLI, and `owo mcp` against identical
//! isolated `owod` hubs, including window-resize reflow survival, lock-held timeout rejection,
//! `auto_repeat` suppression, oversized-output RPC frame cap, and fail-closed invalid/missing-prompt
//! rejection with zero state mutation. Never touches the macOS pasteboard.

use std::os::unix::net::UnixStream;

use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent};

fn osc133_fixture_bytes() -> Vec<u8> {
    let mut out = String::new();
    for i in 1..=4 {
        out.push_str("\x1b]133;A\x07");
        out.push_str(&format!("$ \x1b]133;B\x07run-{i}\r\n"));
        out.push_str("\x1b]133;C\x07");
        out.push_str(&format!(
            "block-{i}-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789\r\n"
        ));
        out.push_str(&format!("block-{i}-tail\r\n"));
        out.push_str("\x1b]133;D;0\x07");
    }
    out.push_str("\x1b]133;A\x07$ \x1b]133;B\x07");
    out.into_bytes()
}

fn key_tap(key: &str, mods: &[&str]) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: key.into(),
            modifiers: mods.iter().map(|m| (*m).to_owned()).collect(),
            count: 1,
        }],
        extra: Default::default(),
    }
}

fn shift_cmd_click_batch(x: f64, y: f64) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyDown {
                key: "cmd".into(),
                modifiers: vec![],
            },
            InjectEvent::KeyDown {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::PointerDown {
                x,
                y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x,
                y,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x,
                y,
                button: Some("left".into()),
            },
            InjectEvent::KeyUp {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::KeyUp {
                key: "cmd".into(),
                modifiers: vec![],
            },
        ],
        extra: Default::default(),
    }
}

fn spawn_osc133_fixture(prefix: &str, cols: u16, rows: u16, feed: &[u8]) -> Result<MuxControlFixture> {
    let feed_owned = feed.to_vec();
    let fixture = MuxControlFixture::builder(prefix)
        .clock_ms(10_000)
        .with_runtime_setup(move |rt| {
            let list = json!({"sessions":[
                {"session_id":"local-1","live":true},
                {"session_id":"local-2","live":true}
            ]});
            rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
            {
                let screen = rt.shell_mut().terminal_mut();
                screen.resize(cols, rows)?;
                screen.feed_bytes(&feed_owned);
            }
            // Fail closed offline so UI gestures can NEVER bypass `owod`.
            rt.shell_mut().require_selection_control();
            Ok(())
        })
        .spawn()?;
    until(|| {
        let connected = fixture
            .controller()
            .lock()
            .map_err(|_| "mux lock")?
            .runtime()
            .is_session_control_connected();
        Ok(connected)
    })?;
    Ok(fixture)
}

fn read_status(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    Ok(Value::Object(observer.dispatch_dynamic(
        "mux",
        "status",
        Default::default(),
        None,
    )?))
}

fn read_scroll(observer: &mut RpcClient<UnixStream>) -> Result<u64> {
    read_status(observer)?["terminal_scroll_offset"]
        .as_u64()
        .ok_or_else(|| "missing terminal_scroll_offset".into())
}

fn read_selection(observer: &mut RpcClient<UnixStream>) -> Result<Option<String>> {
    let res = observer.dispatch_dynamic(
        "mux",
        "selection",
        serde_json::from_value(json!({"session": "local-1"}))?,
        None,
    )?;
    Ok(res.get("text").and_then(Value::as_str).map(str::to_owned))
}

fn exercise_prompt_jump(
    entry: Entry,
    inject_duplicate_leaf: bool,
) -> Result<(Value, Option<Value>)> {
    let fixture = spawn_osc133_fixture(
        &format!("t5-osc133-jump-{entry:?}"),
        60,
        6,
        &osc133_fixture_bytes(),
    )?;
    let socket = fixture.socket().to_path_buf();
    let mux = Arc::clone(fixture.controller());
    let mut observer = fixture.hub().connect_client()?;
    assert_eq!(read_scroll(&mut observer)?, 0);

    // Auto-repeat held Shift+Cmd+Up on Simulator must NOT mutate scroll_offset.
    if matches!(entry, Entry::Simulator) {
        let batch = key_tap("up", &["shift", "cmd"]);
        mux.lock()
            .map_err(|_| "mux lock")?
            .runtime_mut()
            .inject_window_input(&batch, 1440, 900, true)?;
        thread::sleep(Duration::from_millis(80));
        assert_eq!(read_scroll(&mut observer)?, 0, "auto-repeat must not jump");
    }

    let invoke_jump = |observer: &mut RpcClient<UnixStream>,
                       dir: &str,
                       expect_change: bool|
     -> Result<(u64, Option<Value>)> {
        let before = read_scroll(observer)?;
        let reply = if matches!(entry, Entry::Simulator) {
            let key = if dir == "prev" { "up" } else { "down" };
            let batch = key_tap(key, &["shift", "cmd"]);
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let rt = ctrl.runtime_mut();
            let local_before = rt.shell().terminal().with_vt(|vt| vt.scroll_offset());
            rt.inject_window_input(&batch, 1440, 900, false)?;
            assert_eq!(
                rt.shell().terminal().with_vt(|vt| vt.scroll_offset()),
                local_before,
                "UI gesture must await owod owner, never mutate synchronously"
            );
            None
        } else {
            let r = invoke_frontend(
                entry,
                &socket,
                "mux",
                "prompt_jump",
                json!({"direction": dir, "session": "local-1"}),
            )?
            .ok_or("missing prompt_jump reply")?;
            Some(r)
        };
        if expect_change {
            until(|| Ok(read_scroll(observer)? != before))?;
        } else {
            thread::sleep(Duration::from_millis(80));
        }
        Ok((read_scroll(observer)?, reply))
    };

    let (off1, r1) = invoke_jump(&mut observer, "prev", true)?;
    let (off2, r2) = invoke_jump(&mut observer, "prev", true)?;
    let (off3, r3) = invoke_jump(&mut observer, "next", true)?;
    assert!(off1 > 0 && off2 > off1 && off3 < off2);

    let status_mid = read_status(&mut observer)?;
    assert_eq!(status_mid["active_session_id"], "local-1");
    assert_eq!(status_mid["selection_revision"], 0);

    // Resize narrow (28x6) to trigger reflow, scroll to bottom, then jump prev again.
    {
        let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
        let screen = ctrl.runtime_mut().shell_mut().terminal_mut();
        screen.with_vt_mut(|vt| vt.scroll_to_bottom());
        screen.resize(28, 6)?;
    }
    assert_eq!(read_scroll(&mut observer)?, 0);
    let (reflow_off, r_reflow) = invoke_jump(&mut observer, "prev", true)?;
    assert!(reflow_off > 0);

    if inject_duplicate_leaf {
        // REAL fixture-level duplicate jump bounce (`next` -> `prev`) through `owod`:
        // ALL final observable fields (`offsets`, `reflow_offset`, `no_prompt_offset`,
        // `active_session_id`, `selection_revision`) stay IDENTICAL while `owod`'s RPC journal
        // records 2 extra valid `mux.prompt_jump` dispatches!
        let _ = invoke_jump(&mut observer, "next", true)?;
        let (bounced_off, _) = invoke_jump(&mut observer, "prev", true)?;
        assert_eq!(bounced_off, reflow_off);
    }

    // Lock-held timeout check: timed-out prompt_jump must fail with Timeout and zero late mutation.
    {
        let before_timeout = read_scroll(&mut observer)?;
        let stall = mux.lock().map_err(|_| "mux lock")?;
        let mut timeout_client = fixture.hub().connect_client()?;
        let timed_out = timeout_client.dispatch_dynamic(
            "mux",
            "prompt_jump",
            serde_json::from_value(json!({"direction": "prev", "session": "local-1"}))?,
            Some(100),
        );
        assert!(timed_out.is_err(), "expected timeout while runtime locked");
        thread::sleep(Duration::from_millis(140));
        drop(stall);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            read_scroll(&mut observer)?,
            before_timeout,
            "timed-out prompt_jump must not apply late mutation"
        );
    }

    // Fail-closed invalid params & stale session on CLI/MCP must leave scroll_offset unchanged.
    let mut errors = Vec::new();
    if !matches!(entry, Entry::Simulator) {
        let before_err = read_scroll(&mut observer)?;
        for bad_args in [
            json!({"direction": "sideways"}),
            json!({"direction": "prev", "extra": 1}),
            json!({"direction": "prev", "session": "stale-session"}),
        ] {
            let err = invoke_frontend(entry, &socket, "mux", "prompt_jump", bad_args)?
                .ok_or("missing error reply")?;
            let msg = err
                .as_str()
                .ok_or_else(|| format!("expected error string, got {err}"))?;
            errors.push(msg.to_owned());
        }
        assert_eq!(
            read_scroll(&mut observer)?,
            before_err,
            "rejected calls must not mutate scroll"
        );
    }

    // Plain non-OSC-133 screen must fail closed (jumped: false, zero scroll mutation).
    {
        let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
        let screen = ctrl.runtime_mut().shell_mut().terminal_mut();
        screen.surface_mut().clear_scrollback();
        screen.feed_bytes(
            b"plain-0\r\nplain-1\r\nplain-2\r\nplain-3\r\nplain-4\r\nplain-5\r\nplain-6\r\nplain-7\r\n",
        );
    }
    let (no_prompt_off, r_none) = invoke_jump(&mut observer, "prev", false)?;
    assert_eq!(no_prompt_off, 0);

    let valid_jump_calls = fixture.hub().count_service_calls_where(
        "mux",
        "prompt_jump",
        if inject_duplicate_leaf { 8 } else { 6 },
        |args| {
            let dir_ok = matches!(
                args.get("direction").and_then(Value::as_str),
                Some("prev" | "next")
            );
            let no_extra = args.get("extra").is_none();
            let not_stale = args.get("session").and_then(Value::as_str) != Some("stale-session");
            dir_ok && no_extra && not_stale
        },
    )?;

    let final_status = read_status(&mut observer)?;
    let trace = json!({
        "offsets": [off1, off2, off3],
        "reflow_offset": reflow_off,
        "no_prompt_offset": no_prompt_off,
        "active_session_id": final_status["active_session_id"],
        "selection_revision": final_status["selection_revision"],
        "valid_jump_calls": valid_jump_calls,
    });
    let rpc_bundle = if matches!(entry, Entry::Simulator) {
        None
    } else {
        Some(json!({
            "r1": r1,
            "r2": r2,
            "r3": r3,
            "r_reflow": r_reflow,
            "r_none": r_none,
            "errors": errors,
        }))
    };
    fixture.shutdown()?;
    Ok((trace, rpc_bundle))
}

fn exercise_select_output(
    entry: Entry,
    inject_duplicate_leaf: bool,
) -> Result<(Value, Option<Value>)> {
    let fixture = spawn_osc133_fixture(
        &format!("t5-osc133-select-{entry:?}"),
        60,
        6,
        &osc133_fixture_bytes(),
    )?;
    let socket = fixture.socket().to_path_buf();
    let mux = Arc::clone(fixture.controller());
    let mut observer = fixture.hub().connect_client()?;
    assert_eq!(read_selection(&mut observer)?, None);

    // 1. Latest command output: Shift+Cmd+A vs CLI/MCP `select_output {}`.
    let r_latest = if matches!(entry, Entry::Simulator) {
        let batch = key_tap("a", &["shift", "cmd"]);
        {
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let rt = ctrl.runtime_mut();
            rt.inject_window_input(&batch, 1440, 900, false)?;
            assert_eq!(
                rt.shell().terminal_copy_selection(),
                None,
                "Shift+Cmd+A must await owod owner, never mutate synchronously"
            );
        }
        until(|| Ok(read_selection(&mut observer)?.is_some()))?;
        None
    } else {
        let reply = invoke_frontend(
            entry,
            &socket,
            "mux",
            "select_output",
            json!({"session": "local-1"}),
        )?
        .ok_or("missing select_output reply")?;
        assert_eq!(reply["selected"], true, "{reply}");
        assert_eq!(
            reply["text"].as_str(),
            read_selection(&mut observer)?.as_deref(),
            "reply text must match mux.selection"
        );
        Some(reply)
    };
    let latest_text =
        read_selection(&mut observer)?.ok_or("expected latest output selection")?;
    assert!(
        latest_text.contains("block-4-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789")
            && latest_text.contains("block-4-tail"),
        "unexpected latest selection: {latest_text:?}"
    );
    assert!(!latest_text.contains("run-4"));

    // 2. Narrow reflow (28x6) + jump to previous prompt, then row-targeted single-click
    //    (`Shift+Cmd+Click` on visible row 1) vs CLI/MCP `select_output {"row": 1}`.
    {
        let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
        let shell = ctrl.runtime_mut().shell_mut();
        shell.terminal_mut().resize(28, 6)?;
        shell.terminal_mut().surface_mut().clear_selection();
    }
    let jump_reply = observer.dispatch_dynamic(
        "mux",
        "prompt_jump",
        serde_json::from_value(json!({"direction": "prev", "session": "local-1"}))?,
        None,
    )?;
    assert_eq!(jump_reply.get("jumped"), Some(&Value::Bool(true)));
    assert_eq!(read_selection(&mut observer)?, None);

    let (row0_pt, row1_pt) = {
        let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
        let (scene, _) = ctrl.runtime_mut().build_scene(1440, 900, 1.0)?;
        let r0 = scene
            .texts
            .iter()
            .find(|t| t.id == "term_run_0_0")
            .ok_or("missing term_run_0_0")?;
        let r1 = scene
            .texts
            .iter()
            .find(|t| t.id == "term_run_1_0")
            .ok_or("missing term_run_1_0")?;
        ((r0.x + 12.0, r0.y + 10.0), (r1.x + 12.0, r1.y + 10.0))
    };

    let r_row = if matches!(entry, Entry::Simulator) {
        let click_batch = shift_cmd_click_batch(row1_pt.0, row1_pt.1);
        {
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let rt = ctrl.runtime_mut();
            rt.inject_window_input(&click_batch, 1440, 900, false)?;
            assert_eq!(
                rt.shell().terminal_copy_selection(),
                None,
                "Shift+Cmd+Click must await owod owner, never mutate synchronously"
            );
        }
        until(|| Ok(read_selection(&mut observer)?.is_some()))?;
        None
    } else {
        let reply = invoke_frontend(
            entry,
            &socket,
            "mux",
            "select_output",
            json!({"row": 1, "session": "local-1"}),
        )?
        .ok_or("missing row select_output reply")?;
        assert_eq!(reply["selected"], true, "{reply}");
        assert_eq!(
            reply["text"].as_str(),
            read_selection(&mut observer)?.as_deref()
        );
        Some(reply)
    };
    if inject_duplicate_leaf {
        // REAL fixture-level duplicate `mux.select_output` bounce (`latest` -> `row: 1`) through
        // `owod`: ALL final observable fields (`latest_text`, `reflowed_row_text`,
        // `oversized_truncated`, `selection_revision`) stay IDENTICAL while `owod`'s RPC journal
        // records 2 extra valid `mux.select_output` calls!
        let _ = observer.dispatch_dynamic(
            "mux",
            "select_output",
            serde_json::from_value(json!({"session": "local-1"}))?,
            None,
        )?;
        let _ = observer.dispatch_dynamic(
            "mux",
            "select_output",
            serde_json::from_value(json!({"row": 1, "session": "local-1"}))?,
            None,
        )?;
    }
    let reflowed_row_text =
        read_selection(&mut observer)?.ok_or("expected reflowed row output")?;
    assert!(
        reflowed_row_text.contains("-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789")
            && reflowed_row_text.contains("-tail"),
        "unexpected reflowed row output: {reflowed_row_text:?}"
    );

    // 3. Prompt row (row 0) is NOT command output -> selected: false, existing selection preserved
    //    across ALL three surfaces (UI Shift+Cmd+Click, CLI, MCP)!
    let r_prompt_row = if matches!(entry, Entry::Simulator) {
        let click_prompt = shift_cmd_click_batch(row0_pt.0, row0_pt.1);
        mux.lock()
            .map_err(|_| "mux lock")?
            .runtime_mut()
            .inject_window_input(&click_prompt, 1440, 900, false)?;
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            read_selection(&mut observer)?.as_deref(),
            Some(reflowed_row_text.as_str()),
            "Shift+Cmd+Click on prompt row must preserve existing selection"
        );
        None
    } else {
        let non_output = invoke_frontend(
            entry,
            &socket,
            "mux",
            "select_output",
            json!({"row": 0, "session": "local-1"}),
        )?
        .ok_or("missing prompt-row reply")?;
        assert_eq!(non_output["selected"], false, "{non_output}");
        assert!(non_output.get("text").is_none(), "{non_output}");
        assert_eq!(
            read_selection(&mut observer)?.as_deref(),
            Some(reflowed_row_text.as_str()),
            "non-output row must preserve existing selection"
        );
        Some(non_output)
    };

    // 4. Lock-held timeout check: timed-out select_output must reject with zero late mutation.
    {
        mux.lock()
            .map_err(|_| "mux lock")?
            .runtime_mut()
            .shell_mut()
            .terminal_mut()
            .surface_mut()
            .clear_selection();
        let stall = mux.lock().map_err(|_| "mux lock")?;
        let mut timeout_client = fixture.hub().connect_client()?;
        let timed_out = timeout_client.dispatch_dynamic(
            "mux",
            "select_output",
            serde_json::from_value(json!({"session": "local-1"}))?,
            Some(100),
        );
        assert!(timed_out.is_err(), "expected timeout while runtime locked");
        thread::sleep(Duration::from_millis(140));
        drop(stall);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            read_selection(&mut observer)?,
            None,
            "timed-out select_output must not apply late selection"
        );
    }

    // 5. Fail-closed invalid params / out-of-range row / stale session on CLI & MCP.
    let mut errors = Vec::new();
    if !matches!(entry, Entry::Simulator) {
        for bad_args in [
            json!({"row": 99, "session": "local-1"}),
            json!({"session": "stale-session"}),
            json!({"row": 1, "unknown": true}),
        ] {
            let err = invoke_frontend(entry, &socket, "mux", "select_output", bad_args)?
                .ok_or("missing error reply")?;
            let msg = err
                .as_str()
                .ok_or_else(|| format!("expected error string, got {err}"))?;
            errors.push(msg.to_owned());
        }
        assert_eq!(
            read_selection(&mut observer)?,
            None,
            "rejected calls must preserve existing selection"
        );
    }

    // 6. Oversized (>260 KiB) command output must cap RPC text cleanly without disconnecting owod.
    let oversized_truncated = {
        let mut big = String::with_capacity(280_000);
        big.push_str("\x1b]133;A\x07$ \x1b]133;B\x07big\r\n\x1b]133;C\x07");
        for i in 0..4_500 {
            use std::fmt::Write;
            let _ = writeln!(
                &mut big,
                "oversized-output-row-{i:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r"
            );
        }
        big.push_str("\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        {
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let screen = ctrl.runtime_mut().shell_mut().terminal_mut();
            screen.resize(80, 12)?;
            screen.surface_mut().clear_scrollback();
            screen.feed_bytes(big.as_bytes());
        }
        let reply = observer.dispatch_dynamic(
            "mux",
            "select_output",
            serde_json::from_value(json!({"session": "local-1"}))?,
            None,
        )?;
        assert_eq!(reply.get("selected"), Some(&Value::Bool(true)));
        assert_eq!(reply.get("truncated"), Some(&Value::Bool(true)));
        // Verify owod connection is still healthy right after oversized reply.
        let st = read_status(&mut observer)?;
        assert_eq!(st["hub_connected"], true);
        true
    };

    let valid_select_calls = fixture.hub().count_service_calls_where(
        "mux",
        "select_output",
        if inject_duplicate_leaf { 7 } else { 5 },
        |args| {
            let row_ok = args.get("row").and_then(Value::as_u64).is_none_or(|r| r < 50);
            let no_unknown = args.get("unknown").is_none();
            let not_stale = args.get("session").and_then(Value::as_str) != Some("stale-session");
            row_ok && no_unknown && not_stale
        },
    )?;

    let final_selection_rev = read_status(&mut observer)?["selection_revision"].clone();
    let trace = json!({
        "latest_text": latest_text,
        "reflowed_row_text": reflowed_row_text,
        "oversized_truncated": oversized_truncated,
        "selection_revision": final_selection_rev,
        "valid_select_calls": valid_select_calls,
    });
    let rpc_bundle = if matches!(entry, Entry::Simulator) {
        None
    } else {
        Some(json!({
            "r_latest": r_latest,
            "r_row": r_row,
            "r_prompt_row": r_prompt_row,
            "errors": errors,
        }))
    };
    fixture.shutdown()?;
    Ok((trace, rpc_bundle))
}

pub(super) fn prompt_jump() -> Result {
    let mut traces = Vec::new();
    let mut rpc_replies = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let (trace, rpc) = exercise_prompt_jump(entry, false)?;
        println!(
            "{}",
            json!({"action": "mux.prompt_jump", "entry": format!("{entry:?}"), "trace": trace})
        );
        traces.push(trace);
        if let Some(bundle) = rpc {
            rpc_replies.push(bundle);
        }
    }
    assert_parity_traces_match(&traces, "mux.prompt_jump")?;
    assert_eq!(rpc_replies.len(), 2);
    assert_eq!(
        rpc_replies[0], rpc_replies[1],
        "CLI and MCP prompt_jump replies (including prompt_row and errors) must match identically"
    );
    // Real fixture-level duplicate jump bounce: ALL final observable state keys match
    // identically while `owod` RPC journal records +2 real `mux.prompt_jump` dispatches.
    let (fault, _) = exercise_prompt_jump(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &[
            "offsets",
            "reflow_offset",
            "no_prompt_offset",
            "active_session_id",
            "selection_revision",
        ],
        "mux.prompt_jump",
    )?;
    println!(
        "{}",
        json!({
            "action": "mux.prompt_jump",
            "case": "Shift+Cmd+Up/Down prev/next, narrow reflow survival, timeout, repeat, and fail-closed rejection",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

pub(super) fn select_output() -> Result {
    let mut traces = Vec::new();
    let mut rpc_replies = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let (trace, rpc) = exercise_select_output(entry, false)?;
        println!(
            "{}",
            json!({"action": "mux.select_output", "entry": format!("{entry:?}"), "trace": trace})
        );
        traces.push(trace);
        if let Some(bundle) = rpc {
            rpc_replies.push(bundle);
        }
    }
    assert_parity_traces_match(&traces, "mux.select_output")?;
    assert_eq!(rpc_replies.len(), 2);
    assert_eq!(
        rpc_replies[0], rpc_replies[1],
        "CLI and MCP select_output replies (including errors) must match identically"
    );
    // Real fixture-level duplicate select_output bounce: ALL final observable state keys match
    // identically while `owod` RPC journal records +2 real `mux.select_output` dispatches.
    let (fault, _) = exercise_select_output(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &[
            "latest_text",
            "reflowed_row_text",
            "oversized_truncated",
            "selection_revision",
        ],
        "mux.select_output",
    )?;
    println!(
        "{}",
        json!({
            "action": "mux.select_output",
            "case": "Shift+Cmd+A latest output, Shift+Cmd+Click row output after reflow, prompt-row no-op, timeout, oversized cap, and fail-closed rejection",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
