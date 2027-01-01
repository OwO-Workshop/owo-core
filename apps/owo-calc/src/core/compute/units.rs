//! `DimVec` dimensional analysis, rational exact unit scaling, CSS units, offline FX unit
//! conversion, and affine temperature rules (`COMP-INV-01`, `COMP-INV-02`).
//!
//! `DimVec`, `UnitSymbol`, `Unit`, and `Quantity` are all `Copy` with zero heap allocations so
//! inner evaluation loops stay well within the `< 150 µs` 512-line tab latency budget.

use std::fmt;

use crate::core::number::{Dec128, FiniteF64, NumberError, Scalar, MAX_SCALE};

use super::fx::{CurrencyCode, FxTable};
use super::{
    fast_dec_div, fast_dec_from_parts, fast_dec_mul, fast_scalar_add, fast_scalar_div,
    fast_scalar_mul, fast_scalar_pow, fast_scalar_sub, ComputeError,
};

/// Stack-allocated UTF-8 unit symbol buffer (`Copy`, max 15 bytes, 16-byte aligned footprint).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct UnitSymbol {
    buf: [u8; 15],
    len: u8,
}

impl Default for UnitSymbol {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl UnitSymbol {
    const EMPTY: Self = Self {
        buf: [0u8; 15],
        len: 0,
    };

    fn push_str(&mut self, s: &str) {
        let mut len = usize::from(self.len);
        for ch in s.chars() {
            let n = ch.len_utf8();
            if len + n > 15 {
                break;
            }
            ch.encode_utf8(&mut self.buf[len..len + n]);
            len += n;
        }
        self.len = len as u8;
    }

    #[must_use]
    fn concat3(a: &str, b: &str, c: &str) -> Self {
        let mut sym = Self::EMPTY;
        sym.push_str(a);
        sym.push_str(b);
        sym.push_str(c);
        sym
    }

    #[must_use]
    fn from_str_trunc(s: &str) -> Self {
        let mut buf = [0u8; 15];
        let mut end = s.len().min(15);
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        buf[..end].copy_from_slice(&s.as_bytes()[..end]);
        Self {
            buf,
            len: end as u8,
        }
    }

    #[must_use]
    const fn from_static(s: &str) -> Self {
        let bytes = s.as_bytes();
        assert!(bytes.len() <= 15);
        let mut buf = [0u8; 15];
        let mut i = 0usize;
        while i < bytes.len() {
            buf[i] = bytes[i];
            i += 1;
        }
        Self {
            buf,
            len: bytes.len() as u8,
        }
    }

    #[must_use]
    fn as_str(&self) -> &str {
        // INVARIANT: `buf[..len]` is always populated from valid UTF-8 on a char boundary.
        std::str::from_utf8(&self.buf[..usize::from(self.len)]).unwrap_or("")
    }

