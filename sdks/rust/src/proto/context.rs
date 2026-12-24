//! Pure evaluation context normalization, validation, wire serialization,
//! and canonical cache-key derivation.
//!
//! Enforces Flagship's evaluation context schema limits without allocating oversized
//! buffers and without leaking raw context values into error messages or `Debug`.

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::eval::Value;
use serde::Serialize;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use crate::openfeature::context::EffectiveTargetingKey;
use crate::openfeature::{ContextValue, ContextView, EvaluationContext};

use super::types::{
    MAX_CONTEXT_ATTRIBUTES, MAX_CONTEXT_DEPTH, MAX_CONTEXT_KEY_LEN, MAX_CONTEXT_NODES,
    MAX_CONTEXT_PAYLOAD_BYTES,
};

const TARGETING_KEY: &str = "targetingKey";
const FLAG_KEY: &str = "flagKey";
const MAX_ESCAPED_PATH_LEN: usize = 160;
/// Maximum exact integer in IEEE-754 double precision (`Number.MAX_SAFE_INTEGER = 2^53 - 1`).
const MAX_JS_SAFE_INT: i64 = (1_i64 << 53) - 1;
/// Minimum exact integer in IEEE-754 double precision (`Number.MIN_SAFE_INTEGER = -(2^53 - 1)`).
const MIN_JS_SAFE_INT: i64 = -MAX_JS_SAFE_INT;
const MAX_JS_SAFE_UINT: u64 = (1_u64 << 53) - 1;
const MAX_JS_SAFE_INT_F64: f64 = 9_007_199_254_740_991.0;

/// Expected typed accessor kind included in [`EvaluationCacheKey`] so lookups
/// with different expected types cannot collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpectedFlagType {
    /// Any dynamic value.
    Any,
    /// Boolean flag evaluation.
    Bool,
    /// String flag evaluation.
    String,
    /// Signed 64-bit integer flag evaluation.
    Int,
    /// 64-bit floating-point flag evaluation.
    Float,
    /// Structured object/JSON flag evaluation.
    Object,
}

impl ExpectedFlagType {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Bool => "bool",
            Self::String => "string",
            Self::Int => "int",
            Self::Float => "float",
            Self::Object => "object",
        }
    }
}

/// Validation or normalization error for an evaluation context.
///
/// Error messages describe only the violated limit and an escaped, bounded
/// attribute path; raw context values are **never** included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextError {
    message: String,
}

impl ContextError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the sanitized diagnostic message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ContextError {}

/// Canonical, deterministic cache key derived from `(flag_key, expected_type, context)`.
///
/// Stores the canonical representation in an [`Arc<str>`] so cloning or
/// indexing the key across cache structures shares a single heap allocation.
/// Both [`fmt::Debug`] and [`fmt::Display`] omit raw context attributes and
/// display only a deterministic 64-bit FNV-1a fingerprint and byte length.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct EvaluationCacheKey {
    canonical: Arc<str>,
    fingerprint: u64,
}

impl EvaluationCacheKey {
    /// Returns the byte length of the underlying canonical representation.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.canonical.len()
    }

    /// Returns a deterministic 64-bit fingerprint suitable for redacted diagnostics.
    #[must_use]
    pub const fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    fn from_canonical(canonical: String) -> Self {
        let fingerprint = fnv1a_64(canonical.as_bytes());
        Self {
            canonical: Arc::from(canonical),
            fingerprint,
        }
    }
}

impl fmt::Debug for EvaluationCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluationCacheKey")
            .field("fingerprint", &format_args!("{:016x}", self.fingerprint))
            .field("byte_len", &self.canonical.len())
            .finish()
    }
}

impl fmt::Display for EvaluationCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cache-key:{:016x}({}B)",
            self.fingerprint,
            self.canonical.len()
        )
    }
}

/// Validated, key-sorted evaluation context ready for wire encoding or caching.
///
/// [`fmt::Debug`] intentionally redacts all attribute names and values.
#[derive(Clone, PartialEq)]
pub struct NormalizedContext {
    values: BTreeMap<String, JsonValue>,
}

