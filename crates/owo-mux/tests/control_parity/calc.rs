//! Tier 5 OwO Control Parity (`PROG-104`) for OwO Calc (`#711`, 0-debt seed).
//!
//! Exercises all 5 seed `calc.*` verbs (`calc.workbook_open`, `calc.status`, `calc.tab_get`,
//! `calc.tab_edit`, `calc.eval`) against the SAME isolated `owod` (`IsolatedHub`) and real
//! `owo-calcd` (`CalcDaemon` + `HardenedWorkbookStore`):
//! - `Entry::Simulator` — organic OwO Mux UI (`MuxControlFixture` via `mux.inject` / `StateTable`
//!   projection + `mux.capture` — ZERO synthetic test-only shell backdoors)
//! - `Entry::Cli` — production `owo calc ...` parser & dynamic dispatcher
//! - `Entry::Mcp` — production `owo mcp` stdio JSON-RPC (`owo_calc_*`)
//!
//! Note: `calc.eval` interactive UI (`⌥`-drag scrubbing) lands in Wave 5 `#718`, so Wave 2
//! exercises `calc.eval` across `Entry::Cli` and `Entry::Mcp` (explicitly recorded in
//! `spec/control-parity/inventory.json` `gaps[]`).
//!
//! Also proves:
//! - Real fixture-level fault/duplicate-effect detection (`assert_real_fault_rejected`,
//!   `OWO_EXPECT_FAIL_PROOF=1`)
//! - `owod`-offline fail-closed banner & zero disk bypass (`hub.stop()` -> `stale == true`)
//! - `calc.tab_get` & `calc.status` ANSI/bidi/Unicode-Tag sanitization + `"content_trust": "untrusted_data"`
//! - `owo-log.db` `redact_args` + `calc.eval` `journal_policy: "skip"` + `MonitorWire` redaction
//!   (`0` raw expression/value sentinel leaks anywhere)

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use owo_calcd::sanitize::{contains_forbidden_control_or_bidi, CONTENT_TRUST_UNTRUSTED_DATA};
use owo_calcd::service::{CalcDaemon, CalcService};
use owo_calcd::store::{
    default_tab_source, managed_mirror_path, HardenedWorkbookStore, ManagedSlug, WorkbookId,
    DEFAULT_TAB_TITLE,
};
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::left_rail::SessionKind;
use serde_json::{json, Map, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    FixtureTempDir, IsolatedHub, MuxControlFixture, Result,
};

const REDACT_SENTINEL: &str = "secret_salary_998877";

/// Reusable isolated `owod` + real `owo-calcd` + connected `MuxControlFixture` test bed.
/// Shared by Wave 2 `#711` seed parity and extensible by Wave 3 `#715` (`calc.format`/`calc.export`).
pub(super) struct CalcParityEnv {
    hub: Option<IsolatedHub>,
    fixture: Option<MuxControlFixture>,
    daemon_stop: Arc<AtomicBool>,
    daemon_thread: Option<JoinHandle<()>>,
    /// Dedicated temp dir independent of `IsolatedHub`'s root so `stop_hub_early()` can stop
    /// `owod` and drop `IsolatedHub` without deleting `calc_dir` or `.mmd` mirrors on disk.
    _calc_tmp: FixtureTempDir,
    calc_dir: PathBuf,
    root_dir: PathBuf,
    socket: PathBuf,
}

impl CalcParityEnv {
    pub(super) fn start(label: &str) -> Result<Self> {
        let hub = IsolatedHub::start(label)?;
        let root_dir = hub.root().to_path_buf();
        let socket = hub.socket().to_path_buf();
        let calc_tmp = FixtureTempDir::new(&format!("{label}-calc"))?;
        let calc_dir = calc_tmp.path().join("products").join("calc");
        fs::create_dir_all(&calc_dir)?;

        // Enable `calc` plugin on the isolated `owod` hub before daemon registration.
        let _ = hub.config_set("plugins.enabled", json!(["calc"]))?;

        let store = HardenedWorkbookStore::open(&calc_dir)?;
        let service = CalcService::new(store);
        let daemon_stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&daemon_stop);
        let sock_clone = socket.clone();
        let daemon_thread = thread::spawn(move || {
            let _ = CalcDaemon::run_reconnecting_with_wake(&sock_clone, service, &stop_clone, None);
        });

        // Wait until `calc.status` answers over `owod.sock`.
        until(|| Ok(hub.dispatch_dynamic("calc", "status", Map::new()).is_ok()))?;

        let fixture = MuxControlFixture::builder(format!("{label}-mux"))
            .attach_to_hub(&hub)
            .clock_ms(10_000)
            .spawn()?;

