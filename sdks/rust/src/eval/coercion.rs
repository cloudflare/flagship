//! ECMAScript-compatible value coercion for local flag evaluation.
//!
//! Follows Flagship's exact stringification (using `ryu-js` for ES262
//! `Number::toString` / `String(value)`), numeric coercion (`Number(value)` with
//! blank strings as `NaN`), and V8-compatible ECMAScript ISO-8601 Date Time String
//! Format parsing (treating no-offset local times as UTC).
//!
//! Date parsing intentionally implements only the standardized ECMAScript ISO-8601
//! Date Time String Format (`parse_iso_millis`); implementation-defined legacy V8
//! fallback date strings (such as `"Jun 1 2023"` or 2-digit-year heuristics) are
//! intentionally not emulated.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;

use super::Value;
use super::context::ResolvedAttr;
use super::value::MAX_JSON_DEPTH;

/// Maximum exact integer magnitude in IEEE-754 `f64` (`2^53 - 1`).
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
/// ECMAScript `TimeClip` maximum epoch millisecond magnitude (`±8.64e15` ms).
const MAX_ES_TIME_MS: i64 = 8_640_000_000_000_000;

/// Inline single-entry pointer cache with lazy `HashMap` overflow.
///
/// Single-condition and single-attribute evaluations (the common case) avoid allocating
/// a `HashMap` entirely while still deduplicating repeated coercions of the same borrowed
/// string attribute across multiple rules or conditions.
struct SmallPtrCache<V> {
    first: Option<((*const u8, usize), V)>,
    overflow: Option<HashMap<(*const u8, usize), V>>,
}

impl<V> Default for SmallPtrCache<V> {
    fn default() -> Self {
        Self {
            first: None,
            overflow: None,
        }
    }
}

impl<V: Copy> SmallPtrCache<V> {
    fn get_or_insert_with(&mut self, value: &str, compute: impl FnOnce(&str) -> V) -> V {
        let key = (value.as_ptr(), value.len());
        if let Some((first_key, first_val)) = self.first {
            if first_key == key {
                return first_val;
            }
            let map = self.overflow.get_or_insert_with(HashMap::new);
            if let Some(&cached) = map.get(&key) {
                return cached;
            }
            let computed = compute(value);
            map.insert(key, computed);
            computed
        } else {
            let computed = compute(value);
            self.first = Some((key, computed));
            computed
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.overflow.as_ref().map_or(0, HashMap::len)
    }
}

/// Per-evaluation coercion cache keyed by borrowed string slice address and length.
///
/// Entries are only inserted for [`ResolvedAttr::Str`] and [`ResolvedAttr::Borrowed`]
/// string values whose storage outlives the evaluation call unchanged.
#[derive(Default)]
pub(super) struct CoercionCache {
    numbers: SmallPtrCache<f64>,
    dates: SmallPtrCache<Option<i64>>,
}

impl CoercionCache {
    fn number_borrowed(&mut self, value: &str) -> f64 {
        self.numbers.get_or_insert_with(value, js_number_string)
    }

    fn date_borrowed(&mut self, value: &str) -> Option<i64> {
        self.dates.get_or_insert_with(value, parse_iso_millis)
    }

    /// Compares a resolved context attribute against a pre-compiled ordering target.
    pub(super) fn compare_with_target(
        &mut self,
        actual: ResolvedAttr<'_>,
        target: &OrderingTarget,
    ) -> Option<Ordering> {
        if !target.is_scalar {
            return None;
        }

        match actual {
            ResolvedAttr::Null => None,
            ResolvedAttr::Bool(b) => {
                let num = if b { 1.0 } else { 0.0 };
                num.partial_cmp(&target.number)
            }
            ResolvedAttr::Int(i) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "ECMAScript represents all numbers as IEEE-754 f64"
                )]
                let num = i as f64;
                num.partial_cmp(&target.number)
            }
            ResolvedAttr::Float(f) => f.partial_cmp(&target.number),
            ResolvedAttr::Str(s) => {
                if target.is_iso_shape
                    && let Some(actual_millis) = self.date_borrowed(s)
                {
                    return Some(actual_millis.cmp(&target.iso_millis?));
                }
                self.number_borrowed(s).partial_cmp(&target.number)
            }
            ResolvedAttr::TransientStr(s) => {
                if target.is_iso_shape
                    && let Some(actual_millis) = parse_iso_millis(s)
                {
                    return Some(actual_millis.cmp(&target.iso_millis?));
                }
                js_number_string(s).partial_cmp(&target.number)
            }
            ResolvedAttr::Borrowed(value) => {
                if !is_scalar(value) {
                    return None;
                }
                if target.is_iso_shape
                    && let Value::String(s) = value
                    && let Some(actual_millis) = self.date_borrowed(s)
                {
                    return Some(actual_millis.cmp(&target.iso_millis?));
                }
                let actual_num = match value {
                    Value::String(s) => self.number_borrowed(s),
                    _ => js_number(value),
                };
                actual_num.partial_cmp(&target.number)
            }
            ResolvedAttr::Transient(value) => {
                if !is_scalar(value) {
                    return None;
                }
                if target.is_iso_shape
                    && let Value::String(s) = value
                    && let Some(actual_millis) = parse_iso_millis(s)
                {
                    return Some(actual_millis.cmp(&target.iso_millis?));
                }
                js_number(value).partial_cmp(&target.number)
            }
        }
    }
}

/// Pre-compiled representation of an ordering operator's target value.
#[derive(Debug, Clone, Copy)]
pub(super) struct OrderingTarget {
    pub(super) is_scalar: bool,
    pub(super) is_iso_shape: bool,
    pub(super) iso_millis: Option<i64>,
    pub(super) number: f64,
}

