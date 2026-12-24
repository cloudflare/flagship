//! Local flag evaluation engine over [`ValidatedSnapshot`] and borrowed [`ContextLookup`].

use std::cmp::Ordering;
use std::sync::Arc;

use super::Value;
use super::coercion::{
    CoercionCache, JsString, is_scalar, js_string_attr, js_string_inline, normalize_case_js,
};
use super::context::{ContextLookup, ResolvedAttr, with_context_value};
use super::definitions::{
    CompiledCondition, CompiledFlag, CompiledRollout, CompiledVariation, FlagRef, HasOpTarget,
    InTargets, OrderingOperator, StringOpTarget, StringOperator, ValidatedSnapshot, VariationRef,
};
use super::murmur::{rollout_bucket, rollout_seed};
use super::types::{
    BucketRandom, EvalError, EvalOutcome, EvaluationReason, ProductionBucketRandom,
};

impl FlagRef<'_> {
    /// Evaluates this flag against `context` for `account_id`.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate<C>(&self, context: &C, account_id: &str) -> Result<EvalOutcome, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        let mut random = ProductionBucketRandom;
        self.evaluate_with_random(context, account_id, &mut random)
    }

    /// Evaluates this flag against `context` using an injectable [`BucketRandom`] source.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate_with_random<C, R>(
        &self,
        context: &C,
        account_id: &str,
        random: &mut R,
    ) -> Result<EvalOutcome, EvalError>
    where
        C: ContextLookup + ?Sized,
        R: BucketRandom + ?Sized,
    {
        let (variation, reason) = resolve_compiled_flag(self.0, context, account_id, random)?;
        Ok(build_outcome(
            self.0,
            variation,
            reason,
            variation.value.clone(),
        ))
    }

    /// Evaluates this flag as a boolean without cloning [`Value`] on the hot path.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not a boolean, or
    /// [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate_bool<C>(
        &self,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<bool>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        let mut random = ProductionBucketRandom;
        let (variation, reason) = resolve_compiled_flag(self.0, context, account_id, &mut random)?;
        let value = variation.value.as_bool().ok_or_else(|| {
            EvalError::type_mismatch(
                &self.0.definition_key,
                "boolean",
                variation.value.kind_name(),
            )
        })?;
        Ok(build_outcome(self.0, variation, reason, value))
    }

    /// Evaluates this flag as a string.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not a string, or
    /// [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate_string<C>(
        &self,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<String>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        let mut random = ProductionBucketRandom;
        let (variation, reason) = resolve_compiled_flag(self.0, context, account_id, &mut random)?;
        let value = match &variation.value {
            Value::String(s) => s.clone(),
            other => {
                return Err(EvalError::type_mismatch(
                    &self.0.definition_key,
                    "string",
                    other.kind_name(),
                ));
            }
        };
        Ok(build_outcome(self.0, variation, reason, value))
    }

    /// Evaluates this flag as a 64-bit integer without cloning [`Value`] on the hot path.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not an integer, or
    /// [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate_int<C>(
        &self,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<i64>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        let mut random = ProductionBucketRandom;
        let (variation, reason) = resolve_compiled_flag(self.0, context, account_id, &mut random)?;
        let value = variation.value.as_i64().ok_or_else(|| {
            EvalError::type_mismatch(
                &self.0.definition_key,
                "integer",
                variation.value.kind_name(),
            )
        })?;
        Ok(build_outcome(self.0, variation, reason, value))
    }

    /// Evaluates this flag as a 64-bit floating-point number without cloning [`Value`]
    /// on the hot path.
    ///
    /// Integer values are widened to `f64` to match JSON numeric semantics.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not numeric, or
    /// [`EvalError::ParseError`] if the chosen variation is not defined.
    pub fn evaluate_float<C>(
        &self,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<f64>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        let mut random = ProductionBucketRandom;
        let (variation, reason) = resolve_compiled_flag(self.0, context, account_id, &mut random)?;
        let value = variation.value.as_f64().ok_or_else(|| {
            EvalError::type_mismatch(&self.0.definition_key, "float", variation.value.kind_name())
        })?;
        Ok(build_outcome(self.0, variation, reason, value))
    }
}

