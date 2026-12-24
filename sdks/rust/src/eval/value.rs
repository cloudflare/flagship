//! Shared dynamic [`Value`] type and direct [`serde::Deserializer`] implementation.
//!
//! Both `flagship-eval` and `cloudflare-flagship::openfeature` share [`Value`] so
//! evaluation contexts, structured flag values, and metadata can be inspected or
//! deserialized into typed Rust structures directly from `&Value` without
//! round-tripping through JSON serialization.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::btree_map;
use std::fmt;
use std::slice;

use serde::de::{
    self, Deserialize, DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess,
    SeqAccess, VariantAccess, Visitor,
};
use serde::ser::{self, Serialize, SerializeMap, SerializeSeq, Serializer};

/// Maximum JSON/Value container nesting depth before conversion or stringification stops recursing.
pub(super) const MAX_JSON_DEPTH: usize = 128;

/// A dynamically typed value shared across local flag evaluation and OpenFeature APIs.
///
/// # Floating-point semantics
///
/// [`Value::Float`] can hold any IEEE-754 `f64` value (including `NaN`, `±Infinity`, and
/// `-0.0`) because [`Value::float`] and [`From<f64>`] are infallible. Use [`Value::try_float`]
/// when non-finite floats must be rejected up front.
///
/// - [`PartialEq`] compares variants strictly (`Value::Int(1) != Value::Float(1.0)`) and uses
///   standard IEEE-754 float equality (`NaN != NaN`, `-0.0 == 0.0`). Use [`Value::numeric_eq`]
///   or [`Value::cmp_numeric`] for cross-variant numeric comparisons without precision loss.
/// - [`serde::Serialize`] rejects non-finite [`Value::Float`] values with a serialization error
///   rather than silently emitting JSON `null`.
/// - [`From<Value> for serde_json::Value`] is infallible and maps non-finite floats to
///   [`serde_json::Value::Null`] because `serde_json::Number` cannot represent non-finite floats.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    /// Represents a null or absent value.
    #[default]
    Null,
    /// A boolean value.
    Bool(bool),
    /// A signed 64-bit integer value.
    Int(i64),
    /// A 64-bit floating-point value.
    Float(f64),
    /// A UTF-8 string value.
    String(String),
    /// An ordered sequence of values.
    Array(Vec<Value>),
    /// A deterministic, key-sorted mapping of string keys to values.
    Object(BTreeMap<String, Value>),
}

impl Value {
    /// Creates a [`Value::Null`].
    #[must_use]
    pub const fn null() -> Self {
        Self::Null
    }

    /// Creates a [`Value::Bool`].
    #[must_use]
    pub const fn bool(value: bool) -> Self {
        Self::Bool(value)
    }

    /// Creates a [`Value::Int`].
    #[must_use]
    pub const fn int(value: i64) -> Self {
        Self::Int(value)
    }

    /// Creates a [`Value::Float`].
    ///
    /// Non-finite values (`NaN`, `±Infinity`) are permitted at construction time but will be
    /// rejected by [`serde::Serialize`]. Prefer [`Value::try_float`] to validate finiteness up
    /// front.
    #[must_use]
    pub const fn float(value: f64) -> Self {
        Self::Float(value)
    }

    /// Creates a [`Value::Float`] if `value` is finite, or returns `None` for `NaN` / `±Infinity`.
    #[must_use]
    pub const fn try_float(value: f64) -> Option<Self> {
        if value.is_finite() {
            Some(Self::Float(value))
        } else {
            None
        }
    }

    /// Creates a [`Value::String`].
    #[must_use]
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    /// Creates a [`Value::Array`].
    #[must_use]
    pub fn array(values: impl Into<Vec<Self>>) -> Self {
        Self::Array(values.into())
    }

    /// Creates a [`Value::Object`].
    #[must_use]
    pub fn object(entries: impl Into<BTreeMap<String, Self>>) -> Self {
        Self::Object(entries.into())
    }