    #[must_use]
    const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl fmt::Debug for UnitSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl fmt::Display for UnitSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Seven-component dimensional exponent vector (`Copy`, 7 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DimVec {
    /// Information / bytes exponent (`B`).
    pub data: i8,
    /// Time exponent (`s`; frequency `Hz` is `time = -1`).
    pub time: i8,
    /// Physical length exponent (`m`).
    pub length: i8,
    /// Mass exponent (`kg`).
    pub mass: i8,
    /// Thermodynamic temperature exponent (`K` / `ΔK`).
    pub temp: i8,
    /// CSS pixel exponent (`px` / `rem` / `em` / `pt`), deliberately disjoint from physical length.
    pub css_px: i8,
    /// Currency exponent (`USD`, `EUR`, ...).
    pub currency: i8,
}

impl DimVec {
    /// Zero exponents (bare scalar, `%`, `bps`).
    pub const DIMENSIONLESS: Self = Self {
        data: 0,
        time: 0,
        length: 0,
        mass: 0,
        temp: 0,
        css_px: 0,
        currency: 0,
    };

    /// Pure information/byte dimension (`data = 1`).
    pub const DATA: Self = Self {
        data: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure time dimension (`time = 1`).
    pub const TIME: Self = Self {
        time: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure frequency dimension (`time = -1`).
    pub const FREQ: Self = Self {
        time: -1,
        ..Self::DIMENSIONLESS
    };

    /// Pure physical length dimension (`length = 1`).
    pub const LENGTH: Self = Self {
        length: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure mass dimension (`mass = 1`).
    pub const MASS: Self = Self {
        mass: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure temperature dimension (`temp = 1`).
    pub const TEMP: Self = Self {
        temp: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure CSS pixel dimension (`css_px = 1`).
    pub const CSS_PX: Self = Self {
        css_px: 1,
        ..Self::DIMENSIONLESS
    };

    /// Pure currency dimension (`currency = 1`).
    pub const CURRENCY: Self = Self {
        currency: 1,
        ..Self::DIMENSIONLESS
    };

    /// Returns `true` when all seven exponents are zero.
    #[must_use]
    pub const fn is_dimensionless(self) -> bool {
        self.data == 0
            && self.time == 0
            && self.length == 0
            && self.mass == 0
            && self.temp == 0
            && self.css_px == 0
            && self.currency == 0
    }

    /// Component-wise exponent addition (used for unit multiplication).
    pub const fn checked_add(self, rhs: Self) -> Result<Self, ComputeError> {
        let (
            Some(data),
            Some(time),
            Some(length),
            Some(mass),
            Some(temp),
            Some(css_px),
            Some(currency),
        ) = (
            self.data.checked_add(rhs.data),
            self.time.checked_add(rhs.time),
            self.length.checked_add(rhs.length),
            self.mass.checked_add(rhs.mass),
            self.temp.checked_add(rhs.temp),
            self.css_px.checked_add(rhs.css_px),
            self.currency.checked_add(rhs.currency),
        )
        else {
            return Err(ComputeError::DimensionOverflow);
        };
        Ok(Self {
            data,
            time,
            length,
            mass,
            temp,
            css_px,
            currency,
        })
    }

    /// Component-wise exponent subtraction (used for unit division).
    pub const fn checked_sub(self, rhs: Self) -> Result<Self, ComputeError> {
        let (
            Some(data),
            Some(time),
            Some(length),
            Some(mass),
            Some(temp),
            Some(css_px),
            Some(currency),
        ) = (
            self.data.checked_sub(rhs.data),
            self.time.checked_sub(rhs.time),
            self.length.checked_sub(rhs.length),
            self.mass.checked_sub(rhs.mass),
            self.temp.checked_sub(rhs.temp),
            self.css_px.checked_sub(rhs.css_px),
            self.currency.checked_sub(rhs.currency),
        )
        else {
            return Err(ComputeError::DimensionOverflow);
        };
        Ok(Self {
            data,
            time,
            length,
            mass,
            temp,
            css_px,
            currency,
        })
    }

    /// Component-wise exponent scaling (used for integer powers of units).
    pub const fn checked_mul(self, exp: i8) -> Result<Self, ComputeError> {
        let (
            Some(data),
            Some(time),
            Some(length),
            Some(mass),
            Some(temp),
            Some(css_px),
            Some(currency),
        ) = (
            self.data.checked_mul(exp),
            self.time.checked_mul(exp),
            self.length.checked_mul(exp),
            self.mass.checked_mul(exp),
            self.temp.checked_mul(exp),
            self.css_px.checked_mul(exp),
            self.currency.checked_mul(exp),
        )
        else {
            return Err(ComputeError::DimensionOverflow);
        };
        Ok(Self {
            data,
            time,
            length,
            mass,
            temp,
            css_px,
            currency,
        })
    }

    /// Exact component-wise division by `divisor` (used for `sqrt`, where `divisor = 2`).
    pub const fn checked_div_exact(self, divisor: i8) -> Option<Self> {
        if divisor == 0 {
            return None;
        }
        if self.data % divisor != 0
            || self.time % divisor != 0
            || self.length % divisor != 0
            || self.mass % divisor != 0
            || self.temp % divisor != 0
            || self.css_px % divisor != 0
            || self.currency % divisor != 0
        {
            return None;
        }
        Some(Self {
            data: self.data / divisor,
            time: self.time / divisor,
            length: self.length / divisor,
            mass: self.mass / divisor,
            temp: self.temp / divisor,
            css_px: self.css_px / divisor,
            currency: self.currency / divisor,
        })
    }

    /// Returns `true` if any component is non-zero in both `self` and `other`.
    const fn shares_any_axis(self, other: Self) -> bool {
        (self.data != 0 && other.data != 0)
            || (self.time != 0 && other.time != 0)
            || (self.length != 0 && other.length != 0)
            || (self.mass != 0 && other.mass != 0)
            || (self.temp != 0 && other.temp != 0)
            || (self.css_px != 0 && other.css_px != 0)
            || (self.currency != 0 && other.currency != 0)
    }
}

/// Affine vs delta temperature classification (`COMP-INV-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TempKind {
    /// Non-affine linear unit (all non-temperature units plus absolute Kelvin `K`).
    #[default]
    None,
    /// Absolute offset Celsius point (`T_K = T_C + 273.15`).
    Celsius,
    /// Absolute offset Fahrenheit point (`T_K = (T_F + 459.67) * 5/9`).
    Fahrenheit,
    /// Linear temperature difference (`Δ°C`, `Δ°F`, `ΔK`), composable with offset temperatures.
    Delta,
}

impl TempKind {
    /// Returns `true` for offset affine temperature points (`°C`, `°F`).
    #[must_use]
    pub const fn is_offset_point(self) -> bool {
        matches!(self, Self::Celsius | Self::Fahrenheit)
    }
}

/// Configurable CSS typography unit context (defaults to standard `16px` root and em).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitContext {
    /// Pixel size of `1 rem` (default `16`).
    pub css_root_px: Dec128,
    /// Pixel size of `1 em` (default `16`).
    pub css_em_px: Dec128,
}

impl Default for UnitContext {
    fn default() -> Self {
        Self {
            css_root_px: Dec128::from_i128(16),
            css_em_px: Dec128::from_i128(16),
        }
    }
}

/// Exact rational decimal scale `(num / den) * 10^exp10` (`Copy`, 24 bytes, align 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RationalScale {
    num: u64,
    den: u64,
    exp10: i8,
}

impl RationalScale {
    const ONE: Self = Self {
        num: 1,
        den: 1,
        exp10: 0,
    };

    const fn new_raw(num: u64, den: u64, exp10: i8) -> Self {
        Self { num, den, exp10 }
    }

    fn normalized(num: u128, den: u128, mut exp10: i32) -> Result<Self, ComputeError> {
        if num == 0 || den == 0 {
            return Err(ComputeError::Number(NumberError::DivisionByZero));
        }
        // Hardware 64-bit fast path avoids software `__umodti3`/`__udivti3` on ARM64.
        if let (Ok(mut n64), Ok(mut d64)) = (u64::try_from(num), u64::try_from(den)) {
            while n64.is_multiple_of(10) {
                n64 /= 10;
                exp10 += 1;
            }
            while d64.is_multiple_of(10) {
                d64 /= 10;
                exp10 -= 1;
            }
            if n64 != 1 && d64 != 1 {
                let g = gcd_u64(n64, d64);
                n64 /= g;
                d64 /= g;
            }
            let exp_i8 = i8::try_from(exp10).map_err(|_| ComputeError::DimensionOverflow)?;
            return Ok(Self {
                num: n64,
                den: d64,
                exp10: exp_i8,
            });
        }
        let mut n = num;
        let mut d = den;
        while n.is_multiple_of(10) {
            n /= 10;
            exp10 += 1;
        }
        while d.is_multiple_of(10) {
            d /= 10;
            exp10 -= 1;
        }
        let g = gcd_u128(n, d);
        n /= g;
        d /= g;
        let num_u64 = u64::try_from(n).map_err(|_| ComputeError::Number(NumberError::Overflow))?;
        let den_u64 = u64::try_from(d).map_err(|_| ComputeError::Number(NumberError::Overflow))?;
        let exp_i8 = i8::try_from(exp10).map_err(|_| ComputeError::DimensionOverflow)?;
        Ok(Self {
            num: num_u64,
            den: den_u64,
            exp10: exp_i8,
        })
    }

    fn from_positive_dec(dec: Dec128) -> Result<Self, ComputeError> {
        if dec <= Dec128::zero() {
            return Err(ComputeError::DomainError {
                message: "unit scale factor must be strictly positive".to_owned(),
            });
        }
        Self::normalized(dec.mantissa() as u128, 1, -i32::from(dec.scale()))
    }

    fn checked_mul(self, rhs: Self) -> Result<Self, ComputeError> {
        let num = u128::from(self.num) * u128::from(rhs.num);
        let den = u128::from(self.den) * u128::from(rhs.den);
        let exp10 = i32::from(self.exp10) + i32::from(rhs.exp10);
        Self::normalized(num, den, exp10)
    }

    fn checked_div(self, rhs: Self) -> Result<Self, ComputeError> {
        let num = u128::from(self.num) * u128::from(rhs.den);
        let den = u128::from(self.den) * u128::from(rhs.num);
        let exp10 = i32::from(self.exp10) - i32::from(rhs.exp10);
        Self::normalized(num, den, exp10)
    }

    fn checked_pow(self, exp: i8) -> Result<Self, ComputeError> {
        if exp == 0 {
            return Ok(Self::ONE);
        }
        let abs_e = u32::from(exp.unsigned_abs());
        let (base_n, base_d) = if exp > 0 {
            (u128::from(self.num), u128::from(self.den))
        } else {
            (u128::from(self.den), u128::from(self.num))
        };
        let num = base_n
            .checked_pow(abs_e)
            .ok_or(ComputeError::Number(NumberError::Overflow))?;
        let den = base_d
            .checked_pow(abs_e)
            .ok_or(ComputeError::Number(NumberError::Overflow))?;
        let exp10 = i32::from(self.exp10)
            .checked_mul(i32::from(exp))
            .ok_or(ComputeError::DimensionOverflow)?;
        Self::normalized(num, den, exp10)
    }
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Dimensional unit carrying a compact exact rational scale `(num / den) * 10^exp10`, affine
/// temperature classification, optional currency code, and inline display symbol (`Copy`, 48 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Unit {
    scale_num: u64,
    scale_den: u64,
    symbol: UnitSymbol,
    dim: DimVec,
    currency: Option<CurrencyCode>,
    scale_exp10: i8,
    temp_kind: TempKind,
}

impl Default for Unit {
    fn default() -> Self {
        Self::NONE
    }
}

impl Unit {
    /// Bare dimensionless unit (`scale = 1/1`, empty symbol).
    pub const NONE: Self = Self {
        scale_num: 1,
        scale_den: 1,
        symbol: UnitSymbol::EMPTY,
        dim: DimVec::DIMENSIONLESS,
        currency: None,
        scale_exp10: 0,
        temp_kind: TempKind::None,
    };

    #[inline]
    const fn scale(self) -> RationalScale {
        RationalScale {
            num: self.scale_num,
            den: self.scale_den,
            exp10: self.scale_exp10,
        }
    }

    #[inline]
    const fn from_parts(
        scale: RationalScale,
        symbol: UnitSymbol,
        dim: DimVec,
        currency: Option<CurrencyCode>,
        temp_kind: TempKind,
    ) -> Self {
        Self {
            scale_num: scale.num,
            scale_den: scale.den,
            symbol,
            dim,
            currency,
            scale_exp10: scale.exp10,
            temp_kind,
        }
    }

    /// Constructs a linear unit for `currency`.
    #[must_use]
    pub fn from_currency(code: CurrencyCode) -> Self {
        Self::from_parts(
            RationalScale::ONE,
            UnitSymbol::from_str_trunc(code.as_str()),
            DimVec::CURRENCY,
            Some(code),
            TempKind::None,
        )
    }

    /// Dimensional exponent vector of this unit.
    #[must_use]
    pub const fn dim(self) -> DimVec {
        self.dim
    }

    /// Display symbol (`""` for bare dimensionless numbers).
    #[must_use]
    pub fn symbol(&self) -> &str {
        self.symbol.as_str()
    }

    /// Associated currency code when `dim.currency != 0`.
    #[must_use]
    pub const fn currency(self) -> Option<CurrencyCode> {
        self.currency
    }

    /// Affine/delta temperature classification.
    #[must_use]
    pub const fn temp_kind(self) -> TempKind {
        self.temp_kind
    }

    /// Returns `true` when this is the bare unitless `Unit::NONE` (not `%` or `bps`).
    #[must_use]
    pub const fn is_bare_dimensionless(self) -> bool {
        self.dim.is_dimensionless()
            && self.scale_num == 1
            && self.scale_den == 1
            && self.scale_exp10 == 0
            && self.symbol.is_empty()
    }

    /// Returns the delta temperature unit corresponding to an absolute temperature unit.
    #[must_use]
    pub const fn to_delta_temp(self) -> Self {
        match self.temp_kind {
            TempKind::Celsius => Self::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::Delta, "Δ°C"),
            TempKind::Fahrenheit => {
                Self::atom_const(DimVec::TEMP, 5, 9, 0, TempKind::Delta, "Δ°F")
            }
            TempKind::Delta => self,
            TempKind::None => {
                if self.dim.temp == 1
                    && self.dim.data == 0
                    && self.dim.time == 0
                    && self.dim.length == 0
                    && self.dim.mass == 0
                    && self.dim.css_px == 0
                    && self.dim.currency == 0
                {
                    Self::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::Delta, "ΔK")
                } else {
                    self
                }
            }
        }
    }

    /// Parses a simple or compound unit string (`GiB`, `km/hr`, `m/s^2`, `°C`, `Δ°C`, `USD/hr`,
    /// `px`, `rem`, `%`, `bps`).
    #[inline]
    pub fn parse(raw: &str, ctx: &UnitContext) -> Result<Self, ComputeError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::NONE);
        }
        // Single O(1) match for all atomic units and frequent compounds (zero pre-scan).
        match parse_unit_atom(trimmed, ctx) {
            Ok(u) => return Ok(u),
            Err(ComputeError::UnknownUnit { .. }) => {}
            Err(err) => return Err(err),
        }
        if !trimmed.contains(['/', '*', '·', '^']) {
            return Err(ComputeError::UnknownUnit {
                symbol: trimmed.to_owned(),
            });
        }

