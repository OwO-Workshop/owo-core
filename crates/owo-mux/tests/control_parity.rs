//! Tier 5. Production entry points through isolated Control fixtures.
#[path = "control_parity/biome1_596.rs"]
mod biome1_596;
#[path = "control_parity/display_pack_603.rs"]
mod display_pack_603;
#[path = "control_parity/clipboard.rs"]
mod clipboard;
#[path = "control_parity/external_capture_590.rs"]
mod external_capture_590;
#[path = "control_parity/session_switch.rs"]
mod session_switch;
#[path = "control_parity/mixed_surfaces.rs"]
mod mixed_surfaces;
#[path = "control_parity/links.rs"]
mod links;
#[path = "control_parity/presets.rs"]
mod presets;
#[path = "control_parity/helper.rs"]
mod helper;
#[path = "control_parity/osc133.rs"]
mod osc133;
#[path = "control_parity/screensaver.rs"]
mod screensaver;
#[path = "control_parity/telemetry.rs"]
mod telemetry;
use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::sim::SimClock;
use owo_hw_broker::{
    decode_pad_key_report, run_owod_service_loop, run_sim_attach_client_loop, AdapterMode,
    HwBroker, HwError, InjectOutcome, PadKey, PadTransport, SimWindowBridge, VirtualPadTransport,
    VirtualTerminalTransport, DEFAULT_PSRAM_BUDGET_BYTES, RAW_HID_REPORT_LEN,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};

#[path = "control_parity/artifacts.rs"]
mod artifacts;
#[path = "control_parity/auth_permissions.rs"]
mod auth_permissions;
#[path = "control_parity/auth_resolve_ref.rs"]
mod auth_resolve_ref;
#[path = "control_parity/buddy_care.rs"]
mod buddy_care;
#[path = "control_parity/hw_permissions.rs"]
mod hw_permissions;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: Duration = Duration::from_secs(3);
const REJECTION: &str = "parity fixture rejected key";

/// Only the hardware transport is replaced. Count attempts separately from
/// effects so duplicate deliveries cannot hide behind key de-bouncing.
struct Pad {
    inner: VirtualPadTransport,
    reject: bool,
    attempts: Arc<AtomicUsize>,
}

impl PadTransport for Pad {
    fn adapter_name(&self) -> &str {
        self.inner.adapter_name()
    }
    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }
    fn write_heartbeat(
        &mut self,
        report: &[u8; RAW_HID_REPORT_LEN],
    ) -> std::result::Result<(), HwError> {
        self.inner.write_heartbeat(report)
    }
    fn read_report(&mut self) -> std::result::Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError> {
        self.inner.read_report()
    }
    fn inject_key_report(
        &mut self,
        report: [u8; RAW_HID_REPORT_LEN],
    ) -> std::result::Result<(), HwError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let key = decode_pad_key_report(&report)?;
        if key.key != PadKey::K1 || !key.pressed {
            return Err(HwError::InvalidParams("expected K1 down".into()));
        }
        if self.reject {
            return Err(HwError::Conflict(REJECTION.into()));
        }
        self.inner.inject_key_report(report)
    }
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Settings,
    Keyboard,
    Simulator,
    Cli,
    Mcp,
}