impl PartialEq for OrderingTarget {
    fn eq(&self, other: &Self) -> bool {
        self.is_scalar == other.is_scalar
            && self.is_iso_shape == other.is_iso_shape
            && self.iso_millis == other.iso_millis
            && ((self.number.is_nan() && other.number.is_nan())
                || self.number.to_bits() == other.number.to_bits())
    }
}

impl OrderingTarget {
    pub(super) fn compile(target: &serde_json::Value) -> Self {
        let is_scalar = is_json_scalar(target);
        let (is_iso_shape, iso_millis) = match target.as_str() {
            Some(s) if is_iso_target(s) => (true, parse_iso_millis(s)),
            _ => (false, None),
        };
        let number = js_number_json(target);

        Self {
            is_scalar,
            is_iso_shape,
            iso_millis,
            number,
        }
    }
}

/// Returns `true` if `value` is a scalar (`Bool`, `Int`, `Float`, or `String` — not `Null`).
#[must_use]
pub(super) const fn is_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_)
    )
}

/// Returns `true` if `value` is `Null` or a scalar.
#[cfg(test)]
#[must_use]
const fn is_primitive(value: &Value) -> bool {
    value.is_null() || is_scalar(value)
}

/// Returns `true` if a `serde_json::Value` is a scalar (`Bool`, `Number`, or `String`).
#[must_use]
pub(super) const fn is_json_scalar(value: &serde_json::Value) -> bool {
    matches!(
        value,
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) | serde_json::Value::String(_)
    )
}

/// Returns `true` if a `serde_json::Value` is `Null` or a scalar.
#[must_use]
pub(super) const fn is_json_primitive(value: &serde_json::Value) -> bool {
    matches!(value, serde_json::Value::Null) || is_json_scalar(value)
}

/// Fixed-capacity stack-allocated ASCII formatting buffer (zero heap allocations, zero unsafe).
pub(super) struct StackAsciiBuf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> StackAsciiBuf<N> {
    const fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    fn push_str(&mut self, s: &str) {
        let src = s.as_bytes();
        let end = self.len.saturating_add(src.len());
        if let Some(dst) = self.bytes.get_mut(self.len..end) {
            dst.copy_from_slice(src);
            self.len = end;
        }
    }

    fn make_ascii_lowercase(&mut self) {
        if let Some(slice) = self.bytes.get_mut(..self.len) {
            slice.make_ascii_lowercase();
        }
    }

    fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    pub(super) fn as_str(&self) -> &str {
        std::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl<const N: usize> std::fmt::Write for StackAsciiBuf<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let src = s.as_bytes();
        let end = self.len.saturating_add(src.len());
        let Some(dst) = self.bytes.get_mut(self.len..end) else {
            return Err(std::fmt::Error);
        };
        dst.copy_from_slice(src);
        self.len = end;
        Ok(())
    }
}

/// Formats an `f64` identically to ECMAScript `Number::toString(x, 10)` (ES262 6.1.6.1.20)
/// into a stack buffer with zero heap allocations using `ryu-js`.
fn format_js_number(number: f64) -> StackAsciiBuf<32> {
    let mut ryu_buf = ryu_js::Buffer::new();
    let formatted = ryu_buf.format(number);
    let mut out = StackAsciiBuf::<32>::new();
    out.push_str(formatted);
    out
}

/// Formats an `f64` identically to ECMAScript `Number::toString(x, 10)` (ES262 6.1.6.1.20).
#[must_use]
pub(super) fn js_string_f64(number: f64) -> String {
    format_js_number(number).as_str().to_owned()
}

/// Returns the exact UTF-8 byte length of [`js_string_f64`] without allocating.
#[must_use]
pub(super) fn js_string_f64_len(number: f64) -> usize {
    format_js_number(number).len
}

/// Formats an `i64` identically to ECMAScript `Number::toString(x, 10)` into a stack buffer
/// with zero heap allocations.
fn format_js_i64_buf(value: i64) -> StackAsciiBuf<32> {
    if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        let mut out = StackAsciiBuf::<32>::new();
        let _ = write!(out, "{value}");
        out
    } else {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ECMAScript represents all numbers as IEEE-754 f64"
        )]
        let as_float = value as f64;
        format_js_number(as_float)
    }
}

/// Zero-allocation JS stringification result for scalars (`Null`, `Bool`, `Int`, `Float`, `Str`),
/// falling back to heap `String` only for array stringification or non-ASCII case folding.
pub(super) enum JsString<'a> {
    Borrowed(&'a str),
    Inline(StackAsciiBuf<32>),
    Owned(String),
}

impl JsString<'_> {
    #[inline]
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Inline(buf) => buf.as_str(),
            Self::Owned(s) => s.as_str(),
        }
    }
}

fn js_string_i64(value: i64) -> String {
    format_js_i64_buf(value).as_str().to_owned()
}

fn json_number_to_f64(number: &serde_json::Number) -> f64 {
    if let Some(value) = number.as_f64() {
        return value;
    }

    if number.to_string().starts_with('-') {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    }
}

fn js_string_array(values: &[Value], depth: usize) -> String {
    if depth > MAX_JSON_DEPTH {
        return String::new();
    }
    let mut result = String::new();
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            result.push(',');
        }
        if !value.is_null() {
            result.push_str(js_string_bounded(value, depth + 1).as_ref());
        }
    }
    result
}

