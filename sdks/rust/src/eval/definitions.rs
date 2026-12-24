//! Wire definition parsing (`WireDefinitions`) and compiled, immutable evaluation
//! snapshots (`ValidatedSnapshot`).
//!
//! Parsing separates envelope-level validity from per-flag validity: a malformed
//! individual flag definition is isolated as an invalid entry that reports
//! [`EvalError::ParseError`] when evaluated, without preventing valid sibling flags
//! in the same snapshot from compiling and evaluating.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::Value;
use super::coercion::{OrderingTarget, is_json_primitive, js_string_json, normalize_case};
use super::context::CompiledAttribute;
use super::types::EvalError;
use super::value::{MAX_JSON_DEPTH, exceeds_json_depth};

/// Default attribute name used for percentage rollouts when none is configured.
pub(super) const DEFAULT_ROLLOUT_ATTRIBUTE: &str = "targetingKey";
/// Maximum condition nesting depth (`depth <= 5`).
pub(super) const MAX_CONDITION_DEPTH: usize = 5;
const LARGE_SET_THRESHOLD: usize = 16;

fn empty_metadata_arc() -> Arc<BTreeMap<String, Value>> {
    static EMPTY: OnceLock<Arc<BTreeMap<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(BTreeMap::new())))
}

struct RawWireEnvelope {
    flags: BTreeMap<String, Box<RawValue>>,
    metadata: Option<Box<RawValue>>,
}

impl<'de> Deserialize<'de> for RawWireEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        enum EnvelopeField {
            Flags,
            Metadata,
            Ignore,
        }

        impl<'de> Deserialize<'de> for EnvelopeField {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct FieldVisitor;

                impl serde::de::Visitor<'_> for FieldVisitor {
                    type Value = EnvelopeField;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a definitions envelope field name")
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        match value {
                            "flags" => Ok(EnvelopeField::Flags),
                            "metadata" => Ok(EnvelopeField::Metadata),
                            _ => Ok(EnvelopeField::Ignore),
                        }
                    }
                }

                deserializer.deserialize_identifier(FieldVisitor)
            }
        }

        struct EnvelopeVisitor;

        impl<'de> serde::de::Visitor<'de> for EnvelopeVisitor {
            type Value = RawWireEnvelope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object definitions envelope")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut flags: Option<BTreeMap<String, Box<RawValue>>> = None;
                let mut metadata: Option<Option<Box<RawValue>>> = None;

                while let Some(field) = map.next_key::<EnvelopeField>()? {
                    match field {
                        EnvelopeField::Flags => {
                            if flags.is_some() {
                                return Err(serde::de::Error::duplicate_field("flags"));
                            }
                            flags = Some(map.next_value()?);
                        }
                        EnvelopeField::Metadata => {
                            if metadata.is_some() {
                                return Err(serde::de::Error::duplicate_field("metadata"));
                            }
                            metadata = Some(map.next_value()?);
                        }
                        EnvelopeField::Ignore => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let flags = flags.ok_or_else(|| serde::de::Error::missing_field("flags"))?;
                Ok(RawWireEnvelope {
                    flags,
                    metadata: metadata.flatten(),
                })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

fn extract_metadata_version(raw: Option<&RawValue>) -> Option<String> {
    let raw = raw?;
    let parsed = serde_json::from_str::<serde_json::Value>(raw.get()).ok()?;
    parsed
        .as_object()?
        .get("version")?
        .as_str()
        .map(str::to_owned)
}

fn extract_json_envelope(
    value: &serde_json::Value,
) -> Result<(&serde_json::Map<String, serde_json::Value>, Option<String>), EvalError> {
    let Some(root) = value.as_object() else {
        return Err(EvalError::parse_error(
            "definitions response JSON could not be parsed",
        ));
    };
    let Some(flags_map) = root.get("flags").and_then(serde_json::Value::as_object) else {
        return Err(EvalError::parse_error(
            "definitions response JSON could not be parsed",
        ));
    };

    let version = root
        .get("metadata")
        .and_then(serde_json::Value::as_object)
        .and_then(|meta| meta.get("version"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);

    Ok((flags_map, version))
}

/// Raw wire payload deserialized from Flagship's `/definitions` endpoint.
///
/// Each flag entry is retained as a raw JSON value so that structural or recursion
/// errors inside one flag cannot reject valid sibling flags. Call
/// [`WireDefinitions::compile`] (or [`ValidatedSnapshot::from_wire`]) to produce an
/// immutable, pre-compiled [`ValidatedSnapshot`].
pub struct WireDefinitions {
    flags: BTreeMap<String, Box<RawValue>>,
    version: Option<String>,
}

impl<'de> Deserialize<'de> for WireDefinitions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawWireEnvelope::deserialize(deserializer)?;
        let version = extract_metadata_version(raw.metadata.as_deref());
        Ok(Self {
            flags: raw.flags,
            version,
        })
    }
}

impl WireDefinitions {
    /// Parses a Flagship definitions JSON string into [`WireDefinitions`].
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if the top-level JSON envelope is invalid or
    /// does not contain an object `flags` map.
    pub fn from_json_str(json: &str) -> Result<Self, EvalError> {
        serde_json::from_str(json)
            .map_err(|_| EvalError::parse_error("definitions response JSON could not be parsed"))
    }

    /// Parses a Flagship definitions UTF-8 JSON byte slice into [`WireDefinitions`].
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if `bytes` is not valid UTF-8 or does not
    /// contain a valid definitions envelope.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, EvalError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| EvalError::parse_error("definitions response JSON could not be parsed"))?;
        Self::from_json_str(text)
    }

    /// Converts an already-parsed [`serde_json::Value`] envelope into [`WireDefinitions`].
    ///
    /// Individual flag entries nested deeper than 128 levels are isolated as malformed
    /// entries so deeply nested trees cannot overflow the stack or reject sibling flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if `value` is not a JSON object containing an
    /// object `flags` map.
    pub fn from_json_value(value: &serde_json::Value) -> Result<Self, EvalError> {
        let (flags_map, version) = extract_json_envelope(value)?;

        let mut flags = BTreeMap::new();
        for (key, flag_val) in flags_map {
            let raw = if exceeds_json_depth(flag_val, MAX_JSON_DEPTH) {
                // Isolate excessively nested flag entries without overflowing `to_raw_value`.
                RawValue::from_string("null".to_owned()).map_err(|_| {
                    EvalError::parse_error("definitions response JSON could not be parsed")
                })?
            } else {
                serde_json::value::to_raw_value(flag_val).map_err(|_| {
                    EvalError::parse_error("definitions response JSON could not be parsed")
                })?
            };
            flags.insert(key.clone(), raw);
        }

        Ok(Self { flags, version })
    }

    /// Returns the envelope's `metadata.version` string, if present.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Returns the number of flag entries present in the wire envelope.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flags.len()
    }

    /// Returns `true` if the wire envelope contains no flags.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    /// Validates and pre-compiles this wire payload into an immutable [`ValidatedSnapshot`].
    #[must_use]
    pub fn compile(self) -> ValidatedSnapshot {
        ValidatedSnapshot::from_wire(self)
    }
}

