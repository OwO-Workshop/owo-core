// SPDX-License-Identifier: Apache-2.0

//! Single-owner RuneLite process and `osrs.session` lifecycle actor.
//!
//! [`RuneLiteSupervisor`] owns launch planning, bridge JAR staging, PGID spawn/stop,
//! [`OsrsSessionState`], monotonic `session_epoch`, saved vs launched config revision,
//! and the managed child. Idle running sessions park on `ManagedProcess::wait_exit`
//! with zero timer wakeups.

use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::capture::CaptureCoordinator;
use crate::error::OsrsError;
use crate::launcher::{
    LaunchPlan, LauncherConfig, ManagedProcess, ProcessRunner, StopEscalation, build_launch_plan,
    stop_managed_process,
};
use crate::service::{EVENT_CMD_CLOSE, EVENT_SESSION_CHANGED, EventSink};
use crate::state::{BridgeStateUpdate, OsrsSessionState, SessionLifecycleState, now_unix_ms};

/// Commands accepted by the supervisor actor.
enum SupervisorCommand {
    Launch {
        reply: oneshot::Sender<Result<Map<String, Value>, OsrsError>>,
    },
    Close {
        force: bool,
        reply: oneshot::Sender<Result<Map<String, Value>, OsrsError>>,
    },
    BridgeState {
        epoch_hint: Option<u64>,
        update: BridgeStateUpdate,
        reply: oneshot::Sender<Result<Map<String, Value>, OsrsError>>,
    },
    OwodDisconnected,
    UpdateConfig {
        config: LauncherConfig,
        saved_rev: u64,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Cloneable handle used by [`crate::service::OsrsService`] to talk to the actor.
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: mpsc::Sender<SupervisorCommand>,
    state_rx: watch::Receiver<OsrsSessionState>,
}

impl SupervisorHandle {
    /// Starts the supervisor task on the current Tokio runtime.
    pub fn spawn(
        config: LauncherConfig,
        saved_config_rev: u64,
        runner: Arc<dyn ProcessRunner>,
        events: EventSink,
        captures: Arc<CaptureCoordinator>,
        state_tx: watch::Sender<OsrsSessionState>,
        state_rx: watch::Receiver<OsrsSessionState>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let actor = RuneLiteSupervisor {
            config,
            saved_config_rev,
            launched_config_rev: None,
            session_epoch: 0,
            fence_bridge_resurrection: false,
            state: OsrsSessionState::stopped(now_unix_ms()),
            state_tx,
            child: None,
            runner,
            events,
            captures,
        };
        tokio::spawn(actor.run(rx));
        Self { tx, state_rx }
    }

    /// Returns a watch receiver for `osrs.session` publishing.
    #[must_use]
    pub fn state_receiver(&self) -> watch::Receiver<OsrsSessionState> {
        self.state_rx.clone()
    }

    /// Snapshot of the current session state.
    #[must_use]
    pub fn current_state(&self) -> OsrsSessionState {
        self.state_rx.borrow().clone()
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> SupervisorCommand,
    ) -> Result<T, OsrsError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .await
            .map_err(|_| OsrsError::Unavailable("RuneLite supervisor stopped".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| OsrsError::Unavailable("RuneLite supervisor dropped reply".to_owned()))
    }

    /// Idempotent `osrs.launch`.
    pub async fn launch(&self) -> Result<Map<String, Value>, OsrsError> {
        self.call(|reply| SupervisorCommand::Launch { reply })
            .await?
    }

    /// `osrs.close` with optional force escalation.
    pub async fn close(&self, force: bool) -> Result<Map<String, Value>, OsrsError> {
        self.call(|reply| SupervisorCommand::Close { force, reply })
            .await?
    }

    /// Applies a `bridge_state` callback, fencing stale epochs.
    pub async fn bridge_state(
        &self,
        epoch_hint: Option<u64>,
        update: BridgeStateUpdate,
    ) -> Result<Map<String, Value>, OsrsError> {
        self.call(|reply| SupervisorCommand::BridgeState {
            epoch_hint,
            update,
            reply,
        })
        .await?
    }

