//! OpenFeature v0.9.0 evaluation context, zero-allocation layered [`ContextView`],
//! and async transaction context propagation.

use std::borrow::Cow;
use std::collections::{BTreeMap, btree_map};
use std::fmt;
use std::future::Future;
use std::iter::FusedIterator;
use std::time::SystemTime;

use crate::eval::Value;

use super::timestamp::Timestamp;

const TARGETING_KEY: &str = "targetingKey";

/// Effective `"targetingKey"` resolved across [`ContextView`] layers in exact OpenFeature
/// precedence order (`hook_override > invocation > client > transaction > global`).
///
/// Within a single layer, a dedicated `targeting_key` takes precedence over a custom
/// `"targetingKey"` field; across layers, whichever higher-precedence layer sets either
/// representation wins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum EffectiveTargetingKey<'a> {
    /// Winning layer set its dedicated `targeting_key` (`with_targeting_key`).
    Dedicated(&'a str),
    /// Winning layer set a custom `"targetingKey"` attribute (`with("targetingKey", ...)`).
    Custom(&'a ContextValue),
}

tokio::task_local! {
    static TRANSACTION_CONTEXT: EvaluationContext;
}

/// Runs `future` with `context` bound as the OpenFeature transaction [`EvaluationContext`]
/// for the active Tokio task.
///
/// Evaluations performed inside `future` automatically layer this transaction context
/// between the API global context and the client context (`global < transaction < client < invocation < hook`).
pub async fn with_transaction_context<F>(context: EvaluationContext, future: F) -> F::Output
where
    F: Future,
{
    TRANSACTION_CONTEXT.scope(context, future).await
}

/// Returns a cloned copy of the active task's transaction [`EvaluationContext`], if set.
#[must_use]
pub fn current_transaction_context() -> Option<EvaluationContext> {
    TRANSACTION_CONTEXT.try_with(Clone::clone).ok()
}

/// Borrows the active task's transaction [`EvaluationContext`] (if any) without allocating.
pub(crate) fn with_transaction_context_ref<R>(
    f: impl FnOnce(Option<&EvaluationContext>) -> R,
) -> R {
    if TRANSACTION_CONTEXT.try_with(|_| ()).is_ok() {
        TRANSACTION_CONTEXT.with(|ctx| f(Some(ctx)))
    } else {
        f(None)
    }
}

/// Strongly typed attribute value stored inside an [`EvaluationContext`].
///
/// Mirrors [`crate::eval::Value`] with native [`Timestamp`] support for OpenFeature
/// datetime attributes (zero `Arc<dyn Any>`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ContextValue {
    /// Null or absent attribute value.
    #[default]
    Null,
    /// Boolean attribute value.
    Bool(bool),
    /// Signed 64-bit integer attribute value.
    Int(i64),
    /// 64-bit floating-point attribute value.
    Float(f64),
    /// UTF-8 string attribute value.
    String(String),
    /// UTC timestamp attribute value.
    DateTime(Timestamp),
    /// Ordered list of context values.
    Array(Vec<Self>),
    /// Nested map of context values.
    Object(BTreeMap<String, Self>),
}

impl ContextValue {
    /// Returns `true` if this value is [`ContextValue::Null`].
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the boolean value if this is [`ContextValue::Bool`].
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `i64` value if this is [`ContextValue::Int`].
    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `f64` value if this is [`ContextValue::Float`] or [`ContextValue::Int`].
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Returns the string slice if this is [`ContextValue::String`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(v) => Some(v.as_str()),
            _ => None,
        }
    }

    /// Returns the [`Timestamp`] if this is [`ContextValue::DateTime`].
    #[must_use]
    pub const fn as_datetime(&self) -> Option<Timestamp> {
        match self {
            Self::DateTime(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the slice of items if this is [`ContextValue::Array`].
    #[must_use]
    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns the map of fields if this is [`ContextValue::Object`].
    #[must_use]
    pub const fn as_object(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Object(v) => Some(v),
            _ => None,
        }
    }

    /// Converts this context value into a [`crate::eval::Value`].
    ///
    /// [`ContextValue::DateTime`] values are formatted as RFC 3339 strings.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(v) => Value::Bool(*v),
            Self::Int(v) => Value::Int(*v),
            Self::Float(v) => Value::Float(*v),
            Self::String(v) => Value::String(v.clone()),
            Self::DateTime(ts) => Value::String(ts.to_rfc3339()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_value).collect()),
            Self::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_value()))
                    .collect(),
            ),
        }
    }
}