        let mut parts = trimmed.split('/');
        let first = parts.next().unwrap_or("").trim();
        if first.is_empty() {
            return Err(ComputeError::UnknownUnit {
                symbol: trimmed.to_owned(),
            });
        }
        let second = parts.next();
        let mut acc = if first == "1" && second.is_some() {
            Unit::NONE
        } else {
            parse_product_segment(first, ctx)?
        };
        let mut has_compound = first.contains(['*', '·', '^']);
        for denom_seg in second.into_iter().chain(parts) {
            has_compound = true;
            if denom_seg.trim().is_empty() {
                return Err(ComputeError::UnknownUnit {
                    symbol: trimmed.to_owned(),
                });
            }
            let rhs = parse_product_segment(denom_seg, ctx)?;
            acc = combine_units_div(acc, rhs)?;
        }
        if has_compound && acc.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "offset temperature (°C/°F) cannot appear in compound units; use Δ°C/Δ°F/K"
                    .to_owned(),
            });
        }
        acc.symbol = UnitSymbol::from_str_trunc(trimmed);
        Ok(acc)
    }

    const fn atom_const(
        dim: DimVec,
        num: u64,
        den: u64,
        exp10: i8,
        temp_kind: TempKind,
        sym: &str,
    ) -> Self {
        Self::from_parts(
            RationalScale::new_raw(num, den, exp10),
            UnitSymbol::from_static(sym),
            dim,
            None,
            temp_kind,
        )
    }

    const fn currency_const(code: CurrencyCode, sym: &str) -> Self {
        Self::from_parts(
            RationalScale::ONE,
            UnitSymbol::from_static(sym),
            DimVec::CURRENCY,
            Some(code),
            TempKind::None,
        )
    }

    fn canonical_for(dim: DimVec, currency: Option<CurrencyCode>, temp_kind: TempKind) -> Self {
        if dim.is_dimensionless() {
            return Self::NONE;
        }
        let symbol = format_canonical_dim_symbol(dim, currency, temp_kind);
        Self::from_parts(
            RationalScale::ONE,
            symbol,
            dim,
            if dim.currency != 0 { currency } else { None },
            if dim == DimVec::TEMP && temp_kind == TempKind::Delta {
                TempKind::Delta
            } else {
                TempKind::None
            },
        )
    }
}

fn parse_product_segment(seg: &str, ctx: &UnitContext) -> Result<Unit, ComputeError> {
    let mut iter = seg.split(['*', '·']);
    let first = iter.next().unwrap_or("").trim();
    if first.is_empty() {
        return Err(ComputeError::UnknownUnit {
            symbol: seg.trim().to_owned(),
        });
    }
    let mut acc = parse_power_atom(first, ctx)?;
    for next in iter {
        let factor_str = next.trim();
        if factor_str.is_empty() {
            return Err(ComputeError::UnknownUnit {
                symbol: seg.trim().to_owned(),
            });
        }
        let rhs = parse_power_atom(factor_str, ctx)?;
        acc = combine_units_mul(acc, rhs)?;
    }
    Ok(acc)
}

fn parse_power_atom(raw: &str, ctx: &UnitContext) -> Result<Unit, ComputeError> {
    let trimmed = raw.trim();
    let Some((base_s, exp_s)) = trimmed.split_once('^') else {
        return parse_unit_atom(trimmed, ctx);
    };
    let base = parse_unit_atom(base_s.trim(), ctx)?;
    let exp: i8 = exp_s
        .trim()
        .parse()
        .map_err(|_| ComputeError::UnknownUnit {
            symbol: trimmed.to_owned(),
        })?;
    if base.temp_kind.is_offset_point() && exp != 1 {
        return Err(ComputeError::UnitMismatch {
            reason: "offset temperature (°C/°F) cannot be raised to a power; use Δ°C/Δ°F/K"
                .to_owned(),
        });
    }
    pow_unit(base, exp)
}

fn pow_unit(unit: Unit, exp: i8) -> Result<Unit, ComputeError> {
    if exp == 0 {
        return Ok(Unit::NONE);
    }
    if exp == 1 {
        return Ok(unit);
    }
    let dim = unit.dim.checked_mul(exp)?;
    let scale = unit.scale().checked_pow(exp)?;
    let mut exp_buf = [0u8; 4];
    let exp_str = format_i8_inline(exp, &mut exp_buf);
    let symbol = UnitSymbol::concat3(unit.symbol(), "^", exp_str);
    Ok(Unit::from_parts(
        scale,
        symbol,
        dim,
        if dim.currency != 0 {
            unit.currency
        } else {
            None
        },
        TempKind::None,
    ))
}

fn combine_units_mul(lhs: Unit, rhs: Unit) -> Result<Unit, ComputeError> {
    if lhs.temp_kind.is_offset_point() || rhs.temp_kind.is_offset_point() {
        return Err(ComputeError::UnitMismatch {
            reason: "offset temperature (°C/°F) cannot participate in multiplication".to_owned(),
        });
    }
    let currency = merge_currency(lhs.currency, rhs.currency)?;
    let dim = lhs.dim.checked_add(rhs.dim)?;
    let scale = lhs.scale().checked_mul(rhs.scale())?;
    let symbol = if lhs.symbol().is_empty() {
        rhs.symbol
    } else if rhs.symbol().is_empty() {
        lhs.symbol
    } else {
        UnitSymbol::concat3(lhs.symbol(), "*", rhs.symbol())
    };
    Ok(Unit::from_parts(
        scale,
        symbol,
        dim,
        if dim.currency != 0 { currency } else { None },
        TempKind::None,
    ))
}

fn combine_units_div(lhs: Unit, rhs: Unit) -> Result<Unit, ComputeError> {
    if lhs.temp_kind.is_offset_point() || rhs.temp_kind.is_offset_point() {
        return Err(ComputeError::UnitMismatch {
            reason: "offset temperature (°C/°F) cannot participate in division".to_owned(),
        });
    }
    let currency = merge_currency(lhs.currency, rhs.currency)?;
    let dim = lhs.dim.checked_sub(rhs.dim)?;
    let scale = lhs.scale().checked_div(rhs.scale())?;
    let symbol = if rhs.symbol().is_empty() {
        lhs.symbol
    } else if lhs.symbol().is_empty() {
        UnitSymbol::concat3("1/", rhs.symbol(), "")
    } else {
        UnitSymbol::concat3(lhs.symbol(), "/", rhs.symbol())
    };
    Ok(Unit::from_parts(
        scale,
        symbol,
        dim,
        if dim.currency != 0 { currency } else { None },
        TempKind::None,
    ))
}