impl ValidatedSnapshot {
    /// Evaluates `flag_key` against `context` for `account_id`.
    ///
    /// # Errors
    ///
    /// Returns:
    /// - [`EvalError::FlagNotFound`] if `flag_key` is absent from this snapshot.
    /// - [`EvalError::ParseError`] if the flag definition is malformed or the chosen
    ///   variation is not defined.
    pub fn evaluate<C>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        self.get_flag(flag_key)?.evaluate(context, account_id)
    }

    /// Evaluates `flag_key` against `context` using an injectable [`BucketRandom`] source.
    ///
    /// Useful for deterministic testing of rollouts whose attribute is absent or `null`.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::FlagNotFound`] or [`EvalError::ParseError`] on missing or
    /// malformed flag definitions.
    pub fn evaluate_with_random<C, R>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
        random: &mut R,
    ) -> Result<EvalOutcome, EvalError>
    where
        C: ContextLookup + ?Sized,
        R: BucketRandom + ?Sized,
    {
        self.get_flag(flag_key)?
            .evaluate_with_random(context, account_id, random)
    }

    /// Evaluates `flag_key` as a boolean flag without cloning [`Value`] on the hot path.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not a boolean, in
    /// addition to any errors returned by [`ValidatedSnapshot::evaluate`].
    pub fn evaluate_bool<C>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<bool>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        self.get_flag(flag_key)?.evaluate_bool(context, account_id)
    }

    /// Evaluates `flag_key` as a string flag.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not a string, in
    /// addition to any errors returned by [`ValidatedSnapshot::evaluate`].
    pub fn evaluate_string<C>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<String>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        self.get_flag(flag_key)?
            .evaluate_string(context, account_id)
    }

    /// Evaluates `flag_key` as a 64-bit integer flag without cloning [`Value`] on the hot path.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not an integer, in
    /// addition to any errors returned by [`ValidatedSnapshot::evaluate`].
    pub fn evaluate_int<C>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<i64>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        self.get_flag(flag_key)?.evaluate_int(context, account_id)
    }

    /// Evaluates `flag_key` as a 64-bit floating-point flag without cloning [`Value`] on the hot path.
    ///
    /// Integer values are widened to `f64` to match JSON numeric semantics.
    ///
    /// # Errors
    ///
    /// Returns [`EvalError::TypeMismatch`] if the resolved value is not numeric, in
    /// addition to any errors returned by [`ValidatedSnapshot::evaluate`].
    pub fn evaluate_float<C>(
        &self,
        flag_key: &str,
        context: &C,
        account_id: &str,
    ) -> Result<EvalOutcome<f64>, EvalError>
    where
        C: ContextLookup + ?Sized,
    {
        self.get_flag(flag_key)?.evaluate_float(context, account_id)
    }
}

fn build_outcome<T>(
    flag: &CompiledFlag,
    variation: &CompiledVariation,
    reason: EvaluationReason,
    value: T,
) -> EvalOutcome<T> {
    EvalOutcome {
        value,
        variant: Some(Arc::clone(&variation.name)),
        reason,
        flag_metadata: Arc::clone(&flag.metadata),
    }
}

/// Evaluates `flag_key` against `snapshot` and `context`, returning a dynamic [`Value`] outcome.
///
/// Convenience wrapper around [`ValidatedSnapshot::evaluate`].
///
/// # Errors
///
/// Returns [`EvalError::FlagNotFound`] or [`EvalError::ParseError`] if the flag is absent
/// or misconfigured.
pub fn evaluate_value<C>(
    snapshot: &ValidatedSnapshot,
    flag_key: &str,
    context: &C,
    account_id: &str,
) -> Result<EvalOutcome, EvalError>
where
    C: ContextLookup + ?Sized,
{
    snapshot.evaluate(flag_key, context, account_id)
}

/// Evaluates `flag_key` against `snapshot` and `context`, requiring a boolean result.
///
/// Convenience wrapper around [`ValidatedSnapshot::evaluate_bool`].
///
/// # Errors
///
/// Returns [`EvalError::TypeMismatch`] if the resolved flag value is not a boolean, or
/// [`EvalError::FlagNotFound`] / [`EvalError::ParseError`] on missing/invalid definitions.
pub fn evaluate_bool<C>(
    snapshot: &ValidatedSnapshot,
    flag_key: &str,
    context: &C,
    account_id: &str,
) -> Result<EvalOutcome<bool>, EvalError>
where
    C: ContextLookup + ?Sized,
{
    snapshot.evaluate_bool(flag_key, context, account_id)
}

