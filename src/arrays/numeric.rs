// SPDX-License-Identifier: AGPL-3.0-only
//! Redis array aggregates use a 64-bit binary significand and the extended
//! exponent range. Integer arithmetic supplies parsing, rounding and formatting
//! without relying on the platform's C floating-point representation.
use std::cmp::Ordering;

const MIN_EXPONENT: i32 = -16445;
const MAX_EXPONENT: i32 = 16320;
const MAX_NUMERIC_BYTES: usize = 5120;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Magnitude(Vec<u32>);

impl Magnitude {
    fn new(value: u64) -> Self {
        let mut result = Self(vec![value as u32, (value >> 32) as u32]);
        result.trim();
        result
    }

    fn trim(&mut self) {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
    }

    fn bits(&self) -> usize {
        self.0.last().map_or(0, |last| {
            (self.0.len() - 1) * 32 + (32 - last.leading_zeros()) as usize
        })
    }

    fn compare(&self, other: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.iter().rev().cmp(other.0.iter().rev()))
    }

    fn multiply(&mut self, value: u32) {
        let mut carry = 0u64;
        for word in &mut self.0 {
            let product = u64::from(*word) * u64::from(value) + carry;
            *word = product as u32;
            carry = product >> 32;
        }
        if carry != 0 {
            self.0.push(carry as u32);
        }
        self.trim();
    }

    fn add_digit(&mut self, digit: u32) {
        let mut carry = u64::from(digit);
        for word in &mut self.0 {
            let sum = u64::from(*word) + carry;
            *word = sum as u32;
            carry = sum >> 32;
            if carry == 0 {
                return;
            }
        }
        if carry != 0 {
            self.0.push(carry as u32);
        }
    }

    fn shift(&self, bits: usize) -> Self {
        if self.0.is_empty() {
            return Self::default();
        }
        let mut words = vec![0; bits / 32];
        let mut carry = 0u64;
        for &word in &self.0 {
            let shifted = (u64::from(word) << (bits % 32)) | carry;
            words.push(shifted as u32);
            carry = shifted >> 32;
        }
        if carry != 0 {
            words.push(carry as u32);
        }
        Self(words)
    }

    fn subtract(&mut self, other: &Self) {
        let mut borrow = 0i64;
        for (index, word) in self.0.iter_mut().enumerate() {
            let value =
                i64::from(*word) - i64::from(other.0.get(index).copied().unwrap_or(0)) - borrow;
            *word = value as u32;
            borrow = i64::from(value < 0);
        }
        debug_assert_eq!(borrow, 0);
        self.trim();
    }

    fn power10(&mut self, exponent: usize) {
        for _ in 0..exponent {
            self.multiply(10);
        }
    }
}