    /// Returns `true` if this value is [`Value::Null`].
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the boolean value if this is [`Value::Bool`].
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `i64` value if this is [`Value::Int`].
    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `f64` value if this is [`Value::Float`] or [`Value::Int`].
    ///
    /// Integers are widened to `f64` to match JSON numeric semantics.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Returns the string slice if this is [`Value::String`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(v) => Some(v.as_str()),
            _ => None,
        }
    }

    /// Returns the slice of elements if this is [`Value::Array`].
    #[must_use]
    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns the underlying map if this is [`Value::Object`].
    #[must_use]
    pub const fn as_object(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Object(v) => Some(v),
            _ => None,
        }
    }

    /// Looks up `key` if this value is [`Value::Object`].
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_object()?.get(key)
    }

    /// Compares two numeric values (`Int` or `Float`) with exact mathematical ordering.
    ///
    /// Returns `None` if either value is non-numeric or `NaN`. Unlike casting `i64` to `f64`,
    /// integers outside `f64`'s 53-bit exact range (for example `2^53 + 1` vs `2^53 as f64`)
    /// are compared without precision loss.
    #[must_use]
    pub fn cmp_numeric(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(b)),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b),
            (Self::Int(i), Self::Float(f)) => cmp_i64_f64(*i, *f),
            (Self::Float(f), Self::Int(i)) => cmp_i64_f64(*i, *f).map(Ordering::reverse),
            _ => None,
        }
    }

    /// Returns `true` if `self` and `other` are mathematically equal numeric values (`Int` or `Float`).
    ///
    /// For example, `Value::Int(42).numeric_eq(&Value::Float(42.0))` is `true`, whereas
    /// `Value::Int(9_007_199_254_740_993).numeric_eq(&Value::Float(9_007_199_254_740_992.0))`
    /// is `false`, and `NaN` is never equal to any value.
    #[must_use]
    pub fn numeric_eq(&self, other: &Self) -> bool {
        self.cmp_numeric(other) == Some(Ordering::Equal)
    }

    /// Returns a zero-copy [`ValueDeserializer`] borrowing from `self`.
    #[must_use]
    pub const fn deserializer(&self) -> ValueDeserializer<'_> {
        ValueDeserializer::new(self)
    }

    /// Deserializes `self` directly into any [`serde::Deserialize`] target type
    /// without intermediate JSON encoding or parsing.
    ///
    /// # Errors
    ///
    /// Returns [`ValueDeserializeError`] if the structure or types within `self`
    /// cannot be converted into `T`.
    pub fn deserialize_into<'de, T>(&'de self) -> Result<T, ValueDeserializeError>
    where
        T: Deserialize<'de>,
    {
        T::deserialize(self.deserializer())
    }

    pub(super) const fn kind_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Int(_) => "integer",
            Self::Float(_) => "float",
            Self::String(_) => "string",
            Self::Array(_) => "array",
            Self::Object(_) => "object",
        }
    }

    /// Converts a borrowed [`serde_json::Value`] into [`Value`], returning `None` if nesting
    /// exceeds [`MAX_JSON_DEPTH`].
    pub(super) fn try_from_json_ref(value: &serde_json::Value) -> Option<Self> {
        Self::try_from_json_ref_bounded(value, 0)
    }

    fn try_from_json_ref_bounded(value: &serde_json::Value, depth: usize) -> Option<Self> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        match value {
            serde_json::Value::Null => Some(Self::Null),
            serde_json::Value::Bool(b) => Some(Self::Bool(*b)),
            serde_json::Value::Number(n) => Some(json_number_to_value(n)),
            serde_json::Value::String(s) => Some(Self::String(s.clone())),
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(Self::try_from_json_ref_bounded(item, depth + 1)?);
                }
                Some(Self::Array(out))
            }
            serde_json::Value::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    out.insert(k.clone(), Self::try_from_json_ref_bounded(v, depth + 1)?);
                }
                Some(Self::Object(out))
            }
        }
    }

    /// Infallibly converts a borrowed [`serde_json::Value`] into [`Value`], capping recursion
    /// at [`MAX_JSON_DEPTH`] so deeply nested trees cannot overflow the stack.
    pub(super) fn from_json_ref(value: &serde_json::Value) -> Self {
        Self::from_json_ref_bounded(value, 0)
    }

    fn from_json_ref_bounded(value: &serde_json::Value, depth: usize) -> Self {
        if depth > MAX_JSON_DEPTH {
            return Self::Null;
        }
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => json_number_to_value(n),
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(items) => Self::Array(
                items
                    .iter()
                    .map(|item| Self::from_json_ref_bounded(item, depth + 1))
                    .collect(),
            ),
            serde_json::Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json_ref_bounded(v, depth + 1)))
                    .collect(),
            ),
        }
    }

    fn from_json_owned_bounded(value: serde_json::Value, depth: usize) -> Self {
        if depth > MAX_JSON_DEPTH {
            return Self::Null;
        }
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(b),
            serde_json::Value::Number(n) => json_number_to_value(&n),
            serde_json::Value::String(s) => Self::String(s),
            serde_json::Value::Array(items) => Self::Array(
                items
                    .into_iter()
                    .map(|item| Self::from_json_owned_bounded(item, depth + 1))
                    .collect(),
            ),
            serde_json::Value::Object(map) => Self::Object(
                map.into_iter()
                    .map(|(k, v)| (k, Self::from_json_owned_bounded(v, depth + 1)))
                    .collect(),
            ),
        }
    }

    fn into_json_bounded(self, depth: usize) -> serde_json::Value {
        if depth > MAX_JSON_DEPTH {
            return serde_json::Value::Null;
        }
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(b) => serde_json::Value::Bool(b),
            Self::Int(i) => serde_json::Value::Number(i.into()),
            Self::Float(f) => serde_json::Number::from_f64(f)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            Self::String(s) => serde_json::Value::String(s),
            Self::Array(items) => serde_json::Value::Array(
                items
                    .into_iter()
                    .map(|item| item.into_json_bounded(depth + 1))
                    .collect(),
            ),
            Self::Object(map) => serde_json::Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, v.into_json_bounded(depth + 1)))
                    .collect(),
            ),
        }
    }
}

/// Returns `true` if `value` contains containers nested deeper than `max_depth`.
pub(super) fn exceeds_json_depth(value: &serde_json::Value, max_depth: usize) -> bool {
    fn check(value: &serde_json::Value, depth: usize, max_depth: usize) -> bool {
        if depth > max_depth {
            return true;
        }
        match value {
            serde_json::Value::Array(items) => {
                items.iter().any(|item| check(item, depth + 1, max_depth))
            }
            serde_json::Value::Object(map) => map.values().any(|v| check(v, depth + 1, max_depth)),
            _ => false,
        }
    }

    check(value, 0, max_depth)
}

fn json_number_to_value(n: &serde_json::Number) -> Value {
    if let Some(i) = n.as_i64() {
        Value::Int(i)
    } else if let Some(f) = n.as_f64() {
        Value::Float(f)
    } else if n.to_string().starts_with('-') {
        Value::Float(f64::NEG_INFINITY)
    } else {
        Value::Float(f64::INFINITY)
    }
}