/// Evaluates `flag_key` against `snapshot` and `context`, requiring a string result.
///
/// Convenience wrapper around [`ValidatedSnapshot::evaluate_string`].
///
/// # Errors
///
/// Returns [`EvalError::TypeMismatch`] if the resolved flag value is not a string, or
/// [`EvalError::FlagNotFound`] / [`EvalError::ParseError`] on missing/invalid definitions.
pub fn evaluate_string<C>(
    snapshot: &ValidatedSnapshot,
    flag_key: &str,
    context: &C,
    account_id: &str,
) -> Result<EvalOutcome<String>, EvalError>
where
    C: ContextLookup + ?Sized,
{
    snapshot.evaluate_string(flag_key, context, account_id)
}

/// Evaluates `flag_key` against `snapshot` and `context`, requiring an integer result.
///
/// Convenience wrapper around [`ValidatedSnapshot::evaluate_int`].
///
/// # Errors
///
/// Returns [`EvalError::TypeMismatch`] if the resolved flag value is not an integer, or
/// [`EvalError::FlagNotFound`] / [`EvalError::ParseError`] on missing/invalid definitions.
pub fn evaluate_int<C>(
    snapshot: &ValidatedSnapshot,
    flag_key: &str,
    context: &C,
    account_id: &str,
) -> Result<EvalOutcome<i64>, EvalError>
where
    C: ContextLookup + ?Sized,
{
    snapshot.evaluate_int(flag_key, context, account_id)
}

/// Evaluates `flag_key` against `snapshot` and `context`, requiring a floating-point result.
///
/// Convenience wrapper around [`ValidatedSnapshot::evaluate_float`].
///
/// # Errors
///
/// Returns [`EvalError::TypeMismatch`] if the resolved flag value is not numeric, or
/// [`EvalError::FlagNotFound`] / [`EvalError::ParseError`] on missing/invalid definitions.
pub fn evaluate_float<C>(
    snapshot: &ValidatedSnapshot,
    flag_key: &str,
    context: &C,
    account_id: &str,
) -> Result<EvalOutcome<f64>, EvalError>
where
    C: ContextLookup + ?Sized,
{
    snapshot.evaluate_float(flag_key, context, account_id)
}

fn resolve_compiled_flag<'a, C, R>(
    flag: &'a CompiledFlag,
    context: &C,
    account_id: &str,
    random: &mut R,
) -> Result<(&'a CompiledVariation, EvaluationReason), EvalError>
where
    C: ContextLookup + ?Sized,
    R: BucketRandom + ?Sized,
{
    if !flag.enabled {
        return resolve_variation(flag, &flag.default_variation, EvaluationReason::Disabled);
    }

    if flag.rules.is_empty() {
        return resolve_variation(flag, &flag.default_variation, EvaluationReason::Static);
    }

    let mut seed: Option<u32> = None;
    let mut coercions = CoercionCache::default();

    for rule in &flag.rules {
        let mut matches = rule
            .conditions
            .iter()
            .all(|condition| evaluate_condition(condition, context, &mut coercions));

        let is_split = rule.rollout.as_ref().is_some_and(|r| r.is_split);
        if matches && let Some(rollout) = &rule.rollout {
            matches = rollout_matches(
                rollout,
                context,
                account_id,
                &flag.definition_key,
                &mut seed,
                random,
            );
        }

        if matches {
            let reason = if is_split {
                EvaluationReason::Split
            } else {
                EvaluationReason::TargetingMatch
            };
            return resolve_variation(flag, &rule.serve_variation, reason);
        }
    }

    resolve_variation(flag, &flag.default_variation, EvaluationReason::Default)
}

fn resolve_variation<'a>(
    flag: &'a CompiledFlag,
    variation_ref: &VariationRef,
    reason: EvaluationReason,
) -> Result<(&'a CompiledVariation, EvaluationReason), EvalError> {
    match variation_ref {
        VariationRef::Resolved(idx) => {
            let Some(variation) = flag.variations.get(*idx) else {
                return Err(EvalError::undefined_variation(&flag.definition_key, ""));
            };
            Ok((variation, reason))
        }
        VariationRef::Missing(name) => {
            Err(EvalError::undefined_variation(&flag.definition_key, name))
        }
    }
}