impl fmt::Debug for NormalizedContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NormalizedContext")
            .field("attribute_count", &self.values.len())
            .field("requires_post", &self.requires_post())
            .finish_non_exhaustive()
    }
}

impl NormalizedContext {
    /// Returns the sorted top-level JSON attribute map.
    #[must_use]
    pub const fn values(&self) -> &BTreeMap<String, JsonValue> {
        &self.values
    }

    /// Returns the normalized targeting key, if present as a string.
    #[must_use]
    pub fn targeting_key(&self) -> Option<&str> {
        self.values.get(TARGETING_KEY).and_then(JsonValue::as_str)
    }

    /// Returns `true` if any attribute cannot be losslessly round-tripped through
    /// Flagship's `GET /evaluate` query parameter coercion (`coerceQueryParam`)
    /// and therefore requires a JSON `POST` body.
    ///
    /// Returns `true` for:
    /// - a context attribute named `"flagKey"`, which collides with the
    ///   `GET /evaluate` `?flagKey=` query parameter,
    /// - structured values (`null`, arrays, or nested objects),
    /// - string values (including `targetingKey`) that `coerceQueryParam` would
    ///   coerce into a boolean (`"true"`, `"false"`) or a finite JS number,
    /// - integers outside the JS safe integer range (`-(2^53 - 1)..=(2^53 - 1)`),
    ///   which `coerceQueryParam` would leave as strings on the server.
    #[must_use]
    pub fn requires_post(&self) -> bool {
        self.values.contains_key(FLAG_KEY) || self.values.values().any(value_requires_post)
    }

    /// Converts the normalized attributes into a [`serde_json::Map`].
    #[must_use]
    pub fn to_json_object(&self) -> JsonMap<String, JsonValue> {
        let mut map = JsonMap::with_capacity(self.values.len());
        for (key, value) in &self.values {
            map.insert(key.clone(), value.clone());
        }
        map
    }

    /// Serializes a `/evaluate` `POST` JSON payload `{"flagKey": ..., "context": ...}`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] if JSON serialization fails.
    pub fn to_evaluate_body(&self, flag_key: &str) -> Result<Vec<u8>, ContextError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct EvaluateBody<'a> {
            flag_key: &'a str,
            context: &'a BTreeMap<String, JsonValue>,
        }

        serde_json::to_vec(&EvaluateBody {
            flag_key,
            context: &self.values,
        })
        .map_err(|_| ContextError::new("failed to serialize evaluation request body"))
    }

    /// Serializes an OFREP `POST` JSON payload `{"context": ...}`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] if JSON serialization fails.
    pub fn to_ofrep_body(&self) -> Result<Vec<u8>, ContextError> {
        #[derive(Serialize)]
        struct OfrepBody<'a> {
            context: &'a BTreeMap<String, JsonValue>,
        }

        serde_json::to_vec(&OfrepBody {
            context: &self.values,
        })
        .map_err(|_| ContextError::new("failed to serialize OFREP request body"))
    }

    /// Builds deterministic, key-sorted `GET /evaluate` query pairs.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] if the context contains a `"flagKey"` attribute
    /// (which would collide with the `?flagKey=` query parameter) or values that
    /// cannot be losslessly represented as `GET /evaluate` query parameters
    /// without server-side `coerceQueryParam` type corruption (structured values,
    /// boolean/numeric-looking strings including `targetingKey`, or integers
    /// outside JavaScript's safe integer range). Callers should fall back to
    /// `POST /evaluate`.
    pub fn query_pairs(&self, flag_key: &str) -> Result<Vec<(String, String)>, ContextError> {
        let mut pairs = Vec::with_capacity(self.values.len() + 1);
        for (key, value) in &self.values {
            let path = ContextPath::Root(key);
            if key == FLAG_KEY {
                return Err(invalid_context(
                    Some(&path),
                    "collides with the GET flagKey query parameter and requires a JSON POST body",
                ));
            }
            pairs.push((key.clone(), primitive_query_value(value, &path)?));
        }
        pairs.push((FLAG_KEY.to_owned(), flag_key.to_owned()));
        pairs.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(pairs)
    }

    /// Computes a deterministic, redacted [`EvaluationCacheKey`] for `(flag_key, expected_type, self)`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError`] if canonical serialization fails.
    pub fn cache_key(
        &self,
        flag_key: &str,
        expected_type: ExpectedFlagType,
    ) -> Result<EvaluationCacheKey, ContextError> {
        let canonical = serde_json::to_string(&(flag_key, expected_type.as_str(), &self.values))
            .map_err(|_| ContextError::new("failed to compute canonical evaluation cache key"))?;
        Ok(EvaluationCacheKey::from_canonical(canonical))
    }
}

