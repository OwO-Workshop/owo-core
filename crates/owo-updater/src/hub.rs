//! One verified session. Control may forward another action while this one
//! waits for a config or publication reply, so keep those calls in order.
use owo_ctl::{
    io_poll::{wait_ready, PollInterest},
    parse_hub_draining_reconnect_ms, read_frame, write_frame, ClientIdentity, CtlClient, CtlError,
    Envelope, ErrorCode, ErrorObject, HelloParams, PeerRole, SessionExit, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    os::unix::{io::AsRawFd, net::UnixStream},
    path::Path,
    time::Duration,
};

use super::{manifest, Result};

pub enum HubRecv {
    Frame(Envelope),
    Timeout,
    Exit(SessionExit),
}

pub struct Hub {
    stream: UnixStream,
    next: u64,
    pending: VecDeque<Envelope>,
}

impl Hub {
    pub fn open_ctl(socket: &Path) -> std::result::Result<Self, CtlError> {
        let timeout = Duration::from_secs(3);
        let mut client = CtlClient::connect(socket, timeout)?;
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let capabilities = vec![
            "commands".into(),
            "state.publish".into(),
            "config.get".into(),
            "config.set".into(),
        ];
        client.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some("updater".into()),
                version: version.into(),
                pid,
                instance_id: format!("owo-updater-{pid}"),
            },
            capabilities: capabilities.clone(),
            features: Vec::new(),
            required_features: Vec::new(),
        })?;
        let next = client.next_request_id();
        let stream = client.into_inner();
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| CtlError::io("set_read_timeout", e))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| CtlError::io("set_write_timeout", e))?;
        let mut hub = Hub {
            stream,
            next,
            pending: VecDeque::new(),
        };
        let abilities = manifest().map_err(|e| CtlError::InvalidParams(e.to_string()))?;
        hub.call(
            "service.register",
            json!({"service_id":"updater","version":version,"pid":pid,"capabilities":capabilities,"abilities":abilities}),
        )
        .map_err(|e| CtlError::InvalidFrame(e.to_string()))?;
        Ok(hub)
    }

    pub fn open(socket: &Path) -> Result<Self> {
        Ok(Self::open_ctl(socket)?)
    }

    pub fn send(&mut self, frame: Envelope) -> Result<()> {
        write_frame(&mut self.stream, &frame, MAX_FRAME_BYTES)?;
        Ok(())
    }

    fn read_once(&mut self) -> std::result::Result<HubRecv, CtlError> {
        match read_frame(&mut self.stream, MAX_FRAME_BYTES) {
            Ok(Envelope::Ping { ts_ms }) => {
                write_frame(&mut self.stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES)?;
                Ok(HubRecv::Timeout)
            }
            Ok(Envelope::Notify { method, params, .. }) if method == "hub.draining" => {
                Ok(HubRecv::Exit(SessionExit::Draining {
                    reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                }))
            }
            Ok(Envelope::Notify { method, .. }) if method == "lifecycle.quit" => {
                Ok(HubRecv::Exit(SessionExit::Shutdown))
            }
            Ok(Envelope::Notify { .. } | Envelope::Pong { .. }) => Ok(HubRecv::Timeout),
            Ok(other) => Ok(HubRecv::Frame(other)),
            Err(err) if err.is_peer_closed() => Ok(HubRecv::Exit(SessionExit::Disconnected)),
            Err(err) => Err(err),
        }
    }

    fn read(&mut self) -> Result<Option<Envelope>> {
        match self.read_once()? {
            HubRecv::Frame(env) => Ok(Some(env)),
            HubRecv::Timeout => Ok(None),
            HubRecv::Exit(_) => Err("Control disconnected".into()),
        }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next;
        self.next = id.checked_add(2).ok_or("request ID exhausted")?;
        self.send(Envelope::Req {
            id,
            method: method.into(),
            params: serde_json::from_value(params)?,
        })?;
        loop {
            match self.read()? {
                Some(Envelope::ResOk { id: reply, result }) if reply == id => {
                    return Ok(Value::Object(result))
                }
                Some(Envelope::ResErr { id: reply, error }) if reply == id => {
                    return Err(error.message.into())
                }
                Some(request @ Envelope::Req { id: incoming, .. }) => {
                    if self.pending.len() < 32 {
                        self.pending.push_back(request);
                    } else {
                        self.send(Envelope::ResErr {
                            id: incoming,
                            error: ErrorObject::new(
                                ErrorCode::TooManyInflight,
                                "Updater queue full",
                            ),
                        })?;
                    }
                }
                None => (),
                _ => return Err("unexpected Control reply".into()),
            }
        }
    }

    pub fn receive_session(&mut self, _busy: bool) -> std::result::Result<HubRecv, CtlError> {
        if let Some(request) = self.pending.pop_front() {
            return Ok(HubRecv::Frame(request));
        }
        let timeout = Duration::from_millis(200);
        let ready = wait_ready(self.stream.as_raw_fd(), PollInterest::Readable, timeout)?;
        if ready.hangup {
            return Ok(HubRecv::Exit(SessionExit::Disconnected));
        }
        if ready.readable {
            self.read_once()
        } else {
            Ok(HubRecv::Timeout)
        }
    }
}