fn rollout_matches<C, R>(
    rollout: &CompiledRollout,
    context: &C,
    account_id: &str,
    definition_key: &str,
    seed: &mut Option<u32>,
    random: &mut R,
) -> bool
where
    C: ContextLookup + ?Sized,
    R: BucketRandom + ?Sized,
{
    with_context_value(context, &rollout.attribute, |resolved| {
        if let Some(attr) = resolved
            && !attr_is_null(attr)
            && !attr_is_scalar(attr)
        {
            return false;
        }

        if rollout.percentage >= 100.0 || rollout.percentage.is_nan() {
            return true;
        }

        let bucket = match resolved {
            Some(attr) if attr_is_scalar(attr) => {
                let seed_val =
                    *seed.get_or_insert_with(|| rollout_seed(account_id, definition_key));
                // Rollout bucketing always uses raw (case-sensitive) canonical JS stringification.
                rollout_bucket(js_string_attr(attr).as_str(), seed_val)
            }
            None | Some(_) => random.bucket(),
        };

        bucket < rollout.percentage
    })
}

fn evaluate_condition<C>(
    condition: &CompiledCondition,
    context: &C,
    coercions: &mut CoercionCache,
) -> bool
where
    C: ContextLookup + ?Sized,
{
    match condition {
        CompiledCondition::AlwaysFalse => false,
        CompiledCondition::And(clauses) => clauses
            .iter()
            .all(|clause| evaluate_condition(clause, context, coercions)),
        CompiledCondition::Or(clauses) => clauses
            .iter()
            .any(|clause| evaluate_condition(clause, context, coercions)),
        CompiledCondition::StringOp {
            attribute,
            operator,
            target,
            ..
        } => with_context_value(context, attribute, |resolved| {
            let Some(actual) = resolved else {
                return false;
            };
            evaluate_string_op(*operator, actual, target)
        }),
        CompiledCondition::OrderingOp {
            attribute,
            operator,
            target,
        } => with_context_value(context, attribute, |resolved| {
            let Some(actual) = resolved else {
                return false;
            };
            let Some(ordering) = coercions.compare_with_target(actual, target) else {
                return false;
            };
            match operator {
                OrderingOperator::GreaterThan => ordering == Ordering::Greater,
                OrderingOperator::LessThan => ordering == Ordering::Less,
                OrderingOperator::GreaterThanOrEquals => ordering != Ordering::Less,
                OrderingOperator::LessThanOrEquals => ordering != Ordering::Greater,
            }
        }),
        CompiledCondition::InOp {
            attribute,
            negated,
            targets,
            ..
        } => with_context_value(context, attribute, |resolved| {
            let Some(actual) = resolved else {
                return false;
            };
            if attr_is_null(actual) {
                return *negated;
            }
            if !attr_is_scalar(actual) {
                return false;
            }
            let contained = match targets {
                InTargets::Exact(set) => set.contains(js_string_attr(actual).as_str()),
                InTargets::CaseInsensitive {
                    exact_strings,
                    exact_non_strings,
                    folded_strings,
                } => {
                    if let Some(s) = attr_as_str(actual) {
                        let folded = normalize_case_js(JsString::Borrowed(s), false);
                        folded_strings.contains(folded.as_str()) || exact_non_strings.contains(s)
                    } else {
                        let actual_str = js_string_attr(actual);
                        let raw = actual_str.as_str();
                        exact_strings.contains(raw) || exact_non_strings.contains(raw)
                    }
                }
            };
            if *negated { !contained } else { contained }
        }),
        CompiledCondition::HasOp {
            attribute,
            negated,
            target,
            ..
        } => with_context_value(context, attribute, |resolved| {
            let Some(actual) = resolved else {
                return false;
            };
            let Some(items) = attr_as_array(actual) else {
                return false;
            };
            let contained = match target {
                HasOpTarget::Exact(expected) => items
                    .iter()
                    .any(|item| is_scalar(item) && js_string_inline(item).as_str() == expected),
                HasOpTarget::CaseInsensitiveString { raw, folded } => {
                    items.iter().any(|item| match item {
                        Value::String(s) => {
                            normalize_case_js(JsString::Borrowed(s.as_str()), false).as_str()
                                == folded.as_str()
                        }
                        _ => is_scalar(item) && js_string_inline(item).as_str() == raw.as_str(),
                    })
                }
            };
            if *negated { !contained } else { contained }
        }),
    }
}

