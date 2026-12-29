//! Verified full-duplex `owod.sock` control session for `owo-updater`, backed by
//! [`owo_ctl::DaemonHost`].

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use owo_ctl::{CtlError, DaemonHost, HelloParams, PeerAuthPolicy, RegisterParams, SyncCursor};
use serde_json::Map;

use super::{manifest, Result};

pub struct Hub {
    host: DaemonHost<UnixStream>,
}

impl Hub {
    pub fn open_ctl(socket: &Path) -> std::result::Result<Self, CtlError> {
        Self::open_ctl_with_cursor(socket, SyncCursor::new())
    }

    pub fn open_ctl_with_cursor(
        socket: &Path,
        cursor: SyncCursor,
    ) -> std::result::Result<Self, CtlError> {
        let timeout = Duration::from_secs(3);
        let pid = std::process::id().max(1);
        let version = env!("CARGO_PKG_VERSION");
        let capabilities = ["commands", "state.publish", "config.get", "config.set"];
        let hello = HelloParams::product("updater", version, &capabilities, &[]);
        let abilities = manifest().map_err(|e| CtlError::InvalidParams(e.to_string()))?;
        let register = RegisterParams {
            service_id: "updater".to_owned(),
            version: version.to_owned(),
            pid,
            host_id: None,
            capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
            abilities,
            extra: Map::new(),
        };
        let mut host = DaemonHost::connect(
            socket,
            timeout,
            &PeerAuthPolicy::default(),
            &hello,
            cursor,
        )?;
        host.set_drain_unexpected_stream_fds(true);
        let _ = host.subscribe_events_with_cursor(vec!["config.changed".to_owned()])?;
        let _ = host.register(&register)?;
        Ok(Self { host })
    }

    pub fn open(socket: &Path) -> Result<Self> {
        Ok(Self::open_ctl(socket)?)
    }

    pub fn cursor(&self) -> SyncCursor {
        self.host.cursor().clone()
    }

    #[cfg(test)]
    pub fn from_host(mut host: DaemonHost<UnixStream>) -> Self {
        host.set_drain_unexpected_stream_fds(true);
        Self { host }
    }

    pub fn host_mut(&mut self) -> &mut DaemonHost<UnixStream> {
        &mut self.host
    }
}
