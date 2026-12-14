//! Tier 5. Production entry points through isolated Control fixtures.
#[path = "control_parity/presets.rs"]
mod presets;
#[path = "control_parity/links.rs"]
mod links;
use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    Simulator,
    Cli,
    Mcp,
}

fn until(mut ready: impl FnMut() -> Result<bool>) -> Result {
    let deadline = Instant::now() + LIMIT;
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for Control".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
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
        Entry::Simulator => Err("human action requires its product handler".into()),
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

// Frozen at the pre-gate commit. Editing inventory.json cannot extend this
// exception. A case function must complete a real replay before returning Ok.
type Case = (&'static str, fn() -> Result);
const CASES: &[Case] = &[
    ("hw.inject", hw_inject_k1_parity),
    ("ptyd.preset", presets::catalog),
    ("ptyd.session_create", presets::launch),
    ("ptyd.artifact_list", artifacts::list),
    ("ptyd.artifact_open", artifacts::open),
    ("mux.open_link", links::replay),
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
    for entry in inventory.services {
        let service = &entry.service;
        assert!(services.insert(service.clone()));
        assert!(
            !entry.actions.is_empty()
                && !entry.human.trim().is_empty()
                && !entry.observable.trim().is_empty()
                && !entry.source.trim().is_empty()
        );
        let mut seen = BTreeSet::new();
        for name in entry.actions {
            let (tool, verb) = owo_cli::mcp::mcp_tool_name(service, &name)
                .ok_or_else(|| format!("invalid route {name}"))?;
            assert!(seen.insert(name.clone()));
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
    for gap in inventory.gaps {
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
    let mut components = BTreeSet::new();
    for crate_dir in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))? {
        let file = crate_dir?.path().join("owo-component.json");
        if file.try_exists()? {
            let meta: Value = serde_json::from_slice(&fs::read(file)?)?;
            components.insert(
                meta["service_id"]
                    .as_str()
                    .ok_or("missing service id")?
                    .to_owned(),
            );
        }
    }
    assert_eq!(
        components, local,
        "Service registrations differ from the audit"
    );
    compare_actions(&declared, &compiled)?;
    let debt = include_str!("../../../spec/control-parity/debt-ed089b7.txt")
        .lines()
        .map(String::from)
        .collect::<BTreeSet<_>>();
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