fn evaluate_string_op(
    operator: StringOperator,
    actual: ResolvedAttr<'_>,
    target: &StringOpTarget,
) -> bool {
    if attr_is_null(actual) {
        return matches!(operator, StringOperator::NotEquals);
    }
    if !attr_is_scalar(actual) {
        return false;
    }

    match target {
        StringOpTarget::NonPrimitiveNotEquals => false,
        StringOpTarget::Exact(expected) => {
            let actual_str = js_string_attr(actual);
            apply_string_op(operator, actual_str.as_str(), expected.as_str())
        }
        StringOpTarget::CaseInsensitiveString { raw, folded } => {
            if let Some(s) = attr_as_str(actual) {
                let actual_folded = normalize_case_js(JsString::Borrowed(s), false);
                apply_string_op(operator, actual_folded.as_str(), folded.as_str())
            } else {
                let actual_str = js_string_attr(actual);
                apply_string_op(operator, actual_str.as_str(), raw.as_str())
            }
        }
    }
}

fn apply_string_op(operator: StringOperator, actual: &str, expected: &str) -> bool {
    match operator {
        StringOperator::Equals => actual == expected,
        StringOperator::NotEquals => actual != expected,
        StringOperator::Contains => actual.contains(expected),
        StringOperator::StartsWith => actual.starts_with(expected),
        StringOperator::EndsWith => actual.ends_with(expected),
    }
}

fn attr_as_str(attr: ResolvedAttr<'_>) -> Option<&str> {
    match attr {
        ResolvedAttr::Str(s) | ResolvedAttr::TransientStr(s) => Some(s),
        ResolvedAttr::Borrowed(Value::String(s)) | ResolvedAttr::Transient(Value::String(s)) => {
            Some(s.as_str())
        }
        _ => None,
    }
}

const fn attr_is_null(attr: ResolvedAttr<'_>) -> bool {
    matches!(
        attr,
        ResolvedAttr::Null
            | ResolvedAttr::Borrowed(Value::Null)
            | ResolvedAttr::Transient(Value::Null)
    )
}

const fn attr_is_scalar(attr: ResolvedAttr<'_>) -> bool {
    match attr {
        ResolvedAttr::Bool(_)
        | ResolvedAttr::Int(_)
        | ResolvedAttr::Float(_)
        | ResolvedAttr::Str(_)
        | ResolvedAttr::TransientStr(_) => true,
        ResolvedAttr::Null => false,
        ResolvedAttr::Borrowed(v) | ResolvedAttr::Transient(v) => is_scalar(v),
    }
}

