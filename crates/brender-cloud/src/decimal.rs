use std::cmp::Ordering;
use std::fmt::Write as _;

const DECIMALS: usize = 40;
const BASE: u64 = 1_000_000_000;
const LIMB_DIGITS: usize = 9;
const MAX_EXPONENT: i64 = 100;
const MAX_SCALED_DIGITS: usize = 200;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FixedDecimal {
    negative: bool,
    limbs: Vec<u32>,
}

impl FixedDecimal {
    #[must_use]
    pub fn zero() -> Self {
        Self {
            negative: false,
            limbs: Vec::new(),
        }
    }

    #[must_use]
    pub fn is_positive(&self) -> bool {
        !self.negative && !self.limbs.is_empty()
    }

    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty decimal value");
        }
        let (negative, unsigned) = match trimmed.as_bytes().first() {
            Some(b'-') => (true, trimmed.get(1..).unwrap_or("")),
            Some(b'+') => (false, trimmed.get(1..).unwrap_or("")),
            _ => (false, trimmed),
        };
        let (mantissa, exp) = split_exponent(unsigned)?;
        let (digits, frac_digits) = parse_mantissa(mantissa)?;
        let shift = exp
            .checked_sub(i64::try_from(frac_digits).map_err(|_| "exponent overflow")?)
            .and_then(|v| v.checked_add(i64::try_from(DECIMALS).ok()?))
            .ok_or("exponent overflow")?;
        let scaled = scale_digits(&digits, shift)?;
        let limbs = digits_to_limbs(&scaled)?;
        let mut out = Self { negative, limbs };
        out.normalize();
        Ok(out)
    }

    #[must_use]
    pub fn add(&self, other: &Self) -> Self {
        if self.negative == other.negative {
            let mut out = Self {
                negative: self.negative,
                limbs: add_limbs(&self.limbs, &other.limbs),
            };
            out.normalize();
            return out;
        }
        match cmp_limbs(&self.limbs, &other.limbs) {
            Ordering::Equal => Self::zero(),
            Ordering::Greater => {
                let mut out = Self {
                    negative: self.negative,
                    limbs: sub_limbs(&self.limbs, &other.limbs),
                };
                out.normalize();
                out
            }
            Ordering::Less => {
                let mut out = Self {
                    negative: other.negative,
                    limbs: sub_limbs(&other.limbs, &self.limbs),
                };
                out.normalize();
                out
            }
        }
    }

    #[must_use]
    pub fn format_trimmed(&self) -> String {
        if self.limbs.is_empty() {
            return "0".into();
        }
        let mut raw = limbs_to_digits(&self.limbs);
        if raw.len() <= DECIMALS {
            let pad = DECIMALS + 1 - raw.len();
            let mut padded = String::with_capacity(DECIMALS + 1);
            for _ in 0..pad {
                padded.push('0');
            }
            padded.push_str(&raw);
            raw = padded;
        }
        let split = raw.len() - DECIMALS;
        let whole = raw.get(..split).unwrap_or("0");
        let frac = raw.get(split..).unwrap_or("").trim_end_matches('0');
        let mut out = String::new();
        if self.negative {
            out.push('-');
        }
        out.push_str(whole);
        if !frac.is_empty() {
            out.push('.');
            out.push_str(frac);
        }
        if matches!(out.as_str(), "" | "-" | "-0") {
            "0".into()
        } else {
            out
        }
    }

    #[must_use]
    pub fn ratio_to_nano_usd(&self, per_usd: &Self) -> Option<i64> {
        if per_usd.limbs.is_empty() || per_usd.negative {
            return None;
        }
        if self.limbs.is_empty() {
            return Some(0);
        }
        let mut numer = Vec::with_capacity(self.limbs.len() + 1);
        numer.push(0u32);
        numer.extend_from_slice(&self.limbs);
        let (quot, rem) = div_mod_limbs(&numer, &per_usd.limbs)?;
        let mut val = limbs_to_u128(&quot)?;
        let twice_rem = add_limbs(&rem, &rem);
        let round_up = match cmp_limbs(&twice_rem, &per_usd.limbs) {
            Ordering::Greater => true,
            Ordering::Equal => val % 2 == 1,
            Ordering::Less => false,
        };
        if round_up {
            val = val.checked_add(1)?;
        }
        if self.negative {
            i64::try_from(val).ok().and_then(i64::checked_neg)
        } else {
            i64::try_from(val).ok()
        }
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.limbs.is_empty() {
            self.negative = false;
        }
    }
}