impl fmt::Debug for WireDefinitions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireDefinitions")
            .field("flag_count", &self.flags.len())
            .field("has_version", &self.version.is_some())
            .finish()
    }
}

/// Immutable, validated, and pre-compiled flag definitions snapshot.
///
/// Rules are evaluated in wire array order (as delivered by `/definitions`),
/// dotted attribute paths are pre-split,
/// targets are pre-normalized for leaf-level `case_sensitive`, and variations are indexed
/// for O(1) serving. `ValidatedSnapshot` is `Send + Sync` and designed to be shared behind
/// `Arc` (or `ArcSwap`) across concurrent evaluations.
pub struct ValidatedSnapshot {
    pub(super) flags: BTreeMap<String, FlagEntry>,
    version: Option<String>,
}

impl ValidatedSnapshot {
    /// Compiles a [`WireDefinitions`] payload into a [`ValidatedSnapshot`].
    ///
    /// Malformed individual flags are isolated as per-flag [`EvalError::ParseError`]
    /// entries so sibling flags remain evaluable.
    #[must_use]
    pub fn from_wire(wire: WireDefinitions) -> Self {
        let mut flags = BTreeMap::new();
        for (key, raw) in wire.flags {
            let entry = compile_raw_flag(&key, &raw);
            flags.insert(key, entry);
        }

        Self {
            flags,
            version: wire.version,
        }
    }

    /// Parses and compiles a JSON definitions string directly into a [`ValidatedSnapshot`].
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if the top-level definitions envelope is invalid.
    pub fn from_json_str(json: &str) -> Result<Self, EvalError> {
        WireDefinitions::from_json_str(json).map(Self::from_wire)
    }

