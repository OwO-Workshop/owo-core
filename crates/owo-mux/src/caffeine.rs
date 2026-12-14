//! Process-owned idle sleep policy. Only the interactive window installs a power backend.
#[cfg(target_os = "macos")]
pub mod macos;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const KEY: &str = "mux.caffeine";
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Always,
    #[serde(rename = "AC only")]
    Ac,
    #[serde(rename = "Battery only")]
    Battery,
    Off,
}

pub trait Power: Send {
    fn on_ac(&self) -> Result<bool, String>;
    fn acquire(&self) -> Result<u32, String>;
    fn release(&self, id: u32) -> Result<(), String>;
}

#[derive(Default)]
pub(crate) struct Caffeine {
    pub mode: Mode,
    pub power: Option<Box<dyn Power>>,
    initialized: bool,
    assertion: Option<u32>,
    error: Option<String>,
}

impl Caffeine {
    pub fn status(&self) -> Value {
        json!({"mode":self.mode,"active":self.assertion.is_some(),"window":self.power.is_some(),"error":self.error})
    }
    pub fn needs_poll(&self) -> bool {
        !self.initialized || matches!(self.mode, Mode::Ac | Mode::Battery) || self.error.is_some()
    }
    pub fn refresh(&mut self) {
        let Some(power) = &self.power else { return };
        self.initialized = true;
        let desired = match self.mode {
            Mode::Always => Ok(true),
            Mode::Off => Ok(false),
            Mode::Ac => power.on_ac(),
            Mode::Battery => power.on_ac().map(|ac| !ac),
        };
        let effect = match (desired.as_ref().copied().unwrap_or(false), self.assertion) {
            (true, None) => power.acquire().map(|id| self.assertion = Some(id)),
            (false, Some(id)) => power.release(id).map(|()| self.assertion = None),
            _ => Ok(()),
        };
        self.error = effect.err().or_else(|| desired.err());
    }
    pub fn description(&self) -> String {
        let state = if self.assertion.is_some() {
            "Keeping awake"
        } else {
            "Idle sleep allowed"
        };
        match &self.error {
            Some(err) => format!("{state}. {err}. Retrying."),
            None => format!("{state}. Caffeine increases battery use."),
        }
    }
}
impl Drop for Caffeine {
    fn drop(&mut self) {
        self.mode = Mode::Off;
        self.refresh();
        if let Some(error) = &self.error {
            eprintln!("Caffeine release failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicI32, Ordering::SeqCst},
        Arc,
    };

    #[derive(Default)]
    struct Fake {
        ac: AtomicBool,
        fail: AtomicBool,
        active: AtomicI32,
    }
    impl Power for Arc<Fake> {
        fn on_ac(&self) -> Result<bool, String> {
            Ok(self.ac.load(SeqCst))
        }
        fn acquire(&self) -> Result<u32, String> {
            if self.fail.load(SeqCst) {
                return Err("denied".into());
            }
            assert_eq!(self.active.fetch_add(1, SeqCst), 0);
            Ok(42)
        }
        fn release(&self, id: u32) -> Result<(), String> {
            assert_eq!(id, 42);
            if self.fail.load(SeqCst) {
                return Err("failed release".into());
            }
            assert_eq!(self.active.fetch_sub(1, SeqCst), 1);
            Ok(())
        }
    }
    #[test]
    fn no_assertion_until_window_and_no_leaks_or_duplicates() {
        let power = Arc::new(Fake::default());
        let mut c = Caffeine::default();
        c.refresh();
        assert!(c.assertion.is_none());
        c.power = Some(Box::new(power.clone()));
        for _ in 0..100 {
            for (mode, battery, ac) in [
                (Mode::Always, 1, 1),
                (Mode::Ac, 0, 1),
                (Mode::Battery, 1, 0),
                (Mode::Off, 0, 0),
            ] {
                c.mode = mode;
                for (plugged, expected) in [(false, battery), (true, ac)] {
                    power.ac.store(plugged, SeqCst);
                    c.refresh();
                    c.refresh();
                    assert_eq!(power.active.load(SeqCst), expected);
                }
            }
        }
        power.fail.store(true, SeqCst);
        c.mode = Mode::Always;
        c.refresh();
        assert_eq!(c.status()["error"], "denied");
        power.fail.store(false, SeqCst);
        c.refresh();
        power.fail.store(true, SeqCst);
        c.mode = Mode::Off;
        c.refresh();
        assert_eq!(c.status()["error"], "failed release");
        assert_eq!(c.status()["active"], true);
        power.fail.store(false, SeqCst);
        drop(c);
        assert_eq!(power.active.load(SeqCst), 0);
    }
}