impl From<()> for ContextValue {
    fn from((): ()) -> Self {
        Self::Null
    }
}

impl From<bool> for ContextValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i8> for ContextValue {
    fn from(value: i8) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i16> for ContextValue {
    fn from(value: i16) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i32> for ContextValue {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i64> for ContextValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<u8> for ContextValue {
    fn from(value: u8) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u16> for ContextValue {
    fn from(value: u16) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u32> for ContextValue {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f32> for ContextValue {
    fn from(value: f32) -> Self {
        Self::Float(f64::from(value))
    }
}

impl From<f64> for ContextValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<String> for ContextValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for ContextValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<Cow<'_, str>> for ContextValue {
    fn from(value: Cow<'_, str>) -> Self {
        Self::String(value.into_owned())
    }
}

impl From<Timestamp> for ContextValue {
    fn from(value: Timestamp) -> Self {
        Self::DateTime(value)
    }
}

impl From<SystemTime> for ContextValue {
    fn from(value: SystemTime) -> Self {
        Self::DateTime(Timestamp::from(value))
    }
}

impl<T> From<Vec<T>> for ContextValue
where
    T: Into<Self>,
{
    fn from(values: Vec<T>) -> Self {
        Self::Array(values.into_iter().map(Into::into).collect())
    }
}

impl<T> From<BTreeMap<String, T>> for ContextValue
where
    T: Into<Self>,
{
    fn from(entries: BTreeMap<String, T>) -> Self {
        Self::Object(entries.into_iter().map(|(k, v)| (k, v.into())).collect())
    }
}

impl From<Value> for ContextValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(v) => Self::Bool(v),
            Value::Int(v) => Self::Int(v),
            Value::Float(v) => Self::Float(v),
            Value::String(v) => Self::String(v),
            Value::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            Value::Object(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, Self::from(v)))
                    .collect(),
            ),
        }
    }
}

impl From<ContextValue> for Value {
    fn from(value: ContextValue) -> Self {
        match value {
            ContextValue::Null => Self::Null,
            ContextValue::Bool(v) => Self::Bool(v),
            ContextValue::Int(v) => Self::Int(v),
            ContextValue::Float(v) => Self::Float(v),
            ContextValue::String(v) => Self::String(v),
            ContextValue::DateTime(ts) => Self::String(ts.to_rfc3339()),
            ContextValue::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            ContextValue::Object(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, Self::from(v)))
                    .collect(),
            ),
        }
    }
}

/// Evaluation context carrying an optional targeting key and arbitrary attributes.
///
/// Its [`fmt::Debug`] implementation intentionally redacts targeting keys and
/// attribute values, printing only `has_targeting_key` and `field_count`.
#[derive(Clone, PartialEq, Default)]
pub struct EvaluationContext {
    targeting_key: Option<String>,
    fields: BTreeMap<String, ContextValue>,
}

impl fmt::Debug for EvaluationContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluationContext")
            .field("has_targeting_key", &self.targeting_key.is_some())
            .field("field_count", &self.fields.len())
            .finish()
    }
}