/// Normalizes and validates an [`EvaluationContext`] against all Flagship schema limits.
///
/// A dedicated `targeting_key` (including `Some("")`) overrides any custom `"targetingKey"`
/// attribute (which is skipped before validation).
///
/// # Errors
///
/// Returns [`ContextError`] if any attribute count, top-level key length, nesting depth,
/// visited-node count, numeric finiteness, or serialized payload size limit is exceeded.
pub fn normalize_context(context: &EvaluationContext) -> Result<NormalizedContext, ContextError> {
    let fields = context.fields();
    if fields.len() > MAX_CONTEXT_ATTRIBUTES + 1 {
        return Err(too_many_attributes());
    }

    let mut values = BTreeMap::new();
    let mut visited: usize = 0;

    let targeting_key = context.targeting_key();
    if let Some(tk) = targeting_key {
        let path = ContextPath::Root(TARGETING_KEY);
        visit_node(&mut visited, &path)?;
        values.insert(TARGETING_KEY.to_owned(), JsonValue::String(tk.to_owned()));
    }

    for (key, value) in fields {
        if targeting_key.is_some() && key == TARGETING_KEY {
            continue;
        }
        let path = ContextPath::Root(key);
        validate_key(key, &path)?;
        let normalized = normalize_context_value(value, &path, 1, &mut visited)?;
        values.insert(key.clone(), normalized);
    }

    if values.len() > MAX_CONTEXT_ATTRIBUTES {
        return Err(too_many_attributes());
    }

    validate_payload_size(&values)?;
    Ok(NormalizedContext { values })
}

/// Materializes and normalizes a layered [`ContextView`] into a [`NormalizedContext`].
///
/// # Errors
///
/// Returns [`ContextError`] if the merged context violates any Flagship schema limit.
pub fn normalize_context_view(view: ContextView<'_>) -> Result<NormalizedContext, ContextError> {
    let owned = view.to_owned_context();
    normalize_context(&owned)
}