/// Exact comparison between an `i64` and an `f64` without precision loss.
fn cmp_i64_f64(i: i64, f: f64) -> Option<Ordering> {
    // Exact power-of-two bounds in IEEE-754 f64: -2^63 and +2^63.
    const I64_MIN_F64: f64 = -9_223_372_036_854_775_808.0;
    const I64_UPPER_F64: f64 = 9_223_372_036_854_775_808.0;

    if f.is_nan() {
        return None;
    }
    if f < I64_MIN_F64 {
        return Some(Ordering::Greater);
    }
    if f >= I64_UPPER_F64 {
        return Some(Ordering::Less);
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "f is finite and strictly within [-2^63, 2^63), so f.trunc() fits in i64 exactly"
    )]
    let trunc = f.trunc() as i64;
    match i.cmp(&trunc) {
        Ordering::Equal => 0.0_f64.partial_cmp(&f.fract()),
        ord => Some(ord),
    }
}

impl From<()> for Value {
    fn from((): ()) -> Self {
        Self::Null
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i8> for Value {
    fn from(value: i8) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i16> for Value {
    fn from(value: i16) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<u8> for Value {
    fn from(value: u8) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u16> for Value {
    fn from(value: u16) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f32> for Value {
    fn from(value: f32) -> Self {
        Self::Float(f64::from(value))
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<Cow<'_, str>> for Value {
    fn from(value: Cow<'_, str>) -> Self {
        Self::String(value.into_owned())
    }
}

impl<T> From<Option<T>> for Value
where
    T: Into<Self>,
{
    fn from(value: Option<T>) -> Self {
        match value {
            Some(v) => v.into(),
            None => Self::Null,
        }
    }
}

impl<T> From<Vec<T>> for Value
where
    T: Into<Self>,
{
    fn from(values: Vec<T>) -> Self {
        Self::Array(values.into_iter().map(Into::into).collect())
    }
}

impl<T> From<BTreeMap<String, T>> for Value
where
    T: Into<Self>,
{
    fn from(entries: BTreeMap<String, T>) -> Self {
        Self::Object(entries.into_iter().map(|(k, v)| (k, v.into())).collect())
    }
}

impl From<serde_json::Value> for Value {
    fn from(value: serde_json::Value) -> Self {
        Self::from_json_owned_bounded(value, 0)
    }
}

impl From<Value> for serde_json::Value {
    /// Converts a [`Value`] into a [`serde_json::Value`].
    ///
    /// Non-finite [`Value::Float`] values (`NaN`, `±Infinity`) are mapped to
    /// [`serde_json::Value::Null`] because `serde_json::Number` only represents finite floats.
    /// Recursion is bounded to `128` levels to prevent stack overflow on deeply nested trees.
    fn from(value: Value) -> Self {
        value.into_json_bounded(0)
    }
}

impl Serialize for Value {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(v) => serializer.serialize_bool(*v),
            Self::Int(v) => serializer.serialize_i64(*v),
            Self::Float(v) => {
                if !v.is_finite() {
                    return Err(ser::Error::custom("cannot serialize non-finite float"));
                }
                serializer.serialize_f64(*v)
            }
            Self::String(v) => serializer.serialize_str(v),
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any valid dynamic value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(Value::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Value::Int(v))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                i64::try_from(v).map(Value::Int).map_err(|_| {
                    E::custom(format!(
                        "unsigned integer {v} exceeds i64::MAX ({})",
                        i64::MAX
                    ))
                })
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Value::Float(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Value::String(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(Value::String(v))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(Value::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Value::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Value::Array(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry()? {
                    entries.insert(key, value);
                }
                Ok(Value::Object(entries))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

/// Error returned when deserializing a [`Value`] via [`ValueDeserializer`] fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueDeserializeError {
    message: String,
}

impl ValueDeserializeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn type_mismatch(expected: &str, actual: &Value) -> Self {
        Self::new(format!(
            "invalid type: found {}, expected {expected}",
            actual.kind_name()
        ))
    }

    /// Returns the human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ValueDeserializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValueDeserializeError {}

impl de::Error for ValueDeserializeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self::new(msg.to_string())
    }
}

/// Direct [`serde::Deserializer`] over a borrowed [`Value`].
///
/// Enables deserializing any [`serde::Deserialize`] type (including types that
/// borrow `&str`) straight from `&Value` without JSON serialization round-trips.
#[derive(Debug, Clone, Copy)]
pub struct ValueDeserializer<'de> {
    value: &'de Value,
}

impl<'de> ValueDeserializer<'de> {
    /// Creates a new [`ValueDeserializer`] borrowing from `value`.
    #[must_use]
    pub const fn new(value: &'de Value) -> Self {
        Self { value }
    }

    fn deserialize_signed<T, F, V>(
        self,
        expected: &str,
        visit: F,
    ) -> Result<V, ValueDeserializeError>
    where
        T: TryFrom<i64>,
        F: FnOnce(T) -> Result<V, ValueDeserializeError>,
    {
        match self.value {
            Value::Int(i) => {
                let converted = T::try_from(*i).map_err(|_| {
                    ValueDeserializeError::new(format!(
                        "integer value {i} out of range for {expected}"
                    ))
                })?;
                visit(converted)
            }
            Value::Float(f) => {
                let i = float_to_i64(*f, expected)?;
                let converted = T::try_from(i).map_err(|_| {
                    ValueDeserializeError::new(format!(
                        "float value {f} out of range for {expected}"
                    ))
                })?;
                visit(converted)
            }
            other => Err(ValueDeserializeError::type_mismatch(expected, other)),
        }
    }

    fn deserialize_unsigned<T, F, V>(
        self,
        expected: &str,
        visit: F,
    ) -> Result<V, ValueDeserializeError>
    where
        T: TryFrom<i64> + TryFrom<u64>,
        F: FnOnce(T) -> Result<V, ValueDeserializeError>,
    {
        match self.value {
            Value::Int(i) => {
                let converted = T::try_from(*i).map_err(|_| {
                    ValueDeserializeError::new(format!(
                        "integer value {i} out of range for {expected}"
                    ))
                })?;
                visit(converted)
            }
            Value::Float(f) => {
                let u = float_to_u64(*f, expected)?;
                let converted = T::try_from(u).map_err(|_| {
                    ValueDeserializeError::new(format!(
                        "float value {f} out of range for {expected}"
                    ))
                })?;
                visit(converted)
            }
            other => Err(ValueDeserializeError::type_mismatch(expected, other)),
        }
    }
}

fn float_to_i64(f: f64, expected: &str) -> Result<i64, ValueDeserializeError> {
    const I64_MIN_F64: f64 = -9_223_372_036_854_775_808.0;
    const I64_UPPER_F64: f64 = 9_223_372_036_854_775_808.0;

    if !f.is_finite() || f.fract() != 0.0 {
        return Err(ValueDeserializeError::new(format!(
            "invalid type: found non-integral float {f}, expected {expected}"
        )));
    }
    if !(I64_MIN_F64..I64_UPPER_F64).contains(&f) {
        return Err(ValueDeserializeError::new(format!(
            "float value {f} out of range for {expected}"
        )));
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "f is verified finite, integral, and strictly within [-2^63, 2^63)"
    )]
    Ok(f as i64)
}

fn float_to_i128(f: f64, expected: &str) -> Result<i128, ValueDeserializeError> {
    const I128_MIN_F64: f64 = -170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    const I128_UPPER_F64: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;

    if !f.is_finite() || f.fract() != 0.0 {
        return Err(ValueDeserializeError::new(format!(
            "invalid type: found non-integral float {f}, expected {expected}"
        )));
    }
    if !(I128_MIN_F64..I128_UPPER_F64).contains(&f) {
        return Err(ValueDeserializeError::new(format!(
            "float value {f} out of range for {expected}"
        )));
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "f is verified finite, integral, and strictly within [-2^127, 2^127)"
    )]
    Ok(f as i128)
}

fn float_to_u64(f: f64, expected: &str) -> Result<u64, ValueDeserializeError> {
    const U64_UPPER_F64: f64 = 18_446_744_073_709_551_616.0;

    if !f.is_finite() || f.fract() != 0.0 {
        return Err(ValueDeserializeError::new(format!(
            "invalid type: found non-integral float {f}, expected {expected}"
        )));
    }
    if !(0.0..U64_UPPER_F64).contains(&f) {
        return Err(ValueDeserializeError::new(format!(
            "float value {f} out of range for {expected}"
        )));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "f is verified finite, integral, and strictly within [0.0, 2^64)"
    )]
    Ok(f as u64)
}

fn float_to_u128(f: f64, expected: &str) -> Result<u128, ValueDeserializeError> {
    const U128_UPPER_F64: f64 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0;

    if !f.is_finite() || f.fract() != 0.0 {
        return Err(ValueDeserializeError::new(format!(
            "invalid type: found non-integral float {f}, expected {expected}"
        )));
    }
    if !(0.0..U128_UPPER_F64).contains(&f) {
        return Err(ValueDeserializeError::new(format!(
            "float value {f} out of range for {expected}"
        )));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "f is verified finite, integral, and strictly within [0.0, 2^128)"
    )]
    Ok(f as u128)
}

impl<'de> IntoDeserializer<'de, ValueDeserializeError> for &'de Value {
    type Deserializer = ValueDeserializer<'de>;

    fn into_deserializer(self) -> Self::Deserializer {
        ValueDeserializer::new(self)
    }
}

impl<'de> Deserializer<'de> for ValueDeserializer<'de> {
    type Error = ValueDeserializeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Null => visitor.visit_unit(),
            Value::Bool(v) => visitor.visit_bool(*v),
            Value::Int(v) => visitor.visit_i64(*v),
            Value::Float(v) => visitor.visit_f64(*v),
            Value::String(v) => visitor.visit_borrowed_str(v.as_str()),
            Value::Array(items) => visitor.visit_seq(ValueSeqAccess { iter: items.iter() }),
            Value::Object(entries) => visitor.visit_map(ValueMapAccess {
                iter: entries.iter(),
                pending_value: None,
            }),
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Bool(v) => visitor.visit_bool(*v),
            other => Err(ValueDeserializeError::type_mismatch("boolean", other)),
        }
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_signed::<i8, _, _>("i8", |v| visitor.visit_i8(v))
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_signed::<i16, _, _>("i16", |v| visitor.visit_i16(v))
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_signed::<i32, _, _>("i32", |v| visitor.visit_i32(v))
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_signed::<i64, _, _>("i64", |v| visitor.visit_i64(v))
    }

    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Int(v) => visitor.visit_i128(i128::from(*v)),
            Value::Float(f) => visitor.visit_i128(float_to_i128(*f, "i128")?),
            other => Err(ValueDeserializeError::type_mismatch("i128", other)),
        }
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unsigned::<u8, _, _>("u8", |v| visitor.visit_u8(v))
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unsigned::<u16, _, _>("u16", |v| visitor.visit_u16(v))
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unsigned::<u32, _, _>("u32", |v| visitor.visit_u32(v))
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unsigned::<u64, _, _>("u64", |v| visitor.visit_u64(v))
    }

    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Int(v) => {
                let converted = u128::try_from(*v).map_err(|_| {
                    ValueDeserializeError::new(format!("integer value {v} out of range for u128"))
                })?;
                visitor.visit_u128(converted)
            }
            Value::Float(f) => visitor.visit_u128(float_to_u128(*f, "u128")?),
            other => Err(ValueDeserializeError::type_mismatch("u128", other)),
        }
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Float(v) => {
                let narrowed = *v as f32;
                if v.is_finite() && !narrowed.is_finite() {
                    return Err(ValueDeserializeError::new(format!(
                        "float value {v} out of range for f32"
                    )));
                }
                visitor.visit_f32(narrowed)
            }
            Value::Int(v) => visitor.visit_f32(*v as f32),
            other => Err(ValueDeserializeError::type_mismatch("f32", other)),
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Float(v) => visitor.visit_f64(*v),
            Value::Int(v) => visitor.visit_f64(*v as f64),
            other => Err(ValueDeserializeError::type_mismatch("f64", other)),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::String(s) => {
                let mut chars = s.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => visitor.visit_char(c),
                    _ => Err(ValueDeserializeError::new(format!(
                        "expected single-character string, got string of length {}",
                        s.chars().count()
                    ))),
                }
            }
            other => Err(ValueDeserializeError::type_mismatch("char", other)),
        }
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::String(s) => visitor.visit_borrowed_str(s.as_str()),
            other => Err(ValueDeserializeError::type_mismatch("string", other)),
        }
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::String(s) => visitor.visit_borrowed_bytes(s.as_bytes()),
            Value::Array(items) => visitor.visit_seq(ValueSeqAccess { iter: items.iter() }),
            other => Err(ValueDeserializeError::type_mismatch(
                "byte array or string",
                other,
            )),
        }
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Null => visitor.visit_unit(),
            other => Err(ValueDeserializeError::type_mismatch("null", other)),
        }
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => visitor.visit_seq(ValueSeqAccess { iter: items.iter() }),
            other => Err(ValueDeserializeError::type_mismatch("array", other)),
        }
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => {
                if items.len() != len {
                    return Err(de::Error::invalid_length(
                        items.len(),
                        &FixedLengthExpected(len),
                    ));
                }
                let mut seq = ValueSeqAccess { iter: items.iter() };
                let value = visitor.visit_seq(&mut seq)?;
                if seq.iter.len() != 0 {
                    return Err(de::Error::invalid_length(
                        items.len(),
                        &FixedLengthExpected(len),
                    ));
                }
                Ok(value)
            }
            other => Err(ValueDeserializeError::type_mismatch("array", other)),
        }
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Object(entries) => visitor.visit_map(ValueMapAccess {
                iter: entries.iter(),
                pending_value: None,
            }),
            other => Err(ValueDeserializeError::type_mismatch("object", other)),
        }
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::String(variant) => visitor.visit_enum(ValueEnumAccess {
                variant: variant.as_str(),
                payload: None,
            }),
            Value::Object(entries) => {
                if entries.len() != 1 {
                    return Err(ValueDeserializeError::new(format!(
                        "expected externally tagged enum object with 1 entry, found {}",
                        entries.len()
                    )));
                }
                let mut iter = entries.iter();
                if let Some((variant, payload)) = iter.next() {
                    visitor.visit_enum(ValueEnumAccess {
                        variant: variant.as_str(),
                        payload: Some(payload),
                    })
                } else {
                    Err(ValueDeserializeError::new(
                        "expected non-empty object for enum",
                    ))
                }
            }
            other => Err(ValueDeserializeError::type_mismatch(
                "string or single-entry object for enum",
                other,
            )),
        }
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

