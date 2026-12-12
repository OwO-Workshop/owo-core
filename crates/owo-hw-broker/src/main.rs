use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Espressif ESP32-S3 USB Vendor ID for OwO Terminal hardware.
pub const USB_VID_ESP32_S3: u16 = 0x303A;

/// Mandatory USB CDC settle delay after port open before sending frames.
pub const USB_SETTLE_DELAY: Duration = Duration::from_millis(250);

/// Boring-mode OLED `stats.card` payload (zero Buddy sprite leakage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsCard {
    pub kind: String,
    pub active_sessions: u32,
    pub alert_count: u32,
    pub label: String,
}

impl StatsCard {
    pub fn new(active_sessions: u32, alert_count: u32, label: impl Into<String>) -> Self {
        Self {
            kind: "stats.card".to_owned(),
            active_sessions,
            alert_count,
            label: label.into(),
        }
    }
}

fn main() {
    let card = StatsCard::new(0, 0, "idle");
    if let Ok(json) = serde_json::to_string(&card) {
        println!(
            "owo-hw-broker {} (vid=0x{USB_VID_ESP32_S3:04X}, settle={}ms) {json}",
            env!("CARGO_PKG_VERSION"),
            USB_SETTLE_DELAY.as_millis()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_vid_and_settle_delay_match_hardware_contract() {
        assert_eq!(USB_VID_ESP32_S3, 0x303A);
        assert_eq!(USB_SETTLE_DELAY, Duration::from_millis(250));
    }

    #[test]
    fn stats_card_serializes_with_canonical_kind() -> Result<(), serde_json::Error> {
        let card = StatsCard::new(3, 1, "working");
        let encoded = serde_json::to_string(&card)?;
        let decoded: StatsCard = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.kind, "stats.card");
        assert_eq!(decoded, card);
        Ok(())
    }
}
