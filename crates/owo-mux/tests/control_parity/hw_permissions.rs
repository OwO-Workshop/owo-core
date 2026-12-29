//! Tier 5 Control parity for `hw.request_permission` (headless CLI + MCP over `owod`).
use super::{
    assert_real_fault_rejected, invoke_frontend, until, Entry, IsolatedHub, Result,
};
use owo_ctl::sim::SimClock;
use owo_hw_broker::{
    run_owod_service_loop, AdapterMode, HidManagerSession, HidOpenError, HwBroker, HwError,
    PermissionBackend, PermissionStatus, RealUsbPadTransport, VirtualTerminalTransport,
    DEFAULT_PSRAM_BUDGET_BYTES, INPUT_MONITORING_PERMISSION_ID, INPUT_MONITORING_SETTINGS_URL,
    RAW_HID_REPORT_LEN, STATE_KEY_PERMISSIONS,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

struct ParityPermissions {
    access: Mutex<PermissionStatus>,
    prompt_calls: AtomicUsize,
}

impl ParityPermissions {
    fn new(initial: PermissionStatus) -> Self {
        Self {
            access: Mutex::new(initial),
            prompt_calls: AtomicUsize::new(0),
        }
    }

    fn set_access(&self, next: PermissionStatus) {
        if let Ok(mut guard) = self.access.lock() {
            *guard = next;
        }
    }
}

impl PermissionBackend for ParityPermissions {
    fn check_input_monitoring(&self) -> PermissionStatus {
        self.access
            .lock()
            .map(|g| *g)
            .unwrap_or(PermissionStatus::Denied)
    }

    fn request_input_monitoring(&self) -> bool {
        self.prompt_calls.fetch_add(1, Ordering::AcqRel);
        // Simulate user dismissing prompt without granting yet so watching arms.
        self.set_access(PermissionStatus::Denied);
        false
    }

    fn open_input_monitoring_settings(&self) -> std::result::Result<bool, HwError> {
        Ok(false)
    }
}

struct ParityHidSession;

impl HidManagerSession for ParityHidSession {
    fn pump(&mut self) {}
    fn is_connected(&self) -> bool {
        true
    }
    fn write_output_report(
        &mut self,
        _report: &[u8; RAW_HID_REPORT_LEN],
    ) -> std::result::Result<(), HwError> {
        Ok(())
    }
    fn read_report(&mut self) -> Option<[u8; RAW_HID_REPORT_LEN]> {
        None
    }
}

fn normalize_permissions_payload(mut payload: Value) -> Result<Value> {
    let checked = payload["items"][0]["checked_at_unix_ms"]
        .as_u64()
        .ok_or("missing checked_at_unix_ms")?;
    assert!(checked > 0, "checked_at_unix_ms must be populated");
    payload["items"][0]["checked_at_unix_ms"] = json!(0);
    Ok(payload)
}

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let hub = IsolatedHub::start(&format!("hw-perm-{entry:?}"))?;
    let socket = hub.socket().to_path_buf();

    let backend = Arc::new(ParityPermissions::new(PermissionStatus::NotDetermined));
    let open_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&open_attempts);
    let pad = RealUsbPadTransport::with_backend(
        Arc::clone(&backend) as Arc<dyn PermissionBackend>,
        move |_vid, _up| -> std::result::Result<Box<dyn HidManagerSession>, HidOpenError> {
            attempts_clone.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(ParityHidSession))
        },
    );

    let broker = Arc::new(Mutex::new(HwBroker::with_transports_and_permissions(
        AdapterMode::RealUsb,
        Arc::new(SimClock::new(1_000)),
        Box::new(pad),
        Box::new(VirtualTerminalTransport::new("parity-terminal")),
        Arc::clone(&backend) as Arc<dyn PermissionBackend>,
        Some(hub.root().to_owned()),
        DEFAULT_PSRAM_BUDGET_BYTES,
        false,
        1_000,
    )?));

    let stop = Arc::new(AtomicBool::new(false));
    let owner = {
        let signal = Arc::clone(&stop);
        let service = Arc::clone(&broker);
        let path = socket.clone();
        thread::spawn(move || run_owod_service_loop(&path, service, signal))
    };

    let result = (|| -> Result<Value> {
        let read_permissions = || -> Result<Value> {
            let res = hub.state_get("hw", STATE_KEY_PERMISSIONS)?;
            Ok(res["entries"]
                .get(0)
                .map(|e| e["payload"].clone())
                .unwrap_or(Value::Null))
        };

        until(|| Ok(!read_permissions()?.is_null()))?;
        let initial = normalize_permissions_payload(read_permissions()?)?;
        assert_eq!(initial["schema_version"], 1);
        assert_eq!(initial["service_id"], "hw");
        assert_eq!(initial["gui_capable"], false);
        assert_eq!(initial["items"][0]["id"], INPUT_MONITORING_PERMISSION_ID);
        assert_eq!(initial["items"][0]["status"], "not_determined");
        assert_eq!(initial["items"][0]["can_prompt"], true);
        assert_eq!(initial["items"][0]["watching"], false);

        // Fail-closed invalid inputs must leave StateTable and effect counters untouched,
        // and produce equivalent INVALID_PARAMS rejections across CLI and MCP.
        let mut rejections = Vec::new();
        for bad in [
            json!({"permission": "camera"}),
            json!({"permission": "input_monitoring", "mode": "invalid"}),
            json!({"permission": "input_monitoring", "unexpected": 1}),
        ] {
            let err = invoke_frontend(entry, &socket, "hw", "request_permission", bad)?
                .ok_or("missing rejection")?;
            let msg = err.as_str().ok_or("expected error string")?;
            assert!(
                msg.contains("INVALID_PARAMS") || msg.contains("invalid") || msg.contains("unknown"),
                "expected invalid-params rejection, got {msg}"
            );
            rejections.push(msg.to_owned());
        }
        assert_eq!(backend.prompt_calls.load(Ordering::Acquire), 0);
        assert_eq!(open_attempts.load(Ordering::Acquire), 0);
        assert_eq!(normalize_permissions_payload(read_permissions()?)?, initial);

        // 1. Auto on NotDetermined -> prompts once, transitions to Denied + watching: true.
        let prompted = invoke_frontend(
            entry,
            &socket,
            "hw",
            "request_permission",
            json!({"permission": "input_monitoring", "mode": "auto"}),
        )?
        .ok_or("missing prompt reply")?;
        assert_eq!(prompted["status"], "denied");
        assert_eq!(prompted["action_taken"], "prompted");
        assert_eq!(prompted["watching"], true);
        assert_eq!(prompted["requires_restart"], false);
        assert_eq!(prompted["settings_url"], INPUT_MONITORING_SETTINGS_URL);
        until(|| Ok(read_permissions()?["items"][0]["watching"] == true))?;
        let watching_state = normalize_permissions_payload(read_permissions()?)?;

        if inject_duplicate_leaf {
            // REAL fixture-level duplicate prompt through `owod`: final granted state matches
            // identically while real `prompt_calls` becomes 2 instead of 1.
            backend.set_access(PermissionStatus::NotDetermined);
            let _ = invoke_frontend(
                entry,
                &socket,
                "hw",
                "request_permission",
                json!({"permission": "input_monitoring", "mode": "auto"}),
            )?;
        }

        // 2. Grant externally + recheck -> opens HID live, stops watching, clears requires_restart.
        backend.set_access(PermissionStatus::Granted);
        let rechecked = invoke_frontend(
            entry,
            &socket,
            "hw",
            "request_permission",
            json!({"permission": "input_monitoring", "mode": "recheck"}),
        )?
        .ok_or("missing recheck reply")?;
        assert_eq!(rechecked["status"], "granted");
        assert_eq!(rechecked["action_taken"], "rechecked");
        assert_eq!(rechecked["watching"], false);
        assert_eq!(rechecked["requires_restart"], false);
        until(|| Ok(read_permissions()?["items"][0]["status"] == "granted"))?;
        let final_state = normalize_permissions_payload(read_permissions()?)?;

        Ok(json!({
            "initial": initial,
            "rejections": rejections,
            "prompted": prompted,
            "watching_state": watching_state,
            "rechecked": rechecked,
            "final_state": final_state,
            "prompt_calls": backend.prompt_calls.load(Ordering::Acquire),
            "open_attempts": open_attempts.load(Ordering::Acquire),
        }))
    })();

    stop.store(true, Ordering::Release);
    owner.join().map_err(|_| "hw owner thread failed")??;
    result
}

pub fn replay() -> Result {
    let cli = exercise(Entry::Cli, false)?;
    let mcp = exercise(Entry::Mcp, false)?;
    assert_eq!(cli, mcp);
    assert_eq!(cli["prompt_calls"], 1);
    assert_eq!(cli["open_attempts"], 1);

    // Real fixture-level duplicate prompt: final granted state matches identically while real
    // `prompt_calls == 2` is caught by the parity comparator.
    let fault = exercise(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &cli,
        &fault,
        &["initial", "final_state", "open_attempts"],
        "hw.request_permission",
    )?;
    println!(
        "{}",
        json!({
            "action": "hw.request_permission",
            "case": "Unknown prompt -> Denied watching -> Granted recheck live re-open",
            "status": "verified",
            "duplicate_control": "detected",
            "prompt_calls": cli["prompt_calls"],
            "open_attempts": cli["open_attempts"]
        })
    );
    Ok(())
}
