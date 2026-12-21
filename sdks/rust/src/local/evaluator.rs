//! Local flag evaluation. Missing context attributes are distinct from explicit `null`, and
//! rollout seeds use the definition's `key`, not the lookup key.
//!
//! `cases.json` is a copy of `spec/local-evaluation/cases.json`; a test checks for drift.

use std::time::{SystemTime, UNIX_EPOCH};
use std::{borrow::Cow, cmp::Ordering, collections::BTreeMap, error::Error, fmt};

use serde_json::{Map, Value};
use temporal_rs::Instant;

use super::coercion::{
    CoercionCache, contains_primitive_value, contains_value, fold_case, is_primitive, is_scalar,
    js_number, js_string,
};
use super::murmur::{rollout_bucket, rollout_seed};
use crate::types::EvaluationReason;

const DEFAULT_ROLLOUT_ATTRIBUTE: &str = "targetingKey";
const MAX_PATH_SEGMENTS: usize = 5;
const MAX_CONDITION_DEPTH: usize = 5;
const MAX_ERROR_FIELD_LENGTH: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EvaluationResult {
    pub(crate) value: Value,
    pub(crate) variant: String,
    pub(crate) reason: EvaluationReason,
    pub(crate) metadata: Map<String, Value>,
}

/// An internally inconsistent flag definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FlagConfigError {
    kind: FlagConfigErrorKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FlagConfigErrorKind {
    MalformedDefinition,
    UndefinedVariation { flag_key: String, variant: String },
}

impl FlagConfigError {
    fn malformed_definition() -> Self {
        Self {
            kind: FlagConfigErrorKind::MalformedDefinition,
        }
    }

    fn undefined_variation(flag_key: &str, variant: &str) -> Self {
        Self {
            kind: FlagConfigErrorKind::UndefinedVariation {
                flag_key: bounded_error_field(flag_key),
                variant: bounded_error_field(variant),
            },
        }
    }
}

impl fmt::Display for FlagConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            FlagConfigErrorKind::MalformedDefinition => {
                formatter.write_str("flag definition must be a JSON object")
            }
            FlagConfigErrorKind::UndefinedVariation { flag_key, variant } => write!(
                formatter,
                "Flag '{flag_key}' variation '{variant}' is not defined"
            ),
        }
    }
}

impl Error for FlagConfigError {}

fn bounded_error_field(value: &str) -> String {
    const TRUNCATION_MARKER: &str = "…";

    let mut escaped = String::new();
    let mut sequence_lengths = Vec::new();
    for character in value.chars() {
        let sequence: String = character.escape_default().collect();
        if escaped.len() + sequence.len() > MAX_ERROR_FIELD_LENGTH {
            while escaped.len() + TRUNCATION_MARKER.len() > MAX_ERROR_FIELD_LENGTH {
                let Some(sequence_length) = sequence_lengths.pop() else {
                    return TRUNCATION_MARKER.to_owned();
                };
                escaped.truncate(escaped.len() - sequence_length);
            }
            escaped.push_str(TRUNCATION_MARKER);
            break;
        }
        sequence_lengths.push(sequence.len());
        escaped.push_str(&sequence);
    }

    escaped
}

/// Supplies a random rollout bucket in `[0, 100)`.
pub(crate) trait BucketRandom {
    fn bucket(&mut self) -> f64;
}

impl<F> BucketRandom for F
where
    F: FnMut() -> f64,
{
    fn bucket(&mut self) -> f64 {
        self()
    }
}

struct ProductionBucketRandom;

impl BucketRandom for ProductionBucketRandom {
    fn bucket(&mut self) -> f64 {
        use std::hash::{BuildHasher, Hasher, RandomState};

        // Each `RandomState` gets fresh keys, which is random enough for bucketing.
        let bits = RandomState::new().build_hasher().finish() >> 11;
        #[expect(clippy::cast_precision_loss, reason = "53-bit value fits f64 exactly")]
        let unit = bits as f64 / (1_u64 << 53) as f64;
        unit * 100.0
    }
}

#[derive(Clone, Copy)]
enum ContextValue<'a> {
    Missing,
    Present(&'a Value),
}

#[derive(Clone, Copy)]
struct Rollout<'a> {
    percentage: f64,
    attribute: &'a str,
}

/// Evaluates one raw flag definition without applying provider-level defaults.
pub(crate) fn evaluate_flag(
    definition: &Value,
    context: &BTreeMap<String, Value>,
    account_id: &str,
) -> Result<EvaluationResult, FlagConfigError> {
    let mut random = ProductionBucketRandom;

    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(error) => {
            let millis = error.duration().as_nanos().div_ceil(1_000_000);
            -i64::try_from(millis).unwrap_or(i64::MAX)
        }
    };
    evaluate_flag_at(definition, context, account_id, now, &mut random)
}