/// Validates a layered [`ContextView`] against all Flagship schema limits,
/// including the exact [`MAX_CONTEXT_PAYLOAD_BYTES`] (32 KiB) JavaScript
/// `JSON.stringify` UTF-8 byte budget, without materializing an owned
/// [`EvaluationContext`] or intermediate `BTreeMap<String, JsonValue>`.
///
/// Iterates [`ContextView`]'s merged layers directly in key-sorted precedence
/// order with zero heap allocations for primitive, string, timestamp, array, and object
/// contexts.
///
/// # Errors
///
/// Returns [`ContextError`] if any attribute count, top-level key length, nesting depth,
/// visited-node count, numeric finiteness, or serialized payload size limit is exceeded.
pub fn validate_context_view(view: ContextView<'_>) -> Result<(), ContextError> {
    if view.is_empty() {
        return Ok(());
    }

    let mut visited: usize = 0;
    let mut top_level_count: usize = 0;
    let mut bytes: usize = 0;
    let mut payload_too_large = !add_bytes_checked(&mut bytes, 2); // '{}'
    let mut first_entry = true;

    let effective_tk = view.effective_targeting_key();
    if let Some(tk) = effective_tk {
        let path = ContextPath::Root(TARGETING_KEY);
        top_level_count = top_level_count.saturating_add(1);
        first_entry = false;
        if !payload_too_large {
            payload_too_large |= !add_js_string_bytes(TARGETING_KEY, &mut bytes);
            payload_too_large |= !add_bytes_checked(&mut bytes, 1); // ':'
        }
        match tk {
            EffectiveTargetingKey::Dedicated(s) => {
                visit_node(&mut visited, &path)?;
                if !payload_too_large {
                    payload_too_large |= !add_js_string_bytes(s, &mut bytes);
                }
            }
            EffectiveTargetingKey::Custom(val) => {
                validate_context_value_and_count(
                    val,
                    &path,
                    1,
                    &mut visited,
                    &mut bytes,
                    &mut payload_too_large,
                )?;
            }
        }
    }

    for (key, value) in view.iter_merged() {
        if key == TARGETING_KEY {
            continue;
        }
        top_level_count = top_level_count.saturating_add(1);
        if top_level_count > MAX_CONTEXT_ATTRIBUTES {
            return Err(too_many_attributes());
        }
        let path = ContextPath::Root(key);
        validate_key(key, &path)?;
        if !payload_too_large {
            if !first_entry {
                payload_too_large |= !add_bytes_checked(&mut bytes, 1); // ','
            }
            payload_too_large |= !add_js_string_bytes(key, &mut bytes);
            payload_too_large |= !add_bytes_checked(&mut bytes, 1); // ':'
        }
        first_entry = false;
        validate_context_value_and_count(
            value,
            &path,
            1,
            &mut visited,
            &mut bytes,
            &mut payload_too_large,
        )?;
    }

    if payload_too_large {
        return Err(payload_too_large_error());
    }

    Ok(())
}

/// Normalizes an optional targeting key and a [`BTreeMap<String, Value>`] into a [`NormalizedContext`].
///
/// # Errors
///
/// Returns [`ContextError`] if any schema limit is exceeded.
pub fn normalize_map(
    targeting_key: Option<&str>,
    attributes: &BTreeMap<String, Value>,
) -> Result<NormalizedContext, ContextError> {
    if attributes.len() > MAX_CONTEXT_ATTRIBUTES + 1 {
        return Err(too_many_attributes());
    }

    let mut values = BTreeMap::new();
    let mut visited: usize = 0;

    let tk = targeting_key;
    if let Some(tk) = tk {
        let path = ContextPath::Root(TARGETING_KEY);
        visit_node(&mut visited, &path)?;
        values.insert(TARGETING_KEY.to_owned(), JsonValue::String(tk.to_owned()));
    }

    for (key, value) in attributes {
        if tk.is_some() && key == TARGETING_KEY {
            continue;
        }
        let path = ContextPath::Root(key);
        validate_key(key, &path)?;
        let normalized = normalize_eval_value(value, &path, 1, &mut visited)?;
        values.insert(key.clone(), normalized);
    }

    if values.len() > MAX_CONTEXT_ATTRIBUTES {
        return Err(too_many_attributes());
    }

    validate_payload_size(&values)?;
    Ok(NormalizedContext { values })
}

enum ContextPath<'a> {
    Root(&'a str),
    Field { parent: &'a Self, key: &'a str },
    Index { parent: &'a Self, index: usize },
}

fn normalize_context_value(
    value: &ContextValue,
    path: &ContextPath<'_>,
    depth: usize,
    visited: &mut usize,
) -> Result<JsonValue, ContextError> {
    check_depth(path, depth)?;
    visit_node(visited, path)?;

    match value {
        ContextValue::Null => Ok(JsonValue::Null),
        ContextValue::Bool(v) => Ok(JsonValue::Bool(*v)),
        ContextValue::Int(v) => Ok(JsonValue::Number(JsonNumber::from(*v))),
        ContextValue::Float(v) => {
            let num = finite_number(*v, path)?;
            Ok(JsonValue::Number(num))
        }
        ContextValue::String(s) => Ok(JsonValue::String(s.clone())),
        ContextValue::DateTime(ts) => {
            if !ts.is_valid_js_date() {
                return Err(invalid_context(
                    Some(path),
                    "contains a timestamp outside the valid ECMAScript Date range",
                ));
            }
            Ok(JsonValue::String(ts.to_js_iso_string()))
        }
        ContextValue::Array(items) => {
            let mut array = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let child = ContextPath::Index {
                    parent: path,
                    index,
                };
                array.push(normalize_context_value(item, &child, depth + 1, visited)?);
            }
            Ok(JsonValue::Array(array))
        }
        ContextValue::Object(entries) => {
            let mut object = JsonMap::with_capacity(entries.len());
            for (key, entry_val) in entries {
                let child = ContextPath::Field { parent: path, key };
                let normalized = normalize_context_value(entry_val, &child, depth + 1, visited)?;
                object.insert(key.clone(), normalized);
            }
            Ok(JsonValue::Object(object))
        }
    }
}