static PARITY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Isolated `0o700` temp directory with unique monotonic suffix and unconditional `Drop` cleanup.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self> {
        let seq = PARITY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn until_with(limit: Duration, mut ready: impl FnMut() -> Result<bool>) -> Result {
    let deadline = Instant::now() + limit;
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for Control".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn until(ready: impl FnMut() -> Result<bool>) -> Result {
    until_with(LIMIT, ready)
}

fn invoke(entry: Entry, socket: &Path, attempts: &AtomicUsize) -> Result<Option<Value>> {
    let input =
        json!({"surface":"hw","events":[{"kind":"hardware_key","key_id":"k1","pressed":true}]});
    match entry {
        Entry::Simulator => {
            let bridge = Arc::new(SimWindowBridge::new());
            assert!(bridge.push_key_event(PadKey::K1, true));
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let path = socket.to_owned();
            let worker = thread::spawn(move || run_sim_attach_client_loop(&path, bridge, signal));
            let delivery = until(|| Ok(attempts.load(Ordering::SeqCst) > 0));
            stop.store(true, Ordering::SeqCst);
            worker.join().map_err(|_| "simulator thread failed")??;
            delivery?;
            // The UI is fire-and-forget. Its observable result is the owner's
            // retained display state and event count, not an RPC response body.
            Ok(None)
        }
        _ => invoke_frontend(entry, socket, "hw", "inject", input),
    }
}

fn invoke_frontend(
    entry: Entry,
    socket: &Path,
    product: &str,
    verb: &str,
    input: Value,
) -> Result<Option<Value>> {
    match entry {
        Entry::Settings | Entry::Keyboard | Entry::Simulator => {
            Err("human action requires its product handler".into())
        }
        Entry::Cli => {
            let owo_cli::Route::ServiceCall {
                service,
                action,
                args,
            } = owo_cli::parse_route(&[product, verb, "--json", &input.to_string()])
            else {
                return Err(format!("CLI no longer routes {product} {verb}").into());
            };
            let args = parse_service_call_arguments(&service, &action, &args)?;
            let mut cli = RpcClient::connect(socket, LIMIT)?;
            Ok(Some(
                match cli.dispatch_dynamic(&service, &action, args, None) {
                    Ok(reply) => Value::Object(reply),
                    Err(e) => Value::String(e.format_three_part()),
                },
            ))
        }
        Entry::Mcp => {
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":format!("owo_{product}_{verb}"),"arguments":input}});
            let mut mcp = McpServer::new(RpcClient::connect(socket, LIMIT)?);
            let mut bytes = Vec::new();
            mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
            let lines = String::from_utf8(bytes)?;
            let replies = lines
                .lines()
                .map(serde_json::from_str::<Value>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let responses: Vec<_> = replies.iter().filter(|r| r["id"] == 1).collect();
            assert_eq!(responses.len(), 1);
            if responses[0]["error"]["code"] == -32602 {
                if let Some(message) = responses[0]["error"]["message"].as_str() {
                    return Ok(Some(Value::String(message.to_owned())));
                }
            }
            let body = &responses[0]["result"];
            let text = body["content"][0]["text"]
                .as_str()
                .ok_or("MCP response missing text")?;
            Ok(Some(
                if body["isError"].as_bool().ok_or("missing MCP status")? {
                    Value::String(text.into())
                } else {
                    serde_json::from_str(text)?
                },
            ))
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
struct Trace {
    state: Value,
    effects: u64,
    attempts: usize,
}

fn exercise(entry: Entry, reject: bool, root: &Path) -> Result<(Trace, Option<Value>)> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let broker = Arc::new(Mutex::new(HwBroker::with_transports(
        AdapterMode::HeadlessVirtual,
        Arc::new(SimClock::new(1000)),
        Box::new(Pad {
            inner: VirtualPadTransport::new("parity-pad"),
            reject,
            attempts: attempts.clone(),
        }),
        Box::new(VirtualTerminalTransport::new("parity-terminal")),
        Some(root.to_owned()),
        DEFAULT_PSRAM_BUDGET_BYTES,
        false,
        1000,
    )?));
    let stop = Arc::new(AtomicBool::new(false));
    let owner = {
        let signal = stop.clone();
        let service = broker.clone();
        let path = socket.clone();
        thread::spawn(move || run_owod_service_loop(&path, service, signal))
    };
    let result = (|| -> Result<_> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let mut state = || -> Result<Value> {
            let params =
                serde_json::from_value(json!({"service_id":"hw","key":"hw.display_active"}))?;
            let res = observer.call_raw("state.get", params)?;
            Ok(Value::Object(res)["entries"][0]["payload"].clone())
        };
        until(|| Ok(state()?["active"] == false))?;
        let before = state()?;
        let reply = invoke(entry, &socket, &attempts)?;
        until(|| Ok(state()?["active"] == !reject))?;
        let after = state()?;
        if reject {
            assert_eq!(after, before);
        }
        Ok((after, reply))
    })();
    stop.store(true, Ordering::SeqCst);
    owner.join().map_err(|_| "owner thread failed")??;
    let (state, reply) = result?;
    let effects = broker
        .lock()
        .map_err(|_| "broker lock")?
        .pad()
        .events_emitted();
    Ok((
        Trace {
            state,
            effects,
            attempts: attempts.load(Ordering::SeqCst),
        },
        reply,
    ))
}

fn verify(expected: &Trace, actual: &Trace) -> Result {
    if expected != actual {
        return Err(format!("parity mismatch: expected {expected:?}, observed {actual:?}").into());
    }
    Ok(())
}

fn hw_inject_k1_parity() -> Result {
    for reject in [false, true] {
        let mut traces = Vec::new();
        let mut replies = Vec::new();
        for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
            let root = std::env::temp_dir().join(format!("t5-{}-{entry:?}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&root)?;
            let result = exercise(entry, reject, &root);
            fs::remove_dir_all(&root)?;
            let (trace, reply) = result?;
            println!("hw.inject {entry:?} reject={reject} {trace:?} reply={reply:?}");
            assert_eq!(trace.attempts, 1);
            assert_eq!(trace.effects, u64::from(!reject));
            traces.push(trace);
            replies.extend(reply);
        }
        for trace in &traces[1..] {
            verify(&traces[0], trace)?;
        }
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0], replies[1]);
        if reject {
            assert!(replies[0].as_str().is_some_and(|s| s.contains(REJECTION)));
        } else {
            let result: InjectOutcome = serde_json::from_value(replies[0].clone())?;
            assert_eq!(result.events_emitted.len(), 1);
            assert_eq!(result.events_emitted[0].key_id, "k1");
            assert!(result.events_emitted[0].pressed);
        }
        let mut duplicate = traces[2].clone();
        duplicate.effects += 1;
        assert!(verify(&traces[0], &duplicate).is_err());
        println!(
            "{}",
            json!({"action":"hw.inject","case":"K1 down","rejected":reject,"status":"verified","duplicate_control":"detected"})
        );
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    services: Vec<Service>,
    gaps: Vec<Gap>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    service: String,
    source: String,
    human: String,
    observable: String,
    actions: Vec<String>,
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Gap {
    product: String,
    human: String,
    status: String,
    reason: String,
}

fn compare_actions(declared: &BTreeSet<String>, compiled: &BTreeSet<String>) -> Result {
    if declared != compiled {
        return Err(format!(
            "unaccounted {:?}, stale {:?}",
            compiled.difference(declared),
            declared.difference(compiled)
        )
        .into());
    }
    Ok(())
}

#[path = "control_parity/probe_report.rs"]
mod probe_report;
#[path = "control_parity/workspace.rs"]
mod workspace;
#[path = "control_parity/updater.rs"]
mod updater;

// Frozen at the pre-gate commit. Editing inventory.json cannot extend this
// exception. A case function must complete a real replay before returning Ok.
type Case = (&'static str, fn() -> Result);
const CASES: &[Case] = &[
    ("updater.enable", updater::enable),
    ("updater.disable", updater::disable),
    ("updater.status", updater::status),
    ("updater.check", updater::check),
    ("mux.session_select", session_switch::replay),
    ("mux.caffeine", caffeine_parity),
    ("mux.screensaver_start", screensaver::start),
    ("mux.screensaver_stop", screensaver::stop),
    ("mux.screensaver_status", screensaver::status),
    ("buddy.ask", components_and_tiles::buddy_ask_parity),
    ("buddy.care", buddy_care::replay),
    ("buddy.prop_event", buddy_care::prop_event_replay),
    ("hw.inject", hw_inject_k1_parity),
    ("hw.request_permission", hw_permissions::replay),
    ("auth.workspace_status", workspace::status),
    ("auth.workspace_refresh", workspace::refresh),
    ("auth.probe_report", probe_report::replay),
    ("auth.perm_list", auth_permissions::perm_list),
    ("auth.perm_report", auth_permissions::perm_report),
    ("auth.perm_audit", auth_permissions::perm_audit),
    ("auth.perm_guide", auth_permissions::perm_guide),
    ("auth.resolve_ref", auth_resolve_ref::replay),
    ("ptyd.agent", presets::agent),
    ("ptyd.preset", presets::catalog),
    ("ptyd.helper", helper::replay),
    ("ptyd.session_create", presets::launch),
    ("ptyd.session_close", presets::close),
    ("ptyd.session_set_cwd", artifacts::set_cwd),
    ("ptyd.session_telemetry", telemetry::replay),
    ("ptyd.artifact_list", artifacts::list),
    ("ptyd.artifact_open", artifacts::open),
    ("mux.open_link", links::replay),
    ("mux.capture", external_capture_590::capture),
    ("mux.inject", external_capture_590::inject),
    ("mux.selection", clipboard::selection),
    ("mux.paste", clipboard::paste),
    ("mux.prompt_jump", osc133::prompt_jump),
    ("mux.select_output", osc133::select_output),
];

fn require_case(name: &str) -> Result {
    if !CASES.iter().any(|(route, _)| *route == name) {
        return Err(format!("{name} needs a registered Tier 5 runtime replay").into());
    }
    Ok(())
}

#[test]
fn compiled_actions_have_an_inventory_entry() -> Result {
    let compiled = [
        owo_authd::auth_ability_manifest()?,
        owo_buddyd::service::build_ability_manifest(),
        owo_hw_broker::build_ability_manifest(),
        owo_mux::runtime_bridge::build_mux_ability_manifest(),
        owo_ptyd::build_ability_manifest(),
        owo_stats::build_ability_manifest(),
        owo_updater::manifest()?,
    ]
    .into_iter()
    .flat_map(|m| m.commands)
    .map(|c| c.name)
    .collect::<BTreeSet<_>>();
    let inventory: Inventory =
        serde_json::from_str(include_str!("../../../spec/control-parity/inventory.json"))?;
    let mut declared = BTreeSet::new();
    let mut services = BTreeSet::new();
    let mut local = BTreeSet::new();
    for entry in &inventory.services {
        let service = &entry.service;
        assert!(services.insert(service.clone()));
        assert!(
            !entry.actions.is_empty()
                && !entry.human.trim().is_empty()
                && !entry.observable.trim().is_empty()
                && !entry.source.trim().is_empty()
        );
        let mut seen = BTreeSet::new();
        for name in &entry.actions {
            let (tool, verb) = owo_cli::mcp::mcp_tool_name(service, name)
                .ok_or_else(|| format!("invalid route {name}"))?;
            assert!(seen.insert(name.clone()));
            if entry.source == "broker" {
                match service.as_str() {
                    "control" => {
                        assert!(matches!(verb.as_str(), "discover" | "state"));
                        println!("{}",json!({"action":name,"source":"broker","human":entry.human,"observable":entry.observable,"cli":format!("owo --{verb}"),"mcp":format!("owo_{verb}"),"status":"declared-only"}));
                    }
                    "service" => {
                        assert!(matches!(verb.as_str(), "list" | "start"));
                        println!("{}",json!({"action":name,"source":"broker","human":entry.human,"observable":entry.observable,"cli":format!("owo service {verb}"),"mcp":tool,"status":"declared-only"}));
                    }
                    other => return Err(format!("unexpected broker service {other}").into()),
                }
                continue;
            }
            if entry.source == "core" {
                local.insert(service.clone());
                declared.insert(name.clone());
            }
            println!(
                "{}",
                json!({"action":name,"source":entry.source,"human":entry.human,"observable":entry.observable,"cli":format!("owo {service} {verb}"),"mcp":tool,"status":"declared-only"})
            );
        }
    }
    for gap in &inventory.gaps {
        assert!(matches!(
            gap.status.as_str(),
            "missing" | "blocked" | "non-action"
        ));
        assert!(
            !gap.product.trim().is_empty()
                && !gap.human.trim().is_empty()
                && !gap.reason.trim().is_empty()
        );
        println!("{}", serde_json::to_string(&gap)?);
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut crate_components = BTreeSet::new();
    let mut companion_components = BTreeSet::new();
    for root_name in ["crates", "apps", "swift"] {
        let root = workspace.join(root_name);
        if !root.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&root)? {
            let file = entry?.path().join("owo-component.json");
            if file.try_exists()? {
                let meta: Value = serde_json::from_slice(&fs::read(file)?)?;
                let service_id = meta["service_id"]
                    .as_str()
                    .ok_or("missing service id")?
                    .to_owned();
                if root_name == "crates" {
                    crate_components.insert(service_id);
                } else {
                    companion_components.insert(service_id);
                }
            }
        }
    }
    assert_eq!(
        crate_components, local,
        "Service registrations differ from the audit"
    );
    let inventory_services: BTreeSet<String> = inventory
        .services
        .iter()
        .map(|entry| entry.service.clone())
        .collect();
    for service in &companion_components {
        assert!(
            inventory_services.contains(service),
            "companion service {service} missing from inventory"
        );
    }
    compare_actions(&declared, &compiled)?;
    let debt = include_str!("../../../spec/control-parity/debt-ed089b7.txt")
        .lines()
        .map(String::from)
        .collect::<BTreeSet<_>>();
    let case_names = CASES
        .iter()
        .map(|(route, _)| (*route).to_owned())
        .collect::<BTreeSet<_>>();
    assert!(
        debt.is_disjoint(&case_names),
        "parity debt overlaps executable CASES: {:?}",
        debt.intersection(&case_names).collect::<Vec<_>>()
    );
    for name in compiled.difference(&debt) {
        require_case(name)?;
    }
    for (route, check) in CASES {
        assert!(compiled.contains(*route), "obsolete replay for {route}");
        check()?;
    }
    assert!(require_case("mux.unaccounted").is_err());
    let mut extra = compiled.clone();
    extra.insert("mux.unaccounted".into());
    assert!(compare_actions(&declared, &extra).is_err());
    Ok(())
}

#[derive(Default)]
struct PowerProbe {
    acquired: AtomicUsize,
    released: AtomicUsize,
}
struct Probe(Arc<PowerProbe>);
impl owo_mux::caffeine::Power for Probe {
    fn on_ac(&self) -> std::result::Result<bool, String> {
        Ok(false)
    }
    fn acquire(&self) -> std::result::Result<u32, String> {
        self.0.acquired.fetch_add(1, Ordering::SeqCst);
        Ok(7)
    }
    fn release(&self, id: u32) -> std::result::Result<(), String> {
        assert_eq!(id, 7);
        self.0.released.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn caffeine_trace(entry: Entry, root: &Path) -> Result<Value> {
    use owo_mux::{
        audio_queue::MockAudioBackend,
        clock::ManualClock,
        render_target::MetalOffscreenTarget,
        runtime_bridge::{run_owod_mux_loop, MuxRuntime},
    };
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let power = Arc::new(PowerProbe::default());
    let mut app = MuxRuntime::new_live(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(root.to_owned()),
    )?;
    assert_eq!(app.status()["caffeine"]["active"], false);
    let changes = app.install_caffeine(Box::new(Probe(power.clone())));
    let rt = Arc::new(Mutex::new(app));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = rt.clone();
        let path = socket.clone();
        let shutdown = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };
    let client = {
        let runtime = rt.clone();
        let path = socket.clone();
        let shutdown = stop.clone();
        thread::spawn(move || MuxRuntime::run_caffeine(runtime, Some(path), changes, shutdown))
    };
    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let mut read = || -> Result<Value> {
            Ok(observer
                .dispatch_dynamic("mux", "status", Default::default(), None)?
                .get("caffeine")
                .cloned()
                .ok_or("missing caffeine")?)
        };
        until(|| {
            Ok(read().is_ok_and(|state| state["active"] == true && state["mode"] == "Always"))
        })?;
        let expected = json!({"active":false,"window":true,"mode":"AC only","error":null});
        match entry {
            Entry::Settings | Entry::Keyboard => {
                let mut runtime = rt.lock().map_err(|_| "Mux lock")?;
                let view = runtime.shell_mut().settings_mut();
                view.set_search_query("mux.caffeine");
                if matches!(entry, Entry::Keyboard) {
                    assert_eq!(
                        view.activate_focused_card(1).as_deref(),
                        Some("mux.caffeine")
                    );
                } else {
                    assert!(view.apply_click("settings_select_mux.caffeine", 1));
                }
            }
            Entry::Simulator => return Err("no simulator gesture".into()),
            _ => {
                let reply =
                    invoke_frontend(entry, &socket, "mux", "caffeine", json!({"mode":"AC only"}))?
                        .ok_or("missing Caffeine reply")?;
                assert_eq!(reply["caffeine"], expected, "{reply}");
                let invalid =
                    invoke_frontend(entry, &socket, "mux", "caffeine", json!({"mode":"invalid"}))?
                        .ok_or("missing Caffeine rejection")?;
                assert!(invalid.is_string(), "{invalid}");
            }
        }
        until(|| Ok(read()? == expected))?;
        thread::sleep(Duration::from_millis(100));
        assert_eq!(read()?, expected);
        let config = observer.call_raw("config.get", Default::default())?;
        assert_eq!(config["config"]["mux.caffeine"], "AC only");
        let runtime = rt.lock().map_err(|_| "Mux lock")?;
        assert!(runtime
            .shell()
            .settings()
            .entries()
            .iter()
            .any(|e| e.key == "mux.caffeine"
                && e.current_value == "AC only"
                && e.description.contains("Idle sleep allowed")));
        assert_eq!(power.acquired.load(Ordering::SeqCst), 1);
        assert_eq!(power.released.load(Ordering::SeqCst), 1);
        Ok(json!({"status":expected,"released":power.released.load(Ordering::SeqCst)}))
    })();
    stop.store(true, Ordering::Release);
    client.join().map_err(|_| "Caffeine worker failed")?;
    worker.join().map_err(|_| "Mux worker failed")??;
    result
}

fn caffeine_parity() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Settings, Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("cf-{}-{entry:?}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = caffeine_trace(entry, &root);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!("mux.caffeine {entry:?} {trace} acquired=1 released=1");
        traces.push(trace);
    }
    let equal = |items: &[Value]| items.windows(2).all(|pair| pair[0] == pair[1]);
    assert!(equal(&traces));
    traces[0]["released"] = json!(2);
    assert!(!equal(&traces));
    println!(
        "{}",
        json!({"action":"mux.caffeine","case":"Always to AC only on battery","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

#[path = "control_parity/components_and_tiles.rs"]
mod components_and_tiles;
#[path = "control_parity/discovery.rs"]
mod discovery;

#[test]
fn component_launch_and_double_k_tile_parity() -> Result {
    components_and_tiles::service_list_and_start_parity()?;
    components_and_tiles::double_k_buddy_tile_crud_and_default_parity()?;
    Ok(())
}

#[test]
fn git_workspace_auto_primes_once_and_wakes_host() -> Result {
    workspace::git_workspace_auto_primes_once_and_wakes_host()
}

#[test]
fn artifact_list_retries_after_ptyd_reconnect() -> Result {
    artifacts::artifact_list_retries_after_ptyd_reconnect()
}

#[test]
fn auth_permissions_tier5_parity() -> Result {
    auth_permissions::perm_list()?;
    auth_permissions::perm_report()?;
    auth_permissions::perm_audit()?;
    auth_permissions::perm_guide()?;
    Ok(())
}

#[test]
fn ptyd_session_telemetry_feeds_owo_stats_snapshot_without_legacy_scraping() -> Result {
    telemetry::ptyd_session_telemetry_feeds_owo_stats_snapshot_without_legacy_scraping()
}

#[test]
fn mixed_surface_session_parity() -> Result {
    mixed_surfaces::replay()
}

#[test]
fn biome1_color_scheme_and_wcag_parity() -> Result {
    biome1_596::biome1_color_scheme_and_wcag_parity()
}

#[test]
fn display_pack_store_biome_and_skin_parity() -> Result {
    display_pack_603::display_pack_store_biome_and_skin_parity()
}