fn evaluate_flag_at<R: BucketRandom + ?Sized>(
    definition: &Value,
    context: &BTreeMap<String, Value>,
    account_id: &str,
    now: i64,
    random: &mut R,
) -> Result<EvaluationResult, FlagConfigError> {
    let Some(flag) = definition.as_object() else {
        return Err(FlagConfigError::malformed_definition());
    };
    let flag_key = string_field(flag, "key");
    let default_variation = string_field(flag, "default_variation");
    let variations = flag.get("variations").and_then(Value::as_object);
    let metadata = flag.get("metadata").and_then(Value::as_object);
    let enabled = flag
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return serve_variation(
            variations,
            flag_key,
            default_variation,
            EvaluationReason::DISABLED,
            metadata,
        );
    }
    let rules = flag.get("rules").and_then(Value::as_array);
    if !rules.is_some_and(|rules| rules.iter().any(Value::is_object)) {
        return serve_variation(
            variations,
            flag_key,
            default_variation,
            EvaluationReason::STATIC,
            metadata,
        );
    }

    let mut seed = None;
    let mut coercions = CoercionCache::default();
    for rule in rules.into_iter().flatten().filter_map(Value::as_object) {
        let conditions = rule
            .get("conditions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut matches = conditions.iter().all(|condition| {
            evaluate_condition_at_depth(condition, context, now, 0, &mut coercions)
        });
        let rollout = parse_rollout(rule.get("rollout"));
        let is_split = rollout.is_some_and(|rollout| rollout.percentage < 100.0);

        if matches && let Some(rollout) = rollout {
            matches = rollout_matches(rollout, context, account_id, flag_key, &mut seed, random);
        }

        if matches {
            let variant = variation_field(rule, "serve_variation");
            let reason = if is_split {
                EvaluationReason::SPLIT
            } else {
                EvaluationReason::TARGETING_MATCH
            };

            return serve_variation(variations, flag_key, variant.as_ref(), reason, metadata);
        }
    }

    serve_variation(
        variations,
        flag_key,
        default_variation,
        EvaluationReason::DEFAULT,
        metadata,
    )
}

fn string_field<'a>(object: &'a Map<String, Value>, field: &str) -> &'a str {
    object
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn variation_field<'a>(object: &'a Map<String, Value>, field: &str) -> Cow<'a, str> {
    let Some(value) = object.get(field) else {
        return Cow::Borrowed("");
    };

    value
        .as_str()
        .map_or_else(|| js_string(value), Cow::Borrowed)
}

fn serve_variation(
    variations: Option<&Map<String, Value>>,
    flag_key: &str,
    variant: &str,
    reason: EvaluationReason,
    metadata: Option<&Map<String, Value>>,
) -> Result<EvaluationResult, FlagConfigError> {
    let Some(value) = variations.and_then(|variations| variations.get(variant)) else {
        return Err(FlagConfigError::undefined_variation(flag_key, variant));
    };

    Ok(EvaluationResult {
        value: value.clone(),
        variant: variant.to_owned(),
        reason,
        metadata: metadata.cloned().unwrap_or_default(),
    })
}

fn parse_rollout(value: Option<&Value>) -> Option<Rollout<'_>> {
    let rollout = value?.as_object()?;
    let percentage = rollout.get("percentage").map_or(100.0, js_number);
    let attribute = string_field(rollout, "attribute");
    let attribute = if attribute.is_empty() {
        DEFAULT_ROLLOUT_ATTRIBUTE
    } else {
        attribute
    };

    Some(Rollout {
        percentage,
        attribute,
    })
}

fn rollout_matches<R: BucketRandom + ?Sized>(
    rollout: Rollout<'_>,
    context: &BTreeMap<String, Value>,
    account_id: &str,
    flag_key: &str,
    seed: &mut Option<u32>,
    random: &mut R,
) -> bool {
    let attribute = context_value(context, rollout.attribute);
    if matches!(attribute, ContextValue::Present(value) if !value.is_null() && !is_scalar(value)) {
        return false;
    }
    if rollout.percentage >= 100.0 || rollout.percentage.is_nan() {
        return true;
    }

    let seed = *seed.get_or_insert_with(|| rollout_seed(account_id, flag_key));
    let bucket = match attribute {
        ContextValue::Present(value) if is_scalar(value) => {
            rollout_bucket(js_string(value).as_ref(), seed)
        }
        ContextValue::Missing | ContextValue::Present(_) => random.bucket(),
    };

    bucket < rollout.percentage
}

fn context_value<'a>(context: &'a BTreeMap<String, Value>, attribute: &str) -> ContextValue<'a> {
    if let Some(value) = context.get(attribute) {
        return ContextValue::Present(value);
    }
    if !attribute.contains('.') {
        return ContextValue::Missing;
    }

    let mut segments = attribute.split('.');
    if segments.clone().count() > MAX_PATH_SEGMENTS {
        return ContextValue::Missing;
    }
    let Some(first) = segments.next() else {
        return ContextValue::Missing;
    };

    let Some(mut value) = context.get(first) else {
        return ContextValue::Missing;
    };
    for segment in segments {
        let Some(next) = value.as_object().and_then(|object| object.get(segment)) else {
            return ContextValue::Missing;
        };
        value = next;
    }

    ContextValue::Present(value)
}

#[cfg(test)]
fn evaluate_condition(condition: &Value, context: &BTreeMap<String, Value>) -> bool {
    let mut coercions = CoercionCache::default();

    evaluate_condition_at_depth(condition, context, 0, 0, &mut coercions)
}

