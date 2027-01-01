//! Strictly offline exact-decimal FX rate table and USD/configurable pivot triangulation
//! (`COMP-INV-03`, `CALC-INV-08`).
//!
//! Pure std only: zero network fetches, zero clocks, and zero `auto_refresh_rates` behavior.
//! Staleness checks accept the caller's timestamp as pure data.

use std::fmt;

use crate::core::number::Dec128;

use super::{fast_dec_div, fast_dec_mul, ComputeError};

/// Validated 3-letter uppercase ASCII ISO-4217 currency code (`Copy`, stack-allocated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CurrencyCode([u8; 3]);

impl CurrencyCode {
    /// United States Dollar (`USD`).
    pub const USD: Self = Self(*b"USD");
    /// Euro (`EUR`).
    pub const EUR: Self = Self(*b"EUR");
    /// British Pound Sterling (`GBP`).
    pub const GBP: Self = Self(*b"GBP");
    /// Japanese Yen (`JPY`).
    pub const JPY: Self = Self(*b"JPY");

    /// Parses and uppercases a 3-letter ASCII alphabetic currency code.
    ///
    /// Returns [`ComputeError::UnknownUnit`] if `raw` is not exactly 3 ASCII letters.
    pub fn parse(raw: &str) -> Result<Self, ComputeError> {
        let trimmed = raw.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() != 3 || !bytes.iter().all(u8::is_ascii_alphabetic) {
            return Err(ComputeError::UnknownUnit {
                symbol: trimmed.to_owned(),
            });
        }
        Ok(Self([
            bytes[0].to_ascii_uppercase(),
            bytes[1].to_ascii_uppercase(),
            bytes[2].to_ascii_uppercase(),
        ]))
    }

    /// Parses a currency symbol (`$`, `€`, `£`, `¥`) or exact 3-letter uppercase ASCII code.
    #[must_use]
    pub fn from_unit_token(token: &str) -> Option<Self> {
        match token {
            "$" => return Some(Self::USD),
            "€" => return Some(Self::EUR),
            "£" => return Some(Self::GBP),
            "¥" => return Some(Self::JPY),
            _ => {}
        }
        let bytes = token.as_bytes();
        if bytes.len() == 3 && bytes.iter().all(u8::is_ascii_uppercase) {
            Some(Self([bytes[0], bytes[1], bytes[2]]))
        } else {
            None
        }
    }

    /// Returns the canonical 3-letter uppercase ASCII string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // INVARIANT: `CurrencyCode` only ever stores 3 ASCII uppercase bytes.
        std::str::from_utf8(&self.0).unwrap_or("USD")
    }
}

