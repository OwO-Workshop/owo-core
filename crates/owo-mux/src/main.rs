use serde::{Deserialize, Serialize};

pub const TARGET_REFRESH_HZ: u32 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Boring,
    Fun,
}

/// `⌘M` opens Monitor; `⌘M ×2` promotes to the live Wire Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorOverlay {
    Closed,
    Monitor,
    WireInspector,
}

impl MonitorOverlay {
    pub fn on_cmd_m(self) -> Self {
        match self {
            Self::Closed => Self::Monitor,
            Self::Monitor => Self::WireInspector,
            Self::WireInspector => Self::Closed,
        }
    }
}

/// Pure display-only Fun gate: `Fun` is available only when `owo-buddy` is installed.
pub fn resolve_display_mode(requested: DisplayMode, buddy_installed: bool) -> DisplayMode {
    match (requested, buddy_installed) {
        (DisplayMode::Fun, true) => DisplayMode::Fun,
        _ => DisplayMode::Boring,
    }
}

fn main() {
    println!(
        "owo-mux {} ({TARGET_REFRESH_HZ}Hz GPUI stub, protocol {})",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_m_cycles_monitor_and_wire_inspector() {
        let s = MonitorOverlay::Closed.on_cmd_m();
        assert_eq!(s, MonitorOverlay::Monitor);
        let s = s.on_cmd_m();
        assert_eq!(s, MonitorOverlay::WireInspector);
        let s = s.on_cmd_m();
        assert_eq!(s, MonitorOverlay::Closed);
    }

    #[test]
    fn fun_mode_requires_owo_buddy_component() {
        assert_eq!(resolve_display_mode(DisplayMode::Fun, false), DisplayMode::Boring);
        assert_eq!(resolve_display_mode(DisplayMode::Fun, true), DisplayMode::Fun);
        assert_eq!(resolve_display_mode(DisplayMode::Boring, true), DisplayMode::Boring);
    }
}