impl EvaluationContext {
    /// Creates an empty [`EvaluationContext`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            targeting_key: None,
            fields: BTreeMap::new(),
        }
    }

    /// Builder method setting the targeting key.
    #[must_use]
    pub fn with_targeting_key(mut self, key: impl Into<String>) -> Self {
        self.targeting_key = Some(key.into());
        self
    }

    /// Sets or replaces the targeting key in place.
    pub fn set_targeting_key(&mut self, key: impl Into<String>) {
        self.targeting_key = Some(key.into());
    }

    /// Builder method inserting a custom attribute.
    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: impl Into<ContextValue>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    /// Inserts or overwrites a custom attribute in place.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<ContextValue>) {
        self.fields.insert(key.into(), value.into());
    }

    /// Returns the targeting key, if set.
    #[must_use]
    pub fn targeting_key(&self) -> Option<&str> {
        self.targeting_key.as_deref()
    }

    /// Looks up an attribute by `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&ContextValue> {
        self.fields.get(key)
    }

    /// Returns all custom attributes in key-sorted order.
    #[must_use]
    pub const fn fields(&self) -> &BTreeMap<String, ContextValue> {
        &self.fields
    }

    /// Returns `true` if neither a targeting key nor any custom attributes are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.targeting_key.is_none() && self.fields.is_empty()
    }

    /// Produces a new [`EvaluationContext`] by merging `higher` on top of `self`.
    ///
    /// Duplicate attributes and a `Some` targeting key in `higher` override values in `self`,
    /// while non-conflicting fields in `self` are preserved.
    #[must_use]
    pub fn merge(&self, higher: &Self) -> Self {
        let mut merged = self.clone();
        merged.merge_ref(higher);
        merged
    }

    /// Merges `higher` into `self` in place without consuming `higher`.
    ///
    /// Within `higher`, a dedicated `targeting_key` shadows any custom `"targetingKey"`
    /// attribute. Across `self` and `higher`, a custom `"targetingKey"` in `higher`
    /// overrides a lower-precedence dedicated `targeting_key` in `self`, and vice versa.
    pub fn merge_ref(&mut self, higher: &Self) {
        if let Some(tk) = &higher.targeting_key {
            self.targeting_key = Some(tk.clone());
            self.fields.remove(TARGETING_KEY);
        } else if higher.fields.contains_key(TARGETING_KEY) {
            self.targeting_key = None;
        }
        for (k, v) in &higher.fields {
            if higher.targeting_key.is_some() && k == TARGETING_KEY {
                continue;
            }
            self.fields.insert(k.clone(), v.clone());
        }
    }

    /// Merges `higher` into `self` in place, moving keys and values without extra clones.
    ///
    /// Follows the same mixed `targetingKey` precedence rules as [`Self::merge_ref`].
    pub fn merge_from(&mut self, higher: Self) {
        let higher_has_dedicated_tk = higher.targeting_key.is_some();
        if let Some(tk) = higher.targeting_key {
            self.targeting_key = Some(tk);
            self.fields.remove(TARGETING_KEY);
        } else if higher.fields.contains_key(TARGETING_KEY) {
            self.targeting_key = None;
        }
        for (k, v) in higher.fields {
            if higher_has_dedicated_tk && k == TARGETING_KEY {
                continue;
            }
            self.fields.insert(k, v);
        }
    }

    /// Returns a zero-allocation [`ContextView`] borrowing only `self`.
    #[must_use]
    pub const fn as_view(&self) -> ContextView<'_> {
        ContextView::from_layers(None, None, None, Some(self), None)
    }
}

/// Borrowed layered overlay resolving OpenFeature context precedence with zero heap allocations.
///
/// Precedence from lowest to highest:
/// `global < transaction < client < invocation < hook_override`.
///
/// Its [`fmt::Debug`] implementation intentionally redacts targeting keys and
/// attribute values, printing only `has_targeting_key` and `field_count`.
#[derive(Clone, Copy, Default)]
pub struct ContextView<'a> {
    global: Option<&'a EvaluationContext>,
    transaction: Option<&'a EvaluationContext>,
    client: Option<&'a EvaluationContext>,
    invocation: Option<&'a EvaluationContext>,
    hook_override: Option<&'a EvaluationContext>,
}

impl fmt::Debug for ContextView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field_count: usize = [
            self.global,
            self.transaction,
            self.client,
            self.invocation,
            self.hook_override,
        ]
        .into_iter()
        .flatten()
        .map(|layer| layer.fields().len())
        .sum();
        f.debug_struct("ContextView")
            .field("has_targeting_key", &self.targeting_key().is_some())
            .field("field_count", &field_count)
            .finish()
    }
}