struct FixedLengthExpected(usize);

impl de::Expected for FixedLengthExpected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "an array of length {}", self.0)
    }
}

struct ValueSeqAccess<'de> {
    iter: slice::Iter<'de, Value>,
}

impl<'de> SeqAccess<'de> for ValueSeqAccess<'de> {
    type Error = ValueDeserializeError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some(value) => seed.deserialize(ValueDeserializer::new(value)).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.len())
    }
}

struct ValueMapAccess<'de> {
    iter: btree_map::Iter<'de, String, Value>,
    pending_value: Option<&'de Value>,
}

impl<'de> MapAccess<'de> for ValueMapAccess<'de> {
    type Error = ValueDeserializeError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, value)) => {
                self.pending_value = Some(value);
                seed.deserialize(BorrowedStrDeserializer {
                    value: key.as_str(),
                })
                .map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let value = self.pending_value.take().ok_or_else(|| {
            ValueDeserializeError::new("next_value_seed called before next_key_seed")
        })?;
        seed.deserialize(ValueDeserializer::new(value))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.len())
    }
}

struct BorrowedStrDeserializer<'de> {
    value: &'de str,
}

impl<'de> Deserializer<'de> for BorrowedStrDeserializer<'de> {
    type Error = ValueDeserializeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_borrowed_str(self.value)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct ValueEnumAccess<'de> {
    variant: &'de str,
    payload: Option<&'de Value>,
}