        // Wait until `MuxRuntime` has discovered `calc` in `live_plugin_slots`.
        until(|| {
            let ctrl = fixture.controller().lock().map_err(|_| "Mux lock")?;
            Ok(ctrl
                .runtime()
                .shell()
                .live_plugin_slots()
                .iter()
                .any(|slot| slot.service_id == "calc"))
        })?;

        Ok(Self {
            hub: Some(hub),
            fixture: Some(fixture),
            daemon_stop,
            daemon_thread: Some(daemon_thread),
            _calc_tmp: calc_tmp,
            calc_dir,
            root_dir,
            socket,
        })
    }

    pub(super) fn hub(&self) -> Result<&IsolatedHub> {
        self.hub.as_ref().ok_or_else(|| "hub already stopped".into())
    }

    pub(super) fn fixture(&self) -> Result<&MuxControlFixture> {
        self.fixture
            .as_ref()
            .ok_or_else(|| "fixture already shut down".into())
    }

    pub(super) fn socket(&self) -> &Path {
        &self.socket
    }

    pub(super) fn calc_dir(&self) -> &Path {
        &self.calc_dir
    }

    pub(super) fn mirror_path(&self, wb_id: &str, slug: &str) -> Result<PathBuf> {
        let wb = WorkbookId::parse(wb_id)?;
        let managed = ManagedSlug::parse(slug)?;
        Ok(managed_mirror_path(
            &self.calc_dir().join("workbooks"),
            &wb,
            &managed,
        ))
    }

    pub(super) fn calc_status_state(&self) -> Result<Value> {
        let res = self.hub()?.state_get("calc", "calc.status")?;
        Ok(res["entries"][0]["payload"].clone())
    }

    pub(super) fn open_scratch_and_focus_mux(&self) -> Result {
        self.open_workbook_and_focus_mux("scratch", "Scratch")
    }

    pub(super) fn open_workbook_and_focus_mux(&self, wb_id: &str, title: &str) -> Result {
        let _ = self.hub()?.dispatch_dynamic(
            "calc",
            "workbook_open",
            serde_json::from_value(json!({"id": wb_id, "title": title}))?,
        )?;
        self.wait_for_calc_tile_hydrated(wb_id, 0)?;
        let target = format!("session_tile_calc:{wb_id}");
        let expected_sid = format!("calc:{wb_id}");
        let _ = self.fixture()?.click_target(&target)?;
        until(|| {
            let ctrl = self.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            Ok(ctrl.runtime().shell().left_rail().active_session_id() == expected_sid)
        })?;
        Ok(())
    }

    pub(super) fn wait_for_calc_tile_hydrated(&self, wb_id: &str, min_tab_rev: u64) -> Result {
        let sid = format!("calc:{wb_id}");
        until(|| {
            let ctrl = self.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            let shell = ctrl.runtime().shell();
            let tile_ok = shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == sid && s.kind == SessionKind::Calc);
            let view_ok = shell
                .surfaces()
                .calc_view(wb_id)
                .is_some_and(|v| v.hydrated && v.editor.authoritative_tab_rev() >= min_tab_rev);
            Ok(tile_ok && view_ok)
        })
    }

    pub(super) fn stop_hub_early(&mut self) {
        if let Some(mut hub) = self.hub.take() {
            hub.stop();
        }
    }

    /// Scans both `log.query` RPC rows and raw `owo-log.db` / `-wal` bytes for `needle`.
    pub(super) fn owo_log_db_contains(&self, needle: &str) -> Result<bool> {
        let mut params = Map::new();
        params.insert("kind".into(), json!("rpc"));
        params.insert("limit".into(), json!(500));
        let queried = self.hub()?.call_raw("log.query", params)?;
        if serde_json::to_string(&queried)?.contains(needle) {
            return Ok(true);
        }
        let needle_bytes = needle.as_bytes();
        for rel in [
            "owo-log.db",
            "owo-log.db-wal",
            "db/owo-log.db",
            "db/owo-log.db-wal",
        ] {
            let path = self.root_dir.join(rel);
            if path.is_file() {
                let raw = fs::read(&path)?;
                if raw.windows(needle_bytes.len()).any(|w| w == needle_bytes) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Scans every recorded `MonitorWire` frame in OwO Mux for raw Calc secrets/values.
    pub(super) fn assert_monitor_wire_redacted(&self, forbidden_needles: &[&str]) -> Result {
        let ctrl = self.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
        for frame in ctrl.runtime().shell().monitor_wire().wire_frames() {
            let serialized = serde_json::to_string(&frame.payload)?;
            for needle in forbidden_needles {
                if serialized.contains(needle) {
                    return Err(format!(
                        "raw Calc value/secret {needle:?} leaked into MonitorWire frame {}: {serialized}",
                        frame.method
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    pub(super) fn shutdown(mut self) -> Result {
        if let Some(fixture) = self.fixture.take() {
            fixture.shutdown()?;
        }
        self.daemon_stop.store(true, Ordering::Release);
        if let Some(handle) = self.daemon_thread.take() {
            let _ = handle.join();
        }
        if let Some(mut hub) = self.hub.take() {
            hub.stop();
        }
        Ok(())
    }
}

impl Drop for CalcParityEnv {
    fn drop(&mut self) {
        if let Some(fixture) = self.fixture.take() {
            let _ = fixture.shutdown();
        }
        self.daemon_stop.store(true, Ordering::Release);
        if let Some(handle) = self.daemon_thread.take() {
            let _ = handle.join();
        }
        if let Some(mut hub) = self.hub.take() {
            hub.stop();
        }
    }
}

pub(super) fn assert_json_strings_sanitized(value: &Value, key: Option<&str>) -> Result {
    match value {
        Value::String(s) => {
            let allow_nl = key == Some("source_text");
            if contains_forbidden_control_or_bidi(s, allow_nl) || s.contains("[31m") {
                return Err(format!("unsanitized string leaf (key={key:?}): {s:?}").into());
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_json_strings_sanitized(item, key)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if contains_forbidden_control_or_bidi(k, false) {
                    return Err(format!("unsanitized key: {k:?}").into());
                }
                assert_json_strings_sanitized(v, Some(k.as_str()))?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. calc.workbook_open
// ---------------------------------------------------------------------------

fn exercise_workbook_open(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let env = CalcParityEnv::start(&format!("t5-calc-open-{entry:?}"))?;
    let res = (|| -> Result<Value> {
        let reply = match entry {
            Entry::Simulator => {
                // Production UI gesture: open Session Picker (Cmd+P) and click live-plugin-calc.
                let _ = env.fixture()?.press_key("p", true, false)?;
                let _ = env
                    .fixture()?
                    .click_target("session_picker_core_live-plugin-calc")?;
                None
            }
            Entry::Cli | Entry::Mcp => Some(
                invoke_frontend(
                    entry,
                    env.socket(),
                    "calc",
                    "workbook_open",
                    json!({"id": "scratch"}),
                )?
                .ok_or("missing calc.workbook_open reply")?,
            ),
            other => return Err(format!("unsupported entry {other:?}").into()),
        };

        env.wait_for_calc_tile_hydrated("scratch", 0)?;

        // Verify SessionKind::Calc (NEVER ExternalApp("calc")) and mirror file exists.
        {
            let ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            let shell = ctrl.runtime().shell();
            assert!(
                !shell.surfaces().has_docked_surfaces(),
                "calc.workbook_open must NEVER spawn ExternalApp(\"calc\")"
            );
            let tile = shell
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "calc:scratch")
                .ok_or("calc:scratch tile missing")?;
            assert_eq!(tile.kind, SessionKind::Calc);
            assert_eq!(tile.monogram(), "CAL");
        }

        if inject_duplicate_leaf {
            // REAL extra workbook creation + reopen scratch: final active workbook stays
            // "scratch" identically while real workbook_rev / file count diverges!
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "workbook_open",
                json!({"id": "extra"}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "workbook_open",
                json!({"id": "scratch"}),
            )?;
            until(|| Ok(env.calc_status_state()?["active_wb_id"] == json!("scratch")))?;
        }

        if let Some(ref rep) = reply {
            assert_eq!(rep["wb_id"], json!("scratch"));
            assert_eq!(rep["active_tab_id"], json!("main"));
            assert_eq!(rep["created"], json!(true));
        }

        let state = env.calc_status_state()?;
        let mirror = env.mirror_path("scratch", "main")?;
        assert!(mirror.is_file(), "managed .mmd mirror must exist");
        let workbooks_count = fs::read_dir(env.calc_dir().join("workbooks"))?.count();

        Ok(json!({
            "active_wb_id": state["active_wb_id"],
            "active_tab_id": state["active_tab_id"],
            "workbook_rev": state["workbook_rev"],
            "tab_rev": state["tab_rev"],
            "eval_rev": state["eval_rev"],
            "workbooks_count": workbooks_count,
        }))
    })();
    env.shutdown()?;
    res
}

pub(super) fn workbook_open() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise_workbook_open(entry, false)?;
        println!("calc.workbook_open {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "calc.workbook_open")?;
    let fault = exercise_workbook_open(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["active_wb_id", "active_tab_id", "tab_rev"],
        "calc.workbook_open",
    )?;
    println!(
        "{}",
        json!({"action": "calc.workbook_open", "case": "open scratch workbook via UI picker, CLI, MCP", "duplicate_control": "detected", "status": "verified"})
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. calc.status (organic StateTable + mux.capture projection vs CLI & MCP)
// ---------------------------------------------------------------------------

fn exercise_status(entry: Entry, inject_extra_edit: bool) -> Result<Value> {
    let env = CalcParityEnv::start(&format!("t5-calc-status-{entry:?}"))?;
    let res = (|| -> Result<Value> {
        env.open_scratch_and_focus_mux()?;
        let _ = env.hub()?.dispatch_dynamic(
            "calc",
            "tab_edit",
            serde_json::from_value(json!({
                "wb_id": "scratch",
                "tab_id": "main",
                "text": "a = 0.1 + 0.2\nprev * 10",
                "expected_tab_rev": 0
            }))?,
        )?;
        env.wait_for_calc_tile_hydrated("scratch", 1)?;

        if inject_extra_edit {
            // REAL extra edit through owod with identical KPI ("3") while tab_rev/eval_rev bump 1 -> 2!
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": "a = 0.1 + 0.2\nprev * 10 // rev2",
                    "expected_tab_rev": 1
                }),
            )?;
            env.wait_for_calc_tile_hydrated("scratch", 2)?;
        }

        let observed = match entry {
            Entry::Simulator => {
                // Organic UI surface observation: `mux.capture` + rendered scene texts + StateTable projection.
                let cap = env.fixture()?.capture_sized(Some(1440), Some(900), None, true)?;
                let rects = cap["layout_rects"]
                    .as_array()
                    .ok_or("mux.capture missing layout_rects")?;
                assert!(
                    rects
                        .iter()
                        .any(|r| r["id"].as_str() == Some("calc_editor_viewport")),
                    "calc_editor_viewport missing from mux.capture layout_rects"
                );
                assert!(
                    !rects.iter().any(|r| {
                        r["id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("calc_center_tab_"))
                    }),
                    "Calc center pane MUST have 0 calc_center_tab_* layout rects"
                );
                let mut ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
                let (scene, _) = ctrl.runtime_mut().build_scene(1440, 900, 1.0)?;
                let status_left = scene
                    .texts
                    .iter()
                    .find(|t| t.id == "calc_status_left")
                    .map(|t| t.text.as_str())
                    .ok_or("calc_status_left text missing from rendered scene")?;
                assert!(
                    status_left.contains("Scratch") && status_left.contains(DEFAULT_TAB_TITLE),
                    "calc_status_left missing workbook/tab title: {status_left:?}"
                );
                let status_kpi = scene
                    .texts
                    .iter()
                    .find(|t| t.id == "calc_status_kpi")
                    .map(|t| t.text.as_str())
                    .ok_or("calc_status_kpi text missing from rendered scene")?;
                assert_eq!(status_kpi, "= 3");

                let view = ctrl
                    .runtime()
                    .shell()
                    .surfaces()
                    .calc_view("scratch")
                    .ok_or("calc view missing")?;
                json!({
                    "active_wb_id": view.wb_id,
                    "active_tab_id": view.active_tab_id,
                    "workbook_rev": view.workbook_rev,
                    "tab_rev": view.editor.authoritative_tab_rev(),
                    "eval_rev": view.editor.authoritative_eval_rev(),
                    "error_count": view.error_count,
                    "active_kpi": view.active_kpi,
                })
            }
            Entry::Cli | Entry::Mcp => {
                // Unknown argument must fail closed with typed InvalidParams without mutating state.
                let invalid =
                    invoke_frontend(entry, env.socket(), "calc", "status", json!({"bogus": 1}))?
                        .ok_or("missing invalid calc.status reply")?;
                let invalid_msg = invalid.as_str().ok_or_else(|| {
                    format!("unknown argument to calc.status must be rejected; got {invalid}")
                })?;
                let lower = invalid_msg.to_ascii_lowercase();
                assert!(
                    lower.contains("unexpected") || lower.contains("invalid") || lower.contains("bogus"),
                    "calc.status unknown arg must report typed InvalidParams; got {invalid_msg:?}"
                );
                let rep = invoke_frontend(entry, env.socket(), "calc", "status", json!({}))?
                    .ok_or("missing calc.status reply")?;
                json!({
                    "active_wb_id": rep["active_wb_id"],
                    "active_tab_id": rep["active_tab_id"],
                    "workbook_rev": rep["workbook_rev"],
                    "tab_rev": rep["tab_rev"],
                    "eval_rev": rep["eval_rev"],
                    "error_count": rep["error_count"],
                    "active_kpi": rep["active_kpi"],
                })
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        };

        // Read-only invariant: status leaves tab_rev unchanged.
        let expected_rev = if inject_extra_edit { 2 } else { 1 };
        assert_eq!(env.calc_status_state()?["tab_rev"], json!(expected_rev));
        Ok(observed)
    })();
    env.shutdown()?;
    res
}

pub(super) fn status() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise_status(entry, false)?;
        println!("calc.status {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "calc.status")?;
    let fault = exercise_status(Entry::Cli, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["active_wb_id", "active_tab_id", "active_kpi", "error_count"],
        "calc.status",
    )?;
    println!(
        "{}",
        json!({"action": "calc.status", "case": "read active workbook/tab metadata & 0 center tabs", "duplicate_control": "detected", "status": "verified"})
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. calc.tab_get (organic StateTable-triggered fetch + sanitization + MonitorWire redaction)
// ---------------------------------------------------------------------------

fn exercise_tab_get(entry: Entry) -> Result<Value> {
    let env = CalcParityEnv::start(&format!("t5-calc-get-{entry:?}"))?;
    let res = (|| -> Result<Value> {
        let poisoned_title = "Q1 \u{202E}\u{E0041}\x1b[31mBudget\x1b[0m";
        env.open_workbook_and_focus_mux("scratch", poisoned_title)?;
        // Verify published `calc.status` StateTable payload is sanitized too!
        assert_json_strings_sanitized(&env.calc_status_state()?, None)?;

        // Wait for the initial hydrate `calc.tab_get` journal row so `tab_get_before` is exact.
        let tab_get_before = env
            .hub()?
            .count_service_calls_where("calc", "tab_get", 1, |_| true)?;

        let dirty_text = format!(
            "// {REDACT_SENTINEL} € \u{202E}\u{E0041}\x1b[31mred\x1b[0m\nπ ÷ 2\n0.1 + 0.2"
        );
        let _ = env.hub()?.dispatch_dynamic(
            "calc",
            "tab_edit",
            serde_json::from_value(json!({
                "wb_id": "scratch",
                "tab_id": "main",
                "text": dirty_text,
                "expected_tab_rev": 0
            }))?,
        )?;
        // Organic StateTable `calc.status` delta (tab_rev 0 -> 1) triggers Mux `calc.tab_get`!
        env.wait_for_calc_tile_hydrated("scratch", 1)?;

        let observed = match entry {
            Entry::Simulator => {
                // Prove Mux organically dispatched a real `calc.tab_get` RPC over `owod.sock`
                // (no synthetic shell queue injection!).
                let tab_get_after = env.hub()?.count_service_calls_where(
                    "calc",
                    "tab_get",
                    tab_get_before + 1,
                    |_| true,
                )?;
                assert!(
                    tab_get_after > tab_get_before,
                    "Mux must organically invoke calc.tab_get on calc.status delta"
                );
                // Prove MonitorWire never captures raw Calc source or KPI values (`PROG-081`).
                env.assert_monitor_wire_redacted(&[REDACT_SENTINEL, "π ÷ 2"])?;

                let ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
                let view = ctrl
                    .runtime()
                    .shell()
                    .surfaces()
                    .calc_view("scratch")
                    .ok_or("calc view missing")?;
                let val = json!({
                    "wb_id": view.wb_id,
                    "tab_id": view.active_tab_id,
                    "source_text": view.editor.text(),
                    "kpi": view.active_kpi,
                    "tab_rev": view.editor.authoritative_tab_rev(),
                    "eval_rev": view.editor.authoritative_eval_rev(),
                    "content_trust": view.content_trust,
                });
                assert_json_strings_sanitized(&val, None)?;
                val
            }
            Entry::Cli | Entry::Mcp => {
                let rep = invoke_frontend(
                    entry,
                    env.socket(),
                    "calc",
                    "tab_get",
                    json!({"wb_id": "scratch", "tab_id": "main"}),
                )?
                .ok_or("missing calc.tab_get reply")?;
                assert_json_strings_sanitized(&rep, None)?;
                assert_eq!(rep["content_trust"], json!(CONTENT_TRUST_UNTRUSTED_DATA));
                json!({
                    "wb_id": rep["wb_id"],
                    "tab_id": rep["tab_id"],
                    "source_text": rep["source_text"],
                    "kpi": rep["kpi"],
                    "tab_rev": rep["tab_rev"],
                    "eval_rev": rep["eval_rev"],
                    "content_trust": rep["content_trust"],
                })
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        };

        let src = observed["source_text"]
            .as_str()
            .ok_or("missing source_text")?;
        assert!(src.contains('π') && src.contains('€') && src.contains('÷'));
        assert!(!src.contains('\u{202E}') && !src.contains('\u{E0041}') && !src.contains("[31m"));
        assert_eq!(
            observed["content_trust"],
            json!(CONTENT_TRUST_UNTRUSTED_DATA)
        );
        assert_eq!(observed["kpi"], json!("0.3"));
        Ok(observed)
    })();
    env.shutdown()?;
    res
}

pub(super) fn tab_get() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise_tab_get(entry)?;
        println!("calc.tab_get {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "calc.tab_get")?;
    println!(
        "{}",
        json!({"action": "calc.tab_get", "case": "sanitized source + untrusted_data marker + MonitorWire redaction across UI, CLI, MCP", "status": "verified"})
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. calc.tab_edit (CAS, redact_args scan, MonitorWire redaction, real duplicate-effect control)
// ---------------------------------------------------------------------------

fn exercise_tab_edit(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let env = CalcParityEnv::start(&format!("t5-calc-edit-{entry:?}"))?;
    let res = (|| -> Result<Value> {
        env.open_scratch_and_focus_mux()?;
        let initial_source = default_tab_source(DEFAULT_TAB_TITLE);
        let body_edit = format!("{REDACT_SENTINEL} = 0.1 + 0.2\nprev * 10");
        let full_text = format!("{initial_source}{body_edit}");

        match entry {
            Entry::Simulator => {
                // Deliver text via the real in-process AppKit window input path
                // (`inject_window_input`) rather than `mux.inject` RPC, so `owod` only sees
                // the redacted `calc.tab_edit` RPC (never a test-harness `mux.inject` RPC
                // payload containing raw user text). Initial hydrate places caret right after
                // the `---` frontmatter fence so typing writes cleanly into the sheet body and
                // produces byte-identical source to CLI/MCP `tab_edit`.
                let mut ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
                let _ = ctrl.runtime_mut().inject_window_input(
                    &InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::Text {
                            text: body_edit.clone(),
                        }],
                        extra: Default::default(),
                    },
                    1440,
                    900,
                    false,
                )?;
            }
            Entry::Cli | Entry::Mcp => {
                let rep = invoke_frontend(
                    entry,
                    env.socket(),
                    "calc",
                    "tab_edit",
                    json!({
                        "wb_id": "scratch",
                        "tab_id": "main",
                        "text": full_text,
                        "expected_tab_rev": 0
                    }),
                )?
                .ok_or("missing calc.tab_edit reply")?;
                assert_eq!(rep["tab_rev"], json!(1), "{rep}");
                assert_eq!(rep["kpi"], json!("3"), "{rep}");
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        }

        // Wait for authoritative commit + Mux sync.
        env.wait_for_calc_tile_hydrated("scratch", 1)?;

        // Verify CAS rejection on stale expected_tab_rev == 0 through this frontend (`effect == 0`).
        let conflict_entry = match entry {
            Entry::Simulator => Entry::Cli,
            other => other,
        };
        let stale_reply = invoke_frontend(
            conflict_entry,
            env.socket(),
            "calc",
            "tab_edit",
            json!({
                "wb_id": "scratch",
                "tab_id": "main",
                "text": "stale = 999",
                "expected_tab_rev": 0
            }),
        )?
        .ok_or("missing stale conflict reply")?;
        let stale_msg = stale_reply
            .as_str()
            .ok_or_else(|| format!("stale CAS expected_tab_rev=0 must fail closed; got {stale_reply}"))?;
        assert!(
            stale_msg.to_ascii_lowercase().contains("conflict"),
            "stale CAS rejection must report typed Conflict; got {stale_msg:?}"
        );
        assert_eq!(env.calc_status_state()?["tab_rev"], json!(1));

        // Verify `owo-log.db` redact_args: `text_bytes` logged, ZERO raw `text` arg in journal/DB.
        let edit_journal_rows = env.hub()?.count_service_calls_where("calc", "tab_edit", 1, |args| {
            args.get("text_bytes").is_some() && args.get("text").is_none()
        })?;
        assert!(
            edit_journal_rows >= 1,
            "calc.tab_edit must record redacted text_bytes in owo-log.db"
        );
        let unredacted_rows = env
            .hub()?
            .count_service_calls_where("calc", "tab_edit", 0, |args| args.get("text").is_some())?;
        assert_eq!(
            unredacted_rows, 0,
            "calc.tab_edit must NEVER log raw `text` argument in owo-log.db"
        );
        assert!(
            !env.owo_log_db_contains(REDACT_SENTINEL)?,
            "raw user expression sentinel leaked into owo-log.db!"
        );
        env.assert_monitor_wire_redacted(&[REDACT_SENTINEL, "0.1 + 0.2"])?;

        if inject_duplicate_leaf {
            // REAL fixture-level duplicate edit + revert through owod: final source_text & KPI
            // match identically while tab_rev advances 1 -> 3 (+2) and comparator catches it!
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": "temp = 99",
                    "expected_tab_rev": 1
                }),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": full_text,
                    "expected_tab_rev": 2
                }),
            )?;
            env.wait_for_calc_tile_hydrated("scratch", 3)?;
        }

        let mirror_disk = fs::read_to_string(env.mirror_path("scratch", "main")?)?;
        let state = env.calc_status_state()?;
        let (mux_text, mux_kpi) = {
            let ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            let view = ctrl
                .runtime()
                .shell()
                .surfaces()
                .calc_view("scratch")
                .ok_or("calc view missing")?;
            (view.editor.text().to_owned(), view.active_kpi.clone())
        };
        Ok(json!({
            "source_text": mirror_disk,
            "mux_text": mux_text,
            "kpi": state["active_kpi"],
            "mux_kpi": mux_kpi,
            "error_count": state["error_count"],
            "tab_rev": state["tab_rev"],
            "eval_rev": state["eval_rev"],
        }))
    })();
    env.shutdown()?;
    res
}

pub(super) fn tab_edit() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise_tab_edit(entry, false)?;
        println!("calc.tab_edit {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "calc.tab_edit")?;
    let fault = exercise_tab_edit(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["source_text", "mux_text", "kpi", "mux_kpi", "error_count"],
        "calc.tab_edit",
    )?;
    println!(
        "{}",
        json!({"action": "calc.tab_edit", "case": "CAS edit + redact_args + MonitorWire redaction + duplicate control", "duplicate_control": "detected", "status": "verified"})
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. calc.eval (ephemeral read-only preview across CLI & MCP, journal_policy: "skip", 0 mutations)
//    Interactive UI (`⌥`-drag scrubbing) lands in Wave 5 `#718` (explicitly listed in inventory.json gaps[]).
// ---------------------------------------------------------------------------

fn exercise_eval(entry: Entry, inject_write_fault: bool) -> Result<Value> {
    let env = CalcParityEnv::start(&format!("t5-calc-eval-{entry:?}"))?;
    let res = (|| -> Result<Value> {
        env.open_scratch_and_focus_mux()?;
        let mirror_before = fs::read_to_string(env.mirror_path("scratch", "main")?)?;
        let preview_text = format!("{REDACT_SENTINEL} = 0.1 + 0.2");
        let preview_expr = "prev * 10";

        let rep = invoke_frontend(
            entry,
            env.socket(),
            "calc",
            "eval",
            json!({"text": preview_text, "expr": preview_expr}),
        )?
        .ok_or("missing calc.eval reply")?;
        assert_eq!(rep["ephemeral"], json!(true), "{rep}");
        let kpi = rep["kpi"]
            .as_str()
            .ok_or("calc.eval missing kpi")?
            .to_owned();

        if inject_write_fault {
            // REAL unintended write fault: mutating tab_rev while eval KPI stays "3".
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": "leaked = 1",
                    "expected_tab_rev": 0
                }),
            )?;
            env.wait_for_calc_tile_hydrated("scratch", 1)?;
        }

        // Deterministic FIFO journal flush barrier: issue a tagged `calc.status({"wb_id":"scratch"})`
        // call (distinct from startup `calc.status({})`) and wait until its row lands in `owo-log.db`
        // before asserting 0 rows for the preceding `calc.eval`.
        let _ = env.hub()?.dispatch_dynamic(
            "calc",
            "status",
            serde_json::from_value(json!({"wb_id": "scratch"}))?,
        )?;
        let _ = env.hub()?.count_service_calls_where(
            "calc",
            "status",
            1,
            |args| args.get("wb_id").and_then(Value::as_str) == Some("scratch"),
        )?;

        let eval_journal_rows = env
            .hub()?
            .count_service_calls_where("calc", "eval", 0, |_| true)?;
        assert_eq!(
            eval_journal_rows, 0,
            "calc.eval (journal_policy=skip) must record 0 owo-log.db RPC rows"
        );
        assert!(
            !env.owo_log_db_contains(REDACT_SENTINEL)?,
            "calc.eval sentinel leaked into owo-log.db!"
        );

        let mirror_after = fs::read_to_string(env.mirror_path("scratch", "main")?)?;
        let state = env.calc_status_state()?;
        if !inject_write_fault {
            assert_eq!(mirror_after, mirror_before, "calc.eval must not mutate disk");
            assert_eq!(state["tab_rev"], json!(0), "calc.eval must not bump tab_rev");
        }

        Ok(json!({
            "kpi": kpi,
            "tab_rev": state["tab_rev"],
            "eval_journal_rows": eval_journal_rows,
            "disk_mutated": mirror_after != mirror_before,
        }))
    })();
    env.shutdown()?;
    res
}

pub(super) fn eval() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Cli, Entry::Mcp] {
        let trace = exercise_eval(entry, false)?;
        println!("calc.eval {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "calc.eval")?;
    let fault = exercise_eval(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["kpi", "eval_journal_rows"],
        "calc.eval",
    )?;
    println!(
        "{}",
        json!({"action": "calc.eval", "case": "ephemeral preview across CLI & MCP + journal_policy=skip + 0 mutations (UI scrubbing deferred to #718)", "duplicate_control": "detected", "status": "verified"})
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. owod-offline fail-closed control (online succeeds -> hub.stop() -> stale + 0 disk bypass)
// ---------------------------------------------------------------------------

fn exercise_offline_fail_closed(inject_extra_online_edit: bool) -> Result<Value> {
    let mut env = CalcParityEnv::start(if inject_extra_online_edit {
        "t5-calc-offline-fault"
    } else {
        "t5-calc-offline"
    })?;
    let res = (|| -> Result<Value> {
        env.open_scratch_and_focus_mux()?;
        let initial_source = default_tab_source(DEFAULT_TAB_TITLE);
        let expected_online = format!("{initial_source}x = 21 * 2");

        // Online: mux.inject edit succeeds (`effect == 1`) after frontmatter and updates disk mirror.
        let _ = env.fixture()?.type_text("x = 21 * 2")?;
        env.wait_for_calc_tile_hydrated("scratch", 1)?;
        let mirror_path = env.mirror_path("scratch", "main")?;
        let mirror_online = fs::read_to_string(&mirror_path)?;
        assert_eq!(mirror_online, expected_online);

        let expected_rev = if inject_extra_online_edit {
            // REAL extra edit + revert before disconnect: final source & KPI stay identical while
            // tab_rev advances 1 -> 3 so `assert_real_fault_rejected` / `OWO_EXPECT_FAIL_PROOF=1`
            // detects the extra leaf mutation cleanly!
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": format!("{initial_source}temp = 99"),
                    "expected_tab_rev": 1
                }),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                env.socket(),
                "calc",
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": expected_online,
                    "expected_tab_rev": 2
                }),
            )?;
            env.wait_for_calc_tile_hydrated("scratch", 3)?;
            3_u64
        } else {
            1_u64
        };

        // Stop owod hub -> Mux detects disconnect and marks cached Calc state `stale == true`.
        env.stop_hub_early();
        until(|| {
            let ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            Ok(ctrl
                .runtime()
                .shell()
                .surfaces()
                .calc_view("scratch")
                .is_some_and(|v| v.stale && v.editor.is_stale()))
        })?;

        // Verify offline banner renders, caret hides, AND identical edit fails closed with 0 disk bypass!
        let (offline_action, kpi, tab_rev) = {
            let mut ctrl = env.fixture()?.controller().lock().map_err(|_| "Mux lock")?;
            let (scene, hits) = ctrl.runtime_mut().build_scene(1440, 900, 1.0)?;
            assert!(
                hits.iter().any(|r| r.id == "calc_offline_banner"),
                "offline banner missing after hub.stop()"
            );
            assert!(
                !scene.quads.iter().any(|q| q.id == "calc_editor_caret"),
                "offline read-only Calc sheet must hide editing caret"
            );
            let out = ctrl.runtime_mut().inject_window_input(
                &InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::Text {
                        text: "\nOFFLINE_BYPASS".into(),
                    }],
                    extra: Default::default(),
                },
                1440,
                900,
                false,
            )?;
            assert_eq!(out.dispatched[0].action, "text:calc_offline_rejected");
            assert!(ctrl.runtime_mut().shell_mut().take_calc_actions().is_empty());
            let view = ctrl
                .runtime()
                .shell()
                .surfaces()
                .calc_view("scratch")
                .ok_or("calc view missing")?;
            assert_eq!(view.editor.text(), expected_online);
            assert_eq!(view.active_kpi.as_deref(), Some("42"));
            assert_eq!(view.error_count, 0);
            assert_eq!(view.editor.authoritative_tab_rev(), expected_rev);
            (
                out.dispatched[0].action.clone(),
                view.active_kpi.clone(),
                view.editor.authoritative_tab_rev(),
            )
        };

        // Disk mirror remains byte-identical (zero local disk bypass).
        let mirror_after = fs::read_to_string(&mirror_path)?;
        assert_eq!(mirror_after, mirror_online);
        Ok(json!({
            "source_text": mirror_after,
            "kpi": kpi,
            "offline_action": offline_action,
            "disk_untouched_offline": mirror_after == mirror_online,
            "tab_rev": tab_rev,
        }))
    })();
    env.shutdown()?;
    res
}

pub(super) fn offline_fail_closed_replay() -> Result {
    let baseline = exercise_offline_fail_closed(false)?;
    let fault = exercise_offline_fail_closed(true)?;
    assert_real_fault_rejected(
        &baseline,
        &fault,
        &["source_text", "kpi", "offline_action", "disk_untouched_offline"],
        "calc.offline_fail_closed",
    )?;
    println!(
        "{}",
        json!({"action": "calc.tab_edit", "case": "owod offline fail-closed (stale=true, effect=0, disk untouched)", "duplicate_control": "detected", "status": "verified"})
    );
    Ok(())
}