impl<'a> ContextView<'a> {
    /// Returns an empty [`ContextView`] with no layers.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            global: None,
            transaction: None,
            client: None,
            invocation: None,
            hook_override: None,
        }
    }

    /// Constructs a [`ContextView`] from all five OpenFeature precedence layers.
    #[must_use]
    pub const fn from_layers(
        global: Option<&'a EvaluationContext>,
        transaction: Option<&'a EvaluationContext>,
        client: Option<&'a EvaluationContext>,
        invocation: Option<&'a EvaluationContext>,
        hook_override: Option<&'a EvaluationContext>,
    ) -> Self {
        Self {
            global,
            transaction,
            client,
            invocation,
            hook_override,
        }
    }

    /// Returns a copy of this view with `hook_override` applied as the highest-precedence layer.
    #[must_use]
    pub const fn with_hook_override(
        mut self,
        hook_override: Option<&'a EvaluationContext>,
    ) -> Self {
        self.hook_override = hook_override;
        self
    }

    /// Resolves the effective `"targetingKey"` representation across all layers in reverse
    /// precedence order (`hook_override > invocation > client > transaction > global`)
    /// with zero heap allocations.
    ///
    /// Within a single layer, a dedicated `targeting_key` takes precedence over a custom
    /// `"targetingKey"` attribute. Across layers, whichever higher-precedence layer sets
    /// either representation wins.
    #[must_use]
    pub(crate) fn effective_targeting_key(&self) -> Option<EffectiveTargetingKey<'a>> {
        for layer in [
            self.hook_override,
            self.invocation,
            self.client,
            self.transaction,
            self.global,
        ]
        .into_iter()
        .flatten()
        {
            if let Some(tk) = layer.targeting_key() {
                return Some(EffectiveTargetingKey::Dedicated(tk));
            }
            if let Some(val) = layer.get(TARGETING_KEY) {
                return Some(EffectiveTargetingKey::Custom(val));
            }
        }
        None
    }

    /// Resolves the effective string targeting key across all layers in reverse precedence
    /// order with zero heap allocations.
    ///
    /// Inspects both dedicated `targeting_key` and custom `"targetingKey"` attributes at
    /// each layer (`hook_override > invocation > client > transaction > global`). Returns
    /// `None` if no layer sets a targeting key or if the highest-precedence `"targetingKey"`
    /// is a non-string custom attribute.
    #[must_use]
    pub fn targeting_key(&self) -> Option<&'a str> {
        match self.effective_targeting_key()? {
            EffectiveTargetingKey::Dedicated(tk) => Some(tk),
            EffectiveTargetingKey::Custom(val) => val.as_str(),
        }
    }

    /// Resolves attribute `key` across all layers in reverse precedence order
    /// with zero heap allocations.
    ///
    /// When `key == "targetingKey"`, returns `None` if a dedicated `targeting_key`
    /// wins at the highest-precedence layer (matching [`Self::to_owned_context`]).
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&'a ContextValue> {
        if key == TARGETING_KEY {
            return match self.effective_targeting_key() {
                Some(EffectiveTargetingKey::Custom(val)) => Some(val),
                Some(EffectiveTargetingKey::Dedicated(_)) | None => None,
            };
        }
        self.hook_override
            .and_then(|c| c.get(key))
            .or_else(|| self.invocation.and_then(|c| c.get(key)))
            .or_else(|| self.client.and_then(|c| c.get(key)))
            .or_else(|| self.transaction.and_then(|c| c.get(key)))
            .or_else(|| self.global.and_then(|c| c.get(key)))
    }

    /// Returns `true` if any layer contains `key`.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Returns `true` if every layer is either `None` or empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.global.is_none_or(EvaluationContext::is_empty)
            && self.transaction.is_none_or(EvaluationContext::is_empty)
            && self.client.is_none_or(EvaluationContext::is_empty)
            && self.invocation.is_none_or(EvaluationContext::is_empty)
            && self.hook_override.is_none_or(EvaluationContext::is_empty)
    }

    /// Materializes all layers into an owned [`EvaluationContext`] in precedence order.
    #[must_use]
    pub fn to_owned_context(&self) -> EvaluationContext {
        let mut out = EvaluationContext::new();
        for layer in [
            self.global,
            self.transaction,
            self.client,
            self.invocation,
            self.hook_override,
        ]
        .into_iter()
        .flatten()
        {
            out.merge_ref(layer);
        }
        out
    }

    /// Iterates over all effective custom attributes in strictly ascending key order
    /// with exact OpenFeature precedence (`hook_override > invocation > client > transaction > global`)
    /// and zero heap allocations.
    ///
    /// Omits `"targetingKey"` when a dedicated `targeting_key` wins at the highest-precedence
    /// layer, matching [`Self::to_owned_context`]'s custom `fields()` map.
    #[must_use]
    pub(crate) fn iter_merged(&self) -> ContextViewIter<'a> {
        let skip_targeting_key = matches!(
            self.effective_targeting_key(),
            Some(EffectiveTargetingKey::Dedicated(_))
        );
        let layers = [
            self.hook_override,
            self.invocation,
            self.client,
            self.transaction,
            self.global,
        ];

        let mut single_layer: Option<&'a EvaluationContext> = None;
        let mut non_empty_count: usize = 0;
        for layer in layers.into_iter().flatten() {
            if !layer.fields().is_empty() {
                non_empty_count += 1;
                single_layer = Some(layer);
            }
        }

        match non_empty_count {
            0 => ContextViewIter::Empty,
            1 => single_layer.map_or(ContextViewIter::Empty, |layer| ContextViewIter::Single {
                iter: layer.fields().iter(),
                skip_targeting_key,
            }),
            _ => {
                let mut iters: [Option<btree_map::Iter<'a, String, ContextValue>>; 5] =
                    [None, None, None, None, None];
                let mut peeked: [Option<(&'a str, &'a ContextValue)>; 5] = [None; 5];
                let mut len = 0_usize;

                for layer in layers.into_iter().flatten() {
                    if !layer.fields().is_empty()
                        && let (Some(iter_slot), Some(peek_slot)) =
                            (iters.get_mut(len), peeked.get_mut(len))
                    {
                        let mut iter = layer.fields().iter();
                        *peek_slot = iter.next().map(|(k, v)| (k.as_str(), v));
                        *iter_slot = Some(iter);
                        len += 1;
                    }
                }

                ContextViewIter::Merged {
                    iters,
                    peeked,
                    len,
                    skip_targeting_key,
                }
            }
        }
    }
}