impl<'de> EnumAccess<'de> for ValueEnumAccess<'de> {
    type Error = ValueDeserializeError;
    type Variant = ValueVariantAccess<'de>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let variant = seed.deserialize(BorrowedStrDeserializer {
            value: self.variant,
        })?;
        Ok((
            variant,
            ValueVariantAccess {
                payload: self.payload,
            },
        ))
    }
}

struct ValueVariantAccess<'de> {
    payload: Option<&'de Value>,
}

impl<'de> VariantAccess<'de> for ValueVariantAccess<'de> {
    type Error = ValueDeserializeError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        match self.payload {
            None | Some(Value::Null) => Ok(()),
            Some(other) => Err(ValueDeserializeError::type_mismatch("unit variant", other)),
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let payload = self.payload.ok_or_else(|| {
            ValueDeserializeError::new("expected payload for newtype enum variant")
        })?;
        seed.deserialize(ValueDeserializer::new(payload))
    }

    fn tuple_variant<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let payload = self
            .payload
            .ok_or_else(|| ValueDeserializeError::new("expected payload for tuple enum variant"))?;
        ValueDeserializer::new(payload).deserialize_tuple(len, visitor)
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let payload = self.payload.ok_or_else(|| {
            ValueDeserializeError::new("expected payload for struct enum variant")
        })?;
        ValueDeserializer::new(payload).deserialize_map(visitor)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use super::{Value, ValueDeserializeError, ValueDeserializer};

    #[test]
    fn constructors_and_accessors() {
        assert!(Value::null().is_null());
        assert_eq!(Value::default(), Value::Null);
        assert_eq!(Value::null().as_bool(), None);

        assert_eq!(Value::bool(true).as_bool(), Some(true));
        assert_eq!(Value::bool(false).as_i64(), None);

        assert_eq!(Value::int(42).as_i64(), Some(42));
        assert_eq!(Value::int(42).as_f64(), Some(42.0));
        assert_eq!(Value::int(42).as_str(), None);

        assert_eq!(Value::float(3.5).as_f64(), Some(3.5));
        assert_eq!(Value::float(3.5).as_i64(), None);

        assert_eq!(Value::string("hello").as_str(), Some("hello"));
        assert_eq!(Value::string("hello").as_array(), None);

        let arr = Value::array(vec![Value::int(1), Value::string("two")]);
        assert_eq!(arr.as_array().map(<[Value]>::len), Some(2));
        assert_eq!(arr.as_object(), None);

        let mut map = BTreeMap::new();
        map.insert("a".to_owned(), Value::bool(true));
        let obj = Value::object(map);
        assert_eq!(
            obj.as_object().and_then(|m| m.get("a")),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn from_conversions() {
        assert_eq!(Value::from(()), Value::Null);
        assert_eq!(Value::from(true), Value::Bool(true));
        assert_eq!(Value::from(-8_i8), Value::Int(-8));
        assert_eq!(Value::from(-16_i16), Value::Int(-16));
        assert_eq!(Value::from(-32_i32), Value::Int(-32));
        assert_eq!(Value::from(-64_i64), Value::Int(-64));
        assert_eq!(Value::from(8_u8), Value::Int(8));
        assert_eq!(Value::from(16_u16), Value::Int(16));
        assert_eq!(Value::from(32_u32), Value::Int(32));
        assert_eq!(Value::from(1.5_f32), Value::Float(1.5));
        assert_eq!(Value::from(2.5_f64), Value::Float(2.5));
        assert_eq!(Value::from("abc"), Value::String("abc".to_owned()));
        assert_eq!(
            Value::from(String::from("xyz")),
            Value::String("xyz".to_owned())
        );
        assert_eq!(
            Value::from(Cow::Borrowed("cow")),
            Value::String("cow".to_owned())
        );
        assert_eq!(Value::from(None::<i32>), Value::Null);
        assert_eq!(Value::from(Some(7_i32)), Value::Int(7));
        assert_eq!(
            Value::from(vec![1_i32, 2_i32]),
            Value::Array(vec![Value::Int(1), Value::Int(2)])
        );

        let mut map = BTreeMap::new();
        map.insert("k".to_owned(), "v");
        let obj = Value::from(map);
        assert_eq!(
            obj.as_object().and_then(|m| m.get("k")),
            Some(&Value::String("v".to_owned()))
        );
    }

    #[test]
    fn serde_json_roundtrip() {
        let mut nested = BTreeMap::new();
        nested.insert("enabled".to_owned(), Value::Bool(true));
        nested.insert("ratio".to_owned(), Value::Float(0.25));

        let mut root = BTreeMap::new();
        root.insert("null".to_owned(), Value::Null);
        root.insert("count".to_owned(), Value::Int(-99));
        root.insert("name".to_owned(), Value::String("flagship".to_owned()));
        root.insert(
            "tags".to_owned(),
            Value::Array(vec![Value::string("a"), Value::int(2)]),
        );
        root.insert("nested".to_owned(), Value::Object(nested));

        let value = Value::Object(root);
        let json = serde_json::to_string(&value).unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, value);

        let from_json_val = Value::from(serde_json::from_str::<serde_json::Value>(&json).unwrap());
        assert_eq!(from_json_val, value);
    }

    #[test]
    fn deserialize_into_complex_struct_and_borrowed_str() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Config<'a> {
            title: &'a str,
            retries: u16,
            threshold: f64,
            enabled: bool,
            optional_note: Option<&'a str>,
            weights: Vec<i32>,
            mode: Mode,
            meta: BTreeMap<String, String>,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        enum Mode {
            Fast,
            Weighted { factor: f32 },
            Tagged(u32),
            Pair(String, bool),
        }

        let mut meta = BTreeMap::new();
        meta.insert("env".to_owned(), Value::string("prod"));

        let mut mode_fields = BTreeMap::new();
        mode_fields.insert("factor".to_owned(), Value::float(2.5));
        let mut mode_obj = BTreeMap::new();
        mode_obj.insert("Weighted".to_owned(), Value::Object(mode_fields));

        let mut root = BTreeMap::new();
        root.insert("title".to_owned(), Value::string("checkout"));
        root.insert("retries".to_owned(), Value::int(3));
        root.insert("threshold".to_owned(), Value::int(10));
        root.insert("enabled".to_owned(), Value::bool(true));
        root.insert("optionalNote".to_owned(), Value::Null);
        root.insert(
            "weights".to_owned(),
            Value::array(vec![Value::int(1), Value::int(-2), Value::int(5)]),
        );
        root.insert("mode".to_owned(), Value::Object(mode_obj));
        root.insert("meta".to_owned(), Value::Object(meta));
        root.insert("ignoredExtra".to_owned(), Value::string("skip-me"));

        let value = Value::Object(root);
        let cfg: Config<'_> = value.deserialize_into().unwrap();
        assert_eq!(cfg.title, "checkout");
        assert_eq!(cfg.retries, 3);
        assert!((cfg.threshold - 10.0).abs() < f64::EPSILON);
        assert!(cfg.enabled);
        assert_eq!(cfg.optional_note, None);
        assert_eq!(cfg.weights, vec![1, -2, 5]);
        assert_eq!(cfg.mode, Mode::Weighted { factor: 2.5 });
        assert_eq!(cfg.meta.get("env").map(String::as_str), Some("prod"));

        // Unit enum variant
        let fast: Mode = Value::string("Fast").deserialize_into().unwrap();
        assert_eq!(fast, Mode::Fast);

        // Newtype enum variant
        let mut tagged_map = BTreeMap::new();
        tagged_map.insert("Tagged".to_owned(), Value::int(77));
        let tagged: Mode = Value::Object(tagged_map).deserialize_into().unwrap();
        assert_eq!(tagged, Mode::Tagged(77));

        // Tuple enum variant
        let mut pair_map = BTreeMap::new();
        pair_map.insert(
            "Pair".to_owned(),
            Value::array(vec![Value::string("ok"), Value::bool(false)]),
        );
        let pair: Mode = Value::Object(pair_map).deserialize_into().unwrap();
        assert_eq!(pair, Mode::Pair("ok".to_owned(), false));
    }

    #[test]
    fn deserialize_errors_and_bounds() {
        // Type mismatch
        let err: ValueDeserializeError = Value::string("nope")
            .deserialize_into::<bool>()
            .unwrap_err();
        assert!(err.message().contains("expected boolean"));

        // Negative int into unsigned type
        let err = Value::int(-1).deserialize_into::<u64>().unwrap_err();
        assert!(err.message().contains("out of range"));

        // Overflow into u8
        let err = Value::int(256).deserialize_into::<u8>().unwrap_err();
        assert!(err.message().contains("out of range"));

        // Float into integer rejected
        let err = Value::float(1.5).deserialize_into::<i64>().unwrap_err();
        assert!(err.message().contains("expected i64"));

        // Multi-char string into char rejected
        let err = Value::string("ab").deserialize_into::<char>().unwrap_err();
        assert!(err.message().contains("single-character"));

        // Valid single char succeeds
        let ch: char = Value::string("x").deserialize_into().unwrap();
        assert_eq!(ch, 'x');

        // Direct ValueDeserializer usage
        let val = Value::int(99);
        let n = i64::deserialize(ValueDeserializer::new(&val)).unwrap();
        assert_eq!(n, 99);
    }

    #[test]
    fn deserialize_into_value_itself() {
        let mut map = BTreeMap::new();
        map.insert(
            "nested".to_owned(),
            Value::array(vec![Value::int(1), Value::Null]),
        );
        let original = Value::Object(map);
        let cloned: Value = original.deserialize_into().unwrap();
        assert_eq!(cloned, original);
    }

    #[test]
    fn try_float_and_non_finite_serialization_policy() {
        assert_eq!(Value::try_float(1.5), Some(Value::Float(1.5)));
        assert_eq!(Value::try_float(-0.0), Some(Value::Float(-0.0)));
        assert_eq!(Value::try_float(f64::NAN), None);
        assert_eq!(Value::try_float(f64::INFINITY), None);
        assert_eq!(Value::try_float(f64::NEG_INFINITY), None);

        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = serde_json::to_string(&Value::Float(non_finite)).unwrap_err();
            assert!(
                err.to_string()
                    .contains("cannot serialize non-finite float"),
                "unexpected error for {non_finite}: {err}"
            );
            // Infallible conversion into serde_json::Value maps non-finite floats to null.
            assert_eq!(
                serde_json::Value::from(Value::Float(non_finite)),
                serde_json::Value::Null
            );
        }
    }

    #[test]
    fn value_get_and_to_serde_json_roundtrip() {
        let mut map = BTreeMap::new();
        map.insert("a".to_owned(), Value::int(7));
        map.insert("b".to_owned(), Value::float(2.5));
        map.insert("c".to_owned(), Value::string("ok"));
        let obj = Value::Object(map);

        assert_eq!(obj.get("a"), Some(&Value::Int(7)));
        assert_eq!(obj.get("missing"), None);
        assert_eq!(Value::int(1).get("a"), None);

        let json_val: serde_json::Value = obj.clone().into();
        assert_eq!(Value::from(json_val), obj);
    }

    #[test]
    fn numeric_eq_and_cmp_numeric_are_exact_across_int_and_float() {
        use std::cmp::Ordering;

        assert!(Value::Int(42).numeric_eq(&Value::Float(42.0)));
        assert!(Value::Float(-0.0).numeric_eq(&Value::Int(0)));
        assert_eq!(
            Value::Int(42).cmp_numeric(&Value::Float(42.5)),
            Some(Ordering::Less)
        );
        assert_eq!(
            Value::Int(-1).cmp_numeric(&Value::Float(-1.5)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Value::Int(-2).cmp_numeric(&Value::Float(-1.5)),
            Some(Ordering::Less)
        );

        // Beyond 2^53 exact f64 range: must not lose precision!
        let exact_2_53 = 9_007_199_254_740_992_i64;
        assert!(Value::Int(exact_2_53).numeric_eq(&Value::Float(9_007_199_254_740_992.0)));
        assert!(!Value::Int(exact_2_53 + 1).numeric_eq(&Value::Float(9_007_199_254_740_992.0)));
        assert_eq!(
            Value::Int(exact_2_53 + 1).cmp_numeric(&Value::Float(9_007_199_254_740_992.0)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Value::Int(i64::MAX).cmp_numeric(&Value::Float(9_223_372_036_854_775_808.0)),
            Some(Ordering::Less)
        );
        assert_eq!(
            Value::Int(i64::MIN).cmp_numeric(&Value::Float(-9_223_372_036_854_775_808.0)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            Value::Int(i64::MAX).cmp_numeric(&Value::Float(f64::INFINITY)),
            Some(Ordering::Less)
        );
        assert_eq!(
            Value::Int(i64::MIN).cmp_numeric(&Value::Float(f64::NEG_INFINITY)),
            Some(Ordering::Greater)
        );
        assert_eq!(Value::Int(0).cmp_numeric(&Value::Float(f64::NAN)), None);
        assert!(!Value::Float(f64::NAN).numeric_eq(&Value::Float(f64::NAN)));
        assert_eq!(Value::Int(1).cmp_numeric(&Value::string("1")), None);
    }

    #[test]
    fn deserializer_accepts_integral_floats_and_guards_f32_and_u64_overflow() {
        assert_eq!(Value::float(1.0).deserialize_into::<u32>().unwrap(), 1);
        assert_eq!(Value::float(1e3).deserialize_into::<i64>().unwrap(), 1_000);
        assert_eq!(Value::float(-0.0).deserialize_into::<u64>().unwrap(), 0);
        assert_eq!(Value::float(-42.0).deserialize_into::<i8>().unwrap(), -42);
        assert_eq!(Value::float(255.0).deserialize_into::<u8>().unwrap(), 255);
        assert_eq!(
            Value::float(1e20).deserialize_into::<u128>().unwrap(),
            100_000_000_000_000_000_000
        );
        assert_eq!(
            Value::float(-1e20).deserialize_into::<i128>().unwrap(),
            -100_000_000_000_000_000_000
        );

        // Out-of-range or non-integral floats rejected for integer types.
        assert!(Value::float(1.5).deserialize_into::<u32>().is_err());
        assert!(Value::float(-1.0).deserialize_into::<u32>().is_err());
        assert!(
            Value::float(9_223_372_036_854_775_808.0)
                .deserialize_into::<i64>()
                .is_err()
        );
        assert!(
            Value::float(f64::INFINITY)
                .deserialize_into::<i64>()
                .is_err()
        );
        assert!(Value::float(f64::NAN).deserialize_into::<u64>().is_err());

        // Finite f64 overflowing f32 is rejected instead of becoming inf.
        let f32_err = Value::float(1e300).deserialize_into::<f32>().unwrap_err();
        assert!(f32_err.message().contains("out of range for f32"));
        assert!(
            (Value::float(1.5).deserialize_into::<f32>().unwrap() - 1.5_f32).abs() < f32::EPSILON
        );

        // u64 > i64::MAX rejected when deserializing into Value.
        let too_large = (i64::MAX as u64) + 1;
        let err = serde_json::from_str::<Value>(&too_large.to_string()).unwrap_err();
        assert!(err.to_string().contains("exceeds i64::MAX"));
    }

    #[test]
    fn json_conversion_guards_against_excessive_recursion_depth() {
        let mut deep = serde_json::Value::from(1);
        for _ in 0..200 {
            deep = serde_json::Value::Array(vec![deep]);
        }
        assert!(super::exceeds_json_depth(&deep, super::MAX_JSON_DEPTH));
        assert!(Value::try_from_json_ref(&deep).is_none());

        // Infallible conversions must not stack overflow.
        let truncated = Value::from_json_ref(&deep);
        let roundtripped: serde_json::Value = truncated.into();
        assert!(roundtripped.is_array());
    }

    #[test]
    fn fixed_length_deserialization_enforces_exact_length() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct PairStruct(i64, i64);

        #[derive(Debug, PartialEq, Deserialize)]
        enum Tagged {
            Pair(i64, i64),
        }

        let too_few = Value::array(vec![Value::int(1)]);
        let exact = Value::array(vec![Value::int(1), Value::int(2)]);
        let too_many = Value::array(vec![Value::int(1), Value::int(2), Value::int(3)]);

        // Tuples
        assert_eq!(exact.deserialize_into::<(i64, i64)>().unwrap(), (1, 2));
        let err = too_few.deserialize_into::<(i64, i64)>().unwrap_err();
        assert!(err.message().contains("invalid length 1"), "{err}");
        let err = too_many.deserialize_into::<(i64, i64)>().unwrap_err();
        assert!(err.message().contains("invalid length 3"), "{err}");

        // Fixed-size arrays
        assert_eq!(exact.deserialize_into::<[i64; 2]>().unwrap(), [1, 2]);
        let err = too_few.deserialize_into::<[i64; 2]>().unwrap_err();
        assert!(err.message().contains("invalid length 1"), "{err}");
        let err = too_many.deserialize_into::<[i64; 2]>().unwrap_err();
        assert!(err.message().contains("invalid length 3"), "{err}");

        assert_eq!(
            Value::array(vec![]).deserialize_into::<[i64; 0]>().unwrap(),
            [0_i64; 0]
        );
        let err = too_few.deserialize_into::<[i64; 0]>().unwrap_err();
        assert!(err.message().contains("invalid length 1"), "{err}");

        // Tuple structs
        assert_eq!(
            exact.deserialize_into::<PairStruct>().unwrap(),
            PairStruct(1, 2)
        );
        let err = too_few.deserialize_into::<PairStruct>().unwrap_err();
        assert!(err.message().contains("invalid length 1"), "{err}");
        let err = too_many.deserialize_into::<PairStruct>().unwrap_err();
        assert!(err.message().contains("invalid length 3"), "{err}");

        // Tuple enum variants
        let wrap = |payload: Value| {
            let mut m = BTreeMap::new();
            m.insert("Pair".to_owned(), payload);
            Value::Object(m)
        };
        assert_eq!(
            wrap(exact).deserialize_into::<Tagged>().unwrap(),
            Tagged::Pair(1, 2)
        );
        let err = wrap(too_few).deserialize_into::<Tagged>().unwrap_err();
        assert!(err.message().contains("invalid length 1"), "{err}");
        let err = wrap(too_many).deserialize_into::<Tagged>().unwrap_err();
        assert!(err.message().contains("invalid length 3"), "{err}");
    }
}
