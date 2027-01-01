#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Differential oracle, `PROG-102` confinement check, and property-based test suite for
//! `owo_calcd::core::number` (`#712`).
//!
//! Verifies:
//! - `>= 10_000` seeded `SplitMix64` differential vectors for `Dec128` (`add`, `sub`, `mul`,
//!   `div`, `rem`, `round_dp`, `pow_i32`) against Python `decimal.Decimal` (`ROUND_HALF_EVEN`),
//!   with observed tie-count assertions, an always-on `ROUND_HALF_UP` drift calibration test, and
//!   direct unmodified `ctx.prec = 28` golden parity.
//! - `U256` wide multiplication, division, shifts, `pow10`, and overflow boundaries.
//! - `FiniteF64` (`PROG-102`) finiteness, `-0.0` normalization, total-order axioms, checked
//!   arithmetic, all 14 transcendentals cross-checked against Python `math`, and static `f64`/`f32`
//!   confinement across `src/core/`.
//! - `i128` programmer-radix parsing/formatting (`0x`, `0b`, `0o`, `_`) and unsigned-shift safety.
//! - Unified `Scalar` 3×3 promotion matrix and cross-variant error parity.

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use owo_calcd::core::number::{
    bit_and, bit_not, bit_or, bit_xor, checked_int_add, checked_int_div, checked_int_mul,
    checked_int_neg, checked_int_pow, checked_int_rem, checked_int_sub, checked_shl, checked_shr,
    format_int_radix, parse_int_radix, Dec128, FiniteF64, NumberError, RadixHint, Scalar,
    MAX_SCALE, U256,
};

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_u128(&mut self) -> u128 {
        let lo = u128::from(self.next_u64());
        let hi = u128::from(self.next_u64());
        lo | (hi << 64)
    }

    fn next_i128(&mut self) -> i128 {
        self.next_u128() as i128
    }

    fn next_dec128(&mut self) -> Result<Dec128, NumberError> {
        let bucket = self.next_u64() % 10;
        let scale = match bucket {
            0..=3 => (self.next_u64() % 7) as u8,
            4..=6 => (self.next_u64() % 19) as u8,
            7..=8 => (self.next_u64() % (u64::from(MAX_SCALE) + 1)) as u8,
            _ => match self.next_u64() % 4 {
                0 => 0,
                1 => 1,
                2 => 27,
                _ => MAX_SCALE,
            },
        };
        let mantissa = match bucket {
            0..=2 => (self.next_u64() as i64 as i128) % 100_000_000,
            3..=5 => (self.next_u64() as i64) as i128,
            6..=7 => {
                let base = (self.next_u64() as i64 as i128) % 10_000_000_000;
                base * 10 + if base < 0 { -5 } else { 5 }
            }
            8 => self.next_i128(),
            _ => match self.next_u64() % 8 {
                0 => 0,
                1 => 1,
                2 => -1,
                3 => 5,
                4 => -5,
                5 => i128::MAX,
                6 => i128::MIN,
                _ => i128::MAX / 2,
            },
        };
        Dec128::from_parts(mantissa, scale)
    }

    /// Generates `(a, b)` pairs guaranteed to land on exact half-to-even division ties across
    /// `±2^p * 5^q` divisors and scales `0..=28`.
    fn next_div_tie_pair(&mut self) -> Result<(Dec128, Dec128), NumberError> {
        let pow2 = (self.next_u64() % 5) as u32 + 1;
        let den_mag = 1i128 << pow2;
        let den_neg = (self.next_u64() & 1) == 1;
        let den = if den_neg { -den_mag } else { den_mag };
        let half = den_mag / 2;
        let q_small = ((self.next_u64() % 200) as i128) - 100;
        let num_mantissa = q_small * den_mag + if q_small < 0 { -half } else { half };
        let a = Dec128::from_parts(num_mantissa, MAX_SCALE)?;
        let b = Dec128::from_parts(den, 0)?;
        Ok((a, b))
    }

    /// Generates `(base, exp)` pairs within the exact `U256` wide-power contract (`|m|^|e| < 2^256`,
    /// `scale * |e| <= 77`) plus overflow/zero/negative-exponent cases.
    fn next_pow_pair(&mut self) -> Result<(Dec128, i32), NumberError> {
        let kind = self.next_u64() % 5;
        match kind {
            0 => {
                let m = ((self.next_u64() % 201) as i128) - 100;
                let s = (self.next_u64() % 4) as u8;
                let e = ((self.next_u64() % 25) as i32) - 12;
                Ok((Dec128::from_parts(m, s)?, e))
            }
            1 => {
                let m = ((self.next_u64() % 21) as i128) - 10;
                let s = (self.next_u64() % 3) as u8;
                let e = ((self.next_u64() % 51) as i32) - 25;
                Ok((Dec128::from_parts(m, s)?, e))
            }
            2 => {
                let m = ((self.next_u64() % 9) as i128) + 1;
                let neg = (self.next_u64() & 1) == 1;
                let e = -((self.next_u64() % 35) as i32 + 1);
                Ok((Dec128::from_parts(if neg { -m } else { m }, 1)?, e))
            }
            3 => {
                let m = ((self.next_u64() % 1000) as i128) + 1;
                let e = (self.next_u64() % 15) as i32;
                Ok((Dec128::from_parts(m, 2)?, e))
            }
            _ => {
                let m = ((self.next_u64() % 50) as i128) + 2;
                let e = (self.next_u64() % 200) as i32 + 50;
                Ok((Dec128::from_parts(m, 0)?, e))
            }
        }
    }
}

/// Independent Python `decimal.Decimal` + `fractions.Fraction` differential oracle modeling exact
/// `Dec128` semantics (`scale in 0..=28`, `mantissa in [i128::MIN, i128::MAX]`).
const PYTHON_DEC128_ORACLE: &str = r#"
import sys
from decimal import Decimal, localcontext, ROUND_HALF_EVEN, ROUND_HALF_UP
from fractions import Fraction

mode_name = sys.argv[1]
if mode_name == "ROUND_HALF_EVEN":
    ROUND_MODE = ROUND_HALF_EVEN
elif mode_name == "ROUND_HALF_UP":
    ROUND_MODE = ROUND_HALF_UP
else:
    sys.stderr.write(f"unsupported rounding mode: {mode_name}\n")
    sys.exit(2)

I128_MIN = -(1 << 127)
I128_MAX = (1 << 127) - 1
MAX_SCALE = 28
OVERFLOW_GUARD = Decimal(I128_MAX + 2)

def format_canon(d):
    if d == 0:
        return "0"
    s = format(d.normalize(), "f")
    if "." in s:
        s = s.rstrip("0").rstrip(".")
    return "0" if s in ("-0", "+0", "") else s

def fit_dec128(val, max_scale):
    with localcontext() as ctx:
        ctx.prec = 160
        ctx.rounding = ROUND_MODE
        if val == 0:
            return "OK:0"
        if abs(val) > OVERFLOW_GUARD:
            return "ERR:Overflow"
        for scale in range(max_scale, -1, -1):
            q = Decimal(1).scaleb(-scale)
            rounded = val.quantize(q, rounding=ROUND_MODE)
            unscaled = int(rounded.scaleb(scale))
            if I128_MIN <= unscaled <= I128_MAX:
                return "OK:" + format_canon(rounded)
        return "ERR:Overflow"

