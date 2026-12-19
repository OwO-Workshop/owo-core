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
    fn acquire_display(&self) -> Result<u32, String> {
        self.acquire()
    }
    fn release(&self, id: u32) -> Result<(), String>;
}

pub(crate) struct Caffeine {
    pub mode: Mode,
    pub power: Option<Box<dyn Power>>,
    initialized: bool,
    assertion: Option<u32>,
    error: Option<String>,
    display_mode: Mode,
    display_requested: bool,
    display_assertion: Option<u32>,
    display_error: Option<String>,
}

impl Default for Caffeine {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            power: None,
            initialized: false,
            assertion: None,
            error: None,
            display_mode: Mode::Ac,
            display_requested: false,
            display_assertion: None,
            display_error: None,
        }
    }
}

fn evaluate_mode(
    mode: Mode,
    cached_ac: &mut Option<Result<bool, String>>,
    power: &dyn Power,
) -> Result<bool, String> {
    match mode {
        Mode::Always => Ok(true),
        Mode::Off => Ok(false),
        Mode::Ac => cached_ac.get_or_insert_with(|| power.on_ac()).clone(),
        Mode::Battery => cached_ac
            .get_or_insert_with(|| power.on_ac())
            .clone()
            .map(|ac| !ac),
    }
}

impl Caffeine {
    pub fn status(&self) -> Value {
        json!({"mode":self.mode,"active":self.assertion.is_some(),"window":self.power.is_some(),"error":self.error})
    }
    pub fn set_display_policy(&mut self, requested: bool, mode: Mode) {
        self.display_requested = requested;
        self.display_mode = mode;
    }
    pub fn display_active(&self) -> bool {
        self.display_assertion.is_some()
    }
    pub fn display_error(&self) -> Option<&str> {
        self.display_error.as_deref()
    }
    pub fn has_window(&self) -> bool {
        self.power.is_some()
    }
    pub fn release_display_immediately(&mut self) {
        self.display_requested = false;
        let Some(power) = &self.power else { return };
        if let Some(id) = self.display_assertion {
            match power.release(id) {
                Ok(()) => {
                    self.display_assertion = None;
                    self.display_error = None;
                }
                Err(err) => {
                    self.display_error = Some(err);
                }
            }
        }
    }
    pub fn needs_poll(&self) -> bool {
        !self.initialized
            || matches!(self.mode, Mode::Ac | Mode::Battery)
            || self.error.is_some()
            || (self.display_requested && matches!(self.display_mode, Mode::Ac | Mode::Battery))
            || self.display_error.is_some()
    }
    pub fn refresh(&mut self) {
        let Some(power) = &self.power else { return };
        self.initialized = true;
        let mut cached_ac: Option<Result<bool, String>> = None;

        let desired = evaluate_mode(self.mode, &mut cached_ac, power.as_ref());
        let effect = match (desired.as_ref().copied().unwrap_or(false), self.assertion) {
            (true, None) => power.acquire().map(|id| self.assertion = Some(id)),
            (false, Some(id)) => power.release(id).map(|()| self.assertion = None),
            _ => Ok(()),
        };
        self.error = effect.err().or_else(|| desired.err());

        let desired_display = if self.display_requested {
            evaluate_mode(self.display_mode, &mut cached_ac, power.as_ref())
        } else {
            Ok(false)
        };
        let display_effect = match (
            desired_display.as_ref().copied().unwrap_or(false),
            self.display_assertion,
        ) {
            (true, None) => power
                .acquire_display()
                .map(|id| self.display_assertion = Some(id)),
            (false, Some(id)) => power.release(id).map(|()| self.display_assertion = None),
            _ => Ok(()),
        };
        self.display_error = display_effect.err().or_else(|| desired_display.err());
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
    pub fn display_description(&self) -> String {
        let state = if self.display_assertion.is_some() {
            "Keeping display awake"
        } else {
            "Display sleep allowed"
        };
        match &self.display_error {
            Some(err) => format!("{state}. {err}. Retrying."),
            None => format!("{state}. Releases on screen lock, lid close, or max-awake cap."),
        }
    }
}
impl Drop for Caffeine {
    fn drop(&mut self) {
        self.mode = Mode::Off;
        self.display_requested = false;
        self.refresh();
        if let Some(error) = &self.error {
            eprintln!("Caffeine release failed: {error}");
        }
        if let Some(error) = &self.display_error {
            eprintln!("Screensaver display assertion release failed: {error}");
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

    #[derive(Default)]
    struct DualFake {
        ac: AtomicBool,
        system_active: AtomicI32,
        display_active: AtomicI32,
    }
    impl Power for Arc<DualFake> {
        fn on_ac(&self) -> Result<bool, String> {
            Ok(self.ac.load(SeqCst))
        }
        fn acquire(&self) -> Result<u32, String> {
            assert_eq!(self.system_active.fetch_add(1, SeqCst), 0);
            Ok(101)
        }
        fn acquire_display(&self) -> Result<u32, String> {
            assert_eq!(self.display_active.fetch_add(1, SeqCst), 0);
            Ok(202)
        }
        fn release(&self, id: u32) -> Result<(), String> {
            match id {
                101 => assert_eq!(self.system_active.fetch_sub(1, SeqCst), 1),
                202 => assert_eq!(self.display_active.fetch_sub(1, SeqCst), 1),
                other => return Err(format!("unexpected assertion id {other}")),
            }
            Ok(())
        }
    }

    #[test]
    fn dual_system_and_display_assertions_are_independent_and_drop_fail_closed() {
        let power = Arc::new(DualFake::default());
        let mut c = Caffeine::default();
        c.power = Some(Box::new(power.clone()));
        c.mode = Mode::Always;
        // Default display_mode is AC only; on battery, system is held and display is not.
        power.ac.store(false, SeqCst);
        c.set_display_policy(true, Mode::Ac);
        c.refresh();
        assert_eq!(power.system_active.load(SeqCst), 1);
        assert_eq!(power.display_active.load(SeqCst), 0);
        assert!(!c.display_active());

        // Switching to AC acquires display assertion alongside system assertion.
        power.ac.store(true, SeqCst);
        c.refresh();
        assert_eq!(power.system_active.load(SeqCst), 1);
        assert_eq!(power.display_active.load(SeqCst), 1);
        assert!(c.display_active());

        // Immediate screen-lock release drops only display assertion, leaving system assertion intact.
        c.release_display_immediately();
        assert_eq!(power.system_active.load(SeqCst), 1);
        assert_eq!(power.display_active.load(SeqCst), 0);
        assert!(!c.display_active());

        // Battery-only mode holds display on battery and releases on AC.
        power.ac.store(false, SeqCst);
        c.set_display_policy(true, Mode::Battery);
        c.refresh();
        assert_eq!(power.display_active.load(SeqCst), 1);
        power.ac.store(true, SeqCst);
        c.refresh();
        assert_eq!(power.display_active.load(SeqCst), 0);

        // Always mode holds display on battery, and Drop releases BOTH fail-closed.
        power.ac.store(false, SeqCst);
        c.set_display_policy(true, Mode::Always);
        c.refresh();
        assert_eq!(power.system_active.load(SeqCst), 1);
        assert_eq!(power.display_active.load(SeqCst), 1);
        drop(c);
        assert_eq!(power.system_active.load(SeqCst), 0);
        assert_eq!(power.display_active.load(SeqCst), 0);
    }
}