fn js_string_json_array(values: &[serde_json::Value], depth: usize) -> String {
    if depth > MAX_JSON_DEPTH {
        return String::new();
    }
    let mut result = String::new();
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            result.push(',');
        }
        if !value.is_null() {
            result.push_str(js_string_json_bounded(value, depth + 1).as_ref());
        }
    }
    result
}

fn js_string_bounded(value: &Value, depth: usize) -> Cow<'_, str> {
    match value {
        Value::Null => Cow::Borrowed("null"),
        Value::Bool(true) => Cow::Borrowed("true"),
        Value::Bool(false) => Cow::Borrowed("false"),
        Value::Int(i) => Cow::Owned(js_string_i64(*i)),
        Value::Float(f) => Cow::Owned(js_string_f64(*f)),
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Array(items) => Cow::Owned(js_string_array(items, depth)),
        Value::Object(_) => Cow::Borrowed("[object Object]"),
    }
}

fn js_string_json_bounded(value: &serde_json::Value, depth: usize) -> Cow<'_, str> {
    match value {
        serde_json::Value::Null => Cow::Borrowed("null"),
        serde_json::Value::Bool(true) => Cow::Borrowed("true"),
        serde_json::Value::Bool(false) => Cow::Borrowed("false"),
        serde_json::Value::Number(n) => Cow::Owned(js_string_f64(json_number_to_f64(n))),
        serde_json::Value::String(s) => Cow::Borrowed(s.as_str()),
        serde_json::Value::Array(items) => Cow::Owned(js_string_json_array(items, depth)),
        serde_json::Value::Object(_) => Cow::Borrowed("[object Object]"),
    }
}

/// Converts a [`Value`] like JavaScript `String(value)`.
#[cfg(test)]
#[must_use]
pub(super) fn js_string(value: &Value) -> Cow<'_, str> {
    js_string_bounded(value, 0)
}

/// Converts a [`Value`] like JavaScript `String(value)` without heap allocation
/// for `Null`, `Bool`, `Int`, `Float`, `String`, and `Object`.
#[must_use]
pub(super) fn js_string_inline(value: &Value) -> JsString<'_> {
    match value {
        Value::Null => JsString::Borrowed("null"),
        Value::Bool(true) => JsString::Borrowed("true"),
        Value::Bool(false) => JsString::Borrowed("false"),
        Value::Int(i) => JsString::Inline(format_js_i64_buf(*i)),
        Value::Float(f) => JsString::Inline(format_js_number(*f)),
        Value::String(s) => JsString::Borrowed(s.as_str()),
        Value::Array(items) => JsString::Owned(js_string_array(items, 0)),
        Value::Object(_) => JsString::Borrowed("[object Object]"),
    }
}

/// Converts a [`serde_json::Value`] like JavaScript `String(value)`.
#[must_use]
pub(super) fn js_string_json(value: &serde_json::Value) -> Cow<'_, str> {
    js_string_json_bounded(value, 0)
}

/// Converts a [`ResolvedAttr`] like JavaScript `String(value)` without heap allocation
/// for scalars (`Null`, `Bool`, `Int`, `Float`, `Str`, `TransientStr`).
#[must_use]
pub(super) fn js_string_attr(attr: ResolvedAttr<'_>) -> JsString<'_> {
    match attr {
        ResolvedAttr::Null => JsString::Borrowed("null"),
        ResolvedAttr::Bool(true) => JsString::Borrowed("true"),
        ResolvedAttr::Bool(false) => JsString::Borrowed("false"),
        ResolvedAttr::Int(i) => JsString::Inline(format_js_i64_buf(i)),
        ResolvedAttr::Float(f) => JsString::Inline(format_js_number(f)),
        ResolvedAttr::Str(s) | ResolvedAttr::TransientStr(s) => JsString::Borrowed(s),
        ResolvedAttr::Borrowed(v) | ResolvedAttr::Transient(v) => js_string_inline(v),
    }
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}' | '\u{000B}' | '\u{000C}' | '\u{0020}' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
                | '\n'
                | '\r'
    )
}

fn trim_js_whitespace(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

fn is_decimal_number(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let mut integer_digits = 0_usize;

    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        integer_digits += 1;
        index += 1;
    }

    let mut fractional_digits = 0_usize;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            fractional_digits += 1;
            index += 1;
        }
    }

    if integer_digits + fractional_digits == 0 {
        return false;
    }

    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }

        let exponent_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == exponent_start {
            return false;
        }
    }

    index == bytes.len()
}

const fn radix_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "caller guarantees significand has at most 53 significant bits"
)]
const fn exact_significand_to_f64(significand: u64) -> f64 {
    significand as f64
}