    /// Parses and compiles a UTF-8 JSON definitions byte slice into a [`ValidatedSnapshot`].
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if `bytes` is not valid UTF-8 or has an invalid
    /// definitions envelope.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, EvalError> {
        WireDefinitions::from_json_bytes(bytes).map(Self::from_wire)
    }

    /// Compiles an already-parsed [`serde_json::Value`] envelope into a [`ValidatedSnapshot`].
    ///
    /// Individual flag entries nested deeper than 128 levels are isolated as per-flag
    /// [`EvalError::ParseError`] entries.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if `value` is not a valid definitions envelope.
    pub fn from_json_value(value: &serde_json::Value) -> Result<Self, EvalError> {
        let (flags_map, version) = extract_json_envelope(value)?;

        let mut flags = BTreeMap::new();
        for (key, flag_val) in flags_map {
            let entry = if exceeds_json_depth(flag_val, MAX_JSON_DEPTH) {
                FlagEntry::Invalid(EvalError::malformed_flag_entry(key))
            } else {
                compile_json_flag(key, flag_val)
            };
            flags.insert(key.clone(), entry);
        }

        Ok(Self { flags, version })
    }

    /// Returns the snapshot's `metadata.version` string from the definitions envelope, if present.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Returns the total number of flag entries (valid and malformed) in this snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flags.len()
    }

    /// Returns `true` if this snapshot contains no flags.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    /// Returns `true` if `flag_key` is present in this snapshot.
    #[must_use]
    pub fn contains_flag(&self, flag_key: &str) -> bool {
        self.flags.contains_key(flag_key)
    }

    /// Iterates over all flag keys present in this snapshot in sorted order.
    pub fn flag_keys(&self) -> impl Iterator<Item = &str> {
        self.flags.keys().map(String::as_str)
    }

    /// Looks up a compiled flag in this snapshot in a single map lookup.
    ///
    /// Use the returned [`FlagRef`] to inspect disabled state or evaluate the flag
    /// without re-searching the snapshot map.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::FlagNotFound`] if `flag_key` is absent, or
    /// [`EvalError::ParseError`] if the flag definition is malformed.
    pub fn get_flag(&self, flag_key: &str) -> Result<FlagRef<'_>, EvalError> {
        let Some(entry) = self.flags.get(flag_key) else {
            return Err(EvalError::flag_not_found(flag_key));
        };
        match entry {
            FlagEntry::Invalid(err) => Err(err.clone()),
            FlagEntry::Valid(flag) => Ok(FlagRef(flag)),
        }
    }

    /// Checks whether `flag_key` is a valid disabled flag in this snapshot without
    /// evaluating targeting rules or checking variation value types.
    ///
    /// Performs zero heap allocations when returning `Ok(...)`.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::FlagNotFound`] if `flag_key` is absent, or
    /// [`EvalError::ParseError`] if the flag definition is malformed or has an
    /// undefined `default_variation`.
    pub fn disabled_flag_metadata(
        &self,
        flag_key: &str,
    ) -> Result<Option<&Arc<BTreeMap<String, Value>>>, EvalError> {
        self.get_flag(flag_key)?.disabled_metadata()
    }

    /// Returns the sorted list of flag keys added, removed, or modified compared
    /// to `previous`.
    #[must_use]
    pub fn diff_flag_keys(&self, previous: Option<&Self>) -> Vec<String> {
        let Some(prev) = previous else {
            return self.flags.keys().cloned().collect();
        };
        let mut changed = Vec::new();
        for (key, next_entry) in &self.flags {
            if prev.flags.get(key) != Some(next_entry) {
                changed.push(key.clone());
            }
        }
        for key in prev.flags.keys() {
            if !self.flags.contains_key(key) {
                changed.push(key.clone());
            }
        }
        changed.sort();
        changed
    }
}

impl From<WireDefinitions> for ValidatedSnapshot {
    fn from(wire: WireDefinitions) -> Self {
        Self::from_wire(wire)
    }
}

impl fmt::Debug for ValidatedSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedSnapshot")
            .field("flag_count", &self.flags.len())
            .field("has_version", &self.version.is_some())
            .finish()
    }
}

/// Borrowed handle to a validated, pre-compiled flag inside a [`ValidatedSnapshot`].
///
/// Returned by [`ValidatedSnapshot::get_flag`] so callers can inspect disabled state
/// and evaluate the flag directly without performing a second snapshot lookup.
#[derive(Clone, Copy)]
pub struct FlagRef<'a>(pub(super) &'a CompiledFlag);

impl<'a> FlagRef<'a> {
    /// Returns `true` if this flag is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.0.enabled
    }

    /// Returns the flag's metadata when the flag is disabled, or `None` when enabled,
    /// without evaluating targeting rules or checking variation value types.
    ///
    /// Performs zero heap allocations when returning `Ok(...)`.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if the disabled flag's `default_variation` is
    /// not defined.
    pub fn disabled_metadata(&self) -> Result<Option<&'a Arc<BTreeMap<String, Value>>>, EvalError> {
        if self.0.enabled {
            return Ok(None);
        }
        match &self.0.default_variation {
            VariationRef::Resolved(idx) if self.0.variations.get(*idx).is_some() => {
                Ok(Some(&self.0.metadata))
            }
            VariationRef::Resolved(_) => {
                Err(EvalError::undefined_variation(&self.0.definition_key, ""))
            }
            VariationRef::Missing(name) => {
                Err(EvalError::undefined_variation(&self.0.definition_key, name))
            }
        }
    }
}

impl fmt::Debug for FlagRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagRef")
            .field("enabled", &self.0.enabled)
            .finish()
    }
}

#[derive(PartialEq)]
pub(super) enum FlagEntry {
    Valid(CompiledFlag),
    Invalid(EvalError),
}

#[derive(PartialEq)]
pub(super) struct CompiledFlag {
    /// The flag definition's internal `"key"` field (verified equal to its map key).
    pub(super) definition_key: String,
    pub(super) enabled: bool,
    pub(super) default_variation: VariationRef,
    pub(super) variations: Vec<CompiledVariation>,
    pub(super) metadata: Arc<BTreeMap<String, Value>>,
    pub(super) rules: Vec<CompiledRule>,
}

#[derive(PartialEq)]
pub(super) struct CompiledVariation {
    pub(super) name: Arc<str>,
    pub(super) value: Value,
}

#[derive(PartialEq, Eq)]
pub(super) enum VariationRef {
    Resolved(usize),
    Missing(String),
}

#[derive(PartialEq)]
pub(super) struct CompiledRule {
    pub(super) conditions: Vec<CompiledCondition>,
    pub(super) serve_variation: VariationRef,
    pub(super) rollout: Option<CompiledRollout>,
}

pub(super) struct CompiledRollout {
    pub(super) percentage: f64,
    pub(super) attribute: CompiledAttribute,
    pub(super) is_split: bool,
}