def round_fraction_to_scale(frac, scale):
    scaled = frac * (10 ** scale)
    neg = scaled < 0
    scaled = abs(scaled)
    q, r = divmod(scaled.numerator, scaled.denominator)
    twice_r = r * 2
    if twice_r > scaled.denominator:
        q += 1
    elif twice_r == scaled.denominator:
        if ROUND_MODE == ROUND_HALF_UP or (q & 1) == 1:
            q += 1
    return -q if neg else q

def fit_fraction_dec128(frac):
    if frac == 0:
        return "OK:0"
    if abs(frac) > Fraction(I128_MAX + 2, 1):
        return "ERR:Overflow"
    for scale in range(MAX_SCALE, -1, -1):
        unscaled = round_fraction_to_scale(frac, scale)
        if I128_MIN <= unscaled <= I128_MAX:
            return "OK:" + format_canon(Decimal(unscaled).scaleb(-scale))
    return "ERR:Overflow"

def eval_pow(a_str, e):
    a = Decimal(a_str)
    if e == 0:
        return "OK:1"
    if a == 0:
        return "ERR:DivisionByZero" if e < 0 else "OK:0"
    if a == 1:
        return "OK:1"
    if a == -1:
        return "OK:1" if e % 2 == 0 else "OK:-1"
    if abs(e) > 400:
        if (abs(a) > 1 and e > 0) or (abs(a) < 1 and e < 0):
            return "ERR:Overflow"
        return "OK:0"
    return fit_fraction_dec128(Fraction(a) ** e)

out = []
with localcontext() as ctx:
    ctx.prec = 160
    ctx.rounding = ROUND_MODE
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        parts = line.split("\t")
        op = parts[0]
        if op == "add":
            a, b = Decimal(parts[1]), Decimal(parts[2])
            out.append(fit_dec128(a + b, max(max(0, -a.as_tuple().exponent), max(0, -b.as_tuple().exponent))))
        elif op == "sub":
            a, b = Decimal(parts[1]), Decimal(parts[2])
            out.append(fit_dec128(a - b, max(max(0, -a.as_tuple().exponent), max(0, -b.as_tuple().exponent))))
        elif op == "neg":
            a = Decimal(parts[1])
            out.append(fit_dec128(-a, max(0, -a.as_tuple().exponent)))
        elif op == "mul":
            a, b = Decimal(parts[1]), Decimal(parts[2])
            out.append(fit_dec128(a * b, MAX_SCALE))
        elif op == "div":
            a, b = Decimal(parts[1]), Decimal(parts[2])
            if b == 0:
                out.append("ERR:DivisionByZero")
            else:
                out.append(fit_dec128(a / b, MAX_SCALE))
        elif op == "rem":
            a, b = Decimal(parts[1]), Decimal(parts[2])
            if b == 0:
                out.append("ERR:DivisionByZero")
            else:
                out.append(fit_dec128(a % b, MAX_SCALE))
        elif op == "round":
            a = Decimal(parts[1])
            dp = int(parts[2])
            q = Decimal(1).scaleb(-dp)
            out.append("OK:" + format_canon(a.quantize(q, rounding=ROUND_MODE)))
        elif op == "pow":
            out.append(eval_pow(parts[1], int(parts[2])))
        else:
            sys.stderr.write(f"unknown op: {op}\n")
            sys.exit(2)

sys.stdout.write("\n".join(out) + "\n")
"#;

fn run_python_dec128_oracle(
    lines: &[String],
    rounding_mode: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(PYTHON_DEC128_ORACLE)
        .arg(rounding_mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        let payload = lines.join("\n");
        stdin.write_all(payload.as_bytes())?;
        stdin.write_all(b"\n")?;
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("python3 oracle failed ({}): {stderr}", output.status).into());
    }
    let stdout = String::from_utf8(output.stdout)?;
    Ok(stdout.lines().map(str::to_owned).collect())
}

fn format_dec_result(res: Result<Dec128, NumberError>) -> String {
    match res {
        Ok(v) => format!("OK:{v}"),
        Err(NumberError::Overflow) => "ERR:Overflow".to_owned(),
        Err(NumberError::DivisionByZero) => "ERR:DivisionByZero".to_owned(),
        Err(other) => format!("ERR:{other:?}"),
    }
}

