//! Offline Zone B1 manual FX configuration seam (expanded in Wave 3 without editing `service.rs`).
//!
//! Strictly offline: zero automatic network refresh settings exist in Zone B1.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Static offline FX rate table (expanded in Wave 3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FxConfig {
    /// Base currency code (e.g., `"USD"`).
    pub base_currency: Option<String>,
    /// User-supplied static exchange rate literals (`currency_code -> exact decimal literal`).
    #[serde(default)]
    pub manual_rates: BTreeMap<String, String>,
}