fn normalize_eval_value(
    value: &Value,
    path: &ContextPath<'_>,
    depth: usize,
    visited: &mut usize,
) -> Result<JsonValue, ContextError> {
    check_depth(path, depth)?;
    visit_node(visited, path)?;

    match value {
        Value::Null => Ok(JsonValue::Null),
        Value::Bool(v) => Ok(JsonValue::Bool(*v)),
        Value::Int(v) => Ok(JsonValue::Number(JsonNumber::from(*v))),
        Value::Float(v) => {
            let num = finite_number(*v, path)?;
            Ok(JsonValue::Number(num))
        }
        Value::String(s) => Ok(JsonValue::String(s.clone())),
        Value::Array(items) => {
            let mut array = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let child = ContextPath::Index {
                    parent: path,
                    index,
                };
                array.push(normalize_eval_value(item, &child, depth + 1, visited)?);
            }
            Ok(JsonValue::Array(array))
        }
        Value::Object(entries) => {
            let mut object = JsonMap::with_capacity(entries.len());
            for (key, entry_val) in entries {
                let child = ContextPath::Field { parent: path, key };
                let normalized = normalize_eval_value(entry_val, &child, depth + 1, visited)?;
                object.insert(key.clone(), normalized);
            }
            Ok(JsonValue::Object(object))
        }
    }
}

fn record_bytes(bytes: &mut usize, payload_too_large: &mut bool, added: usize) {
    if !*payload_too_large {
        *payload_too_large |= !add_bytes_checked(bytes, added);
    }
}

fn validate_context_value_and_count(
    value: &ContextValue,
    path: &ContextPath<'_>,
    depth: usize,
    visited: &mut usize,
    bytes: &mut usize,
    payload_too_large: &mut bool,
) -> Result<(), ContextError> {
    check_depth(path, depth)?;
    visit_node(visited, path)?;

    match value {
        ContextValue::Null | ContextValue::Bool(true) => {
            record_bytes(bytes, payload_too_large, 4);
            Ok(())
        }
        ContextValue::Bool(false) => {
            record_bytes(bytes, payload_too_large, 5);
            Ok(())
        }
        ContextValue::Int(v) => {
            if !*payload_too_large {
                record_bytes(bytes, payload_too_large, js_i64_byte_len(*v));
            }
            Ok(())
        }
        ContextValue::Float(v) => {
            if !v.is_finite() {
                return Err(invalid_context(Some(path), "contains a non-finite number"));
            }
            if !*payload_too_large {
                record_bytes(
                    bytes,
                    payload_too_large,
                    crate::eval::format_js_number_len(*v),
                );
            }
            Ok(())
        }
        ContextValue::String(s) => {
            if !*payload_too_large {
                *payload_too_large |= !add_js_string_bytes(s, bytes);
            }
            Ok(())
        }
        ContextValue::DateTime(ts) => {
            if !ts.is_valid_js_date() {
                return Err(invalid_context(
                    Some(path),
                    "contains a timestamp outside the valid ECMAScript Date range",
                ));
            }
            let formatted = ts.format_js_iso_stack();
            if !*payload_too_large {
                *payload_too_large |= !add_js_string_bytes(formatted.as_str(), bytes);
            }
            Ok(())
        }
        ContextValue::Array(items) => {
            record_bytes(bytes, payload_too_large, 2); // '[]'
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    record_bytes(bytes, payload_too_large, 1); // ','
                }
                let child = ContextPath::Index {
                    parent: path,
                    index,
                };
                validate_context_value_and_count(
                    item,
                    &child,
                    depth + 1,
                    visited,
                    bytes,
                    payload_too_large,
                )?;
            }
            Ok(())
        }
        ContextValue::Object(entries) => {
            record_bytes(bytes, payload_too_large, 2); // '{}'
            for (index, (key, entry_val)) in entries.iter().enumerate() {
                let child = ContextPath::Field { parent: path, key };
                if !*payload_too_large {
                    if index != 0 {
                        *payload_too_large |= !add_bytes_checked(bytes, 1); // ','
                    }
                    *payload_too_large |= !add_js_string_bytes(key, bytes);
                    *payload_too_large |= !add_bytes_checked(bytes, 1); // ':'
                }
                validate_context_value_and_count(
                    entry_val,
                    &child,
                    depth + 1,
                    visited,
                    bytes,
                    payload_too_large,
                )?;
            }
            Ok(())
        }
    }
}