fn split_exponent(text: &str) -> Result<(&str, i64), &'static str> {
    let Some(idx) = text.find(['e', 'E']) else {
        return Ok((text, 0));
    };
    let mantissa = text.get(..idx).ok_or("invalid mantissa")?;
    let exp_str = text.get(idx + 1..).ok_or("invalid exponent")?;
    let exp = exp_str.parse::<i64>().map_err(|_| "invalid exponent")?;
    if !(-MAX_EXPONENT..=MAX_EXPONENT).contains(&exp) {
        return Err("exponent out of range");
    }
    Ok((mantissa, exp))
}

fn parse_mantissa(mantissa: &str) -> Result<(Vec<u8>, usize), &'static str> {
    if mantissa.is_empty() {
        return Err("empty mantissa");
    }
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((a, b)) => (a, b),
        None => (mantissa, ""),
    };
    if frac_part.contains('.') || (int_part.is_empty() && frac_part.is_empty()) {
        return Err("invalid decimal syntax");
    }
    let mut digits = Vec::with_capacity(int_part.len() + frac_part.len());
    for byte in int_part.bytes().chain(frac_part.bytes()) {
        if !byte.is_ascii_digit() {
            return Err("invalid digit in decimal");
        }
        digits.push(byte - b'0');
    }
    Ok((digits, frac_part.len()))
}

fn scale_digits(digits: &[u8], shift: i64) -> Result<Vec<u8>, &'static str> {
    let first_nonzero = digits.iter().position(|&d| d != 0);
    let Some(start) = first_nonzero else {
        return Ok(Vec::new());
    };
    let sig = digits.get(start..).unwrap_or(&[]);
    if shift >= 0 {
        let zeros = usize::try_from(shift).map_err(|_| "scale overflow")?;
        let total = sig.len().checked_add(zeros).ok_or("scale overflow")?;
        if total > MAX_SCALED_DIGITS {
            return Err("decimal magnitude out of range");
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(sig);
        out.resize(total, 0);
        return Ok(out);
    }
    let drop_count = usize::try_from(shift.unsigned_abs()).map_err(|_| "scale overflow")?;
    if drop_count > sig.len() {
        return Ok(Vec::new());
    }
    let keep = sig.len() - drop_count;
    if keep > MAX_SCALED_DIGITS {
        return Err("decimal magnitude out of range");
    }
    let mut out = sig.get(..keep).unwrap_or(&[]).to_vec();
    let dropped = sig.get(keep..).unwrap_or(&[]);
    let first_dropped = dropped.first().copied().unwrap_or(0);
    let rest_nonzero = dropped.get(1..).unwrap_or(&[]).iter().any(|&d| d != 0);
    let last_odd = out.last().copied().unwrap_or(0) % 2 == 1;
    let round_up = first_dropped > 5 || (first_dropped == 5 && (rest_nonzero || last_odd));
    if round_up {
        increment_digits(&mut out);
        if out.len() > MAX_SCALED_DIGITS {
            return Err("decimal magnitude out of range");
        }
    }
    Ok(out)
}

fn increment_digits(digits: &mut Vec<u8>) {
    let mut carry = 1u8;
    for digit in digits.iter_mut().rev() {
        let sum = *digit + carry;
        if sum >= 10 {
            *digit = sum - 10;
            carry = 1;
        } else {
            *digit = sum;
            carry = 0;
            break;
        }
    }
    if carry > 0 {
        digits.insert(0, carry);
    }
}

fn digits_to_limbs(digits: &[u8]) -> Result<Vec<u32>, &'static str> {
    if digits.is_empty() {
        return Ok(Vec::new());
    }
    let mut limbs = Vec::with_capacity(digits.len().div_ceil(LIMB_DIGITS));
    let mut end = digits.len();
    while end > 0 {
        let start = end.saturating_sub(LIMB_DIGITS);
        let mut val = 0u32;
        for &digit in digits.get(start..end).ok_or("digit slice")? {
            val = val * 10 + u32::from(digit);
        }
        limbs.push(val);
        end = start;
    }
    Ok(limbs)
}

