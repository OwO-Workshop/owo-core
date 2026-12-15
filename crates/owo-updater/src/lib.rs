//! Opt-in development updates. Only the external worker uses GitHub.
mod hub;

use hub::{Hub, HubRecv};
use owo_ctl::{
    AbilityManifest, BackoffConfig, Envelope, ErrorCode, ErrorObject, ProductDaemonRunner,
    RunnerExit, SessionExit,
};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const KEY: &str = "updater.cutting-edge";
const TAIL: usize = 4096;

pub fn manifest() -> Result<AbilityManifest> {
    let schema = json!({"type":"object","properties":{"cutting-edge":{"type":"boolean"},"config_rev":{"type":"integer"},"running":{"type":"boolean"},"last":{"type":["object","null"]}}});
    let commands = [
        (
            "status",
            "Read the cutting-edge setting and latest update result.",
        ),
        (
            "enable",
            "Enable hourly cutting-edge updates for installed development products.",
        ),
        (
            "disable",
            "Disable new cutting-edge checks. Active work finishes.",
        ),
        (
            "check",
            "Check and apply changed development products now if enabled.",
        ),
    ]
    .map(|(verb, description)| {
        json!({
            "name":format!("updater.{verb}"),"description":description,
            "input_schema":{"type":"object","properties":{},"additionalProperties":false},
            "output_schema":schema,"requires_approval":false,
            "idempotent":verb!="check","risk_tier":if verb=="status" {"read_only"} else {"write"}
        })
    });
    Ok(serde_json::from_value(
        json!({"commands":commands,"state_schemas":{"status":schema}}),
    )?)
}

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn run(worker: &Path) -> io::Result<Value> {
    let (mut reader, writer) = io::pipe()?;
    let mut child = Command::new(worker)
        .envs([("OWO_UPDATE_MANAGED", "1")])
        .stdin(Stdio::null())
        .stderr(writer.try_clone()?)
        .stdout(writer)
        .spawn()?;
    let mut tail = Vec::with_capacity(TAIL);
    let mut block = [0; TAIL];
    let output = loop {
        match reader.read(&mut block) {
            Ok(0) => break Ok(String::from_utf8_lossy(&tail).trim().to_owned()),
            Ok(n) => {
                tail.drain(..(tail.len() + n).saturating_sub(TAIL));
                tail.extend_from_slice(&block[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
    };
    drop(reader);
    let exit = child.wait()?;
    Ok(json!({"success":exit.success(),"exit_code":exit.code(),"output":output?}))
}

pub struct Updater {
    worker: PathBuf,
    active: Option<JoinHandle<io::Result<Value>>>,
    last: Value,
    release: Option<(PathBuf, PathBuf)>,
}

impl Updater {
    pub fn new(worker: PathBuf) -> Self {
        Self {
            worker,
            active: None,
            last: Value::Null,
            release: None,
        }
    }

    /// Follow the stable release pointer only after the worker has finished.
    pub fn follow_release(&mut self, executable: PathBuf, current: PathBuf) -> Result<()> {
        if let Ok(previous) = std::env::var("OWO_UPDATE_PREVIOUS") {
            self.last = serde_json::from_str(&previous)?;
        }
        self.release = Some((executable, current));
        Ok(())
    }

    fn refresh(&self) -> Result<()> {
        use std::os::unix::process::CommandExt;
        if let Some((executable, current)) = &self.release {
            let target = current.canonicalize()?;
            if *executable != target {
                return Err(Command::new(target)
                    .envs([("OWO_UPDATE_PREVIOUS", self.last.to_string())])
                    .exec()
                    .into());
            }
        }
        Ok(())
    }

    fn status(&self, hub: &mut Hub, setting: Option<(bool, u64)>) -> Result<Value> {
        let mut config = hub.call("config.get", json!({"key":KEY}))?;
        let mut enabled = config["value"] == true;
        if let Some((want, deadline)) = setting.filter(|(want, _)| *want != enabled) {
            if now()? >= deadline {
                return Err("Update request expired".into());
            }
            config = hub.call(
                "config.set",
                json!({"entries":[{"key":KEY,"value":want}],"expected_rev":config["config_rev"]}),
            )?;
            enabled = want;
        }
        Ok(
            json!({"cutting-edge":enabled,"config_rev":config["config_rev"],"running":self.active.is_some(),"last":self.last}),
        )
    }

    fn publish(hub: &mut Hub, status: &Value) -> Result<()> {
        hub.call(
            "state.publish",
            json!({"service_id":"updater","key":"status","payload":status}),
        )?;
        Ok(())
    }

    fn invoke(&mut self, hub: &mut Hub, params: Value) -> Result<Value> {
        if params["service_id"] != "updater" || params["arguments"] != json!({}) {
            return Err("Expected updater action with no arguments".into());
        }
        let setting = match params["action"].as_str() {
            Some("enable") => Some(true),
            Some("disable") => Some(false),
            Some("status" | "check") => None,
            _ => return Err("Unknown updater action".into()),
        };
        let deadline = params["deadline_unix_ms"]
            .as_u64()
            .ok_or("Missing deadline")?;
        if now()? >= deadline {
            return Err("Update request expired".into());
        }
        let mut status = self.status(hub, setting.map(|want| (want, deadline)))?;
        if params["action"] == "check" {
            if status["cutting-edge"] != true {
                return Err("Cutting-edge disabled. Run owo updater enable first".into());
            }
            if self.active.is_some() {
                return Err("Update already running".into());
            }
            let worker = self.worker.clone();
            if now()? >= deadline {
                return Err("Update request expired".into());
            }
            self.active = Some(thread::Builder::new().spawn(move || run(&worker))?);
            status["running"] = json!(true);
        }
        Ok(status)
    }

    pub fn serve(&mut self, socket: &Path) -> Result<()> {
        let mut hub = Hub::open(socket)?;
        let shutdown = AtomicBool::new(false);
        let _ = self.serve_session(&mut hub, &shutdown)?;
        Ok(())
    }

    /// Runs `owo-updater` with automatic hub reconnection via [`owo_ctl::ProductDaemonRunner`],
    /// exiting cleanly on `shutdown` / `lifecycle.quit` or returning `Err` on security halt.
    pub fn serve_reconnecting(&mut self, socket: &Path, shutdown: &AtomicBool) -> Result<()> {
        let last_logged_err: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x5550_4441_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket);

        let exit = runner.run(
            shutdown,
            || match Hub::open_ctl(socket) {
                Ok(hub) => {
                    *last_logged_err.borrow_mut() = None;
                    Ok(hub)
                }
                Err(err) => {
                    let msg = err.to_string();
                    let mut logged = last_logged_err.borrow_mut();
                    if logged.as_deref() != Some(msg.as_str()) {
                        eprintln!(
                            "OwO Updater lost Control. Cause: {msg}. Check owod. Retrying with backoff."
                        );
                        *logged = Some(msg);
                    }
                    Err(err)
                }
            },
            |mut hub| match self.serve_session(&mut hub, shutdown) {
                Ok(session_exit) => session_exit,
                Err(err) => {
                    let msg = err.to_string();
                    let mut logged = last_logged_err.borrow_mut();
                    if logged.as_deref() != Some(msg.as_str()) {
                        eprintln!(
                            "OwO Updater lost Control. Cause: {msg}. Check owod. Retrying with backoff."
                        );
                        *logged = Some(msg);
                    }
                    SessionExit::Disconnected
                }
            },
        );

        if exit == RunnerExit::SecurityHalted {
            let msg = runner
                .last_error()
                .map_or_else(|| "hub peer security check failed".to_owned(), ToString::to_string);
            return Err(msg.into());
        }
        Ok(())
    }

    fn serve_session(&mut self, hub: &mut Hub, shutdown: &AtomicBool) -> Result<SessionExit> {
        let mut published = self.status(hub, None)?;
        Self::publish(hub, &published)?;
        while !shutdown.load(Ordering::Acquire) {
            if self.active.as_ref().is_some_and(JoinHandle::is_finished) {
                let task = self.active.take().ok_or("Missing worker")?;
                self.last = match task.join().map_err(|_| "Update worker thread failed")? {
                    Ok(report) => report,
                    Err(err) => json!({"success":false,"output":err.to_string()}),
                };
                self.last["finished_unix_ms"] = json!(now()?);
                published = self.status(hub, None)?;
                Self::publish(hub, &published)?;
                if let Err(err) = self.refresh() {
                    eprintln!("Could not reload updater: {err}");
                }
            }
            match hub.receive_session(self.active.is_some()) {
                Ok(HubRecv::Timeout) => continue,
                Ok(HubRecv::Exit(exit)) => return Ok(exit),
                Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
                Err(err) => return Ok(SessionExit::Error(err)),
                Ok(HubRecv::Frame(Envelope::Req { id, method, params })) => {
                    let result = if method == "service.call" {
                        self.invoke(hub, Value::Object(params))
                    } else {
                        Err("Expected service.call".into())
                    };
                    let response = match result {
                        Ok(status) => {
                            if published != status {
                                Self::publish(hub, &status)?;
                                published = status.clone();
                            }
                            Envelope::ResOk {
                                id,
                                result: serde_json::from_value(status)?,
                            }
                        }
                        Err(e) => Envelope::ResErr {
                            id,
                            error: ErrorObject::new(ErrorCode::InvalidParams, e.to_string()),
                        },
                    };
                    hub.send(response)?;
                }
                Ok(HubRecv::Frame(_)) => {}
            }
        }
        Ok(SessionExit::Shutdown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_runs_the_control_cli_at_minute_zero() -> Result<()> {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install-updater.sh");
        let output = Command::new("bash").arg(script).arg("--dry-run").output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let jobs: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(jobs[0]["Label"], "dev.owo.updater");
        assert_eq!(jobs[0]["AbandonProcessGroup"], true);
        assert_eq!(jobs[1]["StartCalendarInterval"], json!({"Minute":0}));
        let argv = jobs[1]["ProgramArguments"]
            .as_array()
            .ok_or("missing argv")?;
        assert!(argv[0]
            .as_str()
            .is_some_and(|p| p.ends_with("/releases/current/owo")));
        assert_eq!(argv[1..], [json!("updater"), json!("check")]);
        assert!(jobs[1].get("RunAtLoad").is_none());
        Ok(())
    }

    #[test]
    fn manifest_disallows_extra_arguments() -> Result<()> {
        let manifest = manifest()?;
        manifest.validate()?;
        for cmd in &manifest.commands {
            assert_eq!(cmd.input_schema["additionalProperties"], false);
        }
        Ok(())
    }
}
