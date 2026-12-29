//! Background client for the PTY owner's bounded Helper turns.
use super::{
    connect_config_client, detect_helper_agent_in_path, HelperAgentKind as Kind,
    HelperAgentPreference as Preference, HelperAgentRequest, HelperAgentRunner,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct ControlHelper {
    socket: OnceLock<PathBuf>,
    cleared: AtomicU64,
}
impl HelperAgentRunner for ControlHelper {
    fn bind_control(&self, socket: &Path) {
        self.socket.get_or_init(|| socket.to_owned());
    }

    fn clear_through(&self, id: u64) {
        if id > self.cleared.load(Ordering::Relaxed) {
            self.cleared.fetch_max(id, Ordering::Release);
        }
    }

    fn resolve_agent(&self, preference: Preference) -> Option<Kind> {
        // A provisional badge only. The host makes the launch decision.
        detect_helper_agent_in_path(preference, std::env::var_os("PATH").as_deref())
            .map(|(kind, _)| kind)
    }
    fn run(
        &self,
        req: &HelperAgentRequest,
        preference: Preference,
        timeout: Duration,
    ) -> Result<(Kind, String), String> {
        let agent = match preference {
            Preference::Auto => "auto",
            Preference::Force(kind) => kind.program(),
            Preference::Off => return Err("Helper agent disabled (helper.agent = off)".into()),
        };
        let socket = self
            .socket
            .get()
            .ok_or("Helper unavailable. Connect Mux to OwO Control and retry.")?;
        let mut client = connect_config_client(socket, "mux-helper").map_err(|e| e.to_string())?;
        let mut call = |arguments: Value| {
            let params = serde_json::from_value(json!({
                "service_id": "ptyd",
                "action": "helper",
                "arguments": arguments,
                "idempotency_key": owo_ctl::generate_idempotency_key("mux-helper"),
            }))
            .map_err(|e| e.to_string())?;
            client
                .call("service.call", params)
                .map_err(|e| e.to_string())
        };
        let cleared = || self.cleared.load(Ordering::Acquire) >= req.request_id;
        if cleared() {
            return Err("Helper cancelled".into());
        }
        let mut result = call(
            json!({"op":"start","turn":{"agent":agent,"prompt":req.prompt,"workspace_summary":req.workspace_summary,"cwd":req.cwd,"timeout_ms":timeout.as_millis()}}),
        )?;
        let id = result
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("Missing helper turn id")?;
        let deadline = Instant::now() + timeout + Duration::from_secs(1);
        while result.get("done").and_then(Value::as_bool) == Some(false) {
            if cleared() || Instant::now() >= deadline {
                call(json!({"op":"cancel","id":id}))?;
                return Err(if cleared() {
                    "Helper cancelled"
                } else {
                    "Helper timed out"
                }
                .into());
            }
            std::thread::sleep(Duration::from_millis(75));
            result = call(json!({"op":"result","id":id}))?;
        }
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            return Err(error.to_owned());
        }
        let kind = result
            .get("agent")
            .and_then(Value::as_str)
            .and_then(Kind::parse_cli)
            .ok_or("Unknown helper backend")?;
        let reply = result
            .get("reply")
            .and_then(Value::as_str)
            .ok_or("Missing helper reply")?;
        Ok((kind, reply.to_owned()))
    }
}