fn evaluate_condition_at_depth(
    condition: &Value,
    context: &BTreeMap<String, Value>,
    now: i64,
    group_depth: usize,
    coercions: &mut CoercionCache,
) -> bool {
    let Some(condition) = condition.as_object() else {
        return false;
    };

    if let Some(logical_operator) = condition.get("logical_operator") {
        if group_depth >= MAX_CONDITION_DEPTH {
            return false;
        }

        let clauses = condition
            .get("clauses")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();

        return match logical_operator.as_str() {
            Some("AND") => clauses.iter().all(|clause| {
                evaluate_condition_at_depth(clause, context, now, group_depth + 1, coercions)
            }),
            Some("OR") => clauses.iter().any(|clause| {
                evaluate_condition_at_depth(clause, context, now, group_depth + 1, coercions)
            }),
            _ => false,
        };
    }

    let attribute = string_field(condition, "attribute");
    let operator = string_field(condition, "operator");
    if attribute.is_empty() || operator.is_empty() {
        return false;
    }

    let target = condition.get("value").unwrap_or(&Value::Null);
    if matches!(operator, "before" | "after") {
        let parse_millis = |value: &str| {
            value
                .parse::<Instant>()
                .ok()
                .map(|instant| instant.epoch_milliseconds())
        };
        let actual = if attribute == "$now" {
            Some(now)
        } else if let ContextValue::Present(Value::String(value)) =
            context_value(context, attribute)
        {
            parse_millis(value)
        } else {
            None
        };
        let expected = target.as_str().and_then(parse_millis);
        return actual.zip(expected).is_some_and(|(actual, expected)| {
            if operator == "before" {
                actual < expected
            } else {
                actual > expected
            }
        });
    }

    let ContextValue::Present(actual) = context_value(context, attribute) else {
        return false;
    };
    // Strict check: only an explicit `false` opts in, so absent, `true`, and malformed values
    // stay case-sensitive. Logical groups and rules do not carry the field.
    let case_insensitive = condition.get("case_sensitive").and_then(Value::as_bool) == Some(false);

    match operator {
        "equals" | "not_equals" | "contains" | "starts_with" | "ends_with" => {
            evaluate_string_operator(operator, actual, target, case_insensitive)
        }
        "greater_than" | "less_than" | "greater_than_or_equals" | "less_than_or_equals" => {
            evaluate_ordering_operator(operator, actual, target, coercions)
        }
        "in" | "not_in" => evaluate_in_operator(operator, actual, target, case_insensitive),
        "has" | "not_has" => evaluate_has_operator(operator, actual, target, case_insensitive),
        _ => false,
    }
}

fn evaluate_string_operator(
    operator: &str,
    actual: &Value,
    target: &Value,
    case_insensitive: bool,
) -> bool {
    if actual.is_null() {
        return operator == "not_equals";
    }
    if !is_scalar(actual) || !is_primitive(target) {
        return false;
    }

    // Only string-to-string pairs ignore case; numbers and booleans compare exactly.
    let fold = case_insensitive && actual.is_string() && target.is_string();
    let actual = fold_case(js_string(actual), fold);
    let target = fold_case(js_string(target), fold);

    match operator {
        "equals" => actual == target,
        "not_equals" => actual != target,
        "contains" => actual.contains(target.as_ref()),
        "starts_with" => actual.starts_with(target.as_ref()),
        "ends_with" => actual.ends_with(target.as_ref()),
        _ => false,
    }
}

fn evaluate_ordering_operator(
    operator: &str,
    actual: &Value,
    target: &Value,
    coercions: &mut CoercionCache,
) -> bool {
    let Some(ordering) = coercions.compare_values(actual, target) else {
        return false;
    };

    match operator {
        "greater_than" => ordering == Ordering::Greater,
        "less_than" => ordering == Ordering::Less,
        "greater_than_or_equals" => ordering != Ordering::Less,
        "less_than_or_equals" => ordering != Ordering::Greater,
        _ => false,
    }
}

fn evaluate_in_operator(
    operator: &str,
    actual: &Value,
    target: &Value,
    case_insensitive: bool,
) -> bool {
    let Some(target) = target.as_array() else {
        return false;
    };
    if actual.is_null() {
        return operator == "not_in";
    }
    if !is_scalar(actual) {
        return false;
    }

    let contained = contains_value(target, actual, case_insensitive);

    if operator == "in" {
        contained
    } else {
        !contained
    }
}