impl PartialEq for CompiledRollout {
    fn eq(&self, other: &Self) -> bool {
        self.percentage.to_bits() == other.percentage.to_bits()
            && self.attribute == other.attribute
            && self.is_split == other.is_split
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StringOperator {
    Equals,
    NotEquals,
    Contains,
    StartsWith,
    EndsWith,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OrderingOperator {
    GreaterThan,
    LessThan,
    GreaterThanOrEquals,
    LessThanOrEquals,
}

#[derive(PartialEq, Eq)]
pub(super) enum StringSet {
    Small(Box<[String]>),
    Large(HashSet<String>),
}

impl StringSet {
    fn from_vec(values: Vec<String>) -> Self {
        if values.len() > LARGE_SET_THRESHOLD {
            Self::Large(values.into_iter().collect())
        } else {
            Self::Small(values.into_boxed_slice())
        }
    }

    pub(super) fn contains(&self, candidate: &str) -> bool {
        match self {
            Self::Small(items) => items.iter().any(|item| item == candidate),
            Self::Large(set) => set.contains(candidate),
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum StringOpTarget {
    /// Non-primitive target with `not_equals`: matches `null`, rejects scalars.
    NonPrimitiveNotEquals,
    /// Exact comparison only (either `case_sensitive == true`, or non-string primitive target).
    Exact(String),
    /// Case-insensitive string target: uses `folded` when `actual` is a string,
    /// and `raw` when `actual` is a non-string scalar (bool/number).
    CaseInsensitiveString { raw: String, folded: String },
}

#[derive(PartialEq, Eq)]
pub(super) enum InTargets {
    /// Case-sensitive membership over all non-null array elements.
    Exact(StringSet),
    /// Case-insensitive membership (string-to-string folding only):
    /// - String `actual`: matches `folded_strings` case-insensitively or `exact_non_strings` case-sensitively.
    /// - Non-string scalar `actual`: matches `exact_strings` or `exact_non_strings` case-sensitively.
    CaseInsensitive {
        exact_strings: StringSet,
        exact_non_strings: StringSet,
        folded_strings: StringSet,
    },
}

#[derive(PartialEq, Eq)]
pub(super) enum HasOpTarget {
    /// Exact comparison only (either `case_sensitive == true`, or non-string primitive target).
    Exact(String),
    /// Case-insensitive string target (string-to-string folding only):
    /// uses `folded` for string elements and `raw` for non-string scalar elements.
    CaseInsensitiveString { raw: String, folded: String },
}

#[derive(PartialEq)]
pub(super) enum CompiledCondition {
    AlwaysFalse,
    And(Vec<Self>),
    Or(Vec<Self>),
    StringOp {
        attribute: CompiledAttribute,
        operator: StringOperator,
        target: StringOpTarget,
        case_sensitive: bool,
    },
    OrderingOp {
        attribute: CompiledAttribute,
        operator: OrderingOperator,
        target: OrderingTarget,
    },
    InOp {
        attribute: CompiledAttribute,
        negated: bool,
        targets: InTargets,
        case_sensitive: bool,
    },
    HasOp {
        attribute: CompiledAttribute,
        negated: bool,
        target: HasOpTarget,
        case_sensitive: bool,
    },
}

fn compile_raw_flag(lookup_key: &str, raw: &RawValue) -> FlagEntry {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw.get()) else {
        return FlagEntry::Invalid(EvalError::malformed_flag_entry(lookup_key));
    };

    compile_json_flag(lookup_key, &parsed)
}

/// Validates and compiles a single flag entry from a `/definitions` snapshot payload.
fn compile_json_flag(lookup_key: &str, definition: &serde_json::Value) -> FlagEntry {
    let malformed = || FlagEntry::Invalid(EvalError::malformed_flag_entry(lookup_key));

    let Some(flag) = definition.as_object() else {
        return malformed();
    };

    let Some(definition_key) = flag.get("key").and_then(serde_json::Value::as_str) else {
        return malformed();
    };
    if definition_key != lookup_key {
        return malformed();
    }

    let Some(enabled) = flag.get("enabled").and_then(serde_json::Value::as_bool) else {
        return malformed();
    };

    let Some(default_name) = flag
        .get("default_variation")
        .and_then(serde_json::Value::as_str)
    else {
        return malformed();
    };

    let Some(raw_variations) = flag
        .get("variations")
        .and_then(serde_json::Value::as_object)
    else {
        return malformed();
    };

    // Sort variations canonically by key so compiled `variations` vectors and
    // `VariationRef::Resolved(idx)` indices are order-independent even if
    // `serde_json/preserve_order` is enabled in the dependency graph.
    let mut sorted_variations: Vec<(&str, &serde_json::Value)> = raw_variations
        .iter()
        .map(|(name, val)| (name.as_str(), val))
        .collect();
    sorted_variations.sort_unstable_by_key(|(name, _)| *name);

    let mut variations = Vec::with_capacity(sorted_variations.len());
    let mut variation_index = BTreeMap::new();
    for (name, val) in sorted_variations {
        let Some(compiled_val) = Value::try_from_json_ref(val) else {
            return malformed();
        };
        let idx = variations.len();
        variations.push(CompiledVariation {
            name: Arc::from(name),
            value: compiled_val,
        });
        variation_index.insert(name, idx);
    }

    let default_variation = resolve_variation_ref(default_name, &variation_index);

    // Filter unsupported metadata entries (objects, arrays, null, non-finite numbers) and
    // non-object metadata values silently, matching TS `metadata.ts`, Remote, and Client modes.
    let metadata =
        if let Some(raw_meta) = flag.get("metadata").and_then(serde_json::Value::as_object) {
            let mut map = BTreeMap::new();
            for (k, v) in raw_meta {
                if is_valid_metadata_value(v)
                    && let Some(val) = Value::try_from_json_ref(v)
                {
                    map.insert(k.clone(), val);
                }
            }
            if map.is_empty() {
                empty_metadata_arc()
            } else {
                Arc::new(map)
            }
        } else {
            empty_metadata_arc()
        };

    let Some(raw_rules) = flag.get("rules").and_then(serde_json::Value::as_array) else {
        return malformed();
    };

    let mut rules = Vec::with_capacity(raw_rules.len());
    for raw_rule in raw_rules {
        let Ok(compiled) = compile_rule(raw_rule, &variation_index) else {
            return malformed();
        };
        rules.push(compiled);
    }

    FlagEntry::Valid(CompiledFlag {
        definition_key: definition_key.to_owned(),
        enabled,
        default_variation,
        variations,
        metadata,
        rules,
    })
}

fn is_valid_metadata_value(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(_) | serde_json::Value::Bool(_) => true,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

fn compile_rule(
    raw_rule: &serde_json::Value,
    variation_index: &BTreeMap<&str, usize>,
) -> Result<CompiledRule, ()> {
    let rule = raw_rule.as_object().ok_or(())?;

    let serve_name = rule
        .get("serve_variation")
        .and_then(serde_json::Value::as_str)
        .ok_or(())?;

    let raw_conditions = rule
        .get("conditions")
        .and_then(serde_json::Value::as_array)
        .ok_or(())?;

    let mut conditions = Vec::with_capacity(raw_conditions.len());
    for cond in raw_conditions {
        conditions.push(compile_condition(cond, 0)?);
    }

    let serve_variation = resolve_variation_ref(serve_name, variation_index);
    let rollout = compile_rollout(rule.get("rollout"))?;

    Ok(CompiledRule {
        conditions,
        serve_variation,
        rollout,
    })
}

fn compile_rollout(value: Option<&serde_json::Value>) -> Result<Option<CompiledRollout>, ()> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let rollout = raw.as_object().ok_or(())?;
    let percentage = rollout
        .get("percentage")
        .and_then(serde_json::Value::as_f64)
        .filter(|p| p.is_finite() && (0.0..=100.0).contains(p))
        .ok_or(())?;

    let attr_str = match rollout.get("attribute") {
        None => DEFAULT_ROLLOUT_ATTRIBUTE,
        Some(v) => {
            let s = v.as_str().ok_or(())?;
            if s.is_empty() {
                DEFAULT_ROLLOUT_ATTRIBUTE
            } else {
                s
            }
        }
    };
    let is_split = percentage < 100.0;

    Ok(Some(CompiledRollout {
        percentage,
        attribute: CompiledAttribute::new(attr_str),
        is_split,
    }))
}

fn compile_condition(condition: &serde_json::Value, depth: usize) -> Result<CompiledCondition, ()> {
    if depth > MAX_CONDITION_DEPTH {
        return Err(());
    }
    let obj = condition.as_object().ok_or(())?;

    if let Some(logical_op) = obj.get("logical_operator") {
        let op_str = logical_op.as_str().ok_or(())?;
        let raw_clauses = obj
            .get("clauses")
            .and_then(serde_json::Value::as_array)
            .ok_or(())?;

        let mut clauses = Vec::with_capacity(raw_clauses.len());
        for clause in raw_clauses {
            clauses.push(compile_condition(clause, depth + 1)?);
        }

        return match op_str {
            "AND" => Ok(CompiledCondition::And(clauses)),
            "OR" => Ok(CompiledCondition::Or(clauses)),
            _ => Err(()),
        };
    }

    let attribute = obj
        .get("attribute")
        .and_then(serde_json::Value::as_str)
        .ok_or(())?;
    let operator = obj
        .get("operator")
        .and_then(serde_json::Value::as_str)
        .ok_or(())?;
    let target = obj.get("value").ok_or(())?;
    // Only boolean `false` disables case sensitivity; absent, `true`, or non-boolean
    // `case_sensitive` values default to case-sensitive matching.
    let case_sensitive = obj.get("case_sensitive") != Some(&serde_json::Value::Bool(false));

    let compiled_attr = CompiledAttribute::new(attribute);

    match operator {
        "equals" => Ok(compile_string_op(
            compiled_attr,
            StringOperator::Equals,
            target,
            case_sensitive,
        )),
        "not_equals" => Ok(compile_string_op(
            compiled_attr,
            StringOperator::NotEquals,
            target,
            case_sensitive,
        )),
        "contains" => Ok(compile_string_op(
            compiled_attr,
            StringOperator::Contains,
            target,
            case_sensitive,
        )),
        "starts_with" => Ok(compile_string_op(
            compiled_attr,
            StringOperator::StartsWith,
            target,
            case_sensitive,
        )),
        "ends_with" => Ok(compile_string_op(
            compiled_attr,
            StringOperator::EndsWith,
            target,
            case_sensitive,
        )),
        "greater_than" => Ok(CompiledCondition::OrderingOp {
            attribute: compiled_attr,
            operator: OrderingOperator::GreaterThan,
            target: OrderingTarget::compile(target),
        }),
        "less_than" => Ok(CompiledCondition::OrderingOp {
            attribute: compiled_attr,
            operator: OrderingOperator::LessThan,
            target: OrderingTarget::compile(target),
        }),
        "greater_than_or_equals" => Ok(CompiledCondition::OrderingOp {
            attribute: compiled_attr,
            operator: OrderingOperator::GreaterThanOrEquals,
            target: OrderingTarget::compile(target),
        }),
        "less_than_or_equals" => Ok(CompiledCondition::OrderingOp {
            attribute: compiled_attr,
            operator: OrderingOperator::LessThanOrEquals,
            target: OrderingTarget::compile(target),
        }),
        "in" => Ok(compile_in_op(compiled_attr, false, target, case_sensitive)),
        "not_in" => Ok(compile_in_op(compiled_attr, true, target, case_sensitive)),
        "has" => Ok(compile_has_op(compiled_attr, false, target, case_sensitive)),
        "not_has" => Ok(compile_has_op(compiled_attr, true, target, case_sensitive)),
        _ => Err(()),
    }
}

fn compile_string_op(
    attribute: CompiledAttribute,
    operator: StringOperator,
    target: &serde_json::Value,
    case_sensitive: bool,
) -> CompiledCondition {
    if !is_json_primitive(target) {
        return match operator {
            // `null not_equals <non-primitive>` evaluates to `true` because the null
            // check precedes the primitive check in Flagship's evaluator.
            StringOperator::NotEquals => CompiledCondition::StringOp {
                attribute,
                operator,
                target: StringOpTarget::NonPrimitiveNotEquals,
                case_sensitive,
            },
            _ => CompiledCondition::AlwaysFalse,
        };
    }

    let compiled_target = if !case_sensitive && let Some(raw) = target.as_str() {
        let folded = normalize_case(Cow::Borrowed(raw), false).into_owned();
        StringOpTarget::CaseInsensitiveString {
            raw: raw.to_owned(),
            folded,
        }
    } else {
        StringOpTarget::Exact(js_string_json(target).into_owned())
    };

    CompiledCondition::StringOp {
        attribute,
        operator,
        target: compiled_target,
        case_sensitive,
    }
}

fn compile_in_op(
    attribute: CompiledAttribute,
    negated: bool,
    target: &serde_json::Value,
    case_sensitive: bool,
) -> CompiledCondition {
    let Some(items) = target.as_array() else {
        return CompiledCondition::AlwaysFalse;
    };

    let targets = if case_sensitive {
        let exact: Vec<String> = items
            .iter()
            .filter(|v| !v.is_null())
            .map(|v| js_string_json(v).into_owned())
            .collect();
        InTargets::Exact(StringSet::from_vec(exact))
    } else {
        let mut exact_strings = Vec::new();
        let mut exact_non_strings = Vec::new();
        let mut folded_strings = Vec::new();
        for v in items {
            if v.is_null() {
                continue;
            }
            if let Some(s) = v.as_str() {
                exact_strings.push(s.to_owned());
                folded_strings.push(normalize_case(Cow::Borrowed(s), false).into_owned());
            } else {
                exact_non_strings.push(js_string_json(v).into_owned());
            }
        }
        InTargets::CaseInsensitive {
            exact_strings: StringSet::from_vec(exact_strings),
            exact_non_strings: StringSet::from_vec(exact_non_strings),
            folded_strings: StringSet::from_vec(folded_strings),
        }
    };

    CompiledCondition::InOp {
        attribute,
        negated,
        targets,
        case_sensitive,
    }
}

fn compile_has_op(
    attribute: CompiledAttribute,
    negated: bool,
    target: &serde_json::Value,
    case_sensitive: bool,
) -> CompiledCondition {
    if !is_json_primitive(target) {
        return CompiledCondition::AlwaysFalse;
    }

    let compiled_target = if !case_sensitive && let Some(raw) = target.as_str() {
        let folded = normalize_case(Cow::Borrowed(raw), false).into_owned();
        HasOpTarget::CaseInsensitiveString {
            raw: raw.to_owned(),
            folded,
        }
    } else {
        HasOpTarget::Exact(js_string_json(target).into_owned())
    };

    CompiledCondition::HasOp {
        attribute,
        negated,
        target: compiled_target,
        case_sensitive,
    }
}

fn resolve_variation_ref(name: &str, index: &BTreeMap<&str, usize>) -> VariationRef {
    index.get(name).copied().map_or_else(
        || VariationRef::Missing(name.to_owned()),
        VariationRef::Resolved,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    #[test]
    fn envelope_rejects_malformed_top_level_shapes_and_trailing_data() {
        for body in [
            b"not json".as_slice(),
            b"null".as_slice(),
            b"[]".as_slice(),
            b"{}".as_slice(),
            br#"{"flags":null}"#.as_slice(),
            br#"{"flags":[]}"#.as_slice(),
            br#"{"flags":"map"}"#.as_slice(),
            br#"{"flags":{}} trailing"#.as_slice(),
            b"{\"flags\":{\"\xff\":{}}}".as_slice(),
            br#"{"flags":{"\ud800":{}}}"#.as_slice(),
        ] {
            let err = ValidatedSnapshot::from_json_bytes(body).unwrap_err();
            assert_eq!(err.code(), "PARSE_ERROR");
        }
    }

    #[test]
    fn envelope_rejects_positional_array_envelopes_across_all_constructors() {
        for raw in [
            r"[{}]",
            r#"[{},{"version":"v1"}]"#,
            r#"[{"f":{"key":"f","enabled":true,"default_variation":"on","variations":{"on":true},"rules":[]}}]"#,
            r#"[{"f":{"key":"f","enabled":true,"default_variation":"on","variations":{"on":true},"rules":[]}},{"version":"v1"}]"#,
        ] {
            let parsed_val: serde_json::Value = serde_json::from_str(raw).unwrap();

            assert_eq!(
                WireDefinitions::from_json_str(raw).unwrap_err().code(),
                "PARSE_ERROR",
                "WireDefinitions::from_json_str must reject {raw}"
            );
            assert_eq!(
                WireDefinitions::from_json_bytes(raw.as_bytes())
                    .unwrap_err()
                    .code(),
                "PARSE_ERROR",
                "WireDefinitions::from_json_bytes must reject {raw}"
            );
            assert_eq!(
                WireDefinitions::from_json_value(&parsed_val)
                    .unwrap_err()
                    .code(),
                "PARSE_ERROR",
                "WireDefinitions::from_json_value must reject {raw}"
            );
            assert_eq!(
                ValidatedSnapshot::from_json_str(raw).unwrap_err().code(),
                "PARSE_ERROR",
                "ValidatedSnapshot::from_json_str must reject {raw}"
            );
            assert_eq!(
                ValidatedSnapshot::from_json_bytes(raw.as_bytes())
                    .unwrap_err()
                    .code(),
                "PARSE_ERROR",
                "ValidatedSnapshot::from_json_bytes must reject {raw}"
            );
            assert_eq!(
                ValidatedSnapshot::from_json_value(&parsed_val)
                    .unwrap_err()
                    .code(),
                "PARSE_ERROR",
                "ValidatedSnapshot::from_json_value must reject {raw}"
            );
        }

        // Duplicate `flags` or `metadata` keys are rejected, while unknown keys and array metadata stay well-defined.
        assert_eq!(
            WireDefinitions::from_json_str(r#"{"flags":{},"flags":{}}"#)
                .unwrap_err()
                .code(),
            "PARSE_ERROR"
        );
        assert_eq!(
            WireDefinitions::from_json_str(r#"{"flags":{},"metadata":null,"metadata":null}"#)
                .unwrap_err()
                .code(),
            "PARSE_ERROR"
        );

        let with_extra =
            WireDefinitions::from_json_str(r#"{"extra":[1,2],"flags":{},"metadata":["v1"]}"#)
                .unwrap();
        assert_eq!(with_extra.version(), None);
        assert!(with_extra.is_empty());
    }

    #[test]
    fn preserves_metadata_version_on_wire_and_snapshot() {
        let with_version = r#"{"flags":{},"metadata":{"version":"v-abc123"}}"#;
        let wire = WireDefinitions::from_json_str(with_version).unwrap();
        assert_eq!(wire.version(), Some("v-abc123"));
        let snap = wire.compile();
        assert_eq!(snap.version(), Some("v-abc123"));

        let from_val = ValidatedSnapshot::from_json_value(&json!({
            "flags": {},
            "metadata": { "version": "v-from-value" }
        }))
        .unwrap();
        assert_eq!(from_val.version(), Some("v-from-value"));

        let without_version = ValidatedSnapshot::from_json_str(r#"{"flags":{}}"#).unwrap();
        assert_eq!(without_version.version(), None);

        let non_string_version =
            ValidatedSnapshot::from_json_str(r#"{"flags":{},"metadata":{"version":123}}"#).unwrap();
        assert_eq!(non_string_version.version(), None);
    }

    #[test]
    fn malformed_sibling_flag_is_isolated_without_breaking_valid_flags() {
        let deep = format!("{}0{}", "[".repeat(256), "]".repeat(256));
        let body = format!(
            r#"{{"flags":{{"bad_depth":{deep},"bad_surrogate":{{"\ud800":true}},"bad_scalar":42,"good":{{"key":"good","enabled":true,"default_variation":"on","variations":{{"on":true}},"rules":[]}}}}}}"#
        );

        let snapshot = ValidatedSnapshot::from_json_str(&body).unwrap();
        assert_eq!(snapshot.len(), 4);
        assert!(snapshot.contains_flag("good"));

        let good = snapshot.evaluate("good", &(), "acct").unwrap();
        assert_eq!(good.value, Value::Bool(true));

        for bad in ["bad_depth", "bad_surrogate", "bad_scalar"] {
            let err = snapshot.evaluate(bad, &(), "acct").unwrap_err();
            assert_eq!(err.code(), "PARSE_ERROR", "flag {bad}");
        }
    }

    #[test]
    fn from_json_value_isolates_excessively_nested_flag_without_stack_overflow() {
        let mut deep = json!(true);
        for _ in 0..200 {
            deep = serde_json::Value::Array(vec![deep]);
        }

        let envelope = json!({
            "flags": {
                "deep_flag": {
                    "key": "deep_flag",
                    "enabled": true,
                    "default_variation": "v",
                    "variations": { "v": deep },
                    "rules": []
                },
                "healthy": {
                    "key": "healthy",
                    "enabled": true,
                    "default_variation": "on",
                    "variations": { "on": true },
                    "rules": []
                }
            }
        });

        let snap_direct = ValidatedSnapshot::from_json_value(&envelope).unwrap();
        assert_eq!(
            snap_direct
                .evaluate("deep_flag", &(), "acct")
                .unwrap_err()
                .code(),
            "PARSE_ERROR"
        );
        assert_eq!(
            snap_direct.evaluate("healthy", &(), "acct").unwrap().value,
            Value::Bool(true)
        );

        let snap_via_wire = WireDefinitions::from_json_value(&envelope)
            .unwrap()
            .compile();
        assert_eq!(
            snap_via_wire
                .evaluate("deep_flag", &(), "acct")
                .unwrap_err()
                .code(),
            "PARSE_ERROR"
        );
        assert_eq!(
            snap_via_wire
                .evaluate("healthy", &(), "acct")
                .unwrap()
                .value,
            Value::Bool(true)
        );
    }

    #[test]
    fn snapshot_is_send_sync_and_debug_redacts_flag_contents() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ValidatedSnapshot>();
        assert_send_sync::<WireDefinitions>();

        let body = r#"{"flags":{"secret-flag":{"key":"secret-flag","enabled":true,"default_variation":"v","variations":{"v":"secret-val"},"rules":[]}}}"#;
        let wire = WireDefinitions::from_json_str(body).unwrap();
        let wire_debug = format!("{wire:?}");
        assert!(wire_debug.contains("flag_count: 1"));
        assert!(!wire_debug.contains("secret-flag"));
        assert!(!wire_debug.contains("secret-val"));

        let snapshot = Arc::new(wire.compile());
        let snap_debug = format!("{snapshot:?}");
        assert!(snap_debug.contains("flag_count: 1"));
        assert!(!snap_debug.contains("secret-flag"));
        assert!(!snap_debug.contains("secret-val"));

        let flag_ref = snapshot.get_flag("secret-flag").unwrap();
        let flag_debug = format!("{flag_ref:?}");
        assert!(!flag_debug.contains("secret-flag"));
        assert!(!flag_debug.contains("secret-val"));
    }

    #[test]
    fn diff_flag_keys_is_insensitive_to_variation_key_order() {
        let snap_a = ValidatedSnapshot::from_json_str(
            r#"{
                "metadata": { "version": "v1" },
                "flags": {
                    "f": {
                        "key": "f",
                        "enabled": true,
                        "default_variation": "off",
                        "variations": { "on": true, "off": false },
                        "rules": [{ "conditions": [], "serve_variation": "on" }]
                    }
                }
            }"#,
        )
        .unwrap();
        let snap_b = ValidatedSnapshot::from_json_str(
            r#"{
                "metadata": { "version": "v2" },
                "flags": {
                    "f": {
                        "key": "f",
                        "enabled": true,
                        "default_variation": "off",
                        "variations": { "off": false, "on": true },
                        "rules": [{ "conditions": [], "serve_variation": "on" }]
                    }
                }
            }"#,
        )
        .unwrap();

        assert_eq!(snap_b.diff_flag_keys(Some(&snap_a)), Vec::<String>::new());
        assert_eq!(
            snap_a.get_flag("f").unwrap().0.variations[0].name.as_ref(),
            "off"
        );
        assert_eq!(
            snap_b.get_flag("f").unwrap().0.variations[0].name.as_ref(),
            "off"
        );
    }

    #[test]
    fn diff_flag_keys_detects_leaf_case_sensitive_changes() {
        for (op, target) in [
            ("equals", json!("pro")),
            ("equals", json!(true)),
            ("in", json!(["us", "ca"])),
            ("has", json!("beta")),
            ("has", json!(true)),
        ] {
            let snap_sensitive = ValidatedSnapshot::from_json_value(&json!({
                "flags": {
                    "f": {
                        "key": "f",
                        "enabled": true,
                        "default_variation": "off",
                        "variations": { "off": false, "on": true },
                        "rules": [{
                            "conditions": [{
                                "attribute": "a",
                                "operator": op,
                                "value": target
                            }],
                            "serve_variation": "on"
                        }]
                    }
                }
            }))
            .unwrap();

            let snap_insensitive = ValidatedSnapshot::from_json_value(&json!({
                "flags": {
                    "f": {
                        "key": "f",
                        "enabled": true,
                        "default_variation": "off",
                        "variations": { "off": false, "on": true },
                        "rules": [{
                            "conditions": [{
                                "attribute": "a",
                                "operator": op,
                                "value": target,
                                "case_sensitive": false
                            }],
                            "serve_variation": "on"
                        }]
                    }
                }
            }))
            .unwrap();

            assert_eq!(
                snap_insensitive.diff_flag_keys(Some(&snap_sensitive)),
                vec!["f".to_owned()],
                "diff_flag_keys must detect case_sensitive change for op={op} target={target}"
            );
            assert_eq!(
                snap_sensitive.diff_flag_keys(Some(&snap_insensitive)),
                vec!["f".to_owned()],
                "diff_flag_keys must detect reverse case_sensitive change for op={op} target={target}"
            );
        }
    }
}
