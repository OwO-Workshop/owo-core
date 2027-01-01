//! Offline Zone B1 manual FX configuration and `owod` `config_kv` (`calc.fx.*`) decoder
//! (`COMP-INV-03`, `CALC-INV-08`).
//!
//! Strictly offline: zero network fetches, zero HTTP dependencies, and fail-closed rejection of
//! any `auto_refresh_rates` or remote endpoint keys.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::core::compute::fx::{CurrencyCode, FxDirective, FxTable};
use crate::core::compute::ComputeError;
use crate::core::number::Dec128;

/// Typed errors raised when decoding `owod` `config_kv` `calc.fx.*` entries.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FxConfigError {
    /// Forbidden online/network FX key (such as `calc.fx.auto_refresh_rates`) in Zone B1.
    #[error("Zone B1 offline violation: forbidden FX config key '{0}'")]
    OfflineZoneViolation(String),

    /// Currency code was not a valid 3-letter ASCII ISO-4217 code.
    #[error("invalid currency code '{0}'")]
    InvalidCurrency(String),

    /// Exchange rate literal was missing, malformed, duplicated, or `<= 0`.
    #[error("invalid offline FX rate for '{currency}': {reason}")]
    InvalidRate {
        /// Canonical 3-letter currency code whose rate failed validation.
        currency: String,
        /// Human-readable validation failure detail.
        reason: String,
    },

    /// Snapshot timestamp `calc.fx.as_of_epoch_ms` was not a valid unsigned integer.
    #[error("invalid calc.fx.as_of_epoch_ms value: expected non-negative integer")]
    InvalidTimestamp,

    /// Unrecognized key under the `calc.fx.` namespace.
    #[error("unknown FX config key '{0}'")]
    UnknownConfigKey(String),
}

/// Static offline FX rate table decoded from `owod` `config_kv` `calc.fx.*` overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FxConfig {
    /// Base/pivot currency code (defaults to `"USD"` when omitted).
    pub base_currency: Option<String>,
    /// User-supplied static exchange rate literals (`currency_code -> exact decimal literal`).
    #[serde(default)]
    pub manual_rates: BTreeMap<String, String>,
    /// Optional pure-data timestamp (Unix ms) when manual rates were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_epoch_ms: Option<u64>,
}

impl FxConfig {
    /// Decodes `calc.fx.*` entries from an `owod` `config_kv` snapshot map.
    ///
    /// Non-`calc.fx.` keys are ignored. Recognizes:
    /// - `calc.fx.base_currency`: 3-letter currency code string
    /// - `calc.fx.rate.<CUR>` / `calc.fx.rates.<CUR>`: exact positive decimal string or JSON number
    /// - `calc.fx.as_of_epoch_ms`: non-negative integer Unix millisecond timestamp
    ///
    /// Rejects `calc.fx.auto_refresh_rates` and any network/refresh/URL key fail-closed with
    /// [`FxConfigError::OfflineZoneViolation`].
    pub fn from_config_kv(entries: &BTreeMap<String, Value>) -> Result<Self, FxConfigError> {
        let mut cfg = Self::default();
        for (key, value) in entries {
            let Some(rest) = key.strip_prefix("calc.fx.") else {
                continue;
            };
            let lower = rest.to_ascii_lowercase();
            if lower.contains("refresh")
                || lower.contains("url")
                || lower.contains("endpoint")
                || lower.contains("network")
                || lower.contains("http")
            {
                return Err(FxConfigError::OfflineZoneViolation(key.clone()));
            }
            if rest == "base_currency" {
                let raw = value
                    .as_str()
                    .ok_or_else(|| FxConfigError::InvalidCurrency(value.to_string()))?;
                let code = CurrencyCode::parse(raw)
                    .map_err(|_| FxConfigError::InvalidCurrency(raw.to_owned()))?;
                cfg.base_currency = Some(code.as_str().to_owned());
                continue;
            }
            if rest == "as_of_epoch_ms" {
                let ts = value.as_u64().ok_or(FxConfigError::InvalidTimestamp)?;
                cfg.as_of_epoch_ms = Some(ts);
                continue;
            }
            if let Some(raw_cur) = rest
                .strip_prefix("rate.")
                .or_else(|| rest.strip_prefix("rates."))
            {
                if raw_cur.trim() != raw_cur {
                    return Err(FxConfigError::InvalidCurrency(raw_cur.to_owned()));
                }
                let code = CurrencyCode::parse(raw_cur)
                    .map_err(|_| FxConfigError::InvalidCurrency(raw_cur.to_owned()))?;
                let literal = decode_rate_literal(code.as_str(), value)?;
                let parsed = Dec128::parse(&literal).map_err(|err| FxConfigError::InvalidRate {
                    currency: code.as_str().to_owned(),
                    reason: err.to_string(),
                })?;
                if parsed <= Dec128::zero() {
                    return Err(FxConfigError::InvalidRate {
                        currency: code.as_str().to_owned(),
                        reason: "rate must be strictly positive".to_owned(),
                    });
                }
                let canonical = code.as_str().to_owned();
                if cfg.manual_rates.contains_key(&canonical) {
                    return Err(FxConfigError::InvalidRate {
                        currency: canonical,
                        reason: "duplicate FX rate config key".to_owned(),
                    });
                }
                cfg.manual_rates.insert(canonical, parsed.to_string());
                continue;
            }
            return Err(FxConfigError::UnknownConfigKey(key.clone()));
        }
        let pivot = cfg.base_currency.as_deref().unwrap_or("USD");
        if let Some(raw_pivot_rate) = cfg.manual_rates.get(pivot) {
            let parsed = Dec128::parse(raw_pivot_rate).map_err(|err| {
                FxConfigError::InvalidRate {
                    currency: pivot.to_owned(),
                    reason: err.to_string(),
                }
            })?;
            if parsed != Dec128::one() {
                return Err(FxConfigError::InvalidRate {
                    currency: pivot.to_owned(),
                    reason: "pivot currency rate must equal 1".to_owned(),
                });
            }
        }
        Ok(cfg)
    }

    /// Builds a pure offline [`FxTable`] by loading configured `manual_rates` and overlaying `.mmd`
    /// `directives` (sheet directives override `config_kv` rates cleanly).
    pub fn to_fx_table(&self, directives: &[FxDirective]) -> Result<FxTable, ComputeError> {
        let pivot = match self.base_currency.as_deref() {
            Some(raw) => CurrencyCode::parse(raw)?,
            None => CurrencyCode::USD,
        };
        let mut table = FxTable::new(pivot).with_as_of_epoch_ms(self.as_of_epoch_ms);
        for (raw_code, raw_rate) in &self.manual_rates {
            let code = CurrencyCode::parse(raw_code)?;
            let rate = Dec128::parse(raw_rate)?;
            table.set_rate(code, rate)?;
        }
        table.apply_directives(directives)?;
        Ok(table)
    }
}

fn decode_rate_literal(currency: &str, value: &Value) -> Result<String, FxConfigError> {
    match value {
        Value::String(s) => Ok(s.trim().to_owned()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(FxConfigError::InvalidRate {
            currency: currency.to_owned(),
            reason: "expected decimal string or number".to_owned(),
        }),
    }
}