    /// `owod` session dropped: cancel captures and clear bridge presence.
    pub fn owod_disconnected(&self) {
        if self
            .tx
            .try_send(SupervisorCommand::OwodDisconnected)
            .is_err()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let _ = tx.send(SupervisorCommand::OwodDisconnected).await;
            });
        }
    }

    /// Records a newly saved launcher config for the next launch.
    pub fn update_config(&self, config: LauncherConfig, saved_rev: u64) {
        let _ = self
            .tx
            .try_send(SupervisorCommand::UpdateConfig { config, saved_rev });
    }

    /// Stops any managed child during daemon shutdown.
    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(SupervisorCommand::Shutdown { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

/// Actor that owns RuneLite process and session lifecycle.
struct RuneLiteSupervisor {
    config: LauncherConfig,
    saved_config_rev: u64,
    launched_config_rev: Option<u64>,
    session_epoch: u64,
    fence_bridge_resurrection: bool,
    state: OsrsSessionState,
    state_tx: watch::Sender<OsrsSessionState>,
    child: Option<Box<dyn ManagedProcess>>,
    runner: Arc<dyn ProcessRunner>,
    events: EventSink,
    captures: Arc<CaptureCoordinator>,
}

impl RuneLiteSupervisor {
    async fn run(mut self, mut rx: mpsc::Receiver<SupervisorCommand>) {
        loop {
            tokio::select! {
                biased;
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break; };
                    let shutdown = matches!(cmd, SupervisorCommand::Shutdown { .. });
                    self.handle_command(cmd).await;
                    if shutdown {
                        break;
                    }
                }
                exit = async {
                    match self.child.as_mut() {
                        Some(child) => child.wait_exit().await,
                        None => std::future::pending().await,
                    }
                }, if self.child.is_some() => {
                    let _ = exit;
                    self.on_child_exited();
                }
            }
        }
    }

    async fn handle_command(&mut self, cmd: SupervisorCommand) {
        match cmd {
            SupervisorCommand::Launch { reply } => {
                let _ = reply.send(self.launch().await);
            }
            SupervisorCommand::Close { force, reply } => {
                let _ = reply.send(self.close(force).await);
            }
            SupervisorCommand::BridgeState {
                epoch_hint,
                update,
                reply,
            } => {
                let _ = reply.send(self.apply_bridge_state(epoch_hint, update));
            }
            SupervisorCommand::OwodDisconnected => self.on_owod_disconnected(),
            SupervisorCommand::UpdateConfig { config, saved_rev } => {
                self.config = config;
                self.saved_config_rev = saved_rev;
            }
            SupervisorCommand::Shutdown { reply } => {
                let _ = self.close(false).await;
                let _ = reply.send(());
            }
        }
    }

    fn publish(&mut self) {
        let _ = self.state_tx.send(self.state.clone());
        self.events
            .try_emit(EVENT_SESSION_CHANGED, self.state.to_bounded_json_map());
    }

    fn bump_epoch(&mut self) {
        self.session_epoch = self.session_epoch.saturating_add(1);
    }

    async fn launch(&mut self) -> Result<Map<String, Value>, OsrsError> {
        if let Some(child) = self.child.as_mut() {
            if !child.try_exited()? {
                return Ok(launch_already_running(child.pid(), &self.state));
            }
            self.child = None;
        }

        if self.state.bridge_connected && self.state.running {
            return Ok(launch_already_running(self.state.pid, &self.state));
        }

        self.fence_bridge_resurrection = false;
        self.state.on_launching(now_unix_ms());
        self.publish();

        let cfg = self.config.clone();
        let plan = match tokio::task::spawn_blocking(move || build_launch_plan(&cfg)).await {
            Ok(Ok(plan)) => plan,
            Ok(Err(err)) => {
                let msg = err.to_string();
                self.state.on_error(&msg, now_unix_ms());
                self.publish();
                return Err(err);
            }
            Err(join_err) => {
                let msg = format!("launch preparation task failed: {join_err}");
                self.state.on_error(&msg, now_unix_ms());
                self.publish();
                return Err(OsrsError::Internal(msg));
            }
        };

        let child = match self.runner.spawn(&plan) {
            Ok(child) => child,
            Err(err) => {
                let msg = err.to_string();
                self.state.on_error(&msg, now_unix_ms());
                self.publish();
                return Err(err);
            }
        };
        let pid = child.pid();
        let pgid = child.pgid();
        self.child = Some(child);
        self.launched_config_rev = Some(self.saved_config_rev);
        self.bump_epoch();
        self.state.on_running(pid, now_unix_ms());
        self.publish();
        Ok(launch_started(pid, pgid, &plan, &self.state))
    }

    async fn close(&mut self, force: bool) -> Result<Map<String, Value>, OsrsError> {
        self.captures.cancel_all();

        if let Some(mut child) = self.child.take() {
            self.state.on_stopping(now_unix_ms());
            self.publish();

            let mut close_payload = Map::new();
            close_payload.insert("force".to_owned(), Value::Bool(force));
            close_payload.insert("pid".to_owned(), Value::from(child.pid()));
            let _ = self
                .events
                .emit_reliable(EVENT_CMD_CLOSE, close_payload)
                .await;

            let escalation = stop_managed_process(
                child.as_mut(),
                force,
                self.config.close_grace,
                self.config.sigterm_grace,
            )
            .await?;
            self.bump_epoch();
            self.fence_bridge_resurrection = true;
            self.launched_config_rev = None;
            self.state.on_stopped(now_unix_ms());
            self.publish();
            return Ok(close_result(true, false, Some(escalation), &self.state));
        }

        if self.state.bridge_connected || self.state.running {
            let mut payload = Map::new();
            payload.insert("force".to_owned(), Value::Bool(force));
            payload.insert("reason".to_owned(), Value::String("osrs.close".to_owned()));
            if !self.events.emit_reliable(EVENT_CMD_CLOSE, payload).await {
                return Err(OsrsError::Unavailable(
                    "owod event sink disconnected before osrs.cmd.close could be queued".to_owned(),
                ));
            }
            self.bump_epoch();
            self.fence_bridge_resurrection = true;
            self.state.on_stopped(now_unix_ms());
            self.publish();
            return Ok(close_result(
                true,
                false,
                Some(StopEscalation::GracefulEvent),
                &self.state,
            ));
        }

        Ok(close_result(false, true, None, &self.state))
    }

    fn apply_bridge_state(
        &mut self,
        epoch_hint: Option<u64>,
        update: BridgeStateUpdate,
    ) -> Result<Map<String, Value>, OsrsError> {
        if let Some(hint) = epoch_hint
            && hint != self.session_epoch
        {
            return Ok(bridge_state_ok(&self.state));
        }
        if self.state.state == SessionLifecycleState::Stopping {
            return Ok(bridge_state_ok(&self.state));
        }

        let resurrecting = update.bridge_connected == Some(true) || update.running == Some(true);
        if self.fence_bridge_resurrection && resurrecting {
            return Ok(bridge_state_ok(&self.state));
        }
        if update.bridge_connected == Some(false) {
            self.fence_bridge_resurrection = false;
            self.captures.cancel_all();
        }

        self.state
            .apply_bridge_update(update.clone(), now_unix_ms());
        let has_child = self.child.is_some();
        if !has_child && (update.bridge_connected == Some(false) || update.running == Some(false)) {
            self.state.on_stopped(now_unix_ms());
        } else if (self.state.bridge_connected || update.running == Some(true))
            && matches!(
                self.state.state,
                SessionLifecycleState::Stopped
                    | SessionLifecycleState::Launching
                    | SessionLifecycleState::Error
            )
        {
            self.state.on_bridge_running(now_unix_ms());
        }
        self.publish();
        Ok(bridge_state_ok(&self.state))
    }

    fn on_owod_disconnected(&mut self) {
        self.captures.cancel_all();
        if self.state.bridge_connected {
            self.state.on_bridge_disconnected(now_unix_ms());
            if self.child.is_none() && self.state.state == SessionLifecycleState::Running {
                self.state.on_stopped(now_unix_ms());
            }
            self.publish();
        }
    }

    fn on_child_exited(&mut self) {
        self.child = None;
        self.captures.cancel_all();
        self.launched_config_rev = None;
        if self.state.state != SessionLifecycleState::Stopping {
            self.bump_epoch();
            self.fence_bridge_resurrection = true;
            self.state.on_stopped(now_unix_ms());
            self.publish();
        }
    }
}