fn too_many_attributes() -> ContextError {
    ContextError::new(format!(
        "evaluation context exceeds the maximum of {MAX_CONTEXT_ATTRIBUTES} top-level attributes"
    ))
}

fn check_depth(path: &ContextPath<'_>, depth: usize) -> Result<(), ContextError> {
    if depth > MAX_CONTEXT_DEPTH {
        return Err(invalid_context(
            Some(path),
            &format!("exceeds maximum nesting depth of {MAX_CONTEXT_DEPTH}"),
        ));
    }
    Ok(())
}

fn visit_node(visited: &mut usize, path: &ContextPath<'_>) -> Result<(), ContextError> {
    *visited = visited.saturating_add(1);
    if *visited > MAX_CONTEXT_NODES {
        return Err(invalid_context(
            Some(path),
            &format!("exceeds the maximum of {MAX_CONTEXT_NODES} visited values"),
        ));
    }
    Ok(())
}

fn validate_key(key: &str, path: &ContextPath<'_>) -> Result<(), ContextError> {
    // Count UTF-16 code units to match JavaScript `key.length` validation.
    let utf16_len = key.encode_utf16().count();
    if utf16_len == 0 || utf16_len > MAX_CONTEXT_KEY_LEN {
        return Err(invalid_context(
            Some(path),
            &format!("key must contain between 1 and {MAX_CONTEXT_KEY_LEN} UTF-16 code units"),
        ));
    }
    Ok(())
}

fn finite_number(value: f64, path: &ContextPath<'_>) -> Result<JsonNumber, ContextError> {
    JsonNumber::from_f64(value)
        .ok_or_else(|| invalid_context(Some(path), "contains a non-finite number"))
}

/// Returns `true` if `value` would be coerced by `GET /evaluate` query-parameter
/// parsing into a boolean or number instead of remaining a string.
fn would_coerce_query_param(value: &str) -> bool {
    if value == "true" || value == "false" {
        return true;
    }
    if let Ok(number) = value.parse::<f64>()
        && number.is_finite()
        && crate::eval::format_js_number(number) == value
        && (number.fract() != 0.0 || number.abs() <= MAX_JS_SAFE_INT_F64)
    {
        return true;
    }
    false
}

fn number_is_get_safe(num: &JsonNumber) -> bool {
    if let Some(i) = num.as_i64() {
        (MIN_JS_SAFE_INT..=MAX_JS_SAFE_INT).contains(&i)
    } else if let Some(u) = num.as_u64() {
        u <= MAX_JS_SAFE_UINT
    } else if let Some(f) = num.as_f64() {
        f.is_finite() && (f.fract() != 0.0 || f.abs() <= MAX_JS_SAFE_INT_F64)
    } else {
        false
    }
}