fn merge_currency(
    a: Option<CurrencyCode>,
    b: Option<CurrencyCode>,
) -> Result<Option<CurrencyCode>, ComputeError> {
    match (a, b) {
        (None, other) | (other, None) => Ok(other),
        (Some(x), Some(y)) if x == y => Ok(Some(x)),
        (Some(x), Some(y)) => Err(ComputeError::UnitMismatch {
            reason: format!("cannot multiply/divide distinct currencies {x} and {y} directly"),
        }),
    }
}

fn parse_unit_atom(token: &str, ctx: &UnitContext) -> Result<Unit, ComputeError> {
    const VELOCITY: DimVec = DimVec {
        length: 1,
        time: -1,
        ..DimVec::DIMENSIONLESS
    };
    const ACCEL: DimVec = DimVec {
        length: 1,
        time: -2,
        ..DimVec::DIMENSIONLESS
    };
    const BANDWIDTH: DimVec = DimVec {
        data: 1,
        time: -1,
        ..DimVec::DIMENSIONLESS
    };

    let unit = match token {
        "m/s" => Unit::atom_const(VELOCITY, 1, 1, 0, TempKind::None, "m/s"),
        "km/hr" | "km/h" => Unit::atom_const(VELOCITY, 5, 18, 0, TempKind::None, "km/hr"),
        "m/s^2" => Unit::atom_const(ACCEL, 1, 1, 0, TempKind::None, "m/s^2"),
        "B/s" => Unit::atom_const(BANDWIDTH, 1, 1, 0, TempKind::None, "B/s"),
        "KB/s" => Unit::atom_const(BANDWIDTH, 1, 1, 3, TempKind::None, "KB/s"),
        "MB/s" => Unit::atom_const(BANDWIDTH, 1, 1, 6, TempKind::None, "MB/s"),
        "GB/s" => Unit::atom_const(BANDWIDTH, 1, 1, 9, TempKind::None, "GB/s"),
        "KiB/s" => Unit::atom_const(BANDWIDTH, 1_024, 1, 0, TempKind::None, "KiB/s"),
        "MiB/s" => Unit::atom_const(BANDWIDTH, 1_048_576, 1, 0, TempKind::None, "MiB/s"),
        "GiB/s" => Unit::atom_const(BANDWIDTH, 1_073_741_824, 1, 0, TempKind::None, "GiB/s"),

        "B" | "byte" | "bytes" => Unit::atom_const(DimVec::DATA, 1, 1, 0, TempKind::None, "B"),
        "b" | "bit" | "bits" => Unit::atom_const(DimVec::DATA, 1, 8, 0, TempKind::None, "b"),
        "KiB" => Unit::atom_const(DimVec::DATA, 1_024, 1, 0, TempKind::None, "KiB"),
        "MiB" => Unit::atom_const(DimVec::DATA, 1_048_576, 1, 0, TempKind::None, "MiB"),
        "GiB" => Unit::atom_const(DimVec::DATA, 1_073_741_824, 1, 0, TempKind::None, "GiB"),
        "TiB" => Unit::atom_const(DimVec::DATA, 1_099_511_627_776, 1, 0, TempKind::None, "TiB"),
        "PiB" => {
            Unit::atom_const(DimVec::DATA, 1_125_899_906_842_624, 1, 0, TempKind::None, "PiB")
        }
        "KB" | "kB" => Unit::atom_const(DimVec::DATA, 1, 1, 3, TempKind::None, "KB"),
        "MB" => Unit::atom_const(DimVec::DATA, 1, 1, 6, TempKind::None, "MB"),
        "GB" => Unit::atom_const(DimVec::DATA, 1, 1, 9, TempKind::None, "GB"),
        "TB" => Unit::atom_const(DimVec::DATA, 1, 1, 12, TempKind::None, "TB"),
        "PB" => Unit::atom_const(DimVec::DATA, 1, 1, 15, TempKind::None, "PB"),
        "Kb" | "kb" => Unit::atom_const(DimVec::DATA, 1, 8, 3, TempKind::None, "Kb"),
        "Mb" => Unit::atom_const(DimVec::DATA, 1, 8, 6, TempKind::None, "Mb"),
        "Gb" => Unit::atom_const(DimVec::DATA, 1, 8, 9, TempKind::None, "Gb"),
        "Kib" => Unit::atom_const(DimVec::DATA, 128, 1, 0, TempKind::None, "Kib"),
        "Mib" => Unit::atom_const(DimVec::DATA, 131_072, 1, 0, TempKind::None, "Mib"),
        "Gib" => Unit::atom_const(DimVec::DATA, 134_217_728, 1, 0, TempKind::None, "Gib"),

        // Julian year convention: 1 yr = 365.25 day, 1 mo = yr / 12 so 12 mo == 1 yr exactly.
        "ns" => Unit::atom_const(DimVec::TIME, 1, 1, -9, TempKind::None, "ns"),
        "us" | "µs" | "μs" => Unit::atom_const(DimVec::TIME, 1, 1, -6, TempKind::None, "us"),
        "ms" => Unit::atom_const(DimVec::TIME, 1, 1, -3, TempKind::None, "ms"),
        "s" | "sec" | "secs" | "second" | "seconds" => {
            Unit::atom_const(DimVec::TIME, 1, 1, 0, TempKind::None, "s")
        }
        "min" | "mins" | "minute" | "minutes" => {
            Unit::atom_const(DimVec::TIME, 6, 1, 1, TempKind::None, "min")
        }
        "hr" | "hrs" | "h" | "hour" | "hours" => {
            Unit::atom_const(DimVec::TIME, 36, 1, 2, TempKind::None, "hr")
        }
        "day" | "days" | "d" => Unit::atom_const(DimVec::TIME, 864, 1, 2, TempKind::None, "day"),
        "wk" | "wks" | "week" | "weeks" => {
            Unit::atom_const(DimVec::TIME, 6_048, 1, 2, TempKind::None, "wk")
        }
        "mo" | "mos" | "month" | "months" => {
            Unit::atom_const(DimVec::TIME, 26_298, 1, 2, TempKind::None, "mo")
        }
        "yr" | "yrs" | "year" | "years" => {
            Unit::atom_const(DimVec::TIME, 315_576, 1, 2, TempKind::None, "yr")
        }

        "Hz" => Unit::atom_const(DimVec::FREQ, 1, 1, 0, TempKind::None, "Hz"),
        "kHz" => Unit::atom_const(DimVec::FREQ, 1, 1, 3, TempKind::None, "kHz"),
        "MHz" => Unit::atom_const(DimVec::FREQ, 1, 1, 6, TempKind::None, "MHz"),
        "GHz" => Unit::atom_const(DimVec::FREQ, 1, 1, 9, TempKind::None, "GHz"),

        "nm" => Unit::atom_const(DimVec::LENGTH, 1, 1, -9, TempKind::None, "nm"),
        "um" | "µm" | "μm" => Unit::atom_const(DimVec::LENGTH, 1, 1, -6, TempKind::None, "um"),
        "mm" => Unit::atom_const(DimVec::LENGTH, 1, 1, -3, TempKind::None, "mm"),
        "cm" => Unit::atom_const(DimVec::LENGTH, 1, 1, -2, TempKind::None, "cm"),
        "m" | "meter" | "meters" | "metre" | "metres" => {
            Unit::atom_const(DimVec::LENGTH, 1, 1, 0, TempKind::None, "m")
        }
        "km" | "kilometer" | "kilometers" => {
            Unit::atom_const(DimVec::LENGTH, 1, 1, 3, TempKind::None, "km")
        }
        "in" | "inch" | "inches" => {
            Unit::atom_const(DimVec::LENGTH, 254, 1, -4, TempKind::None, "in")
        }
        "ft" | "foot" | "feet" => {
            Unit::atom_const(DimVec::LENGTH, 3_048, 1, -4, TempKind::None, "ft")
        }
        "yd" | "yard" | "yards" => {
            Unit::atom_const(DimVec::LENGTH, 9_144, 1, -4, TempKind::None, "yd")
        }
        "mi" | "mile" | "miles" => {
            Unit::atom_const(DimVec::LENGTH, 1_609_344, 1, -3, TempKind::None, "mi")
        }

        "ug" | "µg" | "μg" => Unit::atom_const(DimVec::MASS, 1, 1, -9, TempKind::None, "ug"),
        "mg" => Unit::atom_const(DimVec::MASS, 1, 1, -6, TempKind::None, "mg"),
        "g" | "gram" | "grams" => Unit::atom_const(DimVec::MASS, 1, 1, -3, TempKind::None, "g"),
        "kg" | "kilogram" | "kilograms" => {
            Unit::atom_const(DimVec::MASS, 1, 1, 0, TempKind::None, "kg")
        }
        "t" | "tonne" | "tonnes" => Unit::atom_const(DimVec::MASS, 1, 1, 3, TempKind::None, "t"),
        "oz" | "ounce" | "ounces" => {
            Unit::atom_const(DimVec::MASS, 28_349_523_125, 1, -12, TempKind::None, "oz")
        }
        "lb" | "lbs" | "pound" | "pounds" => {
            Unit::atom_const(DimVec::MASS, 45_359_237, 1, -8, TempKind::None, "lb")
        }

        "px" => Unit::atom_const(DimVec::CSS_PX, 1, 1, 0, TempKind::None, "px"),
        "rem" => {
            let scale = RationalScale::from_positive_dec(ctx.css_root_px)?;
            Unit::from_parts(
                scale,
                UnitSymbol::from_static("rem"),
                DimVec::CSS_PX,
                None,
                TempKind::None,
            )
        }
        "em" => {
            let scale = RationalScale::from_positive_dec(ctx.css_em_px)?;
            Unit::from_parts(
                scale,
                UnitSymbol::from_static("em"),
                DimVec::CSS_PX,
                None,
                TempKind::None,
            )
        }
        "pt" => Unit::atom_const(DimVec::CSS_PX, 4, 3, 0, TempKind::None, "pt"),

        "USD" | "$" => Unit::currency_const(CurrencyCode::USD, "USD"),
        "EUR" | "€" => Unit::currency_const(CurrencyCode::EUR, "EUR"),
        "GBP" | "£" => Unit::currency_const(CurrencyCode::GBP, "GBP"),
        "JPY" | "¥" => Unit::currency_const(CurrencyCode::JPY, "JPY"),

        "%" | "pct" => Unit::atom_const(DimVec::DIMENSIONLESS, 1, 1, -2, TempKind::None, "%"),
        "bps" => Unit::atom_const(DimVec::DIMENSIONLESS, 1, 1, -4, TempKind::None, "bps"),

        "°C" | "degC" | "C" | "celsius" => {
            Unit::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::Celsius, "°C")
        }
        "°F" | "degF" | "F" | "fahrenheit" => {
            Unit::atom_const(DimVec::TEMP, 5, 9, 0, TempKind::Fahrenheit, "°F")
        }
        "K" | "kelvin" => Unit::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::None, "K"),
        "Δ°C" | "ΔC" | "dC" | "degC_delta" => {
            Unit::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::Delta, "Δ°C")
        }
        "Δ°F" | "ΔF" | "dF" | "degF_delta" => {
            Unit::atom_const(DimVec::TEMP, 5, 9, 0, TempKind::Delta, "Δ°F")
        }
        "ΔK" | "dK" => Unit::atom_const(DimVec::TEMP, 1, 1, 0, TempKind::Delta, "ΔK"),

        other => {
            if let Some(cur) = CurrencyCode::from_unit_token(other) {
                Unit::from_currency(cur)
            } else {
                return Err(ComputeError::UnknownUnit {
                    symbol: other.to_owned(),
                });
            }
        }
    };
    Ok(unit)
}