fn launch_already_running(pid: u32, state: &OsrsSessionState) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("launched".to_owned(), Value::Bool(false));
    out.insert("already_running".to_owned(), Value::Bool(true));
    out.insert("pid".to_owned(), Value::from(pid));
    out.insert(
        "session".to_owned(),
        Value::Object(state.to_bounded_json_map()),
    );
    out
}

fn launch_started(
    pid: u32,
    pgid: libc::pid_t,
    plan: &LaunchPlan,
    state: &OsrsSessionState,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("launched".to_owned(), Value::Bool(true));
    out.insert("already_running".to_owned(), Value::Bool(false));
    out.insert("pid".to_owned(), Value::from(pid));
    out.insert("pgid".to_owned(), Value::from(pgid));
    if let Some(ref staged) = plan.staged_bridge_jar {
        out.insert(
            "staged_bridge_jar".to_owned(),
            Value::String(staged.to_string_lossy().into_owned()),
        );
    }
    out.insert(
        "session".to_owned(),
        Value::Object(state.to_bounded_json_map()),
    );
    out
}

fn close_result(
    closed: bool,
    already_stopped: bool,
    escalation: Option<StopEscalation>,
    state: &OsrsSessionState,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("closed".to_owned(), Value::Bool(closed));
    out.insert("already_stopped".to_owned(), Value::Bool(already_stopped));
    if let Some(escalation) = escalation {
        let escalation_str = match escalation {
            StopEscalation::AlreadyExited => "already_exited",
            StopEscalation::GracefulEvent => "graceful_event",
            StopEscalation::SigTerm => "sigterm",
            StopEscalation::SigKill => "sigkill",
        };
        out.insert(
            "escalation".to_owned(),
            Value::String(escalation_str.to_owned()),
        );
    }
    out.insert(
        "session".to_owned(),
        Value::Object(state.to_bounded_json_map()),
    );
    out
}

