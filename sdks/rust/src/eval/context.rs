//! Borrowed evaluation context lookup abstraction and pre-compiled attribute paths.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;

use super::Value;

/// Maximum number of `.`-separated path segments allowed in dotted attribute lookups.
pub(super) const MAX_PATH_SEGMENTS: usize = 5;

/// Pre-compiled attribute path stored inside a [`super::ValidatedSnapshot`].
///
/// Dotted paths are split once at snapshot compile time so evaluation performs no
/// string splitting or segment counting on the hot path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompiledAttribute {
    /// Full attribute name, checked first as an exact top-level key.
    raw: String,
    /// Pre-split `.`-separated segments when `raw` contains `.` and has at most
    /// [`MAX_PATH_SEGMENTS`] segments; `None` otherwise.
    segments: Option<Box<[String]>>,
}

impl CompiledAttribute {
    pub(super) fn new(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let segments = if raw.contains('.') {
            let parts: Vec<&str> = raw.split('.').take(MAX_PATH_SEGMENTS + 1).collect();
            (parts.len() <= MAX_PATH_SEGMENTS).then(|| {
                parts
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })
        } else {
            None
        };

        Self { raw, segments }
    }
}

/// Inline stack-allocated UTF-8 string (up to 40 bytes) with guaranteed UTF-8
/// and bounds invariants.
///
/// Used by [`ValueRef::InlineStr`] so callers can pass short stack-formatted
/// strings (such as ISO-8601 timestamps) without heap allocation while making
/// invalid UTF-8 or out-of-bounds lengths unrepresentable.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct InlineStr {
    bytes: [u8; 40],
    len: u8,
}

impl InlineStr {
    /// Maximum UTF-8 byte capacity stored inline on the stack.
    pub const MAX_LEN: usize = 40;

    /// Constructs an [`InlineStr`] if `s.len() <= Self::MAX_LEN`, returning
    /// `None` if `s` exceeds the inline capacity.
    #[must_use]
    pub fn try_new(s: &str) -> Option<Self> {
        let src = s.as_bytes();
        let len = u8::try_from(src.len()).ok()?;
        if src.len() > Self::MAX_LEN {
            return None;
        }
        let mut bytes = [0_u8; Self::MAX_LEN];
        bytes.get_mut(..src.len())?.copy_from_slice(src);
        Some(Self { bytes, len })
    }

    /// Borrows the stored UTF-8 string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|slice| std::str::from_utf8(slice).ok())
            .unwrap_or("")
    }

    /// Returns the UTF-8 byte length of the stored string.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns `true` if the stored string is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsRef<str> for InlineStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for InlineStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for InlineStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Borrowed or lightly owned view of a looked-up evaluation context attribute.
