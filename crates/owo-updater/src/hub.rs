//! One verified session. Control may forward another action while this one
//! waits for a config or publication reply, so keep those calls in order.
use owo_ctl::{
    io_poll::{wait_ready, PollInterest},
    read_frame, write_frame, ClientIdentity, CtlClient, Envelope, ErrorCode, ErrorObject,
    HelloParams, PeerRole, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    os::unix::{io::AsRawFd, net::UnixStream},
    path::Path,
    time::Duration,
};

use super::{manifest, Result};

pub struct Hub {
    stream: UnixStream,
    next: u64,
    pending: VecDeque<Envelope>,
}

impl Hub {
    pub fn open(socket: &Path) -> Result<Self> {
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
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut hub = Hub {
            stream,
            next,
            pending: VecDeque::new(),
        };
        hub.call("service.register", json!({"service_id":"updater","version":version,"pid":pid,"capabilities":capabilities,"abilities":manifest()?}))?;
        Ok(hub)
    }

    pub fn send(&mut self, frame: Envelope) -> Result<()> {
        write_frame(&mut self.stream, &frame, MAX_FRAME_BYTES)?;
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Envelope>> {
        match read_frame(&mut self.stream, MAX_FRAME_BYTES)? {
            Envelope::Ping { ts_ms } => self.send(Envelope::Pong { ts_ms })?,
            Envelope::Notify { .. } | Envelope::Pong { .. } => (),
            other => return Ok(Some(other)),
        }
        Ok(None)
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

    pub fn receive(&mut self, busy: bool) -> Result<Option<Envelope>> {
        if let Some(request) = self.pending.pop_front() {
            return Ok(Some(request));
        }
        let timeout = if busy {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(3600)
        };
        let ready = wait_ready(self.stream.as_raw_fd(), PollInterest::Readable, timeout)?;
        if ready.hangup {
            return Err("Control disconnected".into());
        }
        if ready.readable {
            self.read()
        } else {
            Ok(None)
        }
    }
}
