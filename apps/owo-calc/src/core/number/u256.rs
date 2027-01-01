//! Hand-rolled unsigned 256-bit integer arithmetic (`[u64; 4]`, little-endian, zero `unsafe`).
//!
//! Backs [`super::Dec128`] exact alignment, wide multiplication, wide division, exact powers, and
//! remainder without external crates or panicking arithmetic (`PROG-026`, `PROG-072`, `CALC-INV-04`).

use std::cmp::Ordering;

use super::NumberError;

/// Unsigned 256-bit integer stored as four little-endian `u64` limbs (`limbs[0]` least significant).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct U256 {
    limbs: [u64; 4],
}

/// Precomputed powers of 10 that fit in `U256` (`10^0..=10^77`; `10^78 > 2^256`).
const POW10_U256: [U256; 78] = {
    let mut table = [U256::ZERO; 78];
    table[0] = U256::ONE;
    let mut i = 1usize;
    while i < 78 {
        let prev = table[i - 1].limbs;
        let mut out = [0u64; 4];
        let mut carry: u128 = 0;
        let mut j = 0usize;
        while j < 4 {
            let prod = (prev[j] as u128) * 10 + carry;
            out[j] = prod as u64;
            carry = prod >> 64;
            j += 1;
        }
        table[i] = U256 { limbs: out };
        i += 1;
    }
    table
};

impl U256 {
    /// Additive identity (`0`).
    pub const ZERO: Self = Self { limbs: [0; 4] };

    /// Multiplicative identity (`1`).
    pub const ONE: Self = Self {
        limbs: [1, 0, 0, 0],
    };

    /// Maximum representable 256-bit unsigned integer (`2^256 - 1`).
    pub const MAX: Self = Self {
        limbs: [u64::MAX; 4],
    };

    /// Constructs a [`U256`] from four little-endian `u64` limbs (`limbs[0]` least significant).
    #[must_use]
    pub const fn from_limbs(limbs: [u64; 4]) -> Self {
        Self { limbs }
    }

    /// Constructs a [`U256`] from a `u128` placed in the lower two limbs.
    #[must_use]
    pub const fn from_u128(value: u128) -> Self {
        Self {
            limbs: [value as u64, (value >> 64) as u64, 0, 0],
        }
    }

    /// Converts to `u128` when the upper 128 bits are zero, else returns `None`.
    #[must_use]
    pub const fn to_u128(self) -> Option<u128> {
        if self.limbs[2] != 0 || self.limbs[3] != 0 {
            return None;
        }
        Some((self.limbs[0] as u128) | ((self.limbs[1] as u128) << 64))
    }

    /// Returns `10^exp` when `exp <= 77` (the largest power of 10 below `2^256`), else `None`.
    #[must_use]
    pub const fn pow10(exp: u8) -> Option<Self> {
        if (exp as usize) < POW10_U256.len() {
            Some(POW10_U256[exp as usize])
        } else {
            None
        }
    }