fn bridge_state_ok(state: &OsrsSessionState) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert(
        "session".to_owned(),
        Value::Object(state.to_bounded_json_map()),
    );
    out
}

/// In-memory process double used by unit tests.
#[cfg(test)]
#[derive(Clone)]
pub struct FakeProcessRunner {
    inner: Arc<std::sync::Mutex<FakeProcessState>>,
}

#[cfg(test)]
struct FakeProcessState {
    next_pid: u32,
    spawn_count: u32,
    behavior: FakeStopBehavior,
    live: Option<Arc<FakeLiveProcess>>,
}

#[cfg(test)]
struct FakeLiveProcess {
    pid: u32,
    exited: std::sync::Mutex<bool>,
    notify: tokio::sync::Notify,
    ignore_term: bool,
    exit_on_close: bool,
}

/// How a [`FakeProcessRunner`] child reacts to close escalation.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeStopBehavior {
    /// Child exits as soon as close starts waiting (graceful plugin exit).
    Graceful,
    /// Child ignores the close event and exits on `SIGTERM`.
    SigTerm,
    /// Child ignores `SIGTERM` and exits only on `SIGKILL`.
    SigKill,
    /// Child is already gone when close inspects it.
    AlreadyExited,
}

#[cfg(test)]
impl FakeProcessRunner {
    /// Creates a fake runner with the given stop behavior.
    #[must_use]
    pub fn new(behavior: FakeStopBehavior) -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(FakeProcessState {
                next_pid: 4_200,
                spawn_count: 0,
                behavior,
                live: None,
            })),
        }
    }

    /// Number of successful spawn calls.
    #[must_use]
    pub fn spawn_count(&self) -> u32 {
        self.inner
            .lock()
            .map(|guard| guard.spawn_count)
            .unwrap_or(0)
    }

    /// Completes the live fake child, simulating an unexpected process exit.
    pub fn complete_live_child(&self) {
        if let Ok(guard) = self.inner.lock()
            && let Some(live) = guard.live.as_ref()
        {
            live.mark_exited();
        }
    }
}

#[cfg(test)]
impl FakeLiveProcess {
    fn mark_exited(&self) {
        if let Ok(mut exited) = self.exited.lock() {
            *exited = true;
        }
        self.notify.notify_waiters();
    }