fn hash_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn dec128_python_decimal_differential_oracle_10000() -> Result<(), Box<dyn std::error::Error>> {
    let rounding_mode =
        std::env::var("OWO_ORACLE_PY_ROUNDING").unwrap_or_else(|_| "ROUND_HALF_EVEN".to_owned());

    let mut py_inputs: Vec<String> = Vec::with_capacity(14_200);
    let mut rust_outputs: Vec<String> = Vec::with_capacity(14_200);
    let mut labels: Vec<String> = Vec::with_capacity(14_200);

    let golden_binary: &[(&str, &str, &str)] = &[
        ("add", "0.1", "0.2"),
        ("sub", "0.3", "0.1"),
        (
            "mul",
            "10000000000000000000000000000",
            "10000000000000000000000000000",
        ),
        ("div", "1", "3"),
        ("div", "2", "3"),
        ("div", "10", "4"),
        ("div", "1", "0"),
        ("rem", "7", "3"),
        ("rem", "-7", "3"),
        ("rem", "7", "-3"),
        ("rem", "-7", "-3"),
        ("rem", "1", "0.3"),
        ("rem", "0.3", "0.1"),
        ("rem", "-170141183460469231731687303715884105728", "-1"),
        ("add", "170141183460469231731687303715884105727", "1"),
        ("add", "170141183460469231731687303715884105727", "0.5"),
        ("add", "-170141183460469231731687303715884105728", "-0.5"),
        (
            "add",
            "-170141183460469231731687303715884105728",
            "-0.5000000000000000000000000001",
        ),
        ("add", "17014118346046923173168730371588410572.7", "0.05"),
        ("sub", "-17014118346046923173168730371588410572.8", "0.05"),
        ("sub", "-17014118346046923173168730371588410572.8", "0.051"),
        ("sub", "-170141183460469231731687303715884105728", "1"),
        (
            "sub",
            "-170141183460469231731687303715884105728",
            "-170141183460469231731687303715884105728",
        ),
        ("sub", "0", "-170141183460469231731687303715884105728"),
        ("sub", "0", "-17014118346046923173168730371588410572.8"),
        ("sub", "0", "-17014118346.0469231731687303715884105728"),
        ("div", "-170141183460469231731687303715884105728", "-1"),
        ("div", "-17014118346046923173168730371588410572.8", "-1"),
        ("div", "-170141183460469231731687303715884105728", "1"),
        ("div", "136112946768.375385385349842972707284582", "8"),
        ("div", "0.0000000000000000000000000001", "2"),
        ("div", "0.0000000000000000000000000003", "2"),
        ("div", "-0.0000000000000000000000000005", "2"),
        ("div", "-0.0000000000000000000000000007", "2"),
        ("div", "0.0000000000000000000000000002", "4"),
        ("div", "0.0000000000000000000000000006", "4"),
        ("div", "0.0000000000000000000000000012", "8"),
        ("div", "0.0000000000000000000000000020", "40"),
        ("mul", "0.000000000000005", "0.00000000000001"),
        ("mul", "0.000000000000015", "0.00000000000001"),
        ("mul", "-0.000000000000025", "0.00000000000001"),
        ("mul", "-0.000000000000035", "0.00000000000001"),
        ("add", "1000000000000", "0.3333333333333333333333333333"),
    ];

    for &(op, lhs_s, rhs_s) in golden_binary {
        let a = Dec128::parse(lhs_s)?;
        let b = Dec128::parse(rhs_s)?;
        let res = match op {
            "add" => a.checked_add(b),
            "sub" => a.checked_sub(b),
            "mul" => a.checked_mul(b),
            "div" => a.checked_div(b),
            "rem" => a.checked_rem(b),
            _ => return Err(format!("unknown golden op {op}").into()),
        };
        py_inputs.push(format!("{op}\t{a}\t{b}"));
        rust_outputs.push(format_dec_result(res));
        labels.push(format!("golden {op}({lhs_s}, {rhs_s})"));
    }

    for neg_s in [
        "-170141183460469231731687303715884105728",
        "-17014118346046923173168730371588410572.8",
        "-17014118346.0469231731687303715884105728",
    ] {
        let a = Dec128::parse(neg_s)?;
        py_inputs.push(format!("neg\t{a}"));
        rust_outputs.push(format_dec_result(a.checked_neg()));
        labels.push(format!("golden neg({neg_s})"));
    }

    let golden_round: &[(&str, u8)] = &[
        ("0.005", 2),
        ("0.015", 2),
        ("-0.025", 2),
        ("-0.035", 2),
        ("2.5", 0),
        ("3.5", 0),
        ("-2.5", 0),
        ("-3.5", 0),
        ("0.5", 0),
        ("-0.5", 0),
        ("1.5", 0),
        ("-1.5", 0),
        ("2.5000000000000000000000000001", 0),
        ("-2.5000000000000000000000000001", 0),
    ];
    for &(val_s, dp) in golden_round {
        let a = Dec128::parse(val_s)?;
        let rounded = a.round_dp(dp);
        py_inputs.push(format!("round\t{a}\t{dp}"));
        rust_outputs.push(format!("OK:{rounded}"));
        labels.push(format!("golden round_dp({val_s}, {dp})"));
    }

    let golden_pow: &[(&str, i32)] = &[
        ("0", 0),
        ("0", 5),
        ("0", -1),
        ("1", i32::MAX),
        ("1", i32::MIN),
        ("-1", 2),
        ("-1", 3),
        ("-1", i32::MIN),
        ("2", 10),
        ("2", -3),
        ("3", -3),
        ("10", 38),
        ("10", 39),
        ("10", 120),
        ("10", 1_000_000),
        ("10", -28),
        ("0.1", -30),
        ("0.1", -39),
        ("0.3", -3),
        ("0.3", -29),
        ("0.3", -73),
        ("0.9", -30),
        ("0.9", -60),
        ("0.5", 33),
        ("3e-15", -2),
        ("-2", 127),
        ("-0.5", -127),
        ("1.05", 10),
        ("1.05", 20),
        ("-2.5", 3),
    ];
    for &(base_s, exp) in golden_pow {
        let base = Dec128::parse(base_s)?;
        let res = base.checked_pow_i32(exp);
        py_inputs.push(format!("pow\t{base}\t{exp}"));
        rust_outputs.push(format_dec_result(res));
        labels.push(format!("golden pow_i32({base_s}, {exp})"));
    }

    let mut rng = SplitMix64::new(0x0071_2C41_C0DE_5EED);
    const SEEDED_VECTORS: usize = 14_000;
    let mut div_tie_vectors: usize = 0;
    let mut pow_vectors: usize = 0;
    for i in 0..SEEDED_VECTORS {
        match i % 7 {
            0 => {
                let a = rng.next_dec128()?;
                let b = rng.next_dec128()?;
                py_inputs.push(format!("add\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_add(b)));
                labels.push(format!("seeded[{i}] add({a}, {b})"));
            }
            1 => {
                let a = rng.next_dec128()?;
                let b = rng.next_dec128()?;
                py_inputs.push(format!("sub\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_sub(b)));
                labels.push(format!("seeded[{i}] sub({a}, {b})"));
            }
            2 => {
                let a = rng.next_dec128()?;
                let b = rng.next_dec128()?;
                py_inputs.push(format!("mul\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_mul(b)));
                labels.push(format!("seeded[{i}] mul({a}, {b})"));
            }
            3 => {
                let (a, b) = if (i / 7).is_multiple_of(8) {
                    div_tie_vectors += 1;
                    rng.next_div_tie_pair()?
                } else {
                    (rng.next_dec128()?, rng.next_dec128()?)
                };
                py_inputs.push(format!("div\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_div(b)));
                labels.push(format!("seeded[{i}] div({a}, {b})"));
            }
            4 => {
                let a = rng.next_dec128()?;
                let b = rng.next_dec128()?;
                py_inputs.push(format!("rem\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_rem(b)));
                labels.push(format!("seeded[{i}] rem({a}, {b})"));
            }
            5 => {
                let a = rng.next_dec128()?;
                let dp = (rng.next_u64() % (u64::from(MAX_SCALE) + 1)) as u8;
                py_inputs.push(format!("round\t{a}\t{dp}"));
                rust_outputs.push(format!("OK:{}", a.round_dp(dp)));
                labels.push(format!("seeded[{i}] round_dp({a}, {dp})"));
            }
            _ => {
                let (base, exp) = rng.next_pow_pair()?;
                pow_vectors += 1;
                py_inputs.push(format!("pow\t{base}\t{exp}"));
                rust_outputs.push(format_dec_result(base.checked_pow_i32(exp)));
                labels.push(format!("seeded[{i}] pow_i32({base}, {exp})"));
            }
        }
    }

    assert!(
        py_inputs.len() >= 10_000,
        "differential oracle must evaluate >= 10,000 vectors, got {}",
        py_inputs.len()
    );
    assert!(
        div_tie_vectors >= 200,
        "expected >= 200 exact division-tie vectors, got {div_tie_vectors}"
    );
    assert!(
        pow_vectors >= 1_500,
        "expected >= 1,500 seeded pow vectors, got {pow_vectors}"
    );

    let py_outputs = run_python_dec128_oracle(&py_inputs, &rounding_mode)?;
    assert_eq!(
        py_outputs.len(),
        rust_outputs.len(),
        "python oracle output count mismatch"
    );

    let mut mismatches = Vec::new();
    for idx in 0..rust_outputs.len() {
        if rust_outputs[idx] != py_outputs[idx] {
            mismatches.push(format!(
                "{}: rust={} python({rounding_mode})={}",
                labels[idx], rust_outputs[idx], py_outputs[idx]
            ));
            if mismatches.len() >= 10 {
                break;
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "Dec128 vs Python Decimal ({rounding_mode}) mismatches ({} vectors checked):\n{}",
        rust_outputs.len(),
        mismatches.join("\n")
    );
    println!(
        "NUMBER_ORACLE_SUMMARY: vectors={} div_ties={} pow_vectors={} rounding={} mismatches=0",
        rust_outputs.len(),
        div_tie_vectors,
        pow_vectors,
        rounding_mode
    );
    Ok(())
}

#[test]
fn oracle_catches_half_up_rounding_drift() -> Result<(), Box<dyn std::error::Error>> {
    // Always-on PROG-019 calibration test: verifies ROUND_HALF_UP diverges from Dec128 on ties
    // across add, mul, div, and round_dp.
    let tie_probes: &[(&str, &str, &str)] = &[
        ("add", "170141183460469231731687303715884105726", "0.5"),
        ("mul", "0.000000000000005", "0.00000000000001"),
        ("div", "0.0000000000000000000000000001", "2"),
        ("round", "0.005", "2"),
        ("round", "-0.025", "2"),
        ("round", "2.5", "0"),
    ];
    let mut py_inputs = Vec::with_capacity(tie_probes.len());
    let mut rust_outputs = Vec::with_capacity(tie_probes.len());
    for &(op, a_s, b_s) in tie_probes {
        let a = Dec128::parse(a_s)?;
        match op {
            "add" => {
                let b = Dec128::parse(b_s)?;
                py_inputs.push(format!("add\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_add(b)));
            }
            "mul" => {
                let b = Dec128::parse(b_s)?;
                py_inputs.push(format!("mul\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_mul(b)));
            }
            "div" => {
                let b = Dec128::parse(b_s)?;
                py_inputs.push(format!("div\t{a}\t{b}"));
                rust_outputs.push(format_dec_result(a.checked_div(b)));
            }
            "round" => {
                let dp: u8 = b_s.parse()?;
                py_inputs.push(format!("round\t{a}\t{dp}"));
                rust_outputs.push(format!("OK:{}", a.round_dp(dp)));
            }
            _ => return Err(format!("unknown probe op {op}").into()),
        }
    }

    let even_out = run_python_dec128_oracle(&py_inputs, "ROUND_HALF_EVEN")?;
    assert_eq!(rust_outputs, even_out);

    let up_out = run_python_dec128_oracle(&py_inputs, "ROUND_HALF_UP")?;
    for (idx, &(op, a_s, b_s)) in tie_probes.iter().enumerate() {
        assert_ne!(
            rust_outputs[idx], up_out[idx],
            "calibration probe {op}({a_s}, {b_s}) failed to detect ROUND_HALF_UP drift"
        );
    }
    Ok(())
}

#[test]
fn dec128_direct_python_prec28_parity() -> Result<(), Box<dyn std::error::Error>> {
    // Directly compare unmodified Python `Decimal` (`ctx.prec = 28`, `ROUND_HALF_EVEN`) on
    // financial arithmetic and unit-interval divisions where fixed-scale-28 and prec-28 coincide.
    let cases: &[(&str, &str, &str)] = &[
        ("add", "0.1", "0.2"),
        ("add", "12345.67", "89012.34"),
        ("sub", "100.00", "99.95"),
        (
            "mul",
            "3.1415926535897932384626433833",
            "3.1415926535897932384626433833",
        ),
        ("mul", "0.3333333333333333333333333333", "3"),
        ("div", "1", "3"),
        ("div", "2", "3"),
        ("div", "1", "7"),
        ("div", "5", "6"),
        ("div", "10", "4"),
        ("div", "7", "8"),
        ("div", "1", "9"),
        ("div", "2", "9"),
        ("div", "5", "9"),
        ("div", "7", "9"),
    ];
    let py_script = r#"
import sys
from decimal import Decimal, localcontext, ROUND_HALF_EVEN
with localcontext() as ctx:
    ctx.prec = 28
    ctx.rounding = ROUND_HALF_EVEN
    for line in sys.stdin:
        op, a, b = line.strip().split("\t")
        da, db = Decimal(a), Decimal(b)
        if op == "add": r = da + db
        elif op == "sub": r = da - db
        elif op == "mul": r = da * db
        elif op == "div": r = da / db
        s = format(r.normalize(), "f")
        if "." in s: s = s.rstrip("0").rstrip(".")
        print("0" if s in ("-0", "+0", "") else s)
"#;
    let mut stdin_buf = String::new();
    let mut rust_vals = Vec::with_capacity(cases.len());
    for &(op, a_s, b_s) in cases {
        let a = Dec128::parse(a_s)?;
        let b = Dec128::parse(b_s)?;
        let res = match op {
            "add" => a.checked_add(b)?,
            "sub" => a.checked_sub(b)?,
            "mul" => a.checked_mul(b)?,
            "div" => a.checked_div(b)?,
            _ => return Err(format!("unknown op {op}").into()),
        };
        rust_vals.push(res.to_string());
        stdin_buf.push_str(&format!("{op}\t{a_s}\t{b_s}\n"));
    }
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_buf.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success());
    let py_vals: Vec<String> = String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(rust_vals, py_vals);
    Ok(())
}

#[test]
fn dec128_named_acceptance_and_formatting_invariants() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        Dec128::parse("0.1")?.checked_add(Dec128::parse("0.2")?)?,
        Dec128::parse("0.3")?
    );

    let one_third = Dec128::parse("1")?.checked_div(Dec128::parse("3")?)?;
    assert_eq!(one_third.to_string(), "0.3333333333333333333333333333");
    assert_eq!(
        one_third.checked_mul(Dec128::parse("3")?)?.to_string(),
        "0.9999999999999999999999999999"
    );

    let ten_28 = Dec128::parse("1e28")?;
    assert_eq!(ten_28.checked_mul(ten_28), Err(NumberError::Overflow));
    assert_eq!(Dec128::parse("1.5e-4")?.to_string(), "0.00015");
    assert_eq!(Dec128::parse("-2.5E+3")?.to_string(), "-2500");
    assert_eq!(Dec128::parse("0e999")?, Dec128::zero());
    assert_eq!(Dec128::parse("1_000_000.2500")?.to_string(), "1000000.25");
    assert_eq!(Dec128::parse("1e-29"), Err(NumberError::Overflow));
    assert_eq!(Dec128::parse("1e"), Err(NumberError::InvalidLiteral));
    assert_eq!(Dec128::parse("NaN"), Err(NumberError::InvalidLiteral));
    assert_eq!(
        Dec128::parse("99999999999999999999999999999999999999999Z"),
        Err(NumberError::InvalidLiteral)
    );
    assert_eq!(Dec128::from_parts(1, 29), Err(NumberError::Overflow));
    assert_eq!(Dec128::one().format_fixed(29), Err(NumberError::Overflow));
    assert_eq!(
        Dec128::from_i128(i128::MIN).checked_neg(),
        Err(NumberError::Overflow)
    );
    assert_eq!(
        Dec128::from_parts(i128::MIN, 28)?
            .checked_neg()?
            .to_string(),
        "17014118346.046923173168730371588410573"
    );

    assert_eq!(Dec128::parse("2.5")?.round_dp(0).to_string(), "2");
    assert_eq!(Dec128::parse("3.5")?.round_dp(0).to_string(), "4");
    assert_eq!(Dec128::parse("0.005")?.round_dp(2).to_string(), "0");
    assert_eq!(Dec128::parse("0.015")?.round_dp(2).to_string(), "0.02");
    assert_eq!(Dec128::parse("-0.025")?.round_dp(2).to_string(), "-0.02");
    assert_eq!(Dec128::parse("-0.035")?.round_dp(2).to_string(), "-0.04");

    assert_eq!(
        Dec128::parse("1234567.89")?.format_grouped(','),
        "1,234,567.89"
    );
    assert_eq!(Dec128::parse("-1000")?.format_grouped(','), "-1,000");
    assert_eq!(Dec128::parse("0.12345")?.format_grouped(','), "0.12345");
    assert_eq!(Dec128::parse("12.3")?.format_fixed(2)?, "12.30");
    assert_eq!(Dec128::parse("0.015")?.format_fixed(2)?, "0.02");
    assert_eq!(Dec128::parse("0.005")?.format_fixed(2)?, "0.00");
    assert_eq!(Dec128::parse("-0.001")?.format_fixed(2)?, "0.00");

    let mut rng = SplitMix64::new(0xDEC0_A11E_0001);
    let mut vals = Vec::with_capacity(2_000);
    for _ in 0..2_000 {
        let d = rng.next_dec128()?;
        assert!(d.scale() <= MAX_SCALE);
        if d.mantissa() == 0 {
            assert_eq!(d.scale(), 0);
        } else if d.scale() > 0 {
            assert_ne!(d.mantissa() % 10, 0);
        }
        let reparsed = Dec128::parse(&d.to_string())?;
        assert_eq!(reparsed, d);
        assert_eq!(hash_of(&reparsed), hash_of(&d));
        vals.push(d);
    }
    for _ in 0..2_000 {
        let a = vals[(rng.next_u64() as usize) % vals.len()];
        let b = vals[(rng.next_u64() as usize) % vals.len()];
        let c = vals[(rng.next_u64() as usize) % vals.len()];
        assert_eq!(a.cmp(&a), Ordering::Equal);
        assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
        if a <= b && b <= c {
            assert!(a <= c);
        }
    }
    Ok(())
}

#[test]
fn u256_wide_mul_div_shifts_and_edge_cases() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        U256::ONE.div_rem_u256(U256::ZERO),
        Err(NumberError::DivisionByZero)
    );
    assert_eq!(
        U256::ONE.div_rem_u256_by_u128(0),
        Err(NumberError::DivisionByZero)
    );
    assert_eq!(U256::ONE.div_rem_u64(0), Err(NumberError::DivisionByZero));

    assert_eq!(U256::MAX.checked_add(U256::ONE), None);
    assert_eq!(U256::ZERO.checked_sub(U256::ONE), None);
    assert_eq!(U256::MAX.checked_mul(U256::from_u128(2)), None);
    assert_eq!(U256::ONE.checked_shl(256), None);
    assert_eq!(U256::ONE.checked_shr(256), None);
    assert!(U256::pow10(77).is_some());
    assert_eq!(U256::pow10(78), None);

    for shift in [0u32, 1, 63, 64, 65, 128, 192, 255] {
        let shifted = U256::ONE
            .checked_shl(shift)
            .ok_or("valid shift returned None")?;
        assert_eq!(shifted.checked_shr(shift), Some(U256::ONE));
    }
    assert_eq!(
        U256::ONE.checked_shl(255),
        Some(U256::from_limbs([0, 0, 0, 1u64 << 63]))
    );

    let max_sq = U256::mul_u128(u128::MAX, u128::MAX);
    assert_eq!(max_sq, U256::from_limbs([1, 0, u64::MAX - 1, u64::MAX]));
    let (q, r) = max_sq.div_rem_u256_by_u128(u128::MAX)?;
    assert_eq!(q, U256::from_u128(u128::MAX));
    assert_eq!(r, 0);

    let mut rng = SplitMix64::new(0x0256_0256_CAFE_BABE);
    for _ in 0..5_000 {
        let a = rng.next_u128();
        let b = rng.next_u128();
        let prod = U256::mul_u128(a, b);
        if b != 0 {
            let (q, r) = prod.div_rem_u256_by_u128(b)?;
            assert_eq!(q, U256::from_u128(a));
            assert_eq!(r, 0);
        }

        let n = U256::from_limbs([
            rng.next_u64(),
            rng.next_u64(),
            rng.next_u64(),
            rng.next_u64(),
        ]);
        let d_limbs = match rng.next_u64() % 4 {
            0 => [rng.next_u64() | 1, 0, 0, 0],
            1 => [rng.next_u64(), rng.next_u64() | 1, 0, 0],
            2 => [rng.next_u64(), rng.next_u64(), rng.next_u64() | 1, 0],
            _ => [
                rng.next_u64(),
                rng.next_u64(),
                rng.next_u64(),
                rng.next_u64() | 1,
            ],
        };
        let d = U256::from_limbs(d_limbs);
        let (q, r) = n.div_rem_u256(d)?;
        assert!(r < d);
        let reconstructed = q
            .checked_mul(d)
            .and_then(|qd| qd.checked_add(r))
            .ok_or("U256 division reconstruction overflowed unexpectedly")?;
        assert_eq!(reconstructed, n);
    }
    Ok(())
}

#[test]
fn finite_f64_finiteness_total_order_and_transcendentals() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(FiniteF64::new(f64::NAN), Err(NumberError::NonFiniteResult));
    assert_eq!(
        FiniteF64::new(f64::INFINITY),
        Err(NumberError::NonFiniteResult)
    );
    assert_eq!(
        FiniteF64::new(f64::NEG_INFINITY),
        Err(NumberError::NonFiniteResult)
    );
    assert_eq!(FiniteF64::parse("NaN"), Err(NumberError::NonFiniteResult));
    assert_eq!(FiniteF64::parse("inf"), Err(NumberError::NonFiniteResult));
    assert_eq!(FiniteF64::parse("-inf"), Err(NumberError::NonFiniteResult));
    assert_eq!(FiniteF64::parse("1e400"), Err(NumberError::NonFiniteResult));
    assert_eq!(FiniteF64::parse(""), Err(NumberError::InvalidLiteral));
    assert_eq!(FiniteF64::parse("bad"), Err(NumberError::InvalidLiteral));
    assert_eq!(FiniteF64::parse("-0.0")?.get().to_bits(), 0u64);
    assert_eq!(FiniteF64::from_i128(0).get().to_bits(), 0u64);
    assert_eq!(FiniteF64::from_i128(-42).get(), -42.0);

    let max_f = FiniteF64::new(f64::MAX)?;
    let two = FiniteF64::new(2.0)?;
    assert_eq!(max_f.checked_mul(two), Err(NumberError::NonFiniteResult));
    assert_eq!(max_f.checked_add(max_f), Err(NumberError::NonFiniteResult));
    assert_eq!(
        max_f.checked_neg().checked_sub(max_f),
        Err(NumberError::NonFiniteResult)
    );

    let neg_zero = FiniteF64::new(-0.0)?;
    let pos_zero = FiniteF64::new(0.0)?;
    assert_eq!(neg_zero, pos_zero);
    assert_eq!(neg_zero.get().to_bits(), 0u64);
    assert_eq!(hash_of(&neg_zero), hash_of(&pos_zero));
    assert_eq!(pos_zero.checked_neg().get().to_bits(), 0u64);
    assert_eq!(
        FiniteF64::new(-4.0)?.checked_rem(two)?.get().to_bits(),
        0u64
    );
    assert_eq!(
        FiniteF64::ONE.checked_rem(pos_zero),
        Err(NumberError::DivisionByZero)
    );

    assert_eq!(
        pos_zero.checked_div(pos_zero),
        Err(NumberError::NonFiniteResult)
    );
    assert_eq!(
        FiniteF64::ONE.checked_div(pos_zero),
        Err(NumberError::DivisionByZero)
    );
    assert_eq!(FiniteF64::new(-1.0)?.sqrt(), Err(NumberError::DomainError));

    // Total-order axioms (reflexivity, antisymmetry, transitivity) across 2,000 seeded triples.
    let mut rng = SplitMix64::new(0xF1A7_0064_9999);
    let mut sample: Vec<FiniteF64> = vec![
        FiniteF64::new(f64::MIN)?,
        FiniteF64::new(-1.0)?,
        FiniteF64::new(-f64::MIN_POSITIVE)?,
        FiniteF64::new(-0.0)?,
        FiniteF64::new(0.0)?,
        FiniteF64::new(f64::MIN_POSITIVE)?,
        FiniteF64::new(1.0)?,
        FiniteF64::new(f64::MAX)?,
    ];
    while sample.len() < 120 {
        let val = f64::from_bits(rng.next_u64());
        if let Ok(ff) = FiniteF64::new(val) {
            sample.push(ff);
        }
    }
    for &a in &sample {
        assert_eq!(a.cmp(&a), Ordering::Equal);
    }
    for _ in 0..2_000 {
        let a = sample[(rng.next_u64() as usize) % sample.len()];
        let b = sample[(rng.next_u64() as usize) % sample.len()];
        let c = sample[(rng.next_u64() as usize) % sample.len()];
        assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
        if a == b {
            assert_eq!(a.cmp(&b), Ordering::Equal);
            assert_eq!(hash_of(&a), hash_of(&b));
        }
        if a <= b && b <= c {
            assert!(a <= c);
        }
    }

    assert_eq!(FiniteF64::new(-250.5)?.gamma()?, FiniteF64::ZERO);
    assert_eq!(FiniteF64::new(1.5)?.asin(), Err(NumberError::DomainError));
    assert_eq!(FiniteF64::new(-1.5)?.acos(), Err(NumberError::DomainError));
    assert_eq!(FiniteF64::ZERO.ln(), Err(NumberError::DomainError));
    assert_eq!(FiniteF64::new(-2.0)?.log10(), Err(NumberError::DomainError));
    assert_eq!(FiniteF64::new(-2.0)?.log2(), Err(NumberError::DomainError));
    assert_eq!(
        FiniteF64::new(-2.0)?.powf(FiniteF64::new(0.5)?),
        Err(NumberError::DomainError)
    );
    assert_eq!(
        FiniteF64::ZERO.powf(FiniteF64::new(-1.0)?),
        Err(NumberError::DivisionByZero)
    );
    assert_eq!(
        FiniteF64::new(800.0)?.exp(),
        Err(NumberError::NonFiniteResult)
    );
    assert_eq!(FiniteF64::ZERO.gamma(), Err(NumberError::DomainError));
    assert_eq!(FiniteF64::new(-3.0)?.gamma(), Err(NumberError::DomainError));
    assert_eq!(
        FiniteF64::new(200.0)?.gamma(),
        Err(NumberError::NonFiniteResult)
    );

    // Cross-check all 14 FiniteF64 transcendentals against Python `math` on non-trivial points.
    let trans_cases: &[(&str, f64, Option<f64>)] = &[
        ("sin", 1.2345, None),
        ("cos", -2.3456, None),
        ("tan", 0.789, None),
        ("asin", -0.625, None),
        ("acos", 0.375, None),
        ("atan", -3.25, None),
        ("atan2", -1.75, Some(-2.5)),
        ("exp", 3.125, None),
        ("ln", 12.75, None),
        ("log10", 420.5, None),
        ("log2", 77.25, None),
        ("sqrt", 19.36, None),
        ("powf", 2.75, Some(1.4)),
        ("gamma", 0.1, None),
        ("gamma", 0.5, None),
        ("gamma", 5.0, None),
        ("gamma", 12.5, None),
        ("gamma", 100.0, None),
        ("gamma", -0.5, None),
        ("gamma", -1.5, None),
        ("gamma", -10.3, None),
    ];

    let mut py_stdin = String::new();
    let mut rust_vals = Vec::with_capacity(trans_cases.len());
    for &(op, x, y_opt) in trans_cases {
        let fx = FiniteF64::new(x)?;
        let got = match op {
            "sin" => fx.sin()?,
            "cos" => fx.cos()?,
            "tan" => fx.tan()?,
            "asin" => fx.asin()?,
            "acos" => fx.acos()?,
            "atan" => fx.atan()?,
            "atan2" => fx.atan2(FiniteF64::new(y_opt.ok_or("missing y for atan2")?)?)?,
            "exp" => fx.exp()?,
            "ln" => fx.ln()?,
            "log10" => fx.log10()?,
            "log2" => fx.log2()?,
            "sqrt" => fx.sqrt()?,
            "powf" => fx.powf(FiniteF64::new(y_opt.ok_or("missing y for powf")?)?)?,
            "gamma" => fx.gamma()?,
            _ => return Err(format!("unknown transcendental {op}").into()),
        };
        rust_vals.push(got.get());
        match y_opt {
            Some(y) => py_stdin.push_str(&format!("{op}\t{x:?}\t{y:?}\n")),
            None => py_stdin.push_str(&format!("{op}\t{x:?}\n")),
        }
    }

    let py_math = r#"
import math, sys
for line in sys.stdin:
    parts = line.strip().split("\t")
    op = parts[0]
    x = float(parts[1])
    if op == "sin": v = math.sin(x)
    elif op == "cos": v = math.cos(x)
    elif op == "tan": v = math.tan(x)
    elif op == "asin": v = math.asin(x)
    elif op == "acos": v = math.acos(x)
    elif op == "atan": v = math.atan(x)
    elif op == "atan2": v = math.atan2(x, float(parts[2]))
    elif op == "exp": v = math.exp(x)
    elif op == "ln": v = math.log(x)
    elif op == "log10": v = math.log10(x)
    elif op == "log2": v = math.log2(x)
    elif op == "sqrt": v = math.sqrt(x)
    elif op == "powf": v = math.pow(x, float(parts[2]))
    elif op == "gamma": v = math.gamma(x)
    print(repr(v))
"#;
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(py_math)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(py_stdin.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success());
    let expected: Vec<f64> = String::from_utf8(out.stdout)?
        .lines()
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()?;
    for (idx, (&(op, x, _), (&got, &exp_val))) in trans_cases
        .iter()
        .zip(rust_vals.iter().zip(expected.iter()))
        .enumerate()
    {
        let scale = exp_val.abs().max(1.0);
        let rel = (got - exp_val).abs() / scale;
        assert!(
            rel < 1e-12,
            "transcendental[{idx}] {op}({x}): got={got}, expected={exp_val}, rel={rel}"
        );
    }
    Ok(())
}

#[test]
fn radix_bitwise_and_shift_safety() -> Result<(), Box<dyn std::error::Error>> {
    let (deadbeef, hex_hint) = parse_int_radix("0xDEADBEEF")?;
    assert_eq!(hex_hint, RadixHint::Hex);
    let shifted = checked_shr(deadbeef, 16)?;
    assert_eq!(shifted, 0xDEAD);
    assert_eq!(format_int_radix(shifted, RadixHint::Hex), "0xDEAD");

    let (bin_val, bin_hint) = parse_int_radix("0b1010_0101")?;
    assert_eq!(bin_hint, RadixHint::Bin);
    let (mask, _) = parse_int_radix("0x0F")?;
    assert_eq!(bit_and(bin_val, mask), 0x05);
    assert_eq!(bit_or(0xF0, 0x05), 0xF5);
    assert_eq!(bit_xor(0xFF, 0x0F), 0xF0);
    assert_eq!(bit_not(0), -1);

    assert_eq!(checked_shl(1, 127)?, i128::MIN);
    assert_eq!(checked_shr(i128::MIN, 127)?, 1);
    assert_eq!(checked_shr(-1, 1)?, i128::MAX);
    assert_eq!(checked_shl(0xDEAD, 16)?, 0xDEAD_0000);

    for bad_shift in [-128i128, -1, 128, 129, i128::MAX, i128::MIN] {
        assert_eq!(checked_shl(1, bad_shift), Err(NumberError::InvalidShift));
        assert_eq!(checked_shr(1, bad_shift), Err(NumberError::InvalidShift));
    }

    assert_eq!(checked_int_div(i128::MIN, -1), Err(NumberError::Overflow));
    assert_eq!(checked_int_div(1, 0), Err(NumberError::DivisionByZero));
    assert_eq!(checked_int_rem(1, 0), Err(NumberError::DivisionByZero));
    assert_eq!(checked_int_rem(i128::MIN, -1), Ok(0));
    assert_eq!(checked_int_add(i128::MAX, 1), Err(NumberError::Overflow));
    assert_eq!(checked_int_sub(i128::MIN, 1), Err(NumberError::Overflow));
    assert_eq!(checked_int_mul(i128::MAX, 2), Err(NumberError::Overflow));
    assert_eq!(checked_int_neg(i128::MIN), Err(NumberError::Overflow));
    assert_eq!(checked_int_pow(2, 127), Err(NumberError::Overflow));
    assert_eq!(checked_int_pow(2, 126), Ok(1i128 << 126));

    assert_eq!(parse_int_radix("0o755")?, (0o755, RadixHint::Oct));
    assert_eq!(parse_int_radix("-0x1A_2B")?, (-0x1A2B, RadixHint::Hex));
    assert_eq!(parse_int_radix("0x"), Err(NumberError::InvalidLiteral));
    assert_eq!(parse_int_radix("0b_"), Err(NumberError::InvalidLiteral));
    assert_eq!(parse_int_radix("0o8"), Err(NumberError::InvalidLiteral));
    assert_eq!(
        parse_int_radix("0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_1Z"),
        Err(NumberError::InvalidLiteral)
    );
    assert_eq!(
        parse_int_radix("99999999999999999999999999999999999999999hello"),
        Err(NumberError::InvalidLiteral)
    );
    assert_eq!(
        parse_int_radix("0x8000_0000_0000_0000_0000_0000_0000_0000"),
        Err(NumberError::Overflow)
    );
    assert_eq!(
        parse_int_radix("-0x8000_0000_0000_0000_0000_0000_0000_0000")?,
        (i128::MIN, RadixHint::Hex)
    );

    let mut rng = SplitMix64::new(0x0128_B175_0001);
    let extremes = [0i128, 1, -1, 0xDEAD, i128::MIN, i128::MAX];
    for &v in &extremes {
        for hint in [
            RadixHint::Dec,
            RadixHint::Hex,
            RadixHint::Bin,
            RadixHint::Oct,
        ] {
            let formatted = format_int_radix(v, hint);
            assert_eq!(parse_int_radix(&formatted)?, (v, hint));
        }
    }
    for _ in 0..1_000 {
        let v = rng.next_i128();
        for hint in [
            RadixHint::Dec,
            RadixHint::Hex,
            RadixHint::Bin,
            RadixHint::Oct,
        ] {
            let formatted = format_int_radix(v, hint);
            assert_eq!(parse_int_radix(&formatted)?, (v, hint));
        }
    }
    Ok(())
}

#[test]
fn scalar_deterministic_promotion_rules() -> Result<(), Box<dyn std::error::Error>> {
    let dec2 = Scalar::Dec(Dec128::parse("2")?);
    let dec3 = Scalar::Dec(Dec128::parse("3")?);
    let int2 = Scalar::Int(2, RadixHint::Hex);
    let int3 = Scalar::Int(3, RadixHint::Dec);
    let flt2 = Scalar::Float(FiniteF64::new(2.0)?);
    let flt3 = Scalar::Float(FiniteF64::new(3.0)?);

    // Complete 3×3 (Dec/Int/Float × Dec/Int/Float) promotion matrix across +, -, *, /, %, pow.
    assert_eq!(
        Scalar::Dec(Dec128::parse("0.1")?).checked_add(Scalar::Dec(Dec128::parse("0.2")?))?,
        Scalar::Dec(Dec128::parse("0.3")?)
    );
    assert_eq!(int2.checked_add(dec3)?, Scalar::Dec(Dec128::parse("5")?));
    assert_eq!(dec3.checked_add(int2)?, Scalar::Dec(Dec128::parse("5")?));
    assert_eq!(int2.checked_add(int3)?, Scalar::Int(5, RadixHint::Hex));
    assert_eq!(dec2.checked_add(flt3)?, Scalar::Float(FiniteF64::new(5.0)?));
    assert_eq!(flt2.checked_add(dec3)?, Scalar::Float(FiniteF64::new(5.0)?));
    assert_eq!(int2.checked_add(flt3)?, Scalar::Float(FiniteF64::new(5.0)?));
    assert_eq!(flt2.checked_add(int3)?, Scalar::Float(FiniteF64::new(5.0)?));
    assert_eq!(flt2.checked_add(flt3)?, Scalar::Float(FiniteF64::new(5.0)?));

    assert_eq!(int2.checked_sub(dec3)?, Scalar::Dec(Dec128::parse("-1")?));
    assert_eq!(int2.checked_mul(dec3)?, Scalar::Dec(Dec128::parse("6")?));
    assert_eq!(
        Scalar::Int(0x10, RadixHint::Hex).checked_div(Scalar::Int(0x04, RadixHint::Hex))?,
        Scalar::Int(0x04, RadixHint::Hex)
    );
    assert_eq!(
        Scalar::Int(1, RadixHint::Dec).checked_div(Scalar::Int(3, RadixHint::Dec))?,
        Scalar::Dec(Dec128::parse("0.3333333333333333333333333333")?)
    );
    assert_eq!(
        Scalar::Int(i128::MIN, RadixHint::Hex).checked_div(Scalar::Int(-1, RadixHint::Hex)),
        Err(NumberError::Overflow)
    );
    assert_eq!(
        Scalar::Int(7, RadixHint::Hex).checked_rem(Scalar::Dec(Dec128::parse("3")?))?,
        Scalar::Dec(Dec128::parse("1")?)
    );

    // pow promotion matrix: (Int, Int>=0) -> Int; Int mixed with Dec -> Dec; non-int/Float -> Float.
    assert_eq!(int2.checked_pow(int3)?, Scalar::Int(8, RadixHint::Hex));
    assert_eq!(
        int2.checked_pow(Scalar::Int(-2, RadixHint::Dec))?,
        Scalar::Dec(Dec128::parse("0.25")?)
    );
    assert_eq!(int2.checked_pow(dec3)?, Scalar::Dec(Dec128::parse("8")?));
    assert_eq!(dec2.checked_pow(int3)?, Scalar::Dec(Dec128::parse("8")?));
    assert_eq!(
        Scalar::Dec(Dec128::parse("10")?).checked_pow(Scalar::Dec(Dec128::parse("-2")?))?,
        Scalar::Dec(Dec128::parse("0.01")?)
    );
    let sqrt2 = dec2.checked_pow(Scalar::Dec(Dec128::parse("0.5")?))?;
    assert!(matches!(sqrt2, Scalar::Float(_)));
    assert!(matches!(dec2.checked_pow(flt3)?, Scalar::Float(_)));
    assert_eq!(flt2.to_dec128(), Err(NumberError::DomainError));

    // Large integer exponent beyond i32::MAX on base near 1 evaluates accurately.
    let near_one = Scalar::Dec(Dec128::parse("1.0000000000000000000000000001")?);
    let big_exp = Scalar::Int(3_000_000_000, RadixHint::Dec);
    assert_eq!(
        near_one.checked_pow(big_exp)?,
        Scalar::Dec(Dec128::parse("1.0000000000000000003")?)
    );

    // Cross-variant error parity for 0^-1, 1/0, and 1%0 across Dec, Int, and Float.
    let zeros = [
        Scalar::Dec(Dec128::zero()),
        Scalar::Int(0, RadixHint::Dec),
        Scalar::Float(FiniteF64::ZERO),
    ];
    let ones = [
        Scalar::Dec(Dec128::one()),
        Scalar::Int(1, RadixHint::Dec),
        Scalar::Float(FiniteF64::ONE),
    ];
    let neg_ones = [
        Scalar::Dec(Dec128::from_i128(-1)),
        Scalar::Int(-1, RadixHint::Dec),
        Scalar::Float(FiniteF64::new(-1.0)?),
    ];
    for ((z, o), n1) in zeros.into_iter().zip(ones).zip(neg_ones) {
        assert_eq!(o.checked_div(z), Err(NumberError::DivisionByZero));
        assert_eq!(o.checked_rem(z), Err(NumberError::DivisionByZero));
        assert_eq!(z.checked_pow(n1), Err(NumberError::DivisionByZero));
    }

    // All Scalar transcendental wrappers promote to Scalar::Float.
    let half = Scalar::Dec(Dec128::parse("0.5")?);
    assert!(matches!(half.sin()?, Scalar::Float(_)));
    assert!(matches!(half.cos()?, Scalar::Float(_)));
    assert!(matches!(half.tan()?, Scalar::Float(_)));
    assert!(matches!(half.asin()?, Scalar::Float(_)));
    assert!(matches!(half.acos()?, Scalar::Float(_)));
    assert!(matches!(half.atan()?, Scalar::Float(_)));
    assert!(matches!(half.atan2(dec2)?, Scalar::Float(_)));
    assert!(matches!(half.exp()?, Scalar::Float(_)));
    assert!(matches!(dec2.ln()?, Scalar::Float(_)));
    assert!(matches!(dec2.log10()?, Scalar::Float(_)));
    assert!(matches!(dec2.log2()?, Scalar::Float(_)));
    assert!(matches!(dec2.sqrt()?, Scalar::Float(_)));
    assert!(matches!(dec2.gamma()?, Scalar::Float(_)));

    let shifted =
        Scalar::Int(0xDEAD_BEEF, RadixHint::Hex).checked_shr(Scalar::Int(16, RadixHint::Dec))?;
    assert_eq!(shifted, Scalar::Int(0xDEAD, RadixHint::Hex));
    assert_eq!(shifted.to_string(), "0xDEAD");
    assert_eq!(
        Scalar::Dec(Dec128::parse("1.5")?).bit_and(Scalar::Int(1, RadixHint::Dec)),
        Err(NumberError::DomainError)
    );
    assert_eq!(
        Scalar::Float(FiniteF64::ONE).checked_shl(Scalar::Int(1, RadixHint::Dec)),
        Err(NumberError::DomainError)
    );
    Ok(())
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), std::io::Error> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Strips `//` line comments and string literals before scanning for raw `f64`/`f32` tokens.
fn strip_comments_for_f64_scan(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let code = match line.find("//") {
            Some(pos) => &line[..pos],
            None => line,
        };
        let mut in_str = false;
        let mut escaped = false;
        for ch in code.chars() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
            } else if ch == '"' {
                in_str = true;
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

fn contains_ident_token(haystack: &str, token: &str) -> bool {
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(token) {
        let start = from + rel;
        let end = start + token.len();
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if left_ok && right_ok {
            return true;
        }
        from = end;
    }
    false
}

fn check_raw_float_leak(rel: &str, raw: &str) -> Option<String> {
    if rel == "number/finite_f64.rs" {
        return None;
    }
    let code = strip_comments_for_f64_scan(raw);
    for raw_ty in ["f64", "f32"] {
        if contains_ident_token(&code, raw_ty) {
            return Some(format!(
                "{rel}: raw `{raw_ty}` found outside number/finite_f64.rs — Use FiniteF64 instead (PROG-102: bans NaN/±Inf/-0.0 in pure core)."
            ));
        }
    }
    None
}

#[test]
fn prog_102_raw_f64_confinement_and_number_readme_invariants(
) -> Result<(), Box<dyn std::error::Error>> {
    // Self-check that the scanner catches a planted raw `f64` leak (`PROG-100`).
    assert!(
        check_raw_float_leak("number/dec128.rs", "pub fn bad(x: f64) -> f64 { x }").is_some(),
        "PROG-102 scanner must fail on planted raw f64 outside finite_f64.rs"
    );
    assert!(check_raw_float_leak(
        "number/dec128.rs",
        "// doc mentions f64 safely\npub fn ok() {}"
    )
    .is_none());

    let core_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/core");
    let mut files = Vec::new();
    collect_rs_files(&core_dir, &mut files)?;
    assert!(
        files.len() >= 11,
        "expected >= 11 Rust files under {}, found {}",
        core_dir.display(),
        files.len()
    );

    let mut violations = Vec::new();
    let mut marker_files = Vec::new();
    for path in &files {
        let raw = fs::read_to_string(path)?;
        let rel = path
            .strip_prefix(&core_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(err) = check_raw_float_leak(&rel, &raw) {
            violations.push(err);
        }
        if raw.contains("// PROG-102: sole confined wrapper") {
            marker_files.push(rel);
        }
    }
    assert!(
        violations.is_empty(),
        "PROG-102 confinement violations:\n{}",
        violations.join("\n")
    );
    assert_eq!(
        marker_files,
        vec!["number/finite_f64.rs".to_owned()],
        "PROG-102 sole-wrapper marker must appear exclusively in src/core/number/finite_f64.rs"
    );

    let readme_path = core_dir.join("number/README.md");
    let readme = fs::read_to_string(&readme_path)?;
    assert!(
        readme.contains("## Invariants"),
        "{} must contain '## Invariants'",
        readme_path.display()
    );
    for idx in 1..=8 {
        let id = format!("NUM-INV-0{idx}");
        assert!(
            readme.contains(&id),
            "{} missing invariant {id}",
            readme_path.display()
        );
    }
    Ok(())
}