impl fmt::Display for CurrencyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single `.mmd` `rate <CUR> = <val>` directive specifying `1 <pivot> = <rate> <CUR>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FxDirective {
    /// Target currency code relative to the table pivot.
    pub currency: CurrencyCode,
    /// Strictly positive exact decimal units of `currency` per `1` pivot unit.
    pub rate: Dec128,
}

/// Offline exact-decimal currency conversion table triangulating through a pivot currency.
///
/// Rates are stored as `1 <pivot> = rates[CUR] <CUR>`. Converting `amount` from `from` to `to`
/// computes `(amount * rates[to]) / rates[from]` in exact [`Dec128`] with a single division.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxTable {
    pivot: CurrencyCode,
    rates: Vec<(CurrencyCode, Dec128)>,
    as_of_epoch_ms: Option<u64>,
}

impl Default for FxTable {
    fn default() -> Self {
        Self::new(CurrencyCode::USD)
    }
}

impl FxTable {
    /// Creates an empty offline FX table pivoted on `pivot` (`rates[pivot] == 1`).
    #[must_use]
    pub fn new(pivot: CurrencyCode) -> Self {
        Self {
            pivot,
            rates: vec![(pivot, Dec128::one())],
            as_of_epoch_ms: None,
        }
    }

    /// Overwrites this table from `other`, reusing existing `rates` heap capacity (zero alloc).
    pub(crate) fn copy_from(&mut self, other: &Self) {
        self.pivot = other.pivot;
        self.as_of_epoch_ms = other.as_of_epoch_ms;
        self.rates.clear();
        self.rates.extend_from_slice(&other.rates);
    }

    /// Returns the pivot currency code (defaults to `USD`).
    #[must_use]
    pub const fn pivot(&self) -> CurrencyCode {
        self.pivot
    }

    /// Optional pure-data timestamp (Unix ms) recording when manual rates were last edited.
    #[must_use]
    pub const fn as_of_epoch_ms(&self) -> Option<u64> {
        self.as_of_epoch_ms
    }

    /// Attaches an optional pure-data snapshot timestamp (Unix ms).
    #[must_use]
    pub const fn with_as_of_epoch_ms(mut self, ts: Option<u64>) -> Self {
        self.as_of_epoch_ms = ts;
        self
    }

    /// Returns `true` when `as_of_epoch_ms` is present and older than `max_age_ms` at `now_epoch_ms`.
    #[must_use]
    pub const fn is_stale_at(&self, now_epoch_ms: u64, max_age_ms: u64) -> bool {
        match self.as_of_epoch_ms {
            Some(ts) => now_epoch_ms.saturating_sub(ts) > max_age_ms,
            None => false,
        }
    }

    /// Sets `1 <pivot> = rate_per_pivot <currency>`.
    ///
    /// Rejects non-positive rates with [`ComputeError::InvalidFxRate`]. Setting the pivot currency
    /// to anything other than `1` also fails closed with [`ComputeError::InvalidFxRate`].
    pub fn set_rate(
        &mut self,
        currency: CurrencyCode,
        rate_per_pivot: Dec128,
    ) -> Result<(), ComputeError> {
        if rate_per_pivot <= Dec128::zero() {
            return Err(ComputeError::InvalidFxRate { currency });
        }
        if currency == self.pivot && rate_per_pivot != Dec128::one() {
            return Err(ComputeError::InvalidFxRate { currency });
        }
        if let Some((_, slot)) = self.rates.iter_mut().find(|(c, _)| *c == currency) {
            *slot = rate_per_pivot;
        } else {
            self.rates.push((currency, rate_per_pivot));
        }
        Ok(())
    }

    /// Overlays `.mmd` `rate` directives onto this table in order (last directive wins).
    pub fn apply_directives(&mut self, directives: &[FxDirective]) -> Result<(), ComputeError> {
        for directive in directives {
            self.set_rate(directive.currency, directive.rate)?;
        }
        Ok(())
    }

    /// Returns the exact raw stored rate `1 <pivot> = rate <currency>`, if configured.
    #[inline]
    #[must_use]
    pub fn pivot_rate(&self, currency: CurrencyCode) -> Option<Dec128> {
        if currency == self.pivot {
            return Some(Dec128::one());
        }
        self.rates
            .iter()
            .find(|(c, _)| *c == currency)
            .map(|&(_, r)| r)
    }

    /// Returns the exact `(to_rate, from_rate)` pair for single-division conversion, or
    /// [`ComputeError::MissingFxRate`] when either currency is absent.
    #[inline]
    pub fn conversion_ratio(
        &self,
        from: CurrencyCode,
        to: CurrencyCode,
    ) -> Result<(Dec128, Dec128), ComputeError> {
        if from == to {
            return Ok((Dec128::one(), Dec128::one()));
        }
        let from_rate = self
            .pivot_rate(from)
            .ok_or(ComputeError::MissingFxRate { from, to })?;
        let to_rate = self
            .pivot_rate(to)
            .ok_or(ComputeError::MissingFxRate { from, to })?;
        Ok((to_rate, from_rate))
    }

    /// Returns the triangulated exchange rate `1 <from> = rate <to>` in exact [`Dec128`].
    pub fn rate(&self, from: CurrencyCode, to: CurrencyCode) -> Result<Dec128, ComputeError> {
        let (to_rate, from_rate) = self.conversion_ratio(from, to)?;
        Ok(to_rate.checked_div(from_rate)?)
    }

    /// Converts `amount` from `from` to `to` via single-division exact [`Dec128`] triangulation:
    /// `(amount * rates[to]) / rates[from]`.
    pub fn convert(
        &self,
        amount: Dec128,
        from: CurrencyCode,
        to: CurrencyCode,
    ) -> Result<Dec128, ComputeError> {
        if from == to {
            return Ok(amount);
        }
        let (to_rate, from_rate) = self.conversion_ratio(from, to)?;
        let num = if to_rate == Dec128::one() {
            Ok(amount)
        } else {
            fast_dec_mul(amount, to_rate)
        };
        match num {
            Ok(prod) => {
                if from_rate == Dec128::one() {
                    Ok(prod)
                } else {
                    Ok(fast_dec_div(prod, from_rate)?)
                }
            }
            Err(_) => {
                // Fallback when `amount * to_rate` approaches `i128::MAX` before dividing.
                let ratio = fast_dec_div(to_rate, from_rate)?;
                Ok(fast_dec_mul(amount, ratio)?)
            }
        }
    }
}