fn evaluate_has_operator(
    operator: &str,
    actual: &Value,
    target: &Value,
    case_insensitive: bool,
) -> bool {
    let Some(actual) = actual.as_array() else {
        return false;
    };
    if !is_primitive(target) {
        return false;
    }

    let contained = contains_primitive_value(actual, target, case_insensitive);

    if operator == "has" {
        contained
    } else {
        !contained
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::BTreeMap, path::Path};

    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;

    const FIXTURE: &str = include_str!("cases.json");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FixtureCase {
        name: String,
        definitions: Value,
        account_id: String,
        flag_key: String,
        context: BTreeMap<String, Value>,
        #[serde(default)]
        now: i64,
        expected: Value,
    }

    #[derive(Deserialize)]
    struct FixtureSuite {
        version: u64,
        #[serde(default)]
        cases: Vec<FixtureCase>,
    }

    fn fixture_suite() -> FixtureSuite {
        serde_json::from_str(FIXTURE).expect("packaged local-evaluation fixture must be valid")
    }

    fn evaluate_flag_with_random(
        definition: &Value,
        context: &BTreeMap<String, Value>,
        account_id: &str,
        random: &mut impl BucketRandom,
    ) -> Result<EvaluationResult, FlagConfigError> {
        evaluate_flag_at(definition, context, account_id, 0, random)
    }

    fn fixture_flag(case: &FixtureCase) -> &Value {
        case.definitions
            .get("flags")
            .and_then(Value::as_object)
            .and_then(|flags| flags.get(&case.flag_key))
            .expect("fixture flag must exist")
    }

    fn flag_with_rule(rule: &Value) -> Value {
        json!({
            "key": "test",
            "enabled": true,
            "default_variation": "off",
            "variations": {"off": false, "on": true},
            "rules": [rule]
        })
    }

    fn context(value: Value) -> BTreeMap<String, Value> {
        serde_json::from_value(value).expect("test context must be an object")
    }

    #[test]
    fn packaged_fixture_matches_source_spec_when_available() {
        let spec =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/local-evaluation/cases.json");
        let source = match std::fs::read(&spec) {
            Ok(source) => source,
            Err(error) if std::env::var_os("FLAGSHIP_REQUIRE_SPEC").is_none() => {
                eprintln!("skipping fixture drift check; {}: {error}", spec.display());
                return;
            }
            Err(error) => panic!(
                "FLAGSHIP_REQUIRE_SPEC is set but {} is missing: {error}",
                spec.display()
            ),
        };

        assert_eq!(
            FIXTURE.as_bytes(),
            source,
            "regenerate src/local/cases.json"
        );
    }

    #[test]
    fn executes_all_shared_evaluation_cases() {
        let suite = fixture_suite();

        assert_eq!(suite.version, 1);
        assert!(!suite.cases.is_empty());

        for case in &suite.cases {
            if let Some(reasons) = case.expected.get("reasonOneOf").and_then(Value::as_array) {
                for bucket in [0.0, 99.999] {
                    let calls = Cell::new(0);
                    let mut random = || {
                        calls.set(calls.get() + 1);
                        bucket
                    };
                    let result = evaluate_flag_at(
                        fixture_flag(case),
                        &case.context,
                        &case.account_id,
                        case.now,
                        &mut random,
                    )
                    .unwrap_or_else(|error| panic!("{}: {error}", case.name));

                    assert!(
                        reasons
                            .iter()
                            .any(|reason| reason == result.reason.as_str()),
                        "{}: reason {} not in {reasons:?}",
                        case.name,
                        result.reason.as_str()
                    );
                    assert_eq!(calls.get(), 1, "{}: random calls", case.name);
                }
                continue;
            }

            let mut random = || panic!("{} must not use random bucketing", case.name);
            let result = evaluate_flag_at(
                fixture_flag(case),
                &case.context,
                &case.account_id,
                case.now,
                &mut random,
            );
            let expected = case
                .expected
                .as_object()
                .expect("fixture expected result must be an object");

            if expected.contains_key("error") {
                assert!(
                    matches!(result, Err(FlagConfigError { .. })),
                    "{}: expected config error, got {result:?}",
                    case.name
                );
                continue;
            }

            let result = result.unwrap_or_else(|error| panic!("{}: {error}", case.name));
            assert_eq!(result.value, expected["value"], "{}: value", case.name);
            assert_eq!(
                result.variant, expected["variant"],
                "{}: variant",
                case.name
            );
            assert_eq!(
                result.reason.as_str(),
                expected["reason"],
                "{}: reason",
                case.name
            );
        }
    }

    #[test]
    fn defaults_malformed_definition_fields_like_go() {
        let context = BTreeMap::new();
        let mut never = || panic!("RNG must not be called");
        let malformed = json!({
            "key": 7,
            "enabled": "yes",
            "default_variation": 9,
            "variations": {"": "fallback"},
            "rules": [null, "skip"]
        });

        let result =
            evaluate_flag_with_random(&malformed, &context, "account", &mut never).unwrap();

        assert_eq!(result.value, json!("fallback"));
        assert_eq!(result.variant, "");
        assert_eq!(result.reason, EvaluationReason::DISABLED);
    }

    #[test]
    fn malformed_rules_are_skipped_and_malformed_conditions_do_not_match() {
        let definition = json!({
            "key": "test",
            "enabled": true,
            "default_variation": "off",
            "variations": {"off": false, "on": true},
            "rules": [null, {"conditions": [null], "serve_variation": "on"}]
        });
        let mut never = || panic!("RNG must not be called");

        let result =
            evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                .unwrap();

        assert_eq!(result.reason, EvaluationReason::DEFAULT);
    }

    #[test]
    fn all_invalid_rules_make_an_enabled_flag_static() {
        let definition = json!({
            "key": "test",
            "enabled": true,
            "default_variation": "off",
            "variations": {"off": false},
            "rules": [null, 1, "bad", []]
        });
        let mut never = || panic!("static flag must not call RNG");

        let result =
            evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                .unwrap();

        assert_eq!(result.reason, EvaluationReason::STATIC);
    }

    #[test]
    fn scalar_and_array_definitions_are_clear_parse_errors() {
        let mut never = || panic!("malformed definitions must not call RNG");

        for definition in [json!(null), json!(1), json!("flag"), json!([])] {
            let error =
                evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                    .unwrap_err();

            assert_eq!(error.to_string(), "flag definition must be a JSON object");
        }
    }

    #[test]
    fn logical_defaults_match_go() {
        let cases = [
            (json!({"logical_operator": "AND"}), true),
            (json!({"logical_operator": "OR"}), false),
            (json!({"logical_operator": "AND", "clauses": "bad"}), true),
            (json!({"logical_operator": "X", "clauses": []}), false),
        ];

        for (condition, expected) in cases {
            assert_eq!(evaluate_condition(&condition, &BTreeMap::new()), expected);
        }
    }

    #[test]
    fn logical_condition_depth_is_capped_at_five() {
        let context = context(json!({"x": "yes"}));
        let leaf = json!({"attribute": "x", "operator": "equals", "value": "yes"});

        let mut at_limit = leaf.clone();
        for _ in 0..MAX_CONDITION_DEPTH {
            at_limit = json!({"logical_operator": "AND", "clauses": [at_limit]});
        }

        let beyond_limit = json!({"logical_operator": "AND", "clauses": [at_limit.clone()]});
        let mut empty_group_beyond_limit = json!({"logical_operator": "AND", "clauses": []});
        for _ in 0..MAX_CONDITION_DEPTH {
            empty_group_beyond_limit =
                json!({"logical_operator": "AND", "clauses": [empty_group_beyond_limit]});
        }

        assert!(evaluate_condition(&at_limit, &context));
        assert!(!evaluate_condition(&beyond_limit, &context));
        assert!(!evaluate_condition(&empty_group_beyond_limit, &context));
    }

    #[test]
    fn exact_keys_paths_and_depth_boundaries_are_preserved() {
        let context = context(json!({
            "a.b": "exact",
            "a": {"b": "nested", "c": {"d": {"e": {"f": "five", "g": "six"}}}}
        }));

        assert!(
            matches!(context_value(&context, "a.b"), ContextValue::Present(value) if value == "exact")
        );
        assert!(
            matches!(context_value(&context, "a.c.d.e.f"), ContextValue::Present(value) if value == "five")
        );
        assert!(matches!(
            context_value(&context, "a.c.d.e.f.g"),
            ContextValue::Missing
        ));
        assert!(matches!(
            context_value(&context, "a.c.missing"),
            ContextValue::Missing
        ));
    }

    #[test]
    fn dotted_lookup_rejects_arrays_but_preserves_explicit_null() {
        let context = context(json!({
            "array": [{"value": "hidden"}],
            "object": {"value": null}
        }));

        assert!(matches!(
            context_value(&context, "array.0.value"),
            ContextValue::Missing
        ));
        assert!(matches!(
            context_value(&context, "object.value"),
            ContextValue::Present(Value::Null)
        ));
    }

    #[test]
    fn unknown_and_malformed_operators_do_not_match() {
        let context = context(json!({"x": "secret"}));
        let conditions = [
            json!({"attribute": "x", "operator": "unknown", "value": "secret"}),
            json!({"attribute": 1, "operator": "equals", "value": "secret"}),
            json!({"attribute": "x", "operator": 1, "value": "secret"}),
            json!({"attribute": "missing", "operator": "not_equals", "value": "secret"}),
        ];

        for condition in conditions {
            assert!(!evaluate_condition(&condition, &context));
        }

        assert!(!evaluate_condition(
            &json!({
                "logical_operator": "and",
                "clauses": [
                    {"attribute": "x", "operator": "equals", "value": "secret"}
                ]
            }),
            &context
        ));
    }

    #[test]
    fn has_operators_handle_null_structured_and_malformed_targets() {
        let null_element = context(json!({"tags": [null]}));
        assert!(!evaluate_condition(
            &json!({"attribute": "tags", "operator": "has", "value": null}),
            &null_element
        ));
        assert!(evaluate_condition(
            &json!({"attribute": "tags", "operator": "not_has", "value": null}),
            &null_element
        ));

        let string_element = context(json!({"tags": ["null"]}));
        assert!(evaluate_condition(
            &json!({"attribute": "tags", "operator": "has", "value": null}),
            &string_element
        ));
        assert!(!evaluate_condition(
            &json!({"attribute": "tags", "operator": "not_has", "value": null}),
            &string_element
        ));

        for target in [json!({"nested": true}), json!(["nested"])] {
            for operator in ["has", "not_has"] {
                assert!(!evaluate_condition(
                    &json!({
                        "attribute": "tags",
                        "operator": operator,
                        "value": target.clone()
                    }),
                    &string_element
                ));
            }
        }

        assert!(!evaluate_condition(
            &json!({"attribute": "tags", "operator": "has"}),
            &null_element
        ));
        assert!(evaluate_condition(
            &json!({"attribute": "tags", "operator": "not_has"}),
            &null_element
        ));
    }

    #[test]
    fn nonscalar_in_behavior_uses_data_plane_stringification() {
        let scalar_context = context(json!({"x": "[object Object]"}));
        let object_context = context(json!({"x": {"private": true}}));
        let structured_target = json!({
            "attribute": "x",
            "operator": "in",
            "value": [{"different": "shape"}]
        });
        let scalar_target = json!({
            "attribute": "x",
            "operator": "in",
            "value": ["[object Object]"]
        });

        assert!(evaluate_condition(&structured_target, &scalar_context));
        assert!(!evaluate_condition(&scalar_target, &object_context));
    }

    fn case_insensitive(mut condition: Value) -> Value {
        condition["case_sensitive"] = json!(false);
        condition
    }

    #[test]
    fn case_insensitive_condition_lowercases_string_pairs_for_every_affected_operator() {
        let ctx = context(json!({
            "name": "ÄBC",
            "n": null,
            "tags": ["Beta", null, {"x": "ALPHA"}],
            "mixed": ["US", 1, true],
            "flag": true,
            "count": 7
        }));
        let cases = [
            ("name", "equals", json!("äbc"), true),
            ("name", "not_equals", json!("äbc"), false),
            ("name", "contains", json!("Ä"), true),
            ("name", "starts_with", json!("äB"), true),
            ("name", "ends_with", json!("bC"), true),
            ("name", "in", json!(["x", "äBC"]), true),
            ("name", "not_in", json!(["x", "äBC"]), false),
            ("tags", "has", json!("BETA"), true),
            ("tags", "has", json!("alpha"), false),
            ("tags", "not_has", json!("beta"), false),
            ("mixed", "has", json!("us"), true),
            ("mixed", "has", json!("1"), true),
            ("mixed", "has", json!("TRUE"), false),
            ("n", "not_equals", json!("x"), true),
            ("n", "equals", json!("null"), false),
            ("n", "not_in", json!(["x"]), true),
            ("n", "in", json!(["NULL"]), false),
        ];

        for (attribute, operator, value, expected) in cases {
            let condition = json!({"attribute": attribute, "operator": operator, "value": value});
            assert_eq!(
                evaluate_condition(&case_insensitive(condition.clone()), &ctx),
                expected,
                "{attribute} {operator} {value}"
            );
            // Without the field on the condition the same comparison is case-sensitive.
            if operator == "equals" && attribute == "name" {
                assert!(!evaluate_condition(&condition, &ctx));
            }
        }
    }

    #[test]
    fn case_insensitive_condition_does_not_fold_non_string_operands() {
        let ctx = context(json!({"flag": true, "count": 7, "name": "True", "list": [true, 7]}));
        let cases = [
            // bool/number actual against a string target stays exact.
            ("flag", "equals", json!("TRUE"), false),
            ("flag", "equals", json!("true"), true),
            ("flag", "in", json!(["TRUE"]), false),
            ("flag", "in", json!(["true"]), true),
            ("count", "equals", json!("7"), true),
            // string actual against a bool target stays exact.
            ("name", "equals", json!(true), false),
            ("name", "in", json!([true]), false),
            ("name", "contains", json!(true), false),
            // arrays: only string elements fold.
            ("list", "has", json!("TRUE"), false),
            ("list", "has", json!("true"), true),
            ("list", "has", json!(true), true),
        ];

        for (attribute, operator, value, expected) in cases {
            let condition = case_insensitive(
                json!({"attribute": attribute, "operator": operator, "value": value}),
            );
            assert_eq!(
                evaluate_condition(&condition, &ctx),
                expected,
                "{attribute} {operator} {value}"
            );
        }
    }

    #[test]
    fn case_insensitive_condition_does_not_apply_full_case_folding() {
        let ctx = context(json!({"word": "STRASSE", "greek": "ΣΑΣ"}));
        let condition =
            case_insensitive(json!({"attribute": "word", "operator": "equals", "value": "straße"}));
        assert!(!evaluate_condition(&condition, &ctx));

        let condition =
            case_insensitive(json!({"attribute": "greek", "operator": "equals", "value": "σας"}));
        assert!(evaluate_condition(&condition, &ctx));
    }

    #[test]
    fn case_insensitive_condition_keeps_in_skipping_null_entries_and_non_scalar_rejection() {
        let in_null =
            case_insensitive(json!({"attribute": "x", "operator": "in", "value": [null, "A"]}));
        assert!(!evaluate_condition(
            &in_null,
            &context(json!({"x": "null"}))
        ));
        assert!(!evaluate_condition(
            &case_insensitive(json!({"attribute": "x", "operator": "equals", "value": "a"})),
            &context(json!({"x": ["A"]})),
        ));
        assert!(!evaluate_condition(
            &case_insensitive(json!({"attribute": "x", "operator": "equals", "value": ["a"]})),
            &context(json!({"x": "A"})),
        ));
    }

    #[test]
    fn condition_case_sensitive_absent_true_and_non_false_values_stay_case_sensitive() {
        let ctx = context(json!({"plan": "PRO"}));
        let evaluate = |flag: Option<Value>| {
            let mut condition = json!({"attribute": "plan", "operator": "equals", "value": "pro"});
            if let Some(flag) = flag {
                condition["case_sensitive"] = flag;
            }
            evaluate_condition(&condition, &ctx)
        };

        assert!(!evaluate(None));
        assert!(!evaluate(Some(json!(true))));
        for malformed in [
            json!(null),
            json!("no"),
            json!("false"),
            json!(0),
            json!([]),
            json!({}),
        ] {
            assert!(!evaluate(Some(malformed.clone())), "{malformed}");
        }
        assert!(evaluate(Some(json!(false))));
    }

    #[test]
    fn condition_case_sensitive_is_per_condition_and_logical_groups_do_not_carry_it() {
        let ctx = context(json!({"plan": "PRO", "region": "EU"}));
        let insensitive =
            case_insensitive(json!({"attribute": "plan", "operator": "equals", "value": "pro"}));
        let sensitive = json!({"attribute": "region", "operator": "equals", "value": "eu"});

        // Nested leaves honour their own flag; siblings are unaffected.
        let nested = json!({
            "logical_operator": "AND",
            "clauses": [
                {"logical_operator": "OR", "clauses": [
                    {"attribute": "plan", "operator": "equals", "value": "nope"},
                    insensitive
                ]}
            ]
        });
        assert!(evaluate_condition(&nested, &ctx));
        let with_sensitive_sibling = json!({
            "logical_operator": "AND",
            "clauses": [insensitive, sensitive]
        });
        assert!(!evaluate_condition(&with_sensitive_sibling, &ctx));

        // A flag on the group itself is ignored by its clauses.
        let group_flag = json!({
            "logical_operator": "AND",
            "case_sensitive": false,
            "clauses": [sensitive]
        });
        assert!(!evaluate_condition(&group_flag, &ctx));
    }

    #[test]
    fn rule_level_case_sensitive_is_ignored() {
        let mut never = || panic!("RNG must not be called");
        let rule = json!({
            "case_sensitive": false,
            "conditions": [{"attribute": "plan", "operator": "equals", "value": "pro"}],
            "serve_variation": "on"
        });
        let result = evaluate_flag_with_random(
            &flag_with_rule(&rule),
            &context(json!({"plan": "PRO"})),
            "account",
            &mut never,
        )
        .unwrap_or_else(|_| unreachable!());
        assert_eq!(result.variant, "off");
    }

    #[test]
    fn condition_case_sensitive_does_not_affect_ordering_operands() {
        // "Infinity" is numeric, but a lowercased "infinity" is NaN and would not match.
        let ordering =
            case_insensitive(json!({"attribute": "v", "operator": "greater_than", "value": "5"}));
        assert!(evaluate_condition(
            &ordering,
            &context(json!({"v": "Infinity"}))
        ));
    }

    #[test]
    fn condition_case_sensitive_false_buckets_rollouts_by_the_raw_attribute() {
        // With seed("account", "test") and a 50% rollout, the raw and lowercased forms
        // of these ids land in buckets on opposite sides of 50.
        // "User-0-ABC": raw bucket ~1.6 (in), lowercased ~98.0 (out).
        // "User-4-ABC": raw bucket ~92.6 (out), lowercased ~37.4 (in).
        let mut never = || panic!("RNG must not be called");
        let mut variant_and_reason = |case_sensitive: bool, id: &str| {
            let rule = json!({
                "conditions": [{
                    "attribute": "id",
                    "operator": "contains",
                    "value": "-",
                    "case_sensitive": case_sensitive
                }],
                "rollout": {"percentage": 50, "attribute": "id"},
                "serve_variation": "on"
            });
            let result = evaluate_flag_with_random(
                &flag_with_rule(&rule),
                &context(json!({"id": id})),
                "account",
                &mut never,
            )
            .unwrap_or_else(|_| unreachable!());

            (result.variant, result.reason)
        };
        let served = |reason| ("on".to_owned(), reason);
        let default = ("off".to_owned(), EvaluationReason::DEFAULT);

        for case_sensitive in [false, true] {
            assert_eq!(
                variant_and_reason(case_sensitive, "User-0-ABC"),
                served(EvaluationReason::SPLIT),
                "case_sensitive={case_sensitive}"
            );
            assert_eq!(
                variant_and_reason(case_sensitive, "user-0-abc"),
                default,
                "case_sensitive={case_sensitive}"
            );
            assert_eq!(
                variant_and_reason(case_sensitive, "User-4-ABC"),
                default,
                "case_sensitive={case_sensitive}"
            );
            assert_eq!(
                variant_and_reason(case_sensitive, "user-4-abc"),
                served(EvaluationReason::SPLIT),
                "case_sensitive={case_sensitive}"
            );
        }
    }

    #[test]
    fn evaluator_pins_ecmascript_numeric_coercion_differences() {
        let cases = [
            ("infinity", false),
            ("\u{2007}42\u{2007}", true),
            ("0x100000000000000000000000000000000", true),
        ];

        for (actual, expected) in cases {
            let context = context(json!({"x": actual}));
            let condition = json!({
                "attribute": "x",
                "operator": "greater_than",
                "value": 40
            });

            assert_eq!(
                evaluate_condition(&condition, &context),
                expected,
                "{actual}"
            );
        }
    }

    #[test]
    fn nonstring_serve_variations_use_canonical_javascript_keys() {
        let cases = [
            (json!(1.0), "1", json!("numeric")),
            (json!({"private": true}), "[object Object]", json!("object")),
            (json!([1, 2]), "1,2", json!("array")),
        ];

        for (serve_variation, expected_variant, expected_value) in cases {
            let definition = json!({
                "key": "test",
                "enabled": true,
                "default_variation": "off",
                "variations": {
                    "off": "default",
                    "1": "numeric",
                    "1.0": "wrong numeric key",
                    "[object Object]": "object",
                    "1,2": "array"
                },
                "rules": [{"conditions": [], "serve_variation": serve_variation}]
            });
            let mut never = || panic!("targeting rule must not call RNG");

            let result =
                evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                    .unwrap();

            assert_eq!(result.variant, expected_variant);
            assert_eq!(result.value, expected_value);
        }
    }

    #[test]
    fn rollout_boundaries_and_random_call_counts_match_go() {
        let cases = [
            (-1.0, 0.0, EvaluationReason::DEFAULT),
            (0.0, 0.0, EvaluationReason::DEFAULT),
            (0.5, 0.499, EvaluationReason::SPLIT),
            (0.5, 0.5, EvaluationReason::DEFAULT),
            (100.0, 100.0, EvaluationReason::TARGETING_MATCH),
            (101.0, 100.0, EvaluationReason::TARGETING_MATCH),
        ];

        for (percentage, bucket, expected_reason) in cases {
            let definition = flag_with_rule(&json!({
                "conditions": [],
                "serve_variation": "on",
                "rollout": {"percentage": percentage}
            }));
            let calls = Cell::new(0);
            let mut random = || {
                calls.set(calls.get() + 1);
                bucket
            };

            let result =
                evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut random)
                    .unwrap();

            assert_eq!(result.reason, expected_reason, "percentage {percentage}");
            assert_eq!(calls.get(), usize::from(percentage < 100.0));
        }
    }

    #[test]
    fn missing_and_null_rollout_attributes_each_call_random_once() {
        let definition = flag_with_rule(&json!({
            "conditions": [],
            "serve_variation": "on",
            "rollout": {"percentage": 50}
        }));

        for context in [BTreeMap::new(), context(json!({"targetingKey": null}))] {
            let calls = Cell::new(0);
            let mut random = || {
                calls.set(calls.get() + 1);
                50.0
            };

            let result =
                evaluate_flag_with_random(&definition, &context, "account", &mut random).unwrap();

            assert_eq!(result.reason, EvaluationReason::DEFAULT);
            assert_eq!(result.value, json!(false));
            assert_eq!(result.variant, "off");
            assert_eq!(calls.get(), 1);
        }
    }

    #[test]
    fn null_percentage_is_nan_equivalent_and_does_not_call_rng() {
        let definition = flag_with_rule(&json!({
            "conditions": [],
            "serve_variation": "on",
            "rollout": {"percentage": null}
        }));
        let mut never = || panic!("NaN-equivalent percentage is not a split");

        let result =
            evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                .unwrap();

        assert_eq!(result.reason, EvaluationReason::TARGETING_MATCH);
    }

    #[test]
    fn scalar_rollouts_are_deterministic_and_never_call_rng() {
        let definition = flag_with_rule(&json!({
            "conditions": [],
            "serve_variation": "on",
            "rollout": {"percentage": 50, "attribute": "id"}
        }));
        let context = context(json!({"id": "0"}));
        let mut never = || panic!("scalar rollout must use Murmur hashing");

        let result = evaluate_flag_with_random(
            &definition,
            &context,
            "aaaabbbbccccdddd1111222233334444",
            &mut never,
        )
        .unwrap();

        assert_eq!(result.reason, EvaluationReason::SPLIT);
    }

    #[test]
    fn scalar_rollout_hashes_canonical_ecmascript_strings() {
        let account_id = "aaaabbbbccccdddd1111222233334444";
        let flag_key = "scalar_string_regression";
        let seed = rollout_seed(account_id, flag_key);
        let cases = [
            (json!(1), "1"),
            (json!(-0.0), "0"),
            (json!(1e21), "1e+21"),
            (json!(1e-7), "1e-7"),
            (json!(9_007_199_254_740_991_u64), "9007199254740991"),
            (json!(true), "true"),
        ];

        for (attribute, canonical) in cases {
            assert_eq!(js_string(&attribute), canonical);

            let threshold = rollout_bucket(canonical, seed);
            let next_threshold = f64::from_bits(threshold.to_bits() + 1);
            let context = context(json!({"id": attribute}));

            for (percentage, expected_reason) in [
                (threshold, EvaluationReason::DEFAULT),
                (next_threshold, EvaluationReason::SPLIT),
            ] {
                let definition = json!({
                    "key": flag_key,
                    "enabled": true,
                    "default_variation": "off",
                    "variations": {"off": false, "on": true},
                    "rules": [{
                        "conditions": [],
                        "serve_variation": "on",
                        "rollout": {"percentage": percentage, "attribute": "id"}
                    }]
                });
                let mut never = || panic!("scalar rollout must not call RNG");

                let result =
                    evaluate_flag_with_random(&definition, &context, account_id, &mut never)
                        .unwrap();

                assert_eq!(result.reason, expected_reason, "attribute {canonical}");
            }
        }
    }

    #[test]
    fn nonscalar_rollout_attributes_reject_even_full_rollouts() {
        let definition = flag_with_rule(&json!({
            "conditions": [],
            "serve_variation": "on",
            "rollout": {"percentage": 100, "attribute": "id"}
        }));
        let context = context(json!({"id": ["not", "scalar"]}));
        let mut never = || panic!("full rollout must not call RNG");

        let result =
            evaluate_flag_with_random(&definition, &context, "account", &mut never).unwrap();

        assert_eq!(result.reason, EvaluationReason::DEFAULT);
    }

    #[test]
    fn config_errors_are_cloneable_and_do_not_leak_context_values() {
        let definition = flag_with_rule(&json!({
            "conditions": [{"attribute": "token", "operator": "equals", "value": "private"}],
            "serve_variation": "missing"
        }));
        let context = context(json!({"token": "private"}));
        let mut never = || panic!("RNG must not be called");

        let error =
            evaluate_flag_with_random(&definition, &context, "account", &mut never).unwrap_err();
        let display = error.to_string();

        assert_eq!(error, error.clone());
        assert!(display.contains("test"));
        assert!(display.contains("missing"));
        assert!(!display.contains("private"));
    }

    #[test]
    fn config_error_fields_are_escaped_and_bounded() {
        let flag_key = format!("key\n\0'{}", "k".repeat(1_000));
        let variant = format!("variant\r{}", "v".repeat(1_000));
        let definition = json!({
            "key": flag_key,
            "enabled": true,
            "default_variation": variant,
            "variations": {},
            "rules": []
        });
        let mut never = || panic!("static error must not call RNG");

        let display =
            evaluate_flag_with_random(&definition, &BTreeMap::new(), "account", &mut never)
                .unwrap_err()
                .to_string();

        assert!(display.len() <= MAX_ERROR_FIELD_LENGTH * 2 + 64);
        assert!(display.contains("\\n"));
        assert!(display.contains("\\u{0}"));
        assert!(display.contains("\\'"));
        assert!(display.contains("\\r"));
        assert!(!display.contains('\n'));
        assert!(!display.contains('\r'));
        assert!(!display.contains('\0'));
        assert!(display.matches('…').count() >= 2);
    }

    #[test]
    fn error_fields_keep_all_content_that_fits_the_limit() {
        let value = "x".repeat(MAX_ERROR_FIELD_LENGTH);

        assert_eq!(bounded_error_field(&value), value);
        assert_eq!(
            bounded_error_field(&format!("{value}x")),
            format!("{}…", "x".repeat(MAX_ERROR_FIELD_LENGTH - "…".len()))
        );
    }

    #[test]
    fn production_random_buckets_stay_in_range() {
        let mut random = ProductionBucketRandom;

        for _ in 0..10_000 {
            let bucket = random.bucket();

            assert!((0.0..100.0).contains(&bucket), "bucket {bucket}");
        }
    }

    #[test]
    fn production_entrypoint_evaluates_without_random_for_static_flags() {
        let definition = json!({
            "key": "static",
            "enabled": true,
            "default_variation": "off",
            "variations": {"off": false},
            "rules": []
        });

        let result = evaluate_flag(&definition, &BTreeMap::new(), "account").unwrap();

        assert_eq!(result.reason, EvaluationReason::STATIC);
    }
}
