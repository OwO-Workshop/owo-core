use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Local,
    Ssh,
    Ssm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub service: String,
    pub link_state: LinkState,
    pub transport: TransportKind,
}

fn main() {
    let status = SessionStatus {
        service: "owo-ptyd".to_owned(),
        link_state: LinkState::Connected,
        transport: TransportKind::Local,
    };
    if let Ok(json) = serde_json::to_string(&status) {
        println!("{json}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_state_roundtrips_cleanly() -> Result<(), serde_json::Error> {
        let status = SessionStatus {
            service: "owo-ptyd".to_owned(),
            link_state: LinkState::Disconnected,
            transport: TransportKind::Ssh,
        };
        let encoded = serde_json::to_string(&status)?;
        let decoded: SessionStatus = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, status);
        Ok(())
    }
}