fn format_u8_inline(mut mag: u8, buf: &mut [u8; 3]) -> &str {
    let mut pos = 3usize;
    if mag == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while mag > 0 {
            pos -= 1;
            buf[pos] = b'0' + (mag % 10);
            mag /= 10;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

fn format_i8_inline(v: i8, buf: &mut [u8; 4]) -> &str {
    let mut pos = 4usize;
    let neg = v < 0;
    let mut mag = v.unsigned_abs();
    if mag == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while mag > 0 {
            pos -= 1;
            buf[pos] = b'0' + (mag % 10);
            mag /= 10;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

fn format_canonical_dim_symbol(
    dim: DimVec,
    currency: Option<CurrencyCode>,
    temp_kind: TempKind,
) -> UnitSymbol {
    let temp_label = if temp_kind == TempKind::Delta {
        "ΔK"
    } else {
        "K"
    };
    let cur_label = currency.as_ref().map_or("CUR", CurrencyCode::as_str);
    let axes: [(&str, i8); 7] = [
        (cur_label, dim.currency),
        ("B", dim.data),
        ("m", dim.length),
        ("kg", dim.mass),
        (temp_label, dim.temp),
        ("px", dim.css_px),
        ("s", dim.time),
    ];

    let mut out = UnitSymbol::EMPTY;
    let mut num_count = 0usize;
    let mut den_count = 0usize;
    for &(name, exp) in &axes {
        if exp > 0 {
            if num_count > 0 {
                out.push_str("*");
            }
            out.push_str(name);
            if exp > 1 {
                let mut eb = [0u8; 3];
                out.push_str("^");
                out.push_str(format_u8_inline(exp as u8, &mut eb));
            }
            num_count += 1;
        } else if exp < 0 {
            den_count += 1;
        }
    }

    if den_count > 0 {
        if num_count == 0 {
            out.push_str("1");
        }
        out.push_str("/");
        let mut emitted = 0usize;
        for &(name, exp) in &axes {
            if exp < 0 {
                if emitted > 0 {
                    out.push_str("*");
                }
                out.push_str(name);
                let pos = exp.unsigned_abs();
                if pos > 1 {
                    let mut eb = [0u8; 3];
                    out.push_str("^");
                    out.push_str(format_u8_inline(pos, &mut eb));
                }
                emitted += 1;
            }
        }
    }

    out
}

/// Scalar numeric value paired with a dimensional [`Unit`] (`Copy`, zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quantity {
    /// Underlying exact decimal, programmer integer, or finite float value.
    pub value: Scalar,
    /// Dimensional unit (`Unit::NONE` for bare dimensionless values).
    pub unit: Unit,
}

impl Quantity {
    /// Constructs a bare dimensionless [`Quantity`].
    #[must_use]
    pub const fn scalar(value: Scalar) -> Self {
        Self {
            value,
            unit: Unit::NONE,
        }
    }

    /// Constructs a bare dimensionless exact [`Dec128`] quantity.
    #[must_use]
    pub const fn dec(d: Dec128) -> Self {
        Self::scalar(Scalar::Dec(d))
    }

    /// Constructs a [`Quantity`] with an explicit [`Unit`].
    #[must_use]
    pub const fn new(value: Scalar, unit: Unit) -> Self {
        Self { value, unit }
    }

    /// Returns a scalar with any dimensionless percentage/bps scaling folded into the value.
    pub fn as_dimensionless_scalar(&self) -> Result<Scalar, ComputeError> {
        if !self.unit.dim.is_dimensionless() {
            return Err(ComputeError::UnitMismatch {
                reason: format!("expected dimensionless value, got '{}'", self.unit.symbol()),
            });
        }
        apply_scale(self.value, self.unit.scale())
    }

    /// Converts this quantity into `target`, using exact rational unit factors, exact affine
    /// temperature formulas, and optional offline `fx` triangulation for currencies.
    pub fn convert_to(
        &self,
        target: &Unit,
        fx: Option<&FxTable>,
    ) -> Result<Self, ComputeError> {
        if self.unit == *target {
            return Ok(*self);
        }
        if self.unit.dim != target.dim {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot convert '{}' to incompatible unit '{}'",
                    self.unit.symbol(),
                    target.symbol()
                ),
            });
        }

        if self.unit.dim == DimVec::TEMP {
            return convert_temperature(*self, *target);
        }

        let mut val = self.value;

        if self.unit.dim.currency != 0 {
            let src_cur = self.unit.currency.ok_or_else(|| ComputeError::UnitMismatch {
                reason: "source currency unit missing currency code".to_owned(),
            })?;
            let dst_cur = target.currency.ok_or_else(|| ComputeError::UnitMismatch {
                reason: "target currency unit missing currency code".to_owned(),
            })?;
            if src_cur != dst_cur {
                let table = fx.ok_or(ComputeError::MissingFxRate {
                    from: src_cur,
                    to: dst_cur,
                })?;
                val = apply_fx_power(val, src_cur, dst_cur, self.unit.dim.currency, table)?;
            }
        }

        if self.unit.scale() != target.scale() {
            val = apply_scale_ratio(val, self.unit.scale(), target.scale())?;
        }

        Ok(Self {
            value: val,
            unit: *target,
        })
    }

    /// Checked unary negation; rejects offset temperature points (`°C`/`°F`) with
    /// [`ComputeError::UnitMismatch`] (signed temperature literals such as `-40°C` fold their sign
    /// during parsing).
    pub fn checked_neg(&self) -> Result<Self, ComputeError> {
        if self.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot negate absolute offset temperature '{}'; use Δ°C/Δ°F/K",
                    self.unit.symbol()
                ),
            });
        }
        Ok(Self {
            value: self.value.checked_neg()?,
            unit: self.unit,
        })
    }

    /// Checked dimensionally-safe addition (`COMP-INV-01`, `COMP-INV-02`).
    pub fn checked_add(&self, rhs: &Self, fx: Option<&FxTable>) -> Result<Self, ComputeError> {
        if self.unit.dim != rhs.unit.dim {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot add incompatible units '{}' and '{}'",
                    self.unit.symbol(),
                    rhs.unit.symbol()
                ),
            });
        }
        if self.unit.dim == DimVec::TEMP {
            return add_temperatures(*self, *rhs);
        }
        let rhs_conv = rhs.convert_to(&self.unit, fx)?;
        let sum = fast_scalar_add(self.value, rhs_conv.value)?;
        Ok(Self {
            value: sum,
            unit: self.unit,
        })
    }

    /// Checked dimensionally-safe subtraction (`Point - Point -> Delta`, `Point - Delta -> Point`).
    pub fn checked_sub(&self, rhs: &Self, fx: Option<&FxTable>) -> Result<Self, ComputeError> {
        if self.unit.dim != rhs.unit.dim {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot subtract incompatible units '{}' and '{}'",
                    self.unit.symbol(),
                    rhs.unit.symbol()
                ),
            });
        }
        if self.unit.dim == DimVec::TEMP {
            return sub_temperatures(*self, *rhs);
        }
        let rhs_conv = rhs.convert_to(&self.unit, fx)?;
        let diff = fast_scalar_sub(self.value, rhs_conv.value)?;
        Ok(Self {
            value: diff,
            unit: self.unit,
        })
    }

    /// Checked dimensionally-safe multiplication.
    pub fn checked_mul(&self, rhs: &Self) -> Result<Self, ComputeError> {
        if self.unit.temp_kind.is_offset_point() || rhs.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "cannot multiply offset temperature (°C/°F); convert to K or use Δ°C"
                    .to_owned(),
            });
        }
        // Dimensionless ratio (`%`, `bps`) folds its scale first so `200 * 15% == 30` and
        // `10% * 50% == 0.05` (bare dimensionless), while `200 USD * 15% == 30 USD`.
        let lhs_scaled_ratio =
            self.unit.dim.is_dimensionless() && !self.unit.is_bare_dimensionless();
        let rhs_scaled_ratio =
            rhs.unit.dim.is_dimensionless() && !rhs.unit.is_bare_dimensionless();
        if lhs_scaled_ratio && rhs_scaled_ratio {
            let l = self.as_dimensionless_scalar()?;
            let r = rhs.as_dimensionless_scalar()?;
            return Ok(Self::scalar(fast_scalar_mul(l, r)?));
        }
        if lhs_scaled_ratio {
            let lhs_scaled = self.as_dimensionless_scalar()?;
            return Ok(Self {
                value: fast_scalar_mul(lhs_scaled, rhs.value)?,
                unit: rhs.unit,
            });
        }
        if rhs_scaled_ratio {
            let rhs_scaled = rhs.as_dimensionless_scalar()?;
            return Ok(Self {
                value: fast_scalar_mul(self.value, rhs_scaled)?,
                unit: self.unit,
            });
        }
        if self.unit.is_bare_dimensionless() {
            return Ok(Self {
                value: fast_scalar_mul(self.value, rhs.value)?,
                unit: rhs.unit,
            });
        }
        if rhs.unit.is_bare_dimensionless() {
            return Ok(Self {
                value: fast_scalar_mul(self.value, rhs.value)?,
                unit: self.unit,
            });
        }

        let currency = merge_currency(self.unit.currency, rhs.unit.currency)?;
        let result_dim = self.unit.dim.checked_add(rhs.unit.dim)?;
        let raw_prod = fast_scalar_mul(self.value, rhs.value)?;

        if result_dim.is_dimensionless() || self.unit.dim.shares_any_axis(rhs.unit.dim) {
            // Fold combined scale into canonical base unit so `2 GHz * 1 ns == 2` and
            // `50 USD/hr * 30 min == 25 USD` cancel cleanly.
            let combined = self.unit.scale().checked_mul(rhs.unit.scale())?;
            let val = apply_scale(raw_prod, combined)?;
            let tk = if self.unit.temp_kind == TempKind::Delta || rhs.unit.temp_kind == TempKind::Delta {
                TempKind::Delta
            } else {
                TempKind::None
            };
            return Ok(Self {
                value: val,
                unit: Unit::canonical_for(result_dim, currency, tk),
            });
        }

        let unit = combine_units_mul(self.unit, rhs.unit)?;
        Ok(Self {
            value: raw_prod,
            unit,
        })
    }

    /// Checked dimensionally-safe division.
    pub fn checked_div(&self, rhs: &Self, fx: Option<&FxTable>) -> Result<Self, ComputeError> {
        if self.unit.temp_kind.is_offset_point() || rhs.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "cannot divide offset temperature (°C/°F); convert to K or use Δ°C"
                    .to_owned(),
            });
        }
        if rhs.unit.is_bare_dimensionless() {
            return Ok(Self {
                value: fast_scalar_div(self.value, rhs.value)?,
                unit: self.unit,
            });
        }
        if self.unit.dim == rhs.unit.dim {
            if self.unit.dim.is_dimensionless() {
                let l = self.as_dimensionless_scalar()?;
                let r = rhs.as_dimensionless_scalar()?;
                return Ok(Self::scalar(fast_scalar_div(l, r)?));
            }
            let rhs_in_lhs = rhs.convert_to(&self.unit, fx)?;
            return Ok(Self::scalar(fast_scalar_div(self.value, rhs_in_lhs.value)?));
        }
        if rhs.unit.dim.is_dimensionless() {
            let rhs_scaled = rhs.as_dimensionless_scalar()?;
            return Ok(Self {
                value: fast_scalar_div(self.value, rhs_scaled)?,
                unit: self.unit,
            });
        }

        let mut rhs_val = rhs.value;
        let mut rhs_unit = rhs.unit;
        if let (Some(src_cur), Some(rhs_cur)) = (self.unit.currency, rhs.unit.currency) {
            if src_cur != rhs_cur {
                let table = fx.ok_or(ComputeError::MissingFxRate {
                    from: rhs_cur,
                    to: src_cur,
                })?;
                rhs_val = apply_fx_power(rhs_val, rhs_cur, src_cur, rhs.unit.dim.currency, table)?;
                rhs_unit.currency = Some(src_cur);
            }
        }

        let currency = merge_currency(self.unit.currency, rhs_unit.currency)?;
        let result_dim = self.unit.dim.checked_sub(rhs_unit.dim)?;
        let raw_quot = fast_scalar_div(self.value, rhs_val)?;

        if self.unit.dim.shares_any_axis(rhs_unit.dim) {
            let combined = self.unit.scale().checked_div(rhs_unit.scale())?;
            let val = apply_scale(raw_quot, combined)?;
            return Ok(Self {
                value: val,
                unit: Unit::canonical_for(result_dim, currency, TempKind::None),
            });
        }

        let unit = combine_units_div(self.unit, rhs_unit)?;
        Ok(Self {
            value: raw_quot,
            unit,
        })
    }

    /// Checked remainder requiring compatible units.
    pub fn checked_rem(&self, rhs: &Self, fx: Option<&FxTable>) -> Result<Self, ComputeError> {
        if self.unit.temp_kind.is_offset_point() || rhs.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "remainder is undefined for offset temperatures (°C/°F)".to_owned(),
            });
        }
        if self.unit.dim != rhs.unit.dim {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot take remainder of incompatible units '{}' and '{}'",
                    self.unit.symbol(),
                    rhs.unit.symbol()
                ),
            });
        }
        let rhs_conv = rhs.convert_to(&self.unit, fx)?;
        Ok(Self {
            value: self.value.checked_rem(rhs_conv.value)?,
            unit: self.unit,
        })
    }

    /// Checked exponentiation; dimensioned bases require a dimensionless integer `i8` exponent.
    pub fn checked_pow(&self, exp: &Self) -> Result<Self, ComputeError> {
        let exp_scalar = exp.as_dimensionless_scalar()?;
        if self.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "cannot exponentiate offset temperature (°C/°F)".to_owned(),
            });
        }
        if self.unit.dim.is_dimensionless() {
            let base_val = self.as_dimensionless_scalar()?;
            return Ok(Self::scalar(fast_scalar_pow(base_val, exp_scalar)?));
        }
        let exp_i128 = exp_scalar.to_i128_exact().map_err(|_| {
            ComputeError::UnitMismatch {
                reason: "dimensioned quantity exponent must be an integer".to_owned(),
            }
        })?;
        let exp_i8 = i8::try_from(exp_i128).map_err(|_| ComputeError::DimensionOverflow)?;
        let new_unit = pow_unit(self.unit, exp_i8)?;
        let new_val = fast_scalar_pow(self.value, exp_scalar)?;
        Ok(Self {
            value: new_val,
            unit: new_unit,
        })
    }

    /// Checked square root; supports dimensionless quantities and even-exponent units (`m^2 -> m`).
    pub fn sqrt(&self) -> Result<Self, ComputeError> {
        if self.unit.temp_kind.is_offset_point() {
            return Err(ComputeError::UnitMismatch {
                reason: "sqrt is undefined for offset temperature (°C/°F)".to_owned(),
            });
        }
        if self.unit.dim.is_dimensionless() {
            let val = self.as_dimensionless_scalar()?;
            return Ok(Self::scalar(val.sqrt()?));
        }
        let half_dim = self
            .unit
            .dim
            .checked_div_exact(2)
            .ok_or_else(|| ComputeError::UnitMismatch {
                reason: format!(
                    "cannot take square root of odd-exponent unit '{}'",
                    self.unit.symbol()
                ),
            })?;
        // Convert to canonical base unit first so `sqrt(10000 cm^2) == 1 m` cleanly.
        let base_unit = Unit::canonical_for(self.unit.dim, self.unit.currency, TempKind::None);
        let in_base = self.convert_to(&base_unit, None)?;
        let root_val = in_base.value.sqrt()?;
        let root_unit = Unit::canonical_for(half_dim, self.unit.currency, TempKind::None);
        Ok(Self {
            value: root_val,
            unit: root_unit,
        })
    }
}