fn value_requires_post(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => true,
        JsonValue::Bool(_) => false,
        JsonValue::Number(num) => !number_is_get_safe(num),
        JsonValue::String(s) => would_coerce_query_param(s),
    }
}

fn primitive_query_value(
    value: &JsonValue,
    path: &ContextPath<'_>,
) -> Result<String, ContextError> {
    match value {
        JsonValue::Bool(v) => Ok(v.to_string()),
        JsonValue::Number(num) => {
            if !number_is_get_safe(num) {
                return Err(invalid_context(
                    Some(path),
                    "contains a number outside JavaScript's safe integer range and requires a JSON POST body",
                ));
            }
            if let Some(i) = num.as_i64() {
                Ok(i.to_string())
            } else if let Some(u) = num.as_u64() {
                Ok(u.to_string())
            } else if let Some(f) = num.as_f64()
                && f.is_finite()
            {
                Ok(crate::eval::format_js_number(f))
            } else {
                Err(invalid_context(
                    Some(path),
                    "contains a JSON number outside the supported numeric range",
                ))
            }
        }
        JsonValue::String(s) => {
            if would_coerce_query_param(s) {
                return Err(invalid_context(
                    Some(path),
                    "contains a string that GET query coercion would alter and requires a JSON POST body",
                ));
            }
            Ok(s.clone())
        }
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => {
            Err(invalid_context(Some(path), "requires a JSON request body"))
        }
    }
}

fn payload_too_large_error() -> ContextError {
    ContextError::new(format!(
        "evaluation context exceeds the maximum serialized size of {MAX_CONTEXT_PAYLOAD_BYTES} bytes"
    ))
}

/// Validates that the UTF-8 byte length of JavaScript `JSON.stringify(values)`
/// does not exceed [`MAX_CONTEXT_PAYLOAD_BYTES`] (including ES262
/// `Number::toString` formatting for floating-point numbers).
fn validate_payload_size(values: &BTreeMap<String, JsonValue>) -> Result<(), ContextError> {
    let mut bytes: usize = 0;
    if !add_js_object_bytes(values.iter(), &mut bytes) {
        return Err(payload_too_large_error());
    }
    Ok(())
}

fn add_bytes_checked(bytes: &mut usize, added: usize) -> bool {
    if added > MAX_CONTEXT_PAYLOAD_BYTES.saturating_sub(*bytes) {
        *bytes = MAX_CONTEXT_PAYLOAD_BYTES;
        return false;
    }
    *bytes += added;
    true
}

fn add_js_object_bytes<'a, I>(entries: I, bytes: &mut usize) -> bool
where
    I: IntoIterator<Item = (&'a String, &'a JsonValue)>,
{
    // Opening '{' and closing '}' (2 bytes).
    if !add_bytes_checked(bytes, 2) {
        return false;
    }
    let mut first = true;
    for (key, value) in entries {
        if !first && !add_bytes_checked(bytes, 1) {
            return false;
        }
        first = false;
        if !add_js_string_bytes(key, bytes) {
            return false;
        }
        // ':' separator
        if !add_bytes_checked(bytes, 1) {
            return false;
        }
        if !add_js_value_bytes(value, bytes) {
            return false;
        }
    }
    true
}

fn add_js_value_bytes(value: &JsonValue, bytes: &mut usize) -> bool {
    match value {
        JsonValue::Null | JsonValue::Bool(true) => add_bytes_checked(bytes, 4),
        JsonValue::Bool(false) => add_bytes_checked(bytes, 5),
        JsonValue::Number(num) => add_bytes_checked(bytes, js_json_number_byte_len(num)),
        JsonValue::String(s) => add_js_string_bytes(s, bytes),
        JsonValue::Array(items) => {
            // Opening '[' and closing ']' (2 bytes).
            if !add_bytes_checked(bytes, 2) {
                return false;
            }
            for (idx, item) in items.iter().enumerate() {
                if idx != 0 && !add_bytes_checked(bytes, 1) {
                    return false;
                }
                if !add_js_value_bytes(item, bytes) {
                    return false;
                }
            }
            true
        }
        JsonValue::Object(map) => add_js_object_bytes(map.iter(), bytes),
    }
}