///
/// Allows [`ContextLookup::get_ref`] implementations backed by non-[`Value`] types
/// (such as OpenFeature `ContextValue` or [`serde_json::Value`]) to expose primitive,
/// string, and small stack-formatted string attributes (such as ISO-8601 timestamps)
/// without allocating a temporary [`Value`] or [`String`], while still supporting
/// structured arrays and objects via [`ValueRef::Value`].
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ValueRef<'a> {
    /// A `null` attribute value.
    Null,
    /// A boolean attribute value.
    Bool(bool),
    /// A signed 64-bit integer attribute value.
    Int(i64),
    /// A 64-bit floating-point attribute value.
    Float(f64),
    /// A borrowed UTF-8 string slice with a stable address in the caller's context.
    Str(&'a str),
    /// A short inline stack-allocated UTF-8 string (up to 40 bytes, e.g., ISO timestamps).
    InlineStr(InlineStr),
    /// A borrowed or owned [`Value`] (typically an array, object, or owned string).
    Value(Cow<'a, Value>),
}

impl<'a> ValueRef<'a> {
    /// Stores `value` inline on the stack when `value.len() <= InlineStr::MAX_LEN`
    /// (zero heap allocations), falling back to an owned [`ValueRef::Value`] for longer strings.
    #[must_use]
    pub fn from_inline_str(value: &str) -> Self {
        InlineStr::try_new(value).map_or_else(
            || Self::Value(Cow::Owned(Value::String(value.to_owned()))),
            Self::InlineStr,
        )
    }

    /// Converts a [`Cow<'a, Value>`] into a [`ValueRef<'a>`].
    ///
    /// Primitive variants (`Null`, `Bool`, `Int`, `Float`) and borrowed strings are
    /// unpacked directly into inline [`ValueRef`] variants; owned strings and
    /// structured values (`Array`, `Object`) are retained in [`ValueRef::Value`].
    #[must_use]
    pub fn from_cow(cow: Cow<'a, Value>) -> Self {
        match cow {
            Cow::Borrowed(Value::Null) | Cow::Owned(Value::Null) => Self::Null,
            Cow::Borrowed(Value::Bool(b)) => Self::Bool(*b),
            Cow::Owned(Value::Bool(b)) => Self::Bool(b),
            Cow::Borrowed(Value::Int(i)) => Self::Int(*i),
            Cow::Owned(Value::Int(i)) => Self::Int(i),
            Cow::Borrowed(Value::Float(f)) => Self::Float(*f),
            Cow::Owned(Value::Float(f)) => Self::Float(f),
            Cow::Borrowed(Value::String(s)) => Self::Str(s.as_str()),
            other => Self::Value(other),
        }
    }

    /// Returns `true` if this value represents `null`.
    #[must_use]
    pub fn is_null(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Value(v) => v.is_null(),
            _ => false,
        }
    }

    /// Returns the boolean value if this represents a boolean.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Value(v) => v.as_bool(),
            _ => None,
        }
    }

    /// Returns the `i64` value if this represents an integer.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Value(v) => v.as_i64(),
            _ => None,
        }
    }

    /// Returns the `f64` value if this represents a float or integer.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::Int(i) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "widening i64 to f64 matches Value::as_f64"
                )]
                let f = *i as f64;
                Some(f)
            }
            Self::Value(v) => v.as_f64(),
            _ => None,
        }
    }

    /// Returns the string slice if this represents a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            Self::InlineStr(inline) => Some(inline.as_str()),
            Self::Value(v) => v.as_str(),
            _ => None,
        }
    }

    /// Returns the array slice if this represents an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Value(v) => v.as_array(),
            _ => None,
        }
    }
}

/// Borrowed lookup interface over an evaluation context.
///
/// Implementing this trait allows [`super::ValidatedSnapshot::evaluate`] to inspect
/// evaluation attributes directly from caller-owned maps or OpenFeature context views.
///
/// - Implementations backed by [`Value`] (such as [`BTreeMap<String, Value>`] and
///   [`HashMap<String, Value>`]) return [`Cow::Borrowed`] with zero heap allocations.
/// - Implementations backed by custom value enums can override [`ContextLookup::get_ref`]
///   to return primitive and string values as borrowed [`ValueRef`] variants without
///   allocating a temporary [`Value`] or [`String`].
/// - The [`serde_json::Map`] implementation exposes primitives and strings via
///   [`ContextLookup::get_ref`] without allocating, converting only structured entries
///   into [`Cow::Owned`] [`Value`] on access (bounded to 128 nesting levels).
pub trait ContextLookup {
    /// Returns the context's string `targetingKey`, if present as a string.
    fn targeting_key(&self) -> Option<&str>;

    /// Looks up a top-level attribute by exact key name.
    fn get(&self, key: &str) -> Option<Cow<'_, Value>>;

    /// Looks up a top-level attribute by exact key name as a lightweight [`ValueRef`].
    ///
    /// Contexts backed by non-[`Value`] representations can override this method to avoid
    /// allocating temporary [`Value`]s for primitive and string attributes. The default
    /// implementation delegates to [`Self::get`] and converts via [`ValueRef::from_cow`].
    fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        self.get(key).map(ValueRef::from_cow)
    }

    /// Returns `true` if [`Self::get_ref`] and [`Self::get`] already resolve dotted
    /// attribute paths directly (exact-key-first, up to 5 segments).
    ///
    /// When `true`, local evaluation skips the fallback `get_ref(first_segment)` lookup
    /// after a dotted-path miss so nested objects or arrays are never materialized on misses.
    fn handles_dotted_paths(&self) -> bool {
        false
    }
}

impl<T: ContextLookup + ?Sized> ContextLookup for &T {
    fn targeting_key(&self) -> Option<&str> {
        (**self).targeting_key()
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        (**self).get(key)
    }

    fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        (**self).get_ref(key)
    }

    fn handles_dotted_paths(&self) -> bool {
        (**self).handles_dotted_paths()
    }
}

impl ContextLookup for () {
    fn targeting_key(&self) -> Option<&str> {
        None
    }