/// Zero-allocation sorted k-way merge iterator over a [`ContextView`]'s precedence layers.
#[expect(
    clippy::large_enum_variant,
    reason = "intentionally kept inline on the stack to guarantee zero heap allocations during multi-layer iteration"
)]
pub(crate) enum ContextViewIter<'a> {
    Empty,
    Single {
        iter: btree_map::Iter<'a, String, ContextValue>,
        skip_targeting_key: bool,
    },
    Merged {
        iters: [Option<btree_map::Iter<'a, String, ContextValue>>; 5],
        peeked: [Option<(&'a str, &'a ContextValue)>; 5],
        len: usize,
        skip_targeting_key: bool,
    },
}

impl<'a> Iterator for ContextViewIter<'a> {
    type Item = (&'a str, &'a ContextValue);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Single {
                iter,
                skip_targeting_key,
            } => loop {
                let (k, v) = iter.next()?;
                if *skip_targeting_key && k == TARGETING_KEY {
                    continue;
                }
                return Some((k.as_str(), v));
            },
            Self::Merged {
                iters,
                peeked,
                len,
                skip_targeting_key,
            } => loop {
                let mut chosen: Option<(&'a str, &'a ContextValue)> = None;
                for slot in peeked.iter().take(*len).flatten() {
                    match chosen {
                        None => chosen = Some(*slot),
                        Some((best_key, _)) if slot.0 < best_key => chosen = Some(*slot),
                        Some(_) => {}
                    }
                }

                let (min_key, min_val) = chosen?;

                for (iter_slot, peek_slot) in iters.iter_mut().zip(peeked.iter_mut()).take(*len) {
                    if let Some((k, _)) = *peek_slot
                        && k == min_key
                    {
                        *peek_slot = iter_slot
                            .as_mut()
                            .and_then(Iterator::next)
                            .map(|(next_k, next_v)| (next_k.as_str(), next_v));
                    }
                }

                if *skip_targeting_key && min_key == TARGETING_KEY {
                    continue;
                }

                return Some((min_key, min_val));
            },
        }
    }
}

impl FusedIterator for ContextViewIter<'_> {}