impl fmt::Display for Quantity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.unit.symbol().is_empty() {
            write!(f, "{}", self.value)
        } else if matches!(self.unit.symbol(), "%" | "°C" | "°F") {
            write!(f, "{}{}", self.value, self.unit.symbol())
        } else {
            write!(f, "{} {}", self.value, self.unit.symbol())
        }
    }
}

fn convert_temperature(src: Quantity, target: Unit) -> Result<Quantity, ComputeError> {
    use TempKind::{Celsius, Delta, Fahrenheit, None as Kelvin};

    let v = src.value;
    let out_val = match (src.unit.temp_kind, target.temp_kind) {
        (Delta, Delta) => apply_scale_ratio(v, src.unit.scale(), target.scale())?,
        (Delta, _) | (_, Delta) => {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "cannot convert between absolute temperature '{}' and delta '{}'",
                    src.unit.symbol(),
                    target.symbol()
                ),
            });
        }
        (Celsius, Celsius) | (Fahrenheit, Fahrenheit) | (Kelvin, Kelvin) => v,
        (Celsius, Fahrenheit) => {
            let c9 = Scalar::Dec(Dec128::from_i128(9));
            let c5 = Scalar::Dec(Dec128::from_i128(5));
            let c32 = Scalar::Dec(Dec128::from_i128(32));
            fast_scalar_add(fast_scalar_div(fast_scalar_mul(v, c9)?, c5)?, c32)?
        }
        (Fahrenheit, Celsius) => {
            let c32 = Scalar::Dec(Dec128::from_i128(32));
            let c5 = Scalar::Dec(Dec128::from_i128(5));
            let c9 = Scalar::Dec(Dec128::from_i128(9));
            fast_scalar_div(fast_scalar_mul(fast_scalar_sub(v, c32)?, c5)?, c9)?
        }
        (Celsius, Kelvin) => {
            let c273_15 = Scalar::Dec(Dec128::from_parts(27_315, 2)?);
            fast_scalar_add(v, c273_15)?
        }
        (Kelvin, Celsius) => {
            let c273_15 = Scalar::Dec(Dec128::from_parts(27_315, 2)?);
            fast_scalar_sub(v, c273_15)?
        }
        (Fahrenheit, Kelvin) => {
            let c459_67 = Scalar::Dec(Dec128::from_parts(45_967, 2)?);
            let c5 = Scalar::Dec(Dec128::from_i128(5));
            let c9 = Scalar::Dec(Dec128::from_i128(9));
            fast_scalar_div(fast_scalar_mul(fast_scalar_add(v, c459_67)?, c5)?, c9)?
        }
        (Kelvin, Fahrenheit) => {
            let c459_67 = Scalar::Dec(Dec128::from_parts(45_967, 2)?);
            let c5 = Scalar::Dec(Dec128::from_i128(5));
            let c9 = Scalar::Dec(Dec128::from_i128(9));
            fast_scalar_sub(fast_scalar_div(fast_scalar_mul(v, c9)?, c5)?, c459_67)?
        }
    };

    Ok(Quantity {
        value: out_val,
        unit: target,
    })
}