fn parse_radix_number(digits: &[u8], radix: u8) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }

    let bits_per_digit: usize = match radix {
        2 => 1,
        8 => 3,
        16 => 4,
        _ => return None,
    };

    let mut first_nonzero = None;
    for (index, &byte) in digits.iter().enumerate() {
        let digit = radix_digit(byte)?;
        if digit >= radix {
            return None;
        }
        if digit != 0 && first_nonzero.is_none() {
            first_nonzero = Some((index, digit));
        }
    }

    let Some((first_nonzero, first_digit)) = first_nonzero else {
        return Some(0.0);
    };

    let first_digit_bits = u8::BITS - first_digit.leading_zeros();
    let remaining_digits = digits.len().saturating_sub(first_nonzero + 1);
    let bit_length = remaining_digits
        .saturating_mul(bits_per_digit)
        .saturating_add(first_digit_bits as usize);

    let mut significand = 0_u64;
    let mut significant_bits = 0_usize;
    let mut halfway = false;
    let mut sticky = false;
    let mut seen_first_bit = false;

    for &byte in digits.get(first_nonzero..)? {
        let digit = radix_digit(byte)?;
        for bit_index in (0..bits_per_digit).rev() {
            let bit = (digit >> bit_index) & 1;
            if !seen_first_bit {
                if bit == 0 {
                    continue;
                }
                seen_first_bit = true;
            }

            match significant_bits.cmp(&53) {
                Ordering::Less => {
                    significand = (significand << 1) | u64::from(bit);
                    significant_bits += 1;
                }
                Ordering::Equal => {
                    halfway = bit != 0;
                    significant_bits += 1;
                }
                Ordering::Greater => sticky |= bit != 0,
            }
        }
    }

    if bit_length <= 53 {
        return Some(exact_significand_to_f64(significand));
    }

    let round_up = halfway && (sticky || significand & 1 != 0);
    if round_up {
        significand += 1;
    }

    let rounded_bit_length = bit_length.saturating_add(usize::from(significand == 1 << 53));
    if significand == 1 << 53 {
        significand >>= 1;
    }
    if rounded_bit_length > 1_024 {
        return Some(f64::INFINITY);
    }

    let exponent = i32::try_from(rounded_bit_length - 53).ok()?;

    Some(exact_significand_to_f64(significand) * 2.0_f64.powi(exponent))
}

enum PrefixedNumber {
    NotPrefixed,
    Invalid,
    Value(f64),
}

fn parse_prefixed_number(value: &str) -> PrefixedNumber {
    let bytes = value.as_bytes();
    let (radix, rest) = match bytes {
        [b'0', b'x' | b'X', rest @ ..] => (16, rest),
        [b'0', b'o' | b'O', rest @ ..] => (8, rest),
        [b'0', b'b' | b'B', rest @ ..] => (2, rest),
        _ => return PrefixedNumber::NotPrefixed,
    };

    parse_radix_number(rest, radix).map_or(PrefixedNumber::Invalid, PrefixedNumber::Value)
}

/// JavaScript `Number(string)`, except blank/whitespace-only strings produce `NaN`.
#[must_use]
pub(super) fn js_number_string(value: &str) -> f64 {
    let value = trim_js_whitespace(value);
    if value.is_empty() {
        return f64::NAN;
    }

    match value {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }

    match parse_prefixed_number(value) {
        PrefixedNumber::Value(number) => return number,
        PrefixedNumber::Invalid => return f64::NAN,
        PrefixedNumber::NotPrefixed => {}
    }

    if !is_decimal_number(value) {
        return f64::NAN;
    }

    value.parse().unwrap_or(f64::NAN)
}

/// ECMAScript number coercion for [`Value`], with null, arrays, objects, and blank strings as `NaN`.
#[must_use]
pub(super) fn js_number(value: &Value) -> f64 {
    match value {
        Value::Bool(true) => 1.0,
        Value::Bool(false) => 0.0,
        Value::Int(i) => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "ECMAScript represents all numbers as IEEE-754 f64"
            )]
            let as_float = *i as f64;
            as_float
        }
        Value::Float(f) => *f,
        Value::String(s) => js_number_string(s),
        Value::Null | Value::Array(_) | Value::Object(_) => f64::NAN,
    }
}

/// ECMAScript number coercion for [`serde_json::Value`].
#[must_use]
pub(super) fn js_number_json(value: &serde_json::Value) -> f64 {
    match value {
        serde_json::Value::Bool(true) => 1.0,
        serde_json::Value::Bool(false) => 0.0,
        serde_json::Value::Number(n) => json_number_to_f64(n),
        serde_json::Value::String(s) => js_number_string(s),
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            f64::NAN
        }
    }
}

/// Returns `true` if `value` matches Flagship's ISO-8601 target regex that selects date mode.
#[must_use]
pub(super) fn is_iso_target(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return false;
    }

    let fixed_digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    if fixed_digits
        .iter()
        .any(|&idx| !bytes.get(idx).is_some_and(u8::is_ascii_digit))
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || bytes.get(10) != Some(&b'T')
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return false;
    }

    let mut suffix = 19;
    if bytes.get(suffix) == Some(&b'.') {
        suffix += 1;
        let fraction_start = suffix;
        while bytes.get(suffix).is_some_and(u8::is_ascii_digit) {
            suffix += 1;
        }
        if suffix == fraction_start {
            return false;
        }
    }

    let Some(tz) = bytes.get(suffix..) else {
        return false;
    };

    match tz {
        b"Z" => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            h1.is_ascii_digit() && h2.is_ascii_digit() && m1.is_ascii_digit() && m2.is_ascii_digit()
        }
        _ => false,
    }
}

fn parse_two_digits(bytes: &[u8], index: usize) -> Option<i64> {
    let d1 = *bytes.get(index)?;
    let d2 = *bytes.get(index.checked_add(1)?)?;
    if !d1.is_ascii_digit() || !d2.is_ascii_digit() {
        return None;
    }
    Some(i64::from(d1 - b'0') * 10 + i64::from(d2 - b'0'))
}

fn parse_n_digits(bytes: &[u8], start: usize, count: usize) -> Option<i64> {
    let end = start.checked_add(count)?;
    let slice = bytes.get(start..end)?;
    let mut acc = 0_i64;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + i64::from(b - b'0');
    }
    Some(acc)
}

// Howard Hinnant's civil-date conversion shifted to the Unix epoch.
// Because `day` enters linearly as `day - 1`, out-of-month days in `1..=31` (such as
// `2023-02-30`) naturally roll forward into the next month (`2023-03-02`), matching V8's `MakeDay`.
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