    fn get(&self, _key: &str) -> Option<Cow<'_, Value>> {
        None
    }

    fn get_ref(&self, _key: &str) -> Option<ValueRef<'_>> {
        None
    }
}

impl ContextLookup for BTreeMap<String, Value> {
    fn targeting_key(&self) -> Option<&str> {
        self.get("targetingKey").and_then(Value::as_str)
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        Self::get(self, key).map(Cow::Borrowed)
    }
}

impl<S: BuildHasher> ContextLookup for HashMap<String, Value, S> {
    fn targeting_key(&self) -> Option<&str> {
        self.get("targetingKey").and_then(Value::as_str)
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        Self::get(self, key).map(Cow::Borrowed)
    }
}

/// Exposes primitives and strings via [`ContextLookup::get_ref`] without allocating,
/// converting structured [`serde_json::Value`] entries into [`Cow::Owned`] [`Value`] on access.
///
/// Prefer [`BTreeMap<String, Value>`] or [`HashMap<String, Value>`] when zero-allocation
/// lookups are also required for nested arrays or objects on hot evaluation paths.
impl ContextLookup for serde_json::Map<String, serde_json::Value> {
    fn targeting_key(&self) -> Option<&str> {
        self.get("targetingKey").and_then(serde_json::Value::as_str)
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        Self::get(self, key).map(|v| Cow::Owned(Value::from_json_ref(v)))
    }

    fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        Self::get(self, key).map(|v| match v {
            serde_json::Value::Null => ValueRef::Null,
            serde_json::Value::Bool(b) => ValueRef::Bool(*b),
            serde_json::Value::String(s) => ValueRef::Str(s.as_str()),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    ValueRef::Int(i)
                } else if let Some(f) = n.as_f64() {
                    ValueRef::Float(f)
                } else {
                    ValueRef::from_cow(Cow::Owned(Value::from_json_ref(v)))
                }
            }
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                ValueRef::Value(Cow::Owned(Value::from_json_ref(v)))
            }
        })
    }
}