fn add_temperatures(lhs: Quantity, rhs: Quantity) -> Result<Quantity, ComputeError> {
    use TempKind::{Celsius, Delta, Fahrenheit, None as Kelvin};

    match (lhs.unit.temp_kind, rhs.unit.temp_kind) {
        (Celsius | Fahrenheit | Kelvin, Delta) => {
            let lhs_delta_unit = lhs.unit.to_delta_temp();
            let rhs_delta = convert_temperature(rhs, lhs_delta_unit)?;
            Ok(Quantity {
                value: fast_scalar_add(lhs.value, rhs_delta.value)?,
                unit: lhs.unit,
            })
        }
        (Delta, Celsius | Fahrenheit | Kelvin) => {
            let rhs_delta_unit = rhs.unit.to_delta_temp();
            let lhs_delta = convert_temperature(lhs, rhs_delta_unit)?;
            Ok(Quantity {
                value: fast_scalar_add(rhs.value, lhs_delta.value)?,
                unit: rhs.unit,
            })
        }
        (Delta, Delta) => {
            let rhs_conv = convert_temperature(rhs, lhs.unit)?;
            Ok(Quantity {
                value: fast_scalar_add(lhs.value, rhs_conv.value)?,
                unit: lhs.unit,
            })
        }
        (Celsius | Fahrenheit, _) | (_, Celsius | Fahrenheit) => Err(ComputeError::UnitMismatch {
            reason: format!(
                "cannot add absolute temperatures '{}' and '{}'; add a temperature delta (Δ°C/Δ°F/ΔK) instead",
                lhs.unit.symbol(),
                rhs.unit.symbol()
            ),
        }),
        (Kelvin, Kelvin) => Ok(Quantity {
            value: fast_scalar_add(lhs.value, rhs.value)?,
            unit: lhs.unit,
        }),
    }
}