fn parse_iso_tz_offset(tz: &[u8]) -> Option<i64> {
    match tz {
        b"" | b"Z" | b"z" => Some(0),
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let offset_hour = parse_two_digits(tz, 1)?;
            let offset_minute = parse_two_digits(tz, 4)?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let magnitude = offset_hour * 3_600 + offset_minute * 60;
            Some(if *sign == b'+' { magnitude } else { -magnitude })
        }
        [sign @ (b'+' | b'-'), _, _, _, _] => {
            let offset_hour = parse_two_digits(tz, 1)?;
            let offset_minute = parse_two_digits(tz, 3)?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let magnitude = offset_hour * 3_600 + offset_minute * 60;
            Some(if *sign == b'+' { magnitude } else { -magnitude })
        }
        _ => None,
    }
}

/// Parses `HH:mm[:ss[.sss...]][Z|z|±HH:MM|±HHMM]` starting at `pos`.
/// Returns `(time_seconds, milliseconds, offset_seconds)`.
fn parse_iso_time_and_offset(bytes: &[u8], mut pos: usize) -> Option<(i64, i64, i64)> {
    let hour = parse_two_digits(bytes, pos)?;
    pos += 2;
    if bytes.get(pos) != Some(&b':') {
        return None;
    }
    pos += 1;
    let minute = parse_two_digits(bytes, pos)?;
    pos += 2;

    let mut second = 0_i64;
    let mut milliseconds = 0_i64;
    let mut nonzero_sub_ms = false;
    if bytes.get(pos) == Some(&b':') {
        pos += 1;
        second = parse_two_digits(bytes, pos)?;
        pos += 2;

        if bytes.get(pos) == Some(&b'.') {
            pos += 1;
            let fraction_start = pos;
            for factor in [100_i64, 10, 1] {
                let Some(&digit) = bytes.get(pos).filter(|b| b.is_ascii_digit()) else {
                    break;
                };
                milliseconds += i64::from(digit - b'0') * factor;
                pos += 1;
            }
            while let Some(&digit) = bytes.get(pos).filter(|b| b.is_ascii_digit()) {
                if digit != b'0' {
                    nonzero_sub_ms = true;
                }
                pos += 1;
            }
            if pos == fraction_start {
                return None;
            }
        }
    }

    if hour == 24 {
        if minute != 0 || second != 0 || milliseconds != 0 || nonzero_sub_ms {
            return None;
        }
    } else if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let offset_seconds = parse_iso_tz_offset(bytes.get(pos..)?)?;
    Some((
        hour * 3_600 + minute * 60 + second,
        milliseconds,
        offset_seconds,
    ))
}

/// Parses a V8-compatible ECMAScript Date Time String Format timestamp into UTC epoch
/// milliseconds (treating no-offset local date-times as UTC, matching Cloudflare Workers /
/// `TZ=UTC`).
///
/// Supported forms matching V8's `DateParser::ParseESDateTime`:
/// - Standard 4-digit years (`YYYY`) and signed 6-digit expanded years (`+YYYYYY` / `-YYYYYY`,
///   rejecting `-000000`).
/// - Date-only forms (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, optionally suffixed with `Z`/`z` when
///   `|year| >= 100`).
/// - Calendar day rollover for days `1..=31` (for example `2023-02-30` -> `2023-03-02`).
/// - `T` or `t` date-time separator (and single-space ` ` when `|year| >= 100`).
/// - `HH:mm`, `HH:mm:ss`, and `HH:mm:ss.sss...` (dot fractional separator only; sub-millisecond
///   digits truncated).
/// - Midnight next-day `24:00` / `24:00:00` / `24:00:00.000...` (rejecting any non-zero
///   minute, second, or fractional digit with hour `24`).
/// - Timezone suffixes: omitted (treated as UTC), `Z`, `z`, `±HH:MM`, or `±HHMM` with
///   `00 <= HH <= 23` and `00 <= MM <= 59`.
/// - ECMAScript `TimeClip` bounds (`±8.64e15` ms).
///
/// Legacy, implementation-defined non-ISO V8 fallback forms (such as `"Jun 1 2023"`, `"1"`,
/// `"u-99"`, and space-separated or date-only `Z`/`z` forms with `|year| < 100` like
/// `"0049-01-01 00:00Z"` or `"0075-01-01z"`, which V8 routes through its legacy 2-digit-year
/// heuristic) are intentionally **not** replicated.
#[must_use]
pub(super) fn parse_iso_millis(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    let (year, mut pos) = match bytes.first() {
        Some(sign @ (b'+' | b'-')) => {
            let raw_year = parse_n_digits(bytes, 1, 6)?;
            if *sign == b'-' && raw_year == 0 {
                // ECMAScript explicitly forbids "-000000".
                return None;
            }
            let signed = if *sign == b'-' { -raw_year } else { raw_year };
            (signed, 7_usize)
        }
        Some(_) => (parse_n_digits(bytes, 0, 4)?, 4_usize),
        None => return None,
    };

    let mut month = 1_i64;
    let mut day = 1_i64;
    if bytes.get(pos) == Some(&b'-') {
        month = parse_two_digits(bytes, pos + 1)?;
        if !(1..=12).contains(&month) {
            return None;
        }
        pos += 3;

        if bytes.get(pos) == Some(&b'-') {
            day = parse_two_digits(bytes, pos + 1)?;
            if !(1..=31).contains(&day) {
                return None;
            }
            pos += 3;
        }
    }

    let (time_seconds, milliseconds, offset_seconds) = if pos == bytes.len() {
        (0_i64, 0_i64, 0_i64)
    } else if matches!(bytes.get(pos), Some(b'Z' | b'z')) && pos + 1 == bytes.len() {
        // V8 routes date-only + Z/z through its legacy DateParser, which applies a 2-digit
        // year heuristic (0..=49 -> 2000+, 50..=99 -> 1900+) when `|year| < 100`.
        if year.abs() < 100 {
            return None;
        }
        (0_i64, 0_i64, 0_i64)
    } else if matches!(bytes.get(pos), Some(b'T' | b't')) {
        parse_iso_time_and_offset(bytes, pos + 1)?
    } else if bytes.get(pos) == Some(&b' ') {
        // Space-separated timestamps are likewise routed through V8's legacy DateParser.
        if year.abs() < 100 {
            return None;
        }
        parse_iso_time_and_offset(bytes, pos + 1)?
    } else {
        return None;
    };

    let local_seconds = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(time_seconds)?;
    let utc_seconds = local_seconds.checked_sub(offset_seconds)?;
    let total_millis = utc_seconds.checked_mul(1_000)?.checked_add(milliseconds)?;

    if !(-MAX_ES_TIME_MS..=MAX_ES_TIME_MS).contains(&total_millis) {
        return None;
    }

    Some(total_millis)
}