    fn is_exited(&self) -> bool {
        self.exited.lock().map(|g| *g).unwrap_or(true)
    }

    fn request_close(&self) {
        if self.exit_on_close {
            self.mark_exited();
        }
    }
}

#[cfg(test)]
struct FakeManagedProcess {
    live: Arc<FakeLiveProcess>,
}

#[cfg(test)]
impl ManagedProcess for FakeManagedProcess {
    fn pid(&self) -> u32 {
        self.live.pid
    }

    fn pgid(&self) -> libc::pid_t {
        libc::pid_t::try_from(self.live.pid).unwrap_or(1)
    }

    fn wait_exit(&mut self) -> crate::launcher::ProcessFuture<'_, Result<(), OsrsError>> {
        let live = Arc::clone(&self.live);
        Box::pin(async move {
            loop {
                if live.is_exited() {
                    return Ok(());
                }
                live.notify.notified().await;
            }
        })
    }

    fn try_exited(&mut self) -> Result<bool, OsrsError> {
        Ok(self.live.is_exited())
    }

    fn signal_group(&self, sig: libc::c_int) -> std::io::Result<()> {
        if sig == libc::SIGKILL || (sig == libc::SIGTERM && !self.live.ignore_term) {
            self.live.mark_exited();
        }
        Ok(())
    }

    fn kill_now(&mut self) -> crate::launcher::ProcessFuture<'_, ()> {
        let live = Arc::clone(&self.live);
        Box::pin(async move {
            live.mark_exited();
        })
    }

    fn begin_close(&self) {
        self.live.request_close();
    }
}

#[cfg(test)]
impl ProcessRunner for FakeProcessRunner {
    fn spawn(&self, _plan: &LaunchPlan) -> Result<Box<dyn ManagedProcess>, OsrsError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| OsrsError::Internal("fake process runner lock poisoned".to_owned()))?;
        let pid = guard.next_pid;
        guard.next_pid = guard.next_pid.saturating_add(1);
        guard.spawn_count = guard.spawn_count.saturating_add(1);
        let live = Arc::new(FakeLiveProcess {
            pid,
            exited: std::sync::Mutex::new(matches!(
                guard.behavior,
                FakeStopBehavior::AlreadyExited
            )),
            notify: tokio::sync::Notify::new(),
            ignore_term: matches!(guard.behavior, FakeStopBehavior::SigKill),
            exit_on_close: matches!(guard.behavior, FakeStopBehavior::Graceful),
        });
        guard.live = Some(Arc::clone(&live));
        Ok(Box::new(FakeManagedProcess { live }))
    }
}

/// Waits until `predicate` is true or `timeout` elapses.
/// Yields are bounded so paused-time tests cannot spin forever.
#[cfg(test)]
pub async fn wait_until(timeout: std::time::Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    for _ in 0..10_000 {
        if predicate() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return predicate();
        }
        tokio::task::yield_now().await;
    }
    predicate()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::{LaunchPlan, stop_managed_process};

    #[tokio::test]
    async fn stop_managed_process_reports_already_exited() -> Result<(), OsrsError> {
        let runner = FakeProcessRunner::new(FakeStopBehavior::Graceful);
        let plan = LaunchPlan {
            executable: std::path::PathBuf::from("/unused"),
            args: Vec::new(),
            owo_osrsd_bin: None,
            owo_home: None,
            socket_path: None,
            staged_bridge_jar: None,
        };
        let mut child = runner.spawn(&plan)?;
        runner.complete_live_child();
        let esc = stop_managed_process(
            child.as_mut(),
            false,
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
        )
        .await?;
        assert_eq!(esc, crate::launcher::StopEscalation::AlreadyExited);
        Ok(())
    }

    #[test]
    fn idle_session_parks_on_wait_exit() {
        let src = include_str!("supervisor.rs");
        let run = src
            .split("async fn run(")
            .nth(1)
            .and_then(|rest| rest.split("async fn handle_command").next())
            .unwrap_or("");
        assert!(run.contains("child.wait_exit().await"));
        assert!(run.contains("std::future::pending().await"));
        assert!(!run.contains("tokio::time::sleep"));
        let service = include_str!("service.rs");
        assert!(!service.contains("spawn_exit_monitor"));
    }
}