fn sub_temperatures(lhs: Quantity, rhs: Quantity) -> Result<Quantity, ComputeError> {
    use TempKind::{Celsius, Delta, Fahrenheit, None as Kelvin};

    match (lhs.unit.temp_kind, rhs.unit.temp_kind) {
        (Celsius | Fahrenheit | Kelvin, Delta) => {
            let lhs_delta_unit = lhs.unit.to_delta_temp();
            let rhs_delta = convert_temperature(rhs, lhs_delta_unit)?;
            Ok(Quantity {
                value: fast_scalar_sub(lhs.value, rhs_delta.value)?,
                unit: lhs.unit,
            })
        }
        (Delta, Celsius | Fahrenheit | Kelvin) => Err(ComputeError::UnitMismatch {
            reason: format!(
                "cannot subtract absolute temperature '{}' from delta '{}'",
                rhs.unit.symbol(),
                lhs.unit.symbol()
            ),
        }),
        (Delta, Delta) => {
            let rhs_conv = convert_temperature(rhs, lhs.unit)?;
            Ok(Quantity {
                value: fast_scalar_sub(lhs.value, rhs_conv.value)?,
                unit: lhs.unit,
            })
        }
        (Celsius | Fahrenheit | Kelvin, Celsius | Fahrenheit | Kelvin) => {
            let rhs_in_lhs = convert_temperature(rhs, lhs.unit)?;
            Ok(Quantity {
                value: fast_scalar_sub(lhs.value, rhs_in_lhs.value)?,
                unit: lhs.unit.to_delta_temp(),
            })
        }
    }
}

fn apply_scale(val: Scalar, scale: RationalScale) -> Result<Scalar, ComputeError> {
    if scale == RationalScale::ONE {
        return Ok(val);
    }
    match val {
        Scalar::Float(f) => {
            let n = FiniteF64::from_i128(i128::from(scale.num));
            let d = FiniteF64::from_i128(i128::from(scale.den));
            let mut out = f.checked_mul(n)?.checked_div(d)?;
            if scale.exp10 != 0 {
                let p10 = FiniteF64::from_i128(10)
                    .powf(FiniteF64::from_i128(i128::from(scale.exp10)))?;
                out = out.checked_mul(p10)?;
            }
            Ok(Scalar::Float(out))
        }
        exact => {
            let mut dec = exact.to_dec128()?;
            if scale.num != 1 {
                let num_d = Dec128::from_i128(i128::from(scale.num));
                dec = match fast_dec_mul(dec, num_d) {
                    Ok(v) => v,
                    Err(NumberError::Overflow) => {
                        let den_d = Dec128::from_i128(i128::from(scale.den));
                        let divided = fast_dec_div(dec, den_d)?;
                        let shifted = shift_dec_pow10(divided, scale.exp10)?;
                        return Ok(Scalar::Dec(fast_dec_mul(shifted, num_d)?));
                    }
                    Err(err) => return Err(err.into()),
                };
            }
            if scale.den == 1 {
                if scale.exp10 != 0 {
                    dec = shift_dec_pow10(dec, scale.exp10)?;
                }
                return Ok(Scalar::Dec(dec));
            }
            let den_d = Dec128::from_i128(i128::from(scale.den));
            if scale.exp10 > 0 {
                // Shift positive power-of-10 before dividing so repeating quotients keep all 28 dp.
                match shift_dec_pow10(dec, scale.exp10) {
                    Ok(shifted) => {
                        dec = fast_dec_div(shifted, den_d)?;
                    }
                    Err(NumberError::Overflow) => {
                        dec = shift_dec_pow10(fast_dec_div(dec, den_d)?, scale.exp10)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            } else if scale.exp10 < 0 {
                // Fold negative power-of-10 into denominator when it fits to avoid double rounding.
                let neg_e = scale.exp10.unsigned_abs() as usize;
                let combined_den = super::POW10_I128
                    .get(neg_e)
                    .and_then(|&p| i128::from(scale.den).checked_mul(p));
                if let Some(cd) = combined_den {
                    dec = fast_dec_div(dec, Dec128::from_i128(cd))?;
                } else {
                    dec = shift_dec_pow10(fast_dec_div(dec, den_d)?, scale.exp10)?;
                }
            } else {
                dec = fast_dec_div(dec, den_d)?;
            }
            Ok(Scalar::Dec(dec))
        }
    }
}

fn shift_dec_pow10(mut dec: Dec128, mut exp10: i8) -> Result<Dec128, NumberError> {
    while exp10 != 0 && !dec.is_zero() {
        let next_scale = i32::from(dec.scale()) - i32::from(exp10);
        if (0..=i32::from(MAX_SCALE)).contains(&next_scale) {
            return fast_dec_from_parts(dec.mantissa(), next_scale as u8);
        }
        if exp10 > 0 {
            if next_scale < 0 {
                let grow = next_scale.unsigned_abs() as usize;
                if let Some(&f) = super::POW10_I128.get(grow) {
                    if let Some(m) = dec.mantissa().checked_mul(f) {
                        return Ok(Dec128::from_i128(m));
                    }
                }
            }
            // Step in chunks <= 10^18 so large positive exponents do not overflow standalone 10^exp10.
            let step = exp10.min(18);
            dec = fast_dec_mul(dec, Dec128::from_i128(super::POW10_I128[step as usize]))?;
            exp10 -= step;
        } else if dec.scale() < MAX_SCALE {
            // Shift into Dec128 scale first so trailing zeros cancel before any rounding division.
            let shift = (MAX_SCALE - dec.scale()).min(exp10.unsigned_abs());
            dec = fast_dec_from_parts(dec.mantissa(), dec.scale() + shift)?;
            exp10 += shift as i8;
        } else {
            let step = exp10.unsigned_abs().min(18);
            dec = fast_dec_div(dec, Dec128::from_i128(super::POW10_I128[step as usize]))?;
            exp10 += step as i8;
        }
    }
    Ok(dec)
}

#[inline]
fn apply_scale_ratio(
    val: Scalar,
    src: RationalScale,
    dst: RationalScale,
) -> Result<Scalar, ComputeError> {
    if src == dst {
        return Ok(val);
    }
    // Fast paths avoiding `normalized()` / `gcd` for conversions involving base SI/IEC units.
    if dst == RationalScale::ONE {
        return apply_scale(val, src);
    }
    if src == RationalScale::ONE {
        let inv = RationalScale {
            num: dst.den,
            den: dst.num,
            exp10: dst.exp10.checked_neg().ok_or(ComputeError::DimensionOverflow)?,
        };
        return apply_scale(val, inv);
    }
    if src.den == 1 && dst.num == 1 && dst.den == 1 {
        let exp10 = src
            .exp10
            .checked_sub(dst.exp10)
            .ok_or(ComputeError::DimensionOverflow)?;
        return apply_scale(
            val,
            RationalScale {
                num: src.num,
                den: 1,
                exp10,
            },
        );
    }
    if let Ok(ratio) = src.checked_div(dst) {
        return apply_scale(val, ratio);
    }
    let step1 = apply_scale(val, src)?;
    let inv_dst = RationalScale::ONE.checked_div(dst)?;
    apply_scale(step1, inv_dst)
}

fn apply_rational_scale(val: Scalar, num: Dec128, den: Dec128) -> Result<Scalar, ComputeError> {
    if num == den {
        return Ok(val);
    }
    match val {
        Scalar::Float(f) => {
            let n = num.to_finite_f64()?;
            let d = den.to_finite_f64()?;
            Ok(Scalar::Float(f.checked_mul(n)?.checked_div(d)?))
        }
        exact => {
            let dec = exact.to_dec128()?;
            let scaled = match fast_dec_mul(dec, num) {
                Ok(prod) => fast_dec_div(prod, den)?,
                Err(NumberError::Overflow) => fast_dec_mul(fast_dec_div(dec, den)?, num)?,
                Err(err) => return Err(err.into()),
            };
            Ok(Scalar::Dec(scaled))
        }
    }
}

fn apply_fx_power(
    val: Scalar,
    from: CurrencyCode,
    to: CurrencyCode,
    exp: i8,
    fx: &FxTable,
) -> Result<Scalar, ComputeError> {
    if exp == 1 {
        return match val {
            Scalar::Float(f) => {
                let (to_r, from_r) = fx.conversion_ratio(from, to)?;
                Ok(Scalar::Float(
                    f.checked_mul(to_r.to_finite_f64()?)?
                        .checked_div(from_r.to_finite_f64()?)?,
                ))
            }
            exact => Ok(Scalar::Dec(fx.convert(exact.to_dec128()?, from, to)?)),
        };
    }
    let (to_r, from_r) = fx.conversion_ratio(from, to)?;
    let abs_e = i32::from(exp.unsigned_abs());
    let (num, den) = if exp > 0 {
        (to_r.checked_pow_i32(abs_e)?, from_r.checked_pow_i32(abs_e)?)
    } else {
        (from_r.checked_pow_i32(abs_e)?, to_r.checked_pow_i32(abs_e)?)
    };
    apply_rational_scale(val, num, den)
}