/// Borrowed view of a resolved context attribute during condition or rollout evaluation.
#[derive(Clone, Copy)]
pub(super) enum ResolvedAttr<'a> {
    /// A `null` attribute value.
    Null,
    /// A boolean scalar.
    Bool(bool),
    /// A signed 64-bit integer scalar.
    Int(i64),
    /// A 64-bit floating-point scalar.
    Float(f64),
    /// A borrowed string with a stable address in the caller's context (eligible for caching).
    Str(&'a str),
    /// A short stack-local string (not eligible for pointer-keyed caching).
    TransientStr(&'a str),
    /// A borrowed `Value` with a stable address in the caller's context (eligible for caching).
    Borrowed(&'a Value),
    /// A temporarily materialized `Value` (not eligible for pointer-keyed caching).
    Transient(&'a Value),
}

/// Parses a canonical non-negative JS array index (`"0"`, `"1"`, `"10"`, ...).
///
/// Rejects leading zeros (`"01"`, `"00"`), signs (`"-0"`, `"+1"`), and non-digits,
/// matching JavaScript `Object.hasOwn(array, segment)` index semantics.
fn parse_canonical_array_index(segment: &str) -> Option<usize> {
    let bytes = segment.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() > 1 && bytes.first() == Some(&b'0') {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    segment.parse::<usize>().ok()
}

/// Walks `segments` starting from `root` across objects and arrays, matching Flagship's
/// `Object.hasOwn(value, segment)` traversal (including canonical array indices and `"length"`).
fn resolve_nested<R>(
    mut current: &Value,
    segments: &[String],
    borrowed: bool,
    f: impl FnOnce(Option<ResolvedAttr<'_>>) -> R,
) -> R {
    for (idx, segment) in segments.iter().enumerate() {
        match current {
            Value::Object(map) => {
                let Some(next) = map.get(segment.as_str()) else {
                    return f(None);
                };
                current = next;
            }
            Value::Array(items) => {
                if segment == "length" {
                    // `array.length` is a primitive number; further segments cannot resolve.
                    if idx + 1 != segments.len() {
                        return f(None);
                    }
                    let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
                    return f(Some(ResolvedAttr::Int(len)));
                }
                let Some(elem_idx) = parse_canonical_array_index(segment) else {
                    return f(None);
                };
                let Some(next) = items.get(elem_idx) else {
                    return f(None);
                };
                current = next;
            }
            _ => return f(None),
        }
    }

    if borrowed {
        f(Some(ResolvedAttr::Borrowed(current)))
    } else {
        f(Some(ResolvedAttr::Transient(current)))
    }
}

/// Resolves a pre-compiled `attribute` against `context` following Flagship's exact-key-first,
/// bounded dotted-path lookup rules (including array index and `.length` traversal), invoking `f`
/// without heap allocations for primitive, string, and `Value`-backed lookups.
pub(super) fn with_context_value<C, R>(
    context: &C,
    attribute: &CompiledAttribute,
    f: impl FnOnce(Option<ResolvedAttr<'_>>) -> R,
) -> R
where
    C: ContextLookup + ?Sized,
{
    if attribute.raw == "targetingKey"
        && let Some(targeting_key) = context.targeting_key()
    {
        return f(Some(ResolvedAttr::Str(targeting_key)));
    }

    if let Some(value) = context.get_ref(&attribute.raw) {
        return match value {
            ValueRef::Null => f(Some(ResolvedAttr::Null)),
            ValueRef::Bool(b) => f(Some(ResolvedAttr::Bool(b))),
            ValueRef::Int(i) => f(Some(ResolvedAttr::Int(i))),
            ValueRef::Float(fl) => f(Some(ResolvedAttr::Float(fl))),
            ValueRef::Str(s) => f(Some(ResolvedAttr::Str(s))),
            ValueRef::InlineStr(inline) => f(Some(ResolvedAttr::TransientStr(inline.as_str()))),
            ValueRef::Value(Cow::Borrowed(v)) => f(Some(ResolvedAttr::Borrowed(v))),
            ValueRef::Value(Cow::Owned(v)) => f(Some(ResolvedAttr::Transient(&v))),
        };
    }

    if context.handles_dotted_paths() {
        return f(None);
    }

    let Some(segments) = attribute.segments.as_deref() else {
        return f(None);
    };
    let Some((first, rest)) = segments.split_first() else {
        return f(None);
    };

    let Some(root) = context.get_ref(first) else {
        return f(None);
    };

    match root {
        ValueRef::Value(Cow::Borrowed(v)) => resolve_nested(v, rest, true, f),
        ValueRef::Value(Cow::Owned(owned_root)) => resolve_nested(&owned_root, rest, false, f),
        ValueRef::Null
        | ValueRef::Bool(_)
        | ValueRef::Int(_)
        | ValueRef::Float(_)
        | ValueRef::Str(_)
        | ValueRef::InlineStr(_) => f(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn btree_map_and_json_map_resolve_exact_dotted_and_array_paths() {
        let json_val = json!({
            "targetingKey": "user-1",
            "a.b": "exact",
            "a": {
                "b": "nested",
                "c": { "d": { "e": { "f": "five", "g": "six" } } }
            },
            "arr": [{"x": "found"}, "second"],
            "obj": {"nullField": null}
        });

        let json_map = json_val.as_object().unwrap();
        let value_map: BTreeMap<String, Value> = serde_json::from_value(json_val.clone()).unwrap();

        let check = |ctx: &dyn ContextLookup| {
            assert_eq!(ctx.targeting_key(), Some("user-1"));
            with_context_value(ctx, &CompiledAttribute::new("a.b"), |attr| {
                assert!(matches!(
                    attr,
                    Some(
                        ResolvedAttr::Str("exact")
                            | ResolvedAttr::Borrowed(Value::String(_))
                            | ResolvedAttr::Transient(Value::String(_))
                    )
                ));
            });
            with_context_value(ctx, &CompiledAttribute::new("a.c.d.e.f"), |attr| {
                assert!(matches!(
                    attr,
                    Some(ResolvedAttr::Borrowed(Value::String(s)) | ResolvedAttr::Transient(Value::String(s))) if s == "five"
                ));
            });
            with_context_value(ctx, &CompiledAttribute::new("a.c.d.e.f.g"), |attr| {
                assert!(attr.is_none());
            });

            // Array traversal matching JS Object.hasOwn semantics.
            with_context_value(ctx, &CompiledAttribute::new("arr.0.x"), |attr| {
                assert!(matches!(
                    attr,
                    Some(ResolvedAttr::Borrowed(Value::String(s)) | ResolvedAttr::Transient(Value::String(s))) if s == "found"
                ));
            });
            with_context_value(ctx, &CompiledAttribute::new("arr.1"), |attr| {
                assert!(matches!(
                    attr,
                    Some(ResolvedAttr::Borrowed(Value::String(s)) | ResolvedAttr::Transient(Value::String(s))) if s == "second"
                ));
            });
            with_context_value(ctx, &CompiledAttribute::new("arr.length"), |attr| {
                assert!(matches!(attr, Some(ResolvedAttr::Int(2))));
            });
            for invalid in [
                "arr.01.x",
                "arr.-0.x",
                "arr.2",
                "arr.push",
                "arr.length.foo",
                "arr.1.length",
            ] {
                with_context_value(ctx, &CompiledAttribute::new(invalid), |attr| {
                    assert!(attr.is_none(), "expected None for {invalid}");
                });
            }

            with_context_value(ctx, &CompiledAttribute::new("obj.nullField"), |attr| {
                assert!(matches!(
                    attr,
                    Some(
                        ResolvedAttr::Null
                            | ResolvedAttr::Borrowed(Value::Null)
                            | ResolvedAttr::Transient(Value::Null)
                    )
                ));
            });
        };
        check(&value_map);
        check(&json_map);
    }

    #[test]
    fn huge_dotted_attribute_stops_splitting_after_depth_bound() {
        let huge_path = format!("{}z", "a.".repeat(10_000));
        let compiled = CompiledAttribute::new(huge_path.clone());
        assert!(compiled.segments.is_none());

        let mut map = BTreeMap::new();
        map.insert(huge_path, Value::string("exact-hit"));
        with_context_value(&map, &compiled, |attr| {
            assert!(matches!(attr, Some(ResolvedAttr::Str("exact-hit"))));
        });

        let empty = BTreeMap::new();
        with_context_value(&empty, &compiled, |attr| {
            assert!(attr.is_none());
        });
    }

    #[test]
    fn value_ref_from_cow_and_accessors() {
        let null_val = Value::Null;
        assert!(ValueRef::from_cow(Cow::Borrowed(&null_val)).is_null());
        assert!(ValueRef::from_cow(Cow::Owned(Value::Null)).is_null());

        let bool_val = Value::Bool(true);
        assert_eq!(
            ValueRef::from_cow(Cow::Borrowed(&bool_val)).as_bool(),
            Some(true)
        );
        assert_eq!(
            ValueRef::from_cow(Cow::Owned(Value::Bool(false))).as_bool(),
            Some(false)
        );

        let int_val = Value::Int(42);
        let int_ref = ValueRef::from_cow(Cow::Borrowed(&int_val));
        assert_eq!(int_ref.as_i64(), Some(42));
        assert_eq!(int_ref.as_f64(), Some(42.0));

        let float_val = Value::Float(2.5);
        let float_ref = ValueRef::from_cow(Cow::Borrowed(&float_val));
        assert_eq!(float_ref.as_f64(), Some(2.5));
        assert_eq!(float_ref.as_i64(), None);

        let str_val = Value::string("hello");
        assert!(matches!(
            ValueRef::from_cow(Cow::Borrowed(&str_val)),
            ValueRef::Str("hello")
        ));
        assert_eq!(
            ValueRef::from_cow(Cow::Owned(Value::string("owned"))).as_str(),
            Some("owned")
        );

        let arr_val = Value::array(vec![Value::Int(1)]);
        let arr_ref = ValueRef::from_cow(Cow::Borrowed(&arr_val));
        assert_eq!(arr_ref.as_array().map(<[Value]>::len), Some(1));

        let empty = InlineStr::try_new("").unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.as_str(), "");

        let exact = "a".repeat(InlineStr::MAX_LEN);
        let inline = InlineStr::try_new(&exact).unwrap();
        assert_eq!(inline.len(), InlineStr::MAX_LEN);
        assert_eq!(inline.as_str(), exact);
        assert_eq!(inline.as_ref(), exact);
        assert_eq!(format!("{inline}"), exact);
        assert!(matches!(ValueRef::from_inline_str(&exact), ValueRef::InlineStr(s) if s == inline));

        let too_long = "a".repeat(InlineStr::MAX_LEN + 1);
        assert!(InlineStr::try_new(&too_long).is_none());
        let fallback = ValueRef::from_inline_str(&too_long);
        assert!(matches!(
            fallback,
            ValueRef::Value(Cow::Owned(Value::String(_)))
        ));
        assert_eq!(fallback.as_str(), Some(too_long.as_str()));
    }
}
