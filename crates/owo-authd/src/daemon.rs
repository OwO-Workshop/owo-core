//! Outbound-only `owod.sock` daemon loop for `owo-authd` (`service_id = "auth"`).
//!
//! - Connects strictly outbound to `~/.owo/global/run/owod.sock` (zero side sockets).
//! - Registers [`auth_ability_manifest`] under `PeerRole::Product`, `service_id = "auth"`.
//! - Syncs `auth.enabled_providers` and `auth.switch_confirm` via `config.get` and live
//!   `config.changed` notifications (non-blocking request tracking so interleaved frames
//!   are never dropped).
//! - Publishes immutable read-only projections to `owod` `StateTable` (`state.publish`).
//! - Serves forwarded `service.call` requests with `0.0%` idle CPU via `owo_ctl::wait_ready`.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use owo_ctl::{
    ClientIdentity, CtlClient, Envelope, EventSubscribeParams, FEATURE_RPC_CANCEL, HelloParams,
    MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION, PeerRole, PollInterest, RESERVED_HOST_LOCAL,
    RegisterParams, read_frame, wait_ready, write_frame,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::keychain::KeychainBackend;
use crate::model::AUTH_SERVICE_ID;
use crate::service::{AuthService, auth_ability_manifest};

#[derive(Debug, Deserialize)]
struct IncomingServiceCallParams {
    service_id: String,
    action: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSyncKey {
    EnabledProviders,
    SwitchConfirm,
}

/// Live `owod`-connected daemon handle wrapping [`AuthService`].
pub struct AuthDaemon<K: KeychainBackend> {
    service: AuthService<K>,
    stream: UnixStream,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_config_gets: HashMap<u64, ConfigSyncKey>,
}

impl<K: KeychainBackend> AuthDaemon<K> {
    /// Connects to `owod.sock`, completes `hello` + `service.register`, syncs `auth.*` config,
    /// subscribes to `config.changed`, and publishes initial read-only `StateTable` snapshots.
    pub fn connect(
        socket_path: &Path,
        timeout: Duration,
        mut service: AuthService<K>,
    ) -> Result<Self, AuthError> {
        let mut client = CtlClient::connect(socket_path, timeout)?;
        let hello = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: PROTOCOL_VERSION,
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                instance_id: format!("owo-authd-{}", std::process::id()),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid: std::process::id(),
                service_id: Some(AUTH_SERVICE_ID.to_owned()),
            },
            capabilities: vec!["state".to_owned()],
            features: vec![FEATURE_RPC_CANCEL.to_owned()],
            required_features: Vec::new(),
        };
        let _hello_res = client.handshake(&hello)?;

        let reg = RegisterParams {
            service_id: AUTH_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
            capabilities: vec!["state".to_owned()],
            abilities: auth_ability_manifest()?,
            extra: Map::new(),
        };
        let reg_map = to_object_map(&reg, "service.register")?;
        let _ = client.call("service.register", reg_map)?;

        sync_config_from_hub(&mut client, &mut service)?;

        let sub = EventSubscribeParams {
            topics: vec!["config.changed".to_owned()],
            since_seq: None,
            hub_epoch: None,
            extra: Map::new(),
        };
        let _ = client.call("events.subscribe", to_object_map(&sub, "events.subscribe")?)?;

        for pub_params in service.build_state_publications()? {
            let _ = client.call("state.publish", to_object_map(&pub_params, "state.publish")?)?;
        }