/// Ergonomic macro for constructing an [`EvaluationContext`].
///
/// # Examples
///
/// ```
/// use cloudflare_flagship::openfeature::context;
///
/// let empty = context!();
/// assert!(empty.is_empty());
///
/// let ctx = context!(
///     targeting_key: "user-42",
///     "plan" => "enterprise",
///     "seats" => 25,
///     "beta" => true,
/// );
/// assert_eq!(ctx.targeting_key(), Some("user-42"));
/// assert_eq!(ctx.get("plan").and_then(|v| v.as_str()), Some("enterprise"));
/// ```
#[macro_export]
macro_rules! context {
    () => {
        $crate::openfeature::EvaluationContext::new()
    };
    (targeting_key: $tk:expr $(,)?) => {
        $crate::openfeature::EvaluationContext::new().with_targeting_key($tk)
    };
    (targeting_key: $tk:expr, $($key:expr => $val:expr),+ $(,)?) => {{
        let mut __ctx = $crate::openfeature::EvaluationContext::new().with_targeting_key($tk);
        $(
            __ctx.insert($key, $val);
        )+
        __ctx
    }};
    ($($key:expr => $val:expr),+ $(,)?) => {{
        let mut __ctx = $crate::openfeature::EvaluationContext::new();
        $(
            __ctx.insert($key, $val);
        )+
        __ctx
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_iter_matches_owned(view: ContextView<'_>) {
        let owned = view.to_owned_context();
        let expected: Vec<(&str, &ContextValue)> = owned
            .fields()
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        let mut iter = view.iter_merged();
        let actual: Vec<(&str, &ContextValue)> = iter.by_ref().collect();
        assert_eq!(actual, expected);
        // FusedIterator contract: stays None after exhaustion.
        assert_eq!(iter.next(), None);
        // Strictly ascending key order.
        for pair in actual.windows(2) {
            assert!(pair[0].0 < pair[1].0, "keys must be strictly ascending");
        }
    }

    #[test]
    fn iter_merged_matches_to_owned_context_across_zero_to_five_layers() {
        let empty = EvaluationContext::new();
        let tk_only = EvaluationContext::new().with_targeting_key("user-tk");

        let global = EvaluationContext::new()
            .with_targeting_key("global-tk")
            .with("a", "global")
            .with("shared", "global")
            .with("only_global", 1_i64)
            .with("z", true);

        let tx = EvaluationContext::new()
            .with("b", "tx")
            .with("shared", "tx")
            .with("tx_client", "tx");

        let client = EvaluationContext::new()
            .with("a", "client")
            .with("c", "client")
            .with("tx_client", "client")
            .with("shared", "client");

        let invocation = EvaluationContext::new()
            .with("d", "invocation")
            .with("shared", "invocation")
            .with("z", false);

        let hook = EvaluationContext::new()
            .with("a", "hook")
            .with("e", "hook")
            .with("shared", "hook");

        // 0 non-empty layers (None, empty, targetingKey-only).
        assert_iter_matches_owned(ContextView::empty());
        assert_iter_matches_owned(ContextView::from_layers(
            Some(&empty),
            Some(&tk_only),
            None,
            Some(&empty),
            None,
        ));

        // 1 non-empty layer (each slot in turn, mixed with empty layers).
        assert_iter_matches_owned(ContextView::from_layers(
            Some(&global),
            None,
            Some(&empty),
            None,
            None,
        ));
        assert_iter_matches_owned(ContextView::from_layers(
            None,
            Some(&tx),
            None,
            Some(&tk_only),
            None,
        ));
        assert_iter_matches_owned(ContextView::from_layers(
            None,
            None,
            None,
            None,
            Some(&hook),
        ));

        // 2 overlapping layers.
        assert_iter_matches_owned(ContextView::from_layers(
            Some(&global),
            None,
            Some(&client),
            None,
            None,
        ));
        assert_iter_matches_owned(ContextView::from_layers(
            None,
            Some(&tx),
            None,
            Some(&invocation),
            None,
        ));

        // 3 overlapping layers.
        assert_iter_matches_owned(ContextView::from_layers(
            Some(&global),
            None,
            Some(&client),
            Some(&invocation),
            None,
        ));

        // 4 overlapping layers.
        assert_iter_matches_owned(ContextView::from_layers(
            Some(&global),
            Some(&tx),
            Some(&client),
            Some(&invocation),
            None,
        ));

        // All 5 overlapping layers.
        let five = ContextView::from_layers(
            Some(&global),
            Some(&tx),
            Some(&client),
            Some(&invocation),
            Some(&hook),
        );
        assert_iter_matches_owned(five);

        // Spot-check exact OpenFeature precedence on the 5-layer merge.
        let merged: BTreeMap<&str, &ContextValue> = five.iter_merged().collect();
        assert_eq!(merged["shared"].as_str(), Some("hook"));
        assert_eq!(merged["a"].as_str(), Some("hook"));
        assert_eq!(merged["tx_client"].as_str(), Some("client"));
        assert_eq!(merged["z"].as_bool(), Some(false));
        assert_eq!(merged["only_global"].as_i64(), Some(1));
    }

    #[test]
    fn mixed_targeting_key_representation_precedence_across_layers() {
        // 1. Global dedicated "alice" overridden by higher-priority custom `"targetingKey": ""`.
        let global_dedicated = EvaluationContext::new()
            .with_targeting_key("alice")
            .with("plan", "free");
        let inv_empty_custom = EvaluationContext::new().with("targetingKey", "");
        let view_empty = ContextView::from_layers(
            Some(&global_dedicated),
            None,
            None,
            Some(&inv_empty_custom),
            None,
        );
        assert_eq!(view_empty.targeting_key(), Some(""));
        assert_eq!(
            view_empty
                .get("targetingKey")
                .and_then(ContextValue::as_str),
            Some("")
        );
        assert_iter_matches_owned(view_empty);
        let owned_empty = view_empty.to_owned_context();
        assert_eq!(owned_empty.targeting_key(), None);
        assert_eq!(
            owned_empty
                .get("targetingKey")
                .and_then(ContextValue::as_str),
            Some("")
        );

        // 2. Global dedicated "alice" overridden by higher-priority non-string custom `"targetingKey": 123`.
        let inv_int_custom = EvaluationContext::new().with("targetingKey", 123_i64);
        let view_int = ContextView::from_layers(
            Some(&global_dedicated),
            None,
            None,
            Some(&inv_int_custom),
            None,
        );
        assert_eq!(view_int.targeting_key(), None);
        assert_eq!(
            view_int.get("targetingKey").and_then(ContextValue::as_i64),
            Some(123)
        );
        assert_iter_matches_owned(view_int);
        let owned_int = view_int.to_owned_context();
        assert_eq!(owned_int.targeting_key(), None);
        assert_eq!(
            owned_int.get("targetingKey").and_then(ContextValue::as_i64),
            Some(123)
        );

        // 3. Lower custom `"targetingKey": "old"` overridden by higher dedicated `"new"`.
        let global_custom = EvaluationContext::new()
            .with("targetingKey", "old")
            .with("region", "us");
        let client_dedicated = EvaluationContext::new().with_targeting_key("new");
        let view_dedicated = ContextView::from_layers(
            Some(&global_custom),
            None,
            Some(&client_dedicated),
            None,
            None,
        );
        assert_eq!(view_dedicated.targeting_key(), Some("new"));
        assert_eq!(view_dedicated.get("targetingKey"), None);
        assert_iter_matches_owned(view_dedicated);
        let owned_dedicated = view_dedicated.to_owned_context();
        assert_eq!(owned_dedicated.targeting_key(), Some("new"));
        assert_eq!(owned_dedicated.get("targetingKey"), None);

        // 4. Within a single layer, dedicated `targeting_key` beats custom `"targetingKey"`.
        let single_mixed = EvaluationContext::new()
            .with_targeting_key("dedicated-wins")
            .with("targetingKey", 999_i64)
            .with("tier", "pro");
        let single_view = single_mixed.as_view();
        assert_eq!(single_view.targeting_key(), Some("dedicated-wins"));
        assert_eq!(single_view.get("targetingKey"), None);
        assert_iter_matches_owned(single_view);

        // 5. `merge_from` matches `merge_ref` for both override directions.
        let mut from_a = global_dedicated.clone();
        from_a.merge_from(inv_empty_custom.clone());
        assert_eq!(from_a, owned_empty);

        let mut from_b = global_custom.clone();
        from_b.merge_from(client_dedicated.clone());
        assert_eq!(from_b, owned_dedicated);
    }
}