fn limbs_to_digits(limbs: &[u32]) -> String {
    let Some((&most_sig, rest)) = limbs.split_last() else {
        return "0".into();
    };
    let mut out = String::with_capacity(limbs.len() * LIMB_DIGITS);
    let _ = write!(out, "{most_sig}");
    for &limb in rest.iter().rev() {
        let _ = write!(out, "{limb:09}");
    }
    out
}

fn cmp_limbs(a: &[u32], b: &[u32]) -> Ordering {
    match a.len().cmp(&b.len()) {
        Ordering::Equal => {
            for (x, y) in a.iter().rev().zip(b.iter().rev()) {
                match x.cmp(y) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            }
            Ordering::Equal
        }
        ord => ord,
    }
}

fn add_limbs(a: &[u32], b: &[u32]) -> Vec<u32> {
    let len = a.len().max(b.len());
    let mut out = Vec::with_capacity(len + 1);
    let mut carry = 0u64;
    for idx in 0..len {
        let av = u64::from(a.get(idx).copied().unwrap_or(0));
        let bv = u64::from(b.get(idx).copied().unwrap_or(0));
        let sum = av + bv + carry;
        let digit = sum % BASE;
        carry = sum / BASE;
        out.push(u32::try_from(digit).unwrap_or(0));
    }
    if carry > 0 {
        out.push(u32::try_from(carry).unwrap_or(0));
    }
    out
}

fn sub_limbs(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for idx in 0..a.len() {
        let av = i64::from(a.get(idx).copied().unwrap_or(0));
        let bv = i64::from(b.get(idx).copied().unwrap_or(0));
        let mut diff = av - bv - borrow;
        if diff < 0 {
            diff += i64::try_from(BASE).unwrap_or(1_000_000_000);
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(u32::try_from(diff).unwrap_or(0));
    }
    out
}

fn limbs_to_u128(limbs: &[u32]) -> Option<u128> {
    let mut acc = 0u128;
    for &limb in limbs.iter().rev() {
        acc = acc
            .checked_mul(u128::from(BASE))?
            .checked_add(u128::from(limb))?;
    }
    Some(acc)
}

fn mul_limb_scalar(a: &[u32], k: u64) -> Vec<u32> {
    if k == 0 || a.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(a.len() + 1);
    let mut carry = 0u64;
    for &limb in a {
        let prod = u64::from(limb) * k + carry;
        out.push(u32::try_from(prod % BASE).unwrap_or(0));
        carry = prod / BASE;
    }
    if carry > 0 {
        out.push(u32::try_from(carry).unwrap_or(0));
    }
    out
}

fn div_mod_limbs(numer: &[u32], denom: &[u32]) -> Option<(Vec<u32>, Vec<u32>)> {
    if denom.is_empty() {
        return None;
    }
    let mut rem: Vec<u32> = Vec::new();
    let mut quot = vec![0u32; numer.len()];
    for idx in (0..numer.len()).rev() {
        let limb = *numer.get(idx)?;
        rem.insert(0, limb);
        while rem.last() == Some(&0) {
            rem.pop();
        }
        let digit = find_quot_limb(&rem, denom);
        if digit > 0 {
            let sub = mul_limb_scalar(denom, u64::from(digit));
            rem = sub_limbs(&rem, &sub);
            while rem.last() == Some(&0) {
                rem.pop();
            }
        }
        if let Some(slot) = quot.get_mut(idx) {
            *slot = digit;
        }
    }
    while quot.last() == Some(&0) {
        quot.pop();
    }
    Some((quot, rem))
}

fn find_quot_limb(rem: &[u32], denom: &[u32]) -> u32 {
    if cmp_limbs(rem, denom) == Ordering::Less {
        return 0;
    }
    let mut lo = 1u64;
    let mut hi = BASE - 1;
    let mut best = 0u64;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let prod = mul_limb_scalar(denom, mid);
        match cmp_limbs(&prod, rem) {
            Ordering::Less | Ordering::Equal => {
                best = mid;
                lo = mid + 1;
            }
            Ordering::Greater => {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
    }
    u32::try_from(best).unwrap_or(0)
}