    /// Returns `true` when all four limbs are zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.limbs[0] == 0 && self.limbs[1] == 0 && self.limbs[2] == 0 && self.limbs[3] == 0
    }

    const fn bits(self) -> u32 {
        if self.limbs[3] != 0 {
            256 - self.limbs[3].leading_zeros()
        } else if self.limbs[2] != 0 {
            192 - self.limbs[2].leading_zeros()
        } else if self.limbs[1] != 0 {
            128 - self.limbs[1].leading_zeros()
        } else if self.limbs[0] != 0 {
            64 - self.limbs[0].leading_zeros()
        } else {
            0
        }
    }

    /// Checked addition returning `None` on 256-bit overflow.
    #[must_use]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut out = [0u64; 4];
        let mut carry = false;
        let mut i = 0usize;
        while i < 4 {
            let (sum1, c1) = self.limbs[i].overflowing_add(rhs.limbs[i]);
            let (sum2, c2) = sum1.overflowing_add(carry as u64);
            out[i] = sum2;
            carry = c1 || c2;
            i += 1;
        }
        if carry {
            None
        } else {
            Some(Self { limbs: out })
        }
    }

    /// Checked subtraction returning `None` on underflow (`self < rhs`).
    #[must_use]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut out = [0u64; 4];
        let mut borrow = false;
        let mut i = 0usize;
        while i < 4 {
            let (diff1, b1) = self.limbs[i].overflowing_sub(rhs.limbs[i]);
            let (diff2, b2) = diff1.overflowing_sub(borrow as u64);
            out[i] = diff2;
            borrow = b1 || b2;
            i += 1;
        }
        if borrow {
            None
        } else {
            Some(Self { limbs: out })
        }
    }

    /// Exact widening `u128 * u128 -> U256`; mathematically cannot overflow 256 bits.
    #[must_use]
    pub const fn mul_u128(a: u128, b: u128) -> Self {
        const MASK64: u128 = 0xFFFF_FFFF_FFFF_FFFF;
        let a_lo = a & MASK64;
        let a_hi = a >> 64;
        let b_lo = b & MASK64;
        let b_hi = b >> 64;

        let ll = a_lo * b_lo;
        let lh = a_lo * b_hi;
        let hl = a_hi * b_lo;
        let hh = a_hi * b_hi;

        let mid = (ll >> 64) + (lh & MASK64) + (hl & MASK64);
        let lo = (ll & MASK64) | ((mid & MASK64) << 64);
        let hi = hh + (lh >> 64) + (hl >> 64) + (mid >> 64);

        Self {
            limbs: [lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64],
        }
    }

    /// Checked full 256-by-256 multiplication returning `None` when the product exceeds `U256::MAX`.
    #[must_use]
    pub const fn checked_mul(self, rhs: Self) -> Option<Self> {
        let mut out = [0u64; 4];
        let mut i = 0usize;
        while i < 4 {
            let a = self.limbs[i];
            if a != 0 {
                let mut carry: u128 = 0;
                let mut j = 0usize;
                while j < 4 {
                    let b = rhs.limbs[j];
                    let idx = i + j;
                    if idx >= 4 {
                        if b != 0 || carry != 0 {
                            return None;
                        }
                    } else {
                        let prod = (a as u128) * (b as u128) + (out[idx] as u128) + carry;
                        out[idx] = prod as u64;
                        carry = prod >> 64;
                    }
                    j += 1;
                }
                if carry != 0 {
                    return None;
                }
            }
            i += 1;
        }
        Some(Self { limbs: out })
    }

    /// Checked exponentiation `self^exp` returning `None` on 256-bit overflow (`0^0 == 1`).
    pub(crate) fn checked_pow(self, mut exp: u128) -> Option<Self> {
        if exp == 0 {
            return Some(Self::ONE);
        }
        if self.is_zero() {
            return Some(Self::ZERO);
        }
        if self == Self::ONE {
            return Some(Self::ONE);
        }
        let mut acc = Self::ONE;
        let mut base = self;
        while exp > 0 {
            if (exp & 1) == 1 {
                acc = acc.checked_mul(base)?;
            }
            exp >>= 1;
            if exp > 0 {
                base = base.checked_mul(base)?;
            }
        }
        Some(acc)
    }

    /// Checked left shift by `shift` bits (matches `u128::checked_shl`: returns `None` iff
    /// `shift >= 256`; bits shifted past bit 255 are discarded).
    #[must_use]
    pub const fn checked_shl(self, shift: u32) -> Option<Self> {
        if shift >= 256 {
            return None;
        }
        Some(self.shl_in_bounds(shift))
    }

    /// Checked logical right shift by `shift` bits (matches `u128::checked_shr`: returns `None`
    /// iff `shift >= 256`; zero-fills high bits).
    #[must_use]
    pub const fn checked_shr(self, shift: u32) -> Option<Self> {
        if shift >= 256 {
            return None;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = shift % 64;
        let mut out = [0u64; 4];
        let mut i = 0usize;
        while i + word_shift < 4 {
            let lo = self.limbs[i + word_shift] >> bit_shift;
            let hi = if bit_shift != 0 && i + word_shift + 1 < 4 {
                self.limbs[i + word_shift + 1] << (64 - bit_shift)
            } else {
                0
            };
            out[i] = lo | hi;
            i += 1;
        }
        Some(Self { limbs: out })
    }

    /// Exact Euclidean division and remainder by a non-zero `u64`.
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0`.
    pub fn div_rem_u64(self, rhs: u64) -> Result<(Self, u64), NumberError> {
        if rhs == 0 {
            return Err(NumberError::DivisionByZero);
        }
        let den = u128::from(rhs);
        let mut out = [0u64; 4];
        let mut rem: u128 = 0;
        for i in (0..4).rev() {
            let cur = (rem << 64) | u128::from(self.limbs[i]);
            out[i] = (cur / den) as u64;
            rem = cur % den;
        }
        Ok((Self { limbs: out }, rem as u64))
    }

    /// Exact Euclidean division and remainder of a [`U256`] by a non-zero `u128`.
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0`.
    pub fn div_rem_u256_by_u128(self, rhs: u128) -> Result<(Self, u128), NumberError> {
        if rhs == 0 {
            return Err(NumberError::DivisionByZero);
        }
        if let Some(n) = self.to_u128() {
            return Ok((Self::from_u128(n / rhs), n % rhs));
        }
        let (quot, rem) = self.div_rem_u256(Self::from_u128(rhs))?;
        let rem_u128 = rem.to_u128().ok_or(NumberError::Overflow)?;
        Ok((quot, rem_u128))
    }

    /// Exact 256-bit Euclidean division and remainder (`self == quot * rhs + rem`, `rem < rhs`).
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0`.
    pub fn div_rem_u256(self, rhs: Self) -> Result<(Self, Self), NumberError> {
        if rhs.is_zero() {
            return Err(NumberError::DivisionByZero);
        }
        if self < rhs {
            return Ok((Self::ZERO, self));
        }
        if self == rhs {
            return Ok((Self::ONE, Self::ZERO));
        }
        if let (Some(a), Some(b)) = (self.to_u128(), rhs.to_u128()) {
            return Ok((Self::from_u128(a / b), Self::from_u128(a % b)));
        }

        let shift = self.bits() - rhs.bits();
        let mut rem = self;
        let mut quot = Self::ZERO;
        // `rhs.bits() + shift == self.bits() <= 256`, so no significant bit is shifted out.
        let mut divisor = rhs.shl_in_bounds(shift);
        let mut bit = shift;
        loop {
            if let Some(next_rem) = rem.checked_sub(divisor) {
                rem = next_rem;
                quot.set_bit(bit);
            }
            if bit == 0 {
                break;
            }
            bit -= 1;
            divisor = divisor.shr1();
        }
        Ok((quot, rem))
    }

    const fn shl_in_bounds(self, shift: u32) -> Self {
        let word_shift = (shift / 64) as usize;
        let bit_shift = shift % 64;
        let mut out = [0u64; 4];
        let mut i = word_shift;
        while i < 4 {
            let hi = self.limbs[i - word_shift] << bit_shift;
            let lo = if bit_shift != 0 && i > word_shift {
                self.limbs[i - word_shift - 1] >> (64 - bit_shift)
            } else {
                0
            };
            out[i] = hi | lo;
            i += 1;
        }
        Self { limbs: out }
    }

    const fn shr1(self) -> Self {
        Self {
            limbs: [
                (self.limbs[0] >> 1) | (self.limbs[1] << 63),
                (self.limbs[1] >> 1) | (self.limbs[2] << 63),
                (self.limbs[2] >> 1) | (self.limbs[3] << 63),
                self.limbs[3] >> 1,
            ],
        }
    }

    fn set_bit(&mut self, index: u32) {
        if index < 256 {
            let word = (index / 64) as usize;
            let offset = index % 64;
            self.limbs[word] |= 1u64 << offset;
        }
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        for i in (0..4).rev() {
            match self.limbs[i].cmp(&other.limbs[i]) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