        let max_frame_bytes = client.max_frame_bytes();
        let next_odd_id = client.next_request_id();
        let stream = client.into_inner();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        Ok(Self {
            service,
            stream,
            max_frame_bytes,
            next_odd_id,
            pending_config_gets: HashMap::new(),
        })
    }

    /// Immutable reference to the inner [`AuthService`].
    #[must_use]
    pub const fn service(&self) -> &AuthService<K> {
        &self.service
    }

    /// Mutable reference to the inner [`AuthService`].
    pub fn service_mut(&mut self) -> &mut AuthService<K> {
        &mut self.service
    }

    /// Publishes fresh read-only `StateTable` snapshots to `owod` using one-way `notify`
    /// frames so in-flight responses never interleave with request replies.
    pub fn publish_state_snapshots(&mut self) -> Result<(), AuthError> {
        for params in self.service.build_state_publications()? {
            let map = to_object_map(&params, "state.publish")?;
            let env = Envelope::Notify {
                method: "state.publish".to_owned(),
                seq: None,
                ts_ms: None,
                params: map,
            };
            write_frame(&mut self.stream, &env, self.max_frame_bytes)?;
        }
        Ok(())
    }

    /// Runs the idle-safe (`0.0%` CPU `wait_ready`) event loop until `shutdown` is raised,
    /// `hub.draining` arrives, or the control-plane connection closes.
    pub fn run_until(&mut self, shutdown: &Arc<AtomicBool>) -> Result<(), AuthError> {
        while !shutdown.load(Ordering::Acquire) {
            let ready = wait_ready(
                self.stream.as_raw_fd(),
                PollInterest::Readable,
                Duration::from_millis(100),
            )?;
            if !(ready.readable || ready.hangup) {
                continue;
            }
            let envelope = match read_frame(&mut self.stream, self.max_frame_bytes) {
                Ok(env) => env,
                Err(_) => break,
            };
            if !self.handle_envelope(envelope)? {
                break;
            }
        }
        Ok(())
    }

    fn alloc_odd_id(&mut self) -> u64 {
        let id = self.next_odd_id;
        self.next_odd_id = self.next_odd_id.saturating_add(2);
        id
    }

    fn request_config_refresh(&mut self, target: ConfigSyncKey) -> Result<(), AuthError> {
        let key_name = match target {
            ConfigSyncKey::EnabledProviders => "auth.enabled_providers",
            ConfigSyncKey::SwitchConfirm => "auth.switch_confirm",
        };
        let id = self.alloc_odd_id();
        let mut params = Map::new();
        params.insert("key".to_owned(), Value::String(key_name.to_owned()));
        self.pending_config_gets.insert(id, target);
        write_frame(
            &mut self.stream,
            &Envelope::Req {
                id,
                method: "config.get".to_owned(),
                params,
            },
            self.max_frame_bytes,
        )?;
        Ok(())
    }

    /// Handles a single incoming frame. Returns `Ok(false)` on graceful `hub.draining`.
    fn handle_envelope(&mut self, envelope: Envelope) -> Result<bool, AuthError> {
        match envelope {
            Envelope::Ping { ts_ms } => {
                write_frame(
                    &mut self.stream,
                    &Envelope::Pong { ts_ms },
                    self.max_frame_bytes,
                )?;
            }
            Envelope::Pong { .. } => {}
            Envelope::ResOk { id, result } => {
                if let Some(target) = self.pending_config_gets.remove(&id) {
                    if result.get("found").and_then(Value::as_bool) == Some(true) {
                        if let Some(val) = result.get("value") {
                            let updated = match target {
                                ConfigSyncKey::EnabledProviders => {
                                    self.service.apply_enabled_providers_value(val).is_ok()
                                }
                                ConfigSyncKey::SwitchConfirm => {
                                    self.service.apply_switch_confirm_value(val).is_ok()
                                }
                            };
                            if updated {
                                self.publish_state_snapshots()?;
                            }
                        }
                    }
                }
            }
            Envelope::ResErr { id, .. } => {
                let _ = self.pending_config_gets.remove(&id);
            }
            Envelope::Notify { method, params, .. } => {
                if method == "hub.draining" {
                    return Ok(false);
                }
                if method == "config.changed" {
                    self.handle_config_changed(&params)?;
                } else if matches!(method.as_str(), "event.emit" | "events.emit")
                    && params.get("topic").and_then(Value::as_str) == Some("config.changed")
                {
                    if let Some(payload) = params.get("payload").and_then(Value::as_object) {
                        self.handle_config_changed(payload)?;
                    }
                }
            }
            Envelope::Req { id, method, params } => {
                if method != "service.call" {
                    let err = AuthError::InvalidParams(format!(
                        "owo-authd does not handle request method '{method}'"
                    ));
                    write_frame(
                        &mut self.stream,
                        &Envelope::ResErr {
                            id,
                            error: err.to_error_object(),
                        },
                        self.max_frame_bytes,
                    )?;
                    return Ok(true);
                }

                let reply = match serde_json::from_value::<IncomingServiceCallParams>(
                    Value::Object(params),
                ) {
                    Ok(call) if call.service_id == AUTH_SERVICE_ID => {
                        let args = if call.arguments.is_null() {
                            Value::Object(Map::new())
                        } else {
                            call.arguments
                        };
                        match self.service.dispatch_action(&call.action, args) {
                            Ok((result, mutated)) => {
                                if mutated {
                                    self.publish_state_snapshots()?;
                                }
                                Envelope::ResOk { id, result }
                            }
                            Err(err) => Envelope::ResErr {
                                id,
                                error: err.to_error_object(),
                            },
                        }
                    }
                    Ok(call) => Envelope::ResErr {
                        id,
                        error: AuthError::InvalidParams(format!(
                            "unexpected target service_id '{}', expected '{AUTH_SERVICE_ID}'",
                            call.service_id
                        ))
                        .to_error_object(),
                    },
                    Err(err) => Envelope::ResErr {
                        id,
                        error: AuthError::InvalidParams(format!(
                            "invalid service.call params: {err}"
                        ))
                        .to_error_object(),
                    },
                };
                write_frame(&mut self.stream, &reply, self.max_frame_bytes)?;
            }
            _ => {}
        }
        Ok(true)
    }

    fn handle_config_changed(&mut self, params: &Map<String, Value>) -> Result<(), AuthError> {
        let mut refresh_enabled = false;
        let mut refresh_confirm = false;
        if let Some(keys) = params.get("changed_keys").and_then(Value::as_array) {
            for key in keys.iter().filter_map(Value::as_str) {
                if key == "auth.enabled_providers" {
                    refresh_enabled = true;
                } else if key == "auth.switch_confirm" {
                    refresh_confirm = true;
                }
            }
        }
        if refresh_enabled {
            self.request_config_refresh(ConfigSyncKey::EnabledProviders)?;
        }
        if refresh_confirm {
            self.request_config_refresh(ConfigSyncKey::SwitchConfirm)?;
        }
        Ok(())
    }
}

fn sync_config_from_hub<K: KeychainBackend>(
    client: &mut CtlClient<UnixStream>,
    service: &mut AuthService<K>,
) -> Result<(), AuthError> {
    let mut enabled_params = Map::new();
    enabled_params.insert(
        "key".to_owned(),
        Value::String("auth.enabled_providers".to_owned()),
    );
    let enabled_res = client.call("config.get", enabled_params)?;
    if enabled_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = enabled_res.get("value") {
            service.apply_enabled_providers_value(val)?;
        }
    }

    let mut confirm_params = Map::new();
    confirm_params.insert(
        "key".to_owned(),
        Value::String("auth.switch_confirm".to_owned()),
    );
    let confirm_res = client.call("config.get", confirm_params)?;
    if confirm_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = confirm_res.get("value") {
            service.apply_switch_confirm_value(val)?;
        }
    }

    Ok(())
}

fn to_object_map<T: serde::Serialize>(
    value: &T,
    context: &str,
) -> Result<Map<String, Value>, AuthError> {
    let val = serde_json::to_value(value).map_err(|err| AuthError::json(context, err))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(AuthError::InvalidParams(format!(
            "{context} did not serialize to a JSON object"
        ))),
    }
}