fn attr_as_array(attr: ResolvedAttr<'_>) -> Option<&[Value]> {
    match attr {
        ResolvedAttr::Borrowed(v) | ResolvedAttr::Transient(v) => v.as_array(),
        ResolvedAttr::Null
        | ResolvedAttr::Bool(_)
        | ResolvedAttr::Int(_)
        | ResolvedAttr::Float(_)
        | ResolvedAttr::Str(_)
        | ResolvedAttr::TransientStr(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::super::definitions::MAX_CONDITION_DEPTH;
    use super::*;

    fn snapshot_of(flag: &serde_json::Value) -> ValidatedSnapshot {
        let env = json!({ "flags": { "test": flag } });
        ValidatedSnapshot::from_json_value(&env).unwrap()
    }

    fn flag_with_rule(rule: &serde_json::Value) -> ValidatedSnapshot {
        snapshot_of(&json!({
            "key": "test",
            "enabled": true,
            "default_variation": "off",
            "variations": { "off": false, "on": true },
            "rules": [rule]
        }))
    }

    fn ctx(value: serde_json::Value) -> BTreeMap<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn missing_flag_returns_flag_not_found() {
        let snap = ValidatedSnapshot::from_json_str(r#"{"flags":{}}"#).unwrap();
        let err = snap.evaluate("absent", &(), "acct").unwrap_err();
        assert_eq!(err.code(), "FLAG_NOT_FOUND");
        assert!(matches!(err, EvalError::FlagNotFound { .. }));
    }

    #[test]
    fn typed_evaluators_return_typed_outcomes_and_type_mismatch() {
        let snap = ValidatedSnapshot::from_json_value(&json!({
            "flags": {
                "b": { "key": "b", "enabled": true, "default_variation": "v", "variations": { "v": true }, "rules": [], "metadata": { "owner": "core", "tier": 1 } },
                "s": { "key": "s", "enabled": true, "default_variation": "v", "variations": { "v": "hi" }, "rules": [] },
                "i": { "key": "i", "enabled": true, "default_variation": "v", "variations": { "v": 42 }, "rules": [] },
                "f": { "key": "f", "enabled": true, "default_variation": "v", "variations": { "v": 2.5 }, "rules": [] }
            }
        }))
        .unwrap();

        let b = evaluate_bool(&snap, "b", &(), "acct").unwrap();
        assert!(b.value);
        assert_eq!(b.variant.as_deref(), Some("v"));
        assert_eq!(b.reason, EvaluationReason::Static);
        assert_eq!(
            b.flag_metadata.get("owner"),
            Some(&Value::String("core".to_owned()))
        );
        assert_eq!(b.flag_metadata.get("tier"), Some(&Value::Int(1)));

        assert_eq!(
            evaluate_string(&snap, "s", &(), "acct").unwrap().value,
            "hi"
        );
        assert_eq!(evaluate_int(&snap, "i", &(), "acct").unwrap().value, 42);
        assert!(
            (evaluate_float(&snap, "i", &(), "acct").unwrap().value - 42.0).abs() < f64::EPSILON
        );
        assert!(
            (evaluate_float(&snap, "f", &(), "acct").unwrap().value - 2.5).abs() < f64::EPSILON
        );

        let mismatch = evaluate_bool(&snap, "s", &(), "acct").unwrap_err();
        assert_eq!(mismatch.code(), "TYPE_MISMATCH");
        assert!(matches!(
            mismatch,
            EvalError::TypeMismatch {
                expected: "boolean",
                actual: "string",
                ..
            }
        ));

        let int_mismatch = evaluate_int(&snap, "f", &(), "acct").unwrap_err();
        assert_eq!(int_mismatch.code(), "TYPE_MISMATCH");
    }

    #[test]
    fn rules_are_evaluated_in_wire_array_order() {
        let snap = snapshot_of(&json!({
            "key": "test",
            "enabled": true,
            "default_variation": "def",
            "variations": { "def": "def", "first": "first", "second": "second" },
            "rules": [
                { "priority": 10, "conditions": [], "serve_variation": "first" },
                { "priority": 1, "conditions": [], "serve_variation": "second" }
            ]
        }));

        let outcome = evaluate_value(&snap, "test", &(), "acct").unwrap();
        assert_eq!(outcome.value, Value::string("first"));
        assert_eq!(outcome.variant.as_deref(), Some("first"));
        assert_eq!(outcome.reason, EvaluationReason::TargetingMatch);
    }

    fn assert_parse_errors(invalid_flags: &[serde_json::Value]) {
        for (idx, flag_def) in invalid_flags.iter().enumerate() {
            let snap = snapshot_of(flag_def);
            let mut never = || panic!("malformed flag must not call RNG");
            let err = snap
                .evaluate_with_random("test", &(), "account", &mut never)
                .unwrap_err();
            assert_eq!(
                err.code(),
                "PARSE_ERROR",
                "case {idx} should fail with PARSE_ERROR: {flag_def}"
            );
            assert!(matches!(err, EvalError::ParseError { .. }));
        }
    }

    #[test]
    fn malformed_flag_fields_return_parse_error() {
        assert_parse_errors(&[
            // Non-boolean `enabled` ("yes" -> ParseError, NOT Disabled).
            json!({
                "key": "test",
                "enabled": "yes",
                "default_variation": "off",
                "variations": { "off": false },
                "rules": []
            }),
            // Missing `rules` array.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false }
            }),
            // Non-object rule entries.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false },
                "rules": [null, 1, "bad", []]
            }),
            // Inner `key` does not match map key ("test").
            json!({
                "key": "other_key",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false },
                "rules": []
            }),
            // Non-string `key`.
            json!({
                "key": 7,
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false },
                "rules": []
            }),
            // Non-string `default_variation`.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": 9,
                "variations": { "9": "nine" },
                "rules": []
            }),
        ]);
    }

    #[test]
    fn unsupported_metadata_entries_and_non_object_metadata_are_filtered_silently() {
        let snap = ValidatedSnapshot::from_json_value(&json!({
            "flags": {
                "mixed": {
                    "key": "mixed",
                    "enabled": true,
                    "default_variation": "on",
                    "variations": { "on": true },
                    "metadata": {
                        "owner": "platform",
                        "tier": 2,
                        "ratio": 0.5,
                        "canary": true,
                        "nested": { "bad": true },
                        "list": [1, 2, 3],
                        "empty": null
                    },
                    "rules": []
                },
                "disabled_nested": {
                    "key": "disabled_nested",
                    "enabled": false,
                    "default_variation": "off",
                    "variations": { "off": false },
                    "metadata": {
                        "owner": "ops",
                        "nested": { "ignored": 1 },
                        "nil": null
                    },
                    "rules": []
                },
                "non_object_meta": {
                    "key": "non_object_meta",
                    "enabled": true,
                    "default_variation": "on",
                    "variations": { "on": "ok" },
                    "metadata": ["not", "an", "object"],
                    "rules": []
                }
            }
        }))
        .unwrap();

        let mixed = snap.evaluate("mixed", &(), "acct").unwrap();
        assert_eq!(mixed.value, Value::Bool(true));
        assert_eq!(mixed.flag_metadata.len(), 4);
        assert_eq!(
            mixed.flag_metadata.get("owner"),
            Some(&Value::String("platform".to_owned()))
        );
        assert_eq!(mixed.flag_metadata.get("tier"), Some(&Value::Int(2)));
        assert_eq!(mixed.flag_metadata.get("ratio"), Some(&Value::Float(0.5)));
        assert_eq!(mixed.flag_metadata.get("canary"), Some(&Value::Bool(true)));
        assert!(!mixed.flag_metadata.contains_key("nested"));
        assert!(!mixed.flag_metadata.contains_key("list"));
        assert!(!mixed.flag_metadata.contains_key("empty"));

        let disabled_meta = snap
            .disabled_flag_metadata("disabled_nested")
            .unwrap()
            .unwrap();
        assert_eq!(disabled_meta.len(), 1);
        assert_eq!(
            disabled_meta.get("owner"),
            Some(&Value::String("ops".to_owned()))
        );

        let non_obj = snap.evaluate("non_object_meta", &(), "acct").unwrap();
        assert_eq!(non_obj.value, Value::String("ok".to_owned()));
        assert!(non_obj.flag_metadata.is_empty());
    }

    #[test]
    fn malformed_rules_and_conditions_return_parse_error() {
        assert_parse_errors(&[
            // Non-string `serve_variation`.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": "default", "1": "numeric" },
                "rules": [{ "conditions": [], "serve_variation": 1.0 }]
            }),
            // Missing `value` field in base condition.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{ "attribute": "plan", "operator": "equals" }],
                    "serve_variation": "on"
                }]
            }),
            // Unknown operator in base condition.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{ "attribute": "plan", "operator": "regex", "value": ".*" }],
                    "serve_variation": "on"
                }]
            }),
            // Malformed logical conditions (missing clauses, non-array clauses, invalid logical_operator).
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{ "logical_operator": "AND" }],
                    "serve_variation": "on"
                }]
            }),
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{ "logical_operator": "AND", "clauses": "bad" }],
                    "serve_variation": "on"
                }]
            }),
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{ "logical_operator": "XOR", "clauses": [] }],
                    "serve_variation": "on"
                }]
            }),
            // Non-string rollout attribute.
            json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [],
                    "serve_variation": "on",
                    "rollout": { "percentage": 50, "attribute": 123 }
                }]
            }),
        ]);
    }

    #[test]
    fn logical_condition_depth_is_capped_at_five() {
        let context = ctx(json!({ "x": "yes" }));
        let leaf = json!({ "attribute": "x", "operator": "equals", "value": "yes" });

        let mut at_limit = leaf;
        for _ in 0..MAX_CONDITION_DEPTH {
            at_limit = json!({ "logical_operator": "AND", "clauses": [at_limit] });
        }
        let beyond_limit = json!({ "logical_operator": "AND", "clauses": [at_limit.clone()] });

        let snap_ok = flag_with_rule(&json!({ "conditions": [at_limit], "serve_variation": "on" }));
        let snap_deep =
            flag_with_rule(&json!({ "conditions": [beyond_limit], "serve_variation": "on" }));

        assert_eq!(
            snap_ok.evaluate("test", &context, "acct").unwrap().reason,
            EvaluationReason::TargetingMatch
        );
        // Depth > 5 fails condition validation and returns PARSE_ERROR.
        let err = snap_deep.evaluate("test", &context, "acct").unwrap_err();
        assert_eq!(err.code(), "PARSE_ERROR");
    }

    #[test]
    fn rollout_boundaries_and_random_call_counts() {
        let valid_cases = [
            (0.0, 0.0, EvaluationReason::Default),
            (0.5, 0.499, EvaluationReason::Split),
            (0.5, 0.5, EvaluationReason::Default),
            (100.0, 100.0, EvaluationReason::TargetingMatch),
        ];

        for (percentage, bucket, expected_reason) in valid_cases {
            let snap = flag_with_rule(&json!({
                "conditions": [],
                "serve_variation": "on",
                "rollout": { "percentage": percentage }
            }));
            let calls = Cell::new(0);
            let mut rng = || {
                calls.set(calls.get() + 1);
                bucket
            };

            let result = snap
                .evaluate_with_random("test", &(), "acct", &mut rng)
                .unwrap();

            assert_eq!(result.reason, expected_reason, "percentage {percentage}");
            assert_eq!(calls.get(), usize::from(percentage < 100.0));
        }

        // Invalid rollout percentages (null, negative, > 100, non-numeric) return PARSE_ERROR.
        for bad_pct in [json!(null), json!(-1.0), json!(101.0), json!("50")] {
            let snap = flag_with_rule(&json!({
                "conditions": [],
                "serve_variation": "on",
                "rollout": { "percentage": bad_pct }
            }));
            let mut never = || panic!("invalid rollout must not call RNG");
            let err = snap
                .evaluate_with_random("test", &(), "acct", &mut never)
                .unwrap_err();
            assert_eq!(err.code(), "PARSE_ERROR", "percentage {bad_pct}");
        }
    }

    #[test]
    fn not_equals_with_null_attribute_and_non_primitive_target_matches() {
        let snap = flag_with_rule(&json!({
            "conditions": [{ "attribute": "x", "operator": "not_equals", "value": { "nested": true } }],
            "serve_variation": "on"
        }));

        let null_ctx = ctx(json!({ "x": null }));
        assert_eq!(
            snap.evaluate("test", &null_ctx, "acct").unwrap().reason,
            EvaluationReason::TargetingMatch
        );

        let scalar_ctx = ctx(json!({ "x": "hello" }));
        assert_eq!(
            snap.evaluate("test", &scalar_ctx, "acct").unwrap().reason,
            EvaluationReason::Default
        );
    }

    #[test]
    fn config_errors_never_leak_context_values() {
        let snap = flag_with_rule(&json!({
            "conditions": [{ "attribute": "token", "operator": "equals", "value": "super-secret-value" }],
            "serve_variation": "missing_var"
        }));
        let context = ctx(json!({ "token": "super-secret-value" }));
        let err = snap.evaluate("test", &context, "acct").unwrap_err();

        assert_eq!(err.code(), "PARSE_ERROR");
        assert!(!err.to_string().contains("super-secret-value"));
    }

    #[test]
    fn custom_context_lookup_with_targeting_key_and_zero_cloning() {
        struct CustomView<'a> {
            key: Option<&'a str>,
            attrs: &'a BTreeMap<String, Value>,
        }

        impl ContextLookup for CustomView<'_> {
            fn targeting_key(&self) -> Option<&str> {
                self.key
            }

            fn get(&self, key: &str) -> Option<std::borrow::Cow<'_, Value>> {
                self.attrs.get(key).map(std::borrow::Cow::Borrowed)
            }
        }

        let snap = ValidatedSnapshot::from_json_value(&json!({
            "flags": {
                "rollout_test": {
                    "key": "rollout_test",
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "on": true, "off": false },
                    "rules": [{
                        "conditions": [{ "attribute": "targetingKey", "operator": "equals", "value": "0" }],
                        "serve_variation": "on",
                        "rollout": { "percentage": 50 }
                    }]
                }
            }
        }))
        .unwrap();

        let empty_attrs = BTreeMap::new();
        let view = CustomView {
            key: Some("0"),
            attrs: &empty_attrs,
        };
        let mut never = || panic!("scalar targetingKey must not call RNG");
        let outcome = snap
            .evaluate_with_random(
                "rollout_test",
                &view,
                "aaaabbbbccccdddd1111222233334444",
                &mut never,
            )
            .unwrap();

        assert_eq!(outcome.value, Value::Bool(true));
        assert_eq!(outcome.reason, EvaluationReason::Split);
    }
}