fn add_js_string_bytes(value: &str, bytes: &mut usize) -> bool {
    // Opening and closing quotes.
    if !add_bytes_checked(bytes, 2) {
        return false;
    }
    for ch in value.chars() {
        let added = match ch {
            '"' | '\\' | '\u{0008}' | '\t' | '\n' | '\u{000C}' | '\r' => 2,
            c if (c as u32) < 0x20 => 6, // \u00XX
            c => c.len_utf8(),
        };
        if !add_bytes_checked(bytes, added) {
            return false;
        }
    }
    true
}

fn js_i64_byte_len(v: i64) -> usize {
    if (MIN_JS_SAFE_INT..=MAX_JS_SAFE_INT).contains(&v) {
        return decimal_i64_len(v);
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "ECMAScript JSON.stringify formats numbers as IEEE-754 f64"
    )]
    let f = v as f64;
    crate::eval::format_js_number_len(f)
}

fn js_json_number_byte_len(num: &JsonNumber) -> usize {
    if let Some(i) = num.as_i64()
        && (MIN_JS_SAFE_INT..=MAX_JS_SAFE_INT).contains(&i)
    {
        return decimal_i64_len(i);
    }
    if let Some(u) = num.as_u64()
        && u <= MAX_JS_SAFE_UINT
    {
        return decimal_u64_len(u);
    }
    if let Some(f) = num.as_f64() {
        return crate::eval::format_js_number_len(f);
    }
    num.to_string().len()
}

const fn decimal_u64_len(mut n: u64) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

const fn decimal_i64_len(n: i64) -> usize {
    if n < 0 {
        1 + decimal_u64_len(n.unsigned_abs())
    } else {
        decimal_u64_len(n.unsigned_abs())
    }
}

fn invalid_context(path: Option<&ContextPath<'_>>, problem: &str) -> ContextError {
    let message = path.map_or_else(
        || problem.to_owned(),
        |path| format!("context attribute {} {problem}", escaped_path(path)),
    );
    ContextError::new(message)
}

fn escaped_path(path: &ContextPath<'_>) -> String {
    let mut content = String::with_capacity(MAX_ESCAPED_PATH_LEN);
    let mut truncated = false;
    append_escaped_path(path, &mut content, &mut truncated);

    let mut out = String::with_capacity(content.len() + 5);
    out.push('"');
    out.push_str(&content);
    if truncated {
        out.push('…');
    }
    out.push('"');
    out
}

fn append_escaped_path(path: &ContextPath<'_>, output: &mut String, truncated: &mut bool) {
    if *truncated {
        return;
    }

    match path {
        ContextPath::Root(key) => append_escaped_text(key, output, truncated),
        ContextPath::Field { parent, key } => {
            append_escaped_path(parent, output, truncated);
            append_complete(".", output, truncated);
            append_escaped_text(key, output, truncated);
        }
        ContextPath::Index { parent, index } => {
            append_escaped_path(parent, output, truncated);
            append_complete(&format!("[{index}]"), output, truncated);
        }
    }
}

fn append_escaped_text(value: &str, output: &mut String, truncated: &mut bool) {
    for ch in value.chars() {
        let seq = if is_bidi_or_format(ch) {
            ch.escape_unicode().to_string()
        } else {
            ch.escape_debug().to_string()
        };
        append_complete(&seq, output, truncated);
        if *truncated {
            return;
        }
    }
}

fn append_complete(sequence: &str, output: &mut String, truncated: &mut bool) {
    if *truncated {
        return;
    }
    if output.len() + sequence.len() > MAX_ESCAPED_PATH_LEN {
        *truncated = true;
        return;
    }
    output.push_str(sequence);
}

const fn is_bidi_or_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

// Keep Hash import utilized cleanly via EvaluationCacheKey's derive.
const _: fn(&EvaluationCacheKey) -> u64 = |key| {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
};