/// Applies JS-compatible `str::to_lowercase()` when `case_sensitive` is `false`.
///
/// Uses a zero-allocation ASCII fast path when the input contains only ASCII bytes
/// with no uppercase letters (`A`..=`Z`).
#[must_use]
pub(super) fn normalize_case(value: Cow<'_, str>, case_sensitive: bool) -> Cow<'_, str> {
    if case_sensitive
        || value
            .bytes()
            .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
    {
        value
    } else {
        Cow::Owned(value.to_lowercase())
    }
}

/// Applies JS-compatible `str::to_lowercase()` on a [`JsString`] when `case_sensitive` is `false`.
///
/// Stack-formatted numeric buffers (`JsString::Inline`) are lowercased in place with
/// zero heap allocations; borrowed ASCII strings without uppercase letters stay borrowed.
#[must_use]
pub(super) fn normalize_case_js(value: JsString<'_>, case_sensitive: bool) -> JsString<'_> {
    if case_sensitive {
        return value;
    }
    match value {
        JsString::Inline(mut buf) => {
            buf.make_ascii_lowercase();
            JsString::Inline(buf)
        }
        JsString::Borrowed(s) => {
            if s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
                JsString::Borrowed(s)
            } else {
                JsString::Owned(s.to_lowercase())
            }
        }
        JsString::Owned(s) => {
            if s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
                JsString::Owned(s)
            } else {
                JsString::Owned(s.to_lowercase())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identifies_scalar_and_primitive_values() {
        let cases = [
            (Value::Null, false, true),
            (Value::Bool(true), true, true),
            (Value::Int(1), true, true),
            (Value::Float(1.5), true, true),
            (Value::string("x"), true, true),
            (Value::array(vec![]), false, false),
            (
                Value::Object(std::collections::BTreeMap::new()),
                false,
                false,
            ),
        ];

        for (value, scalar, primitive) in cases {
            assert_eq!(is_scalar(&value), scalar, "scalar: {value:?}");
            assert_eq!(is_primitive(&value), primitive, "primitive: {value:?}");
        }
    }

    #[test]
    fn formats_numbers_like_javascript() {
        let cases = [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-1.0, "-1"),
            (1.5, "1.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-7, "1e-7"),
            (1e-6, "0.000001"),
            (1.23e-6, "0.00000123"),
            (1.23e-7, "1.23e-7"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (-1e21, "-1e+21"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (f64::MAX, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            // Exact midpoint ties: ES262 6.1.6.1.20 breaks ties to even significand.
            (1e15 + 0.25, "1000000000000000.2"),
            (-(1e15 + 0.25), "-1000000000000000.2"),
            (1e15 + 0.75, "1000000000000000.8"),
            (-(1e15 + 0.75), "-1000000000000000.8"),
            (1e15 + 1.25, "1000000000000001.2"),
            (1e15 + 1.75, "1000000000000001.8"),
        ];

        for (value, expected) in cases {
            assert_eq!(js_string_f64(value), expected, "value: {value}");
        }
        assert_eq!(js_string_f64(f64::NAN), "NaN");

        // Verify rollout bucket parity for `1000000000000000.25` (acct / f):
        // `.2` hashes into bucket ~3 vs `.3` hashing into bucket ~66.
        let seed = super::super::murmur::rollout_seed("acct", "f");
        let bucket = super::super::murmur::rollout_bucket(&js_string_f64(1e15 + 0.25), seed);
        assert_eq!(
            bucket.to_bits(),
            super::super::murmur::rollout_bucket("1000000000000000.2", seed).to_bits()
        );
        assert!(bucket < 4.0, "expected bucket ~3, got {bucket}");
    }

    #[test]
    fn stringifies_values_like_javascript() {
        let cases = [
            (Value::Null, "null"),
            (Value::Bool(true), "true"),
            (Value::Bool(false), "false"),
            (Value::Float(1.5), "1.5"),
            (Value::Int(9_007_199_254_740_993_i64), "9007199254740992"),
            (Value::string("hello"), "hello"),
            (
                Value::from(json!(["a", null, 2, [true, false]])),
                "a,,2,true,false",
            ),
            (Value::from(json!({"key": "value"})), "[object Object]"),
        ];

        for (value, expected) in cases {
            assert_eq!(js_string(&value), expected, "value: {value:?}");
        }

        let s = Value::string("borrowed");
        assert!(matches!(js_string(&s), Cow::Borrowed("borrowed")));
        assert!(matches!(js_string(&Value::Null), Cow::Borrowed("null")));
    }

    #[test]
    fn parses_javascript_numbers_and_radix_rounding() {
        let cases = [
            ("42", 42.0),
            ("+42", 42.0),
            (".5", 0.5),
            ("1.", 1.0),
            ("1.25e2", 125.0),
            ("0x10", 16.0),
            ("0o10", 8.0),
            ("0b10", 2.0),
            ("Infinity", f64::INFINITY),
            ("+Infinity", f64::INFINITY),
            ("-Infinity", f64::NEG_INFINITY),
            ("\u{FEFF}\u{2007}42\u{3000}", 42.0),
            ("0x20000000000001", 9_007_199_254_740_992.0),
            ("0x20000000000003", 9_007_199_254_740_996.0),
        ];

        for (value, expected) in cases {
            assert_eq!(
                js_number_string(value).to_bits(),
                expected.to_bits(),
                "value: {value:?}"
            );
        }

        assert_eq!(
            js_number_string("0x1000000000000081").to_bits(),
            0x43b0_0000_0000_0001
        );
        assert_eq!(
            js_number_string("0x1fffffffffffff800").to_bits(),
            0x4400_0000_0000_0000
        );
        assert_eq!(js_number_string("-0").to_bits(), (-0.0_f64).to_bits());
        assert_eq!(js_number_string("1e309").to_bits(), f64::INFINITY.to_bits());
        assert_eq!(
            js_number_string("-1e309").to_bits(),
            f64::NEG_INFINITY.to_bits()
        );
    }

    #[test]
    fn rejects_non_javascript_numbers_and_blank_strings() {
        for value in [
            "",
            " \t\n",
            "inf",
            "nan",
            "infinity",
            "1_000",
            "0x",
            "-0x10",
            "0b2",
            "1e",
            ".",
            "1 2",
            "\u{0085}42",
            "４２",
        ] {
            assert!(js_number_string(value).is_nan(), "value: {value:?}");
        }
    }

    #[test]
    fn parses_and_rejects_iso_timestamps() {
        let valid = [
            ("0000-01-01T00:00:00Z", -62_167_219_200_000),
            ("1970-01-01T00:00:00Z", 0),
            ("1970-01-01T00:00:00z", 0),
            ("1970-01-01t00:00:00z", 0),
            ("1970-01-01 00:00:00Z", 0),
            ("1970-01-01 00:00:00", 0),
            ("1970-01-01T00:00:00", 0),
            ("1970-01-01T00:00", 0),
            ("1970-01-01T00:00Z", 0),
            ("1970-01-01", 0),
            ("1970-01", 0),
            ("1970", 0),
            ("1970-01-01Z", 0),
            ("1970-01-01T00:00:00.1Z", 100),
            ("1970-01-01T00:00:00.123999Z", 123),
            ("1969-12-31T23:59:59.999999Z", -1),
            ("1970-01-01T01:00:00+01:00", 0),
            ("1970-01-01T01:00:00+0100", 0),
            ("1970-01-01T00:00:00+0000", 0),
            ("1969-12-31T23:00:00-01:00", 0),
            ("1969-12-31T23:00:00-0100", 0),
            ("2023-06-01T00:00:00+23:59", 1_685_491_260_000),
            ("2023-06-01T00:00:00-23:59", 1_685_663_940_000),
            ("2023-06-01", 1_685_577_600_000),
            ("2023-06-01T00:00", 1_685_577_600_000),
            ("2023-06-01 00:00:00Z", 1_685_577_600_000),
            ("+002023-06-01T00:00:00Z", 1_685_577_600_000),
            ("-002023-06-01T00:00:00Z", -125_993_836_800_000),
            ("+000000-01-01T00:00:00Z", -62_167_219_200_000),
            ("+275760-09-13T00:00:00Z", 8_640_000_000_000_000),
            ("-271821-04-20T00:00:00Z", -8_640_000_000_000_000),
            // Midnight next-day (24:00)
            ("2023-06-01T24:00:00Z", 1_685_664_000_000),
            ("2023-06-01T24:00:00.000Z", 1_685_664_000_000),
            ("2023-06-01T24:00:00.000000Z", 1_685_664_000_000),
            ("2023-06-01T24:00Z", 1_685_664_000_000),
            ("2023-06-01T24:00", 1_685_664_000_000),
            // Calendar day rollover matching V8 Date.parse
            ("2023-02-29T00:00:00Z", 1_677_628_800_000),
            ("2023-02-30T00:00:00Z", 1_677_715_200_000),
            ("2023-02-30", 1_677_715_200_000),
            ("2023-02-31T00:00:00Z", 1_677_801_600_000),
            ("2023-04-31T00:00:00Z", 1_682_899_200_000),
            ("1900-02-29T00:00:00Z", -2_203_891_200_000),
            ("2000-02-29T00:00:00Z", 951_782_400_000),
        ];
        for (input, expected) in valid {
            assert_eq!(parse_iso_millis(input), Some(expected), "input {input}");
        }

        for invalid in [
            "1970-01-01T0:00:00Z",
            "1970-01-01T00:0:00Z",
            "1970-01-01T00:00:0Z",
            "1970-01-01T00:00:00,123Z",
            "1970-01-01T00:00:00.Z",
            "1970-01-01T00:00.5Z",
            "2023-06-01T24:00:01Z",
            "2023-06-01T24:01:00Z",
            "2023-06-01T24:00:00.001Z",
            "2023-06-01T24:00:00.000001Z",
            "2023-06-01T00:00:00+24:00",
            "2023-06-01T00:00:00-24:00",
            "2023-06-01T00:00:00+24:60",
            "2023-06-01T00:00:00+23:60",
            "2023-06-01T00:00:00+2400",
            "2023-06-01T00:00:00+01",
            "2023-02-32T00:00:00Z",
            "2023-00-01T00:00:00Z",
            "2023-13-01T00:00:00Z",
            "2023-01-00T00:00:00Z",
            "-000000-01-01T00:00:00Z",
            "+275760-09-13T00:00:00.001Z",
            "-271821-04-19T23:59:59.999Z",
            "2023-06-01+01:00",
            "2023-06-01T00:00:00Z ",
            " 2023-06-01T00:00:00Z",
            "Jun 1 2023",
            "1",
        ] {
            assert_eq!(parse_iso_millis(invalid), None, "input {invalid}");
        }

        // Rolled-over dates also work when used as ISO-shaped targets.
        let rolled_target = OrderingTarget::compile(&json!("2023-02-30T00:00:00Z"));
        assert!(rolled_target.is_iso_shape);
        assert_eq!(rolled_target.iso_millis, Some(1_677_715_200_000));
    }

    #[test]
    fn sub_100_year_iso_dates_accept_es_forms_and_reject_legacy_routed_forms() {
        for (input, expected) in [
            ("0049-01-01T00:00:00Z", -60_620_832_000_000),
            ("0049-01-01", -60_620_832_000_000),
            ("0049", -60_620_832_000_000),
            ("0075-01-01T00:00:00Z", -59_800_377_600_000),
            ("0075-01-01", -59_800_377_600_000),
            ("+000050-01-01T00:00:00Z", -60_589_296_000_000),
            ("-000050-01-01T00:00:00Z", -63_745_056_000_000),
            ("0012-03-04T05:06:07+0100", -61_783_070_033_000),
            ("0100-01-01 00:00:00Z", -59_011_459_200_000),
            ("0100-01-01Z", -59_011_459_200_000),
        ] {
            assert_eq!(parse_iso_millis(input), Some(expected), "input {input}");
        }

        for legacy_routed in [
            "0000-01-01 00:00:00Z",
            "0049-01-01 00:00Z",
            "0075-01-01z",
            "0075-01-01Z",
            "+000050-01-01 00:00:00Z",
            "+000050-01-01Z",
            "-000050-01-01 00:00:00Z",
            "-000050-01-01Z",
            "0012-03-04 05:06:07+0100",
        ] {
            assert_eq!(
                parse_iso_millis(legacy_routed),
                None,
                "input {legacy_routed}"
            );
        }
    }

    #[test]
    fn normalize_case_avoids_allocating_for_lowercase_ascii() {
        assert!(matches!(
            normalize_case(Cow::Borrowed("already_lower-123"), false),
            Cow::Borrowed("already_lower-123")
        ));
        assert!(matches!(
            normalize_case(Cow::Borrowed("HasUpper"), false),
            Cow::Owned(ref s) if s == "hasupper"
        ));
        assert!(matches!(
            normalize_case(Cow::Borrowed("ÄBC"), false),
            Cow::Owned(ref s) if s == "äbc"
        ));
    }

    #[test]
    fn array_stringification_guards_against_excessive_recursion() {
        let mut deep_val = Value::int(1);
        let mut deep_json = json!(1);
        for _ in 0..200 {
            deep_val = Value::Array(vec![deep_val]);
            deep_json = serde_json::Value::Array(vec![deep_json]);
        }
        assert_eq!(js_string(&deep_val), "");
        assert_eq!(js_string_json(&deep_json), "");
    }

    #[test]
    fn caches_repeated_borrowed_numeric_and_date_coercions() {
        let numeric = Value::String(format!("0x{}", "f".repeat(2_048)));
        let numeric_target = OrderingTarget::compile(&json!(0));
        let date = Value::String(format!("1970-01-01T00:00:00.{}Z", "1".repeat(2_048)));
        let date_target = OrderingTarget::compile(&json!("1970-01-01T00:00:00Z"));
        let mut cache = CoercionCache::default();

        for _ in 0..100 {
            assert_eq!(
                cache.compare_with_target(ResolvedAttr::Borrowed(&numeric), &numeric_target),
                Some(Ordering::Greater)
            );
            assert_eq!(
                cache.compare_with_target(ResolvedAttr::Borrowed(&date), &date_target),
                Some(Ordering::Greater)
            );
        }

        assert_eq!(cache.numbers.len(), 1);
        assert_eq!(cache.dates.len(), 1);
        assert!(cache.numbers.overflow.is_none());
        assert!(cache.dates.overflow.is_none());

        // A second distinct borrowed attribute lazily spills into the overflow HashMap.
        let numeric_two = Value::String("-10".to_owned());
        let date_two = Value::String("1969-12-31T23:59:59Z".to_owned());
        assert_eq!(
            cache.compare_with_target(ResolvedAttr::Borrowed(&numeric_two), &numeric_target),
            Some(Ordering::Less)
        );
        assert_eq!(
            cache.compare_with_target(ResolvedAttr::Borrowed(&date_two), &date_target),
            Some(Ordering::Less)
        );
        assert_eq!(cache.numbers.len(), 2);
        assert_eq!(cache.dates.len(), 2);
        assert!(cache.numbers.overflow.is_some());
        assert!(cache.dates.overflow.is_some());
    }
}