fn divide(mut numerator: Magnitude, denominator: &Magnitude) -> u128 {
    let mut quotient = 0u128;
    while numerator.compare(denominator) != Ordering::Less {
        let mut shift = numerator.bits() - denominator.bits();
        let mut subtraction = denominator.shift(shift);
        if subtraction.compare(&numerator) == Ordering::Greater {
            shift -= 1;
            subtraction = denominator.shift(shift);
        }
        debug_assert!(shift < 128);
        quotient |= 1u128 << shift;
        numerator.subtract(&subtraction);
    }
    let rounding = numerator.shift(1).compare(denominator);
    quotient
        + u128::from(
            rounding == Ordering::Greater || rounding == Ordering::Equal && quotient & 1 != 0,
        )
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Number {
    Finite {
        negative: bool,
        significand: u64,
        exponent: i32,
    },
    Infinity(bool),
    Nan,
}

impl Number {
    pub(super) fn zero() -> Self {
        Self::Finite {
            negative: false,
            significand: 0,
            exponent: 0,
        }
    }

    fn rounded(negative: bool, mut significand: u128, mut exponent: i32) -> Self {
        if significand == 0 {
            return Self::zero();
        }
        let bits = 128 - significand.leading_zeros() as i32;
        let shift = (bits - 64).max(MIN_EXPONENT - exponent).max(0) as u32;
        if shift >= 128 {
            return Self::zero();
        }
        if shift > 0 {
            let quotient = significand >> shift;
            let remainder = significand & ((1u128 << shift) - 1);
            let halfway = 1u128 << (shift - 1);
            significand = quotient
                + u128::from(remainder > halfway || remainder == halfway && quotient & 1 != 0);
            exponent += shift as i32;
        }
        if significand >= 1u128 << 64 {
            significand >>= 1;
            exponent += 1;
        }
        if significand == 0 {
            return Self::zero();
        }
        let left = (significand.leading_zeros() as i32 - 64)
            .min(exponent - MIN_EXPONENT)
            .max(0);
        significand <<= left;
        exponent -= left;
        if exponent > MAX_EXPONENT {
            Self::Infinity(negative)
        } else {
            Self::Finite {
                negative,
                significand: significand as u64,
                exponent,
            }
        }
    }

    fn ratio(negative: bool, mut numerator: Magnitude, mut denominator: Magnitude) -> Option<Self> {
        if numerator.bits() == 0 {
            return Some(Self::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        let mut binary = numerator.bits() as i32 - denominator.bits() as i32;
        let order = if binary >= 0 {
            numerator.compare(&denominator.shift(binary as usize))
        } else {
            numerator.shift((-binary) as usize).compare(&denominator)
        };
        if order == Ordering::Less {
            binary -= 1;
        }
        // Redis accepts nonzero subnormals, but skips overflowing values and
        // values that underflow all the way to zero.
        if !(-16446..=16383).contains(&binary) {
            return None;
        }
        let exponent = (binary - 63).max(MIN_EXPONENT);
        if exponent < 0 {
            numerator = numerator.shift((-exponent) as usize);
        } else {
            denominator = denominator.shift(exponent as usize);
        }
        let rounded = Self::rounded(negative, divide(numerator, &denominator), exponent);
        match rounded {
            Self::Infinity(_) | Self::Finite { significand: 0, .. } => None,
            _ => Some(rounded),
        }
    }

    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= MAX_NUMERIC_BYTES {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let (negative, text) = if let Some(rest) = text.strip_prefix('-') {
            (true, rest)
        } else {
            (false, text.strip_prefix('+').unwrap_or(text))
        };
        if text.eq_ignore_ascii_case("inf") || text.eq_ignore_ascii_case("infinity") {
            return Some(Self::Infinity(negative));
        }
        if let Some(body) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            return Self::hex(body, negative);
        }
        let (body, explicit) = if let Some(at) = text.find(['e', 'E']) {
            (&text[..at], text[at + 1..].parse::<i32>().ok()?)
        } else {
            (text, 0)
        };
        let mut numerator = Magnitude::default();
        let mut fraction = 0i32;
        let mut kept = 0i32;
        let mut dot = false;
        let mut seen = false;
        for byte in body.bytes() {
            if byte == b'.' && !dot {
                dot = true;
                continue;
            }
            if !byte.is_ascii_digit() {
                return None;
            }
            seen = true;
            fraction += i32::from(dot);
            if numerator.bits() == 0 && byte == b'0' {
                continue;
            }
            numerator.multiply(10);
            numerator.add_digit(u32::from(byte - b'0'));
            kept += 1;
        }
        if !seen {
            return None;
        }
        if numerator.bits() == 0 {
            return Some(Self::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        let scale = explicit.checked_sub(fraction)?;
        let magnitude = scale.checked_add(kept)?;
        if !(-4950..=4933).contains(&magnitude) {
            return None;
        }
        let mut denominator = Magnitude::new(1);
        if scale >= 0 {
            numerator.power10(scale as usize);
        } else {
            denominator.power10((-scale) as usize);
        }
        Self::ratio(negative, numerator, denominator)
    }

    fn hex(text: &str, negative: bool) -> Option<Self> {
        let (body, explicit) = if let Some(at) = text.find(['p', 'P']) {
            (&text[..at], text[at + 1..].parse::<i32>().ok()?)
        } else {
            (text, 0)
        };
        let mut numerator = Magnitude::default();
        let mut fraction = 0i32;
        let mut dot = false;
        let mut seen = false;
        for byte in body.bytes() {
            if byte == b'.' && !dot {
                dot = true;
                continue;
            }
            let digit = (byte as char).to_digit(16)?;
            seen = true;
            fraction += i32::from(dot);
            if numerator.bits() == 0 && digit == 0 {
                continue;
            }
            numerator.multiply(16);
            numerator.add_digit(digit);
        }
        if !seen {
            return None;
        }
        if numerator.bits() == 0 {
            return Some(Self::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        let scale = explicit.checked_sub(fraction.checked_mul(4)?)?;
        let magnitude = (numerator.bits() as i32).checked_add(scale)?;
        if !(-16445..=16385).contains(&magnitude) {
            return None;
        }
        let mut denominator = Magnitude::new(1);
        if scale >= 0 {
            numerator = numerator.shift(scale as usize);
        } else {
            denominator = denominator.shift((-scale) as usize);
        }
        Self::ratio(negative, numerator, denominator)
    }

    pub(super) fn add(self, other: Self) -> Self {
        match (self, other) {
            (Self::Nan, _) | (_, Self::Nan) => Self::Nan,
            (Self::Infinity(a), Self::Infinity(b)) if a != b => Self::Nan,
            (value @ Self::Infinity(_), _) | (_, value @ Self::Infinity(_)) => value,
            (
                Self::Finite {
                    negative: na,
                    significand: a,
                    exponent: ea,
                },
                Self::Finite {
                    negative: nb,
                    significand: b,
                    exponent: eb,
                },
            ) => {
                if a == 0 && b == 0 {
                    return Self::Finite {
                        negative: na && nb,
                        significand: 0,
                        exponent: 0,
                    };
                }
                if a == 0 {
                    return other;
                }
                if b == 0 {
                    return self;
                }
                let exponent = ea.max(eb);
                let aligned = |value: u64, source: i32| {
                    let value = u128::from(value) << 3;
                    let shift = (exponent - source) as u32;
                    if shift >= 128 {
                        1
                    } else if shift == 0 {
                        value
                    } else {
                        (value >> shift) | u128::from(value & ((1u128 << shift) - 1) != 0)
                    }
                };
                let a = aligned(a, ea) as i128 * if na { -1 } else { 1 };
                let b = aligned(b, eb) as i128 * if nb { -1 } else { 1 };
                let sum = a + b;
                Self::rounded(sum < 0, sum.unsigned_abs(), exponent - 3)
            }
        }
    }

    pub(super) fn compare(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Infinity(a), Self::Infinity(b)) => b.cmp(&a),
            (Self::Infinity(true), _) | (_, Self::Infinity(false)) => Ordering::Less,
            (Self::Infinity(false), _) | (_, Self::Infinity(true)) => Ordering::Greater,
            (
                Self::Finite {
                    negative: na,
                    significand: a,
                    exponent: ea,
                },
                Self::Finite {
                    negative: nb,
                    significand: b,
                    exponent: eb,
                },
            ) => {
                if a == 0 && b == 0 {
                    return Ordering::Equal;
                }
                if na != nb {
                    return nb.cmp(&na);
                }
                let order = if a == 0 {
                    Ordering::Less
                } else if b == 0 {
                    Ordering::Greater
                } else {
                    ea.cmp(&eb).then_with(|| a.cmp(&b))
                };
                if na {
                    order.reverse()
                } else {
                    order
                }
            }
            _ => Ordering::Equal,
        }
    }

    pub(super) fn integer(self) -> Option<i64> {
        let Self::Finite {
            negative,
            significand,
            exponent,
        } = self
        else {
            return None;
        };
        let magnitude = if exponent >= 0 {
            u128::from(significand).checked_mul(1u128.checked_shl(exponent as u32)?)?
        } else {
            u128::from(significand.checked_shr((-exponent) as u32).unwrap_or(0))
        };
        let signed = if negative {
            -i128::try_from(magnitude).ok()?
        } else {
            i128::try_from(magnitude).ok()?
        };
        i64::try_from(signed).ok()
    }

    pub(super) fn text(self) -> Vec<u8> {
        let (negative, significand, exponent) = match self {
            Self::Infinity(true) => return b"-inf".to_vec(),
            Self::Infinity(false) => return b"inf".to_vec(),
            Self::Nan => return b"nan".to_vec(),
            Self::Finite {
                negative,
                significand,
                exponent,
            } => (negative, significand, exponent),
        };
        if significand == 0 {
            return if negative {
                b"-0".to_vec()
            } else {
                b"0".to_vec()
            };
        }
        let mut numerator = Magnitude::new(significand);
        let mut denominator = Magnitude::new(1);
        if exponent >= 0 {
            numerator = numerator.shift(exponent as usize);
        } else {
            denominator = denominator.shift((-exponent) as usize);
        }
        let mut decimal = ((significand as f64).log10()
            + f64::from(exponent) * std::f64::consts::LOG10_2)
            .floor() as i32;
        let compare_power = |power: i32| {
            let mut n = numerator.clone();
            let mut d = denominator.clone();
            if power >= 0 {
                d.power10(power as usize);
            } else {
                n.power10((-power) as usize);
            }
            n.compare(&d)
        };
        while compare_power(decimal) == Ordering::Less {
            decimal -= 1;
        }
        while compare_power(decimal + 1) != Ordering::Less {
            decimal += 1;
        }
        let scale = 16 - decimal;
        if scale >= 0 {
            numerator.power10(scale as usize);
        } else {
            denominator.power10((-scale) as usize);
        }
        let mut digits = divide(numerator, &denominator);
        if digits == 100_000_000_000_000_000 {
            digits /= 10;
            decimal += 1;
        }
        let digits = digits.to_string();
        let digits = digits.trim_end_matches('0');
        let mut text = if negative {
            String::from("-")
        } else {
            String::new()
        };
        if (-4..17).contains(&decimal) {
            let point = decimal + 1;
            if point <= 0 {
                text.push_str("0.");
                text.extend(std::iter::repeat_n('0', (-point) as usize));
                text.push_str(digits);
            } else if point >= digits.len() as i32 {
                text.push_str(digits);
                text.extend(std::iter::repeat_n('0', point as usize - digits.len()));
            } else {
                text.push_str(&digits[..point as usize]);
                text.push('.');
                text.push_str(&digits[point as usize..]);
            }
        } else {
            text.push(digits.as_bytes()[0] as char);
            if digits.len() > 1 {
                text.push('.');
                text.push_str(&digits[1..]);
            }
            text.push_str(&format!("e{decimal:+03}"));
        }
        text.into_bytes()
    }
}
