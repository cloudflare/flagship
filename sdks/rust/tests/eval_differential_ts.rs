#![forbid(unsafe_code)]
//! Recorded-fixture parity tests verifying `cloudflare_flagship::eval` against
//! Flagship's HTTP evaluation semantics (all 13 targeting operators, logical
//! `AND`/`OR` groups, nested dotted paths, ECMAScript number/date coercions,
//! `MurmurHash3` rollouts, `DISABLED` omission of `value`/`variant` in OFREP,
//! scalar metadata filtering, malformed per-flag error isolation, leaf-level
//! `case_sensitive: false`, sub-100-year ISO date rejection, and IEEE-754 float
//! stringification).
//!
//! All expected outputs are committed in `spec/fixtures/eval_parity.json` so
//! this suite runs standalone with `--no-default-features` and zero external
//! dependencies.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use cloudflare_flagship::eval::{
    ContextLookup, EvalError, EvalOutcome, EvaluationReason, ValidatedSnapshot, Value, ValueRef,
    murmurhash3,
};
use serde::Deserialize;
use serde_json::json;

const EVAL_PARITY_FIXTURE: &str = include_str!("../spec/fixtures/eval_parity.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalParitySuite {
    version: u64,
    account_id: String,
    murmur_vectors: Vec<MurmurVector>,
    float_stringification: Vec<FloatStringVector>,
    evaluation_cases: Vec<EvaluationCase>,
    targeting_vectors: Vec<TargetingVector>,
    legacy_sub_100_year_dates: Vec<String>,
    metadata_filtering: MetadataFilteringFixture,
    malformed_isolation: MalformedIsolationFixture,
}

#[derive(Deserialize)]
struct MurmurVector {
    name: String,
    input: String,
    seed: u32,
    expected: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FloatStringVector {
    bits_hex: String,
    expected: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvaluationCase {
    name: String,
    category: String,
    #[serde(default)]
    account_id: Option<String>,
    flag: serde_json::Value,
    context: serde_json::Map<String, serde_json::Value>,
    expected: ExpectedEvalOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedEvalOutcome {
    ok: bool,
    #[serde(default)]
    value: Option<serde_json::Value>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    ofrep: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetingVector {
    name: String,
    category: String,
    attribute: String,
    operator: String,
    target: serde_json::Value,
    #[serde(default)]
    case_sensitive: Option<bool>,
    context: serde_json::Map<String, serde_json::Value>,
    expected_match: bool,
    expected_reason: String,
}

#[derive(Deserialize)]
struct MetadataFilteringFixture {
    definitions: serde_json::Value,
    cases: Vec<MetadataFilteringCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataFilteringCase {
    flag_key: String,
    expected_value: serde_json::Value,
    expected_variant: String,
    expected_reason: String,
    expected_filtered_metadata: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MalformedIsolationFixture {
    definitions: serde_json::Value,
    valid_siblings: Vec<ValidSiblingCase>,
    parse_error_flags: Vec<String>,
    non_boolean_case_sensitive_flags: Vec<NonBoolCaseSensitiveCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidSiblingCase {
    flag_key: String,
    context: serde_json::Map<String, serde_json::Value>,
    expected_value: serde_json::Value,
    expected_variant: String,
    expected_reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NonBoolCaseSensitiveCase {
    flag_key: String,
    lower_outcome: SimpleOutcome,
    exact_outcome: SimpleOutcome,
}

#[derive(Deserialize)]
struct SimpleOutcome {
    value: serde_json::Value,
    variant: String,
    reason: String,
}

/// Borrowed `ContextLookup` view implementing `handles_dotted_paths() -> true`
/// and zero-copy `ValueRef` resolution.
struct BorrowedViewContext<'a> {
    map: &'a BTreeMap<String, Value>,
}

impl BorrowedViewContext<'_> {
    fn resolve_dotted_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        let mut parts = key.split('.');
        let first = parts.next()?;
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() || rest.len() + 1 > 5 {
            return None;
        }
        let mut current = self.map.get(first)?;
        for (idx, seg) in rest.iter().enumerate() {
            match current {
                Value::Object(obj) => current = obj.get(*seg)?,
                Value::Array(items) => {
                    if *seg == "length" {
                        if idx + 1 != rest.len() {
                            return None;
                        }
                        return Some(ValueRef::Int(
                            i64::try_from(items.len()).unwrap_or(i64::MAX),
                        ));
                    }
                    if seg.is_empty()
                        || (seg.len() > 1 && seg.starts_with('0'))
                        || !seg.bytes().all(|b| b.is_ascii_digit())
                    {
                        return None;
                    }
                    let elem_idx: usize = seg.parse().ok()?;
                    current = items.get(elem_idx)?;
                }
                _ => return None,
            }
        }
        Some(ValueRef::from_cow(Cow::Borrowed(current)))
    }
}

impl ContextLookup for BorrowedViewContext<'_> {
    fn targeting_key(&self) -> Option<&str> {
        self.map.get("targetingKey").and_then(Value::as_str)
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        if let Some(exact) = self.map.get(key) {
            return Some(Cow::Borrowed(exact));
        }
        if key.contains('.') {
            return match self.resolve_dotted_ref(key)? {
                ValueRef::Null => Some(Cow::Owned(Value::Null)),
                ValueRef::Bool(b) => Some(Cow::Owned(Value::Bool(b))),
                ValueRef::Int(i) => Some(Cow::Owned(Value::Int(i))),
                ValueRef::Float(f) => Some(Cow::Owned(Value::Float(f))),
                ValueRef::Str(s) => Some(Cow::Owned(Value::String(s.to_owned()))),
                ValueRef::Value(v) => Some(v),
                other => other
                    .as_str()
                    .map(|s| Cow::Owned(Value::String(s.to_owned()))),
            };
        }
        None
    }

    fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        if let Some(exact) = self.map.get(key) {
            return Some(ValueRef::from_cow(Cow::Borrowed(exact)));
        }
        if key.contains('.') {
            return self.resolve_dotted_ref(key);
        }
        None
    }

    fn handles_dotted_paths(&self) -> bool {
        true
    }
}

fn load_suite() -> Result<EvalParitySuite, String> {
    let suite: EvalParitySuite =
        serde_json::from_str(EVAL_PARITY_FIXTURE).map_err(|e| format!("parse fixture: {e}"))?;
    if suite.version != 1 {
        return Err(format!("unexpected fixture version: {}", suite.version));
    }
    Ok(suite)
}

fn to_btree_context(map: &serde_json::Map<String, serde_json::Value>) -> BTreeMap<String, Value> {
    map.iter()
        .map(|(k, v)| (k.clone(), Value::from(v.clone())))
        .collect()
}

fn assert_outcome_matches(
    case_name: &str,
    source_label: &str,
    flag_key: &str,
    actual: &EvalOutcome,
    expected: &ExpectedEvalOutcome,
) -> Result<(), String> {
    let expected_val = expected
        .value
        .clone()
        .map(Value::from)
        .ok_or_else(|| format!("{case_name}: missing expected value"))?;
    let expected_meta: BTreeMap<String, Value> = expected
        .metadata
        .as_ref()
        .map(to_btree_context)
        .unwrap_or_default();

    assert_eq!(
        actual.value, expected_val,
        "{case_name} ({source_label}): value mismatch"
    );
    assert_eq!(
        actual.variant.as_deref(),
        expected.variant.as_deref(),
        "{case_name} ({source_label}): variant mismatch"
    );
    assert_eq!(
        Some(actual.reason.as_str()),
        expected.reason.as_deref(),
        "{case_name} ({source_label}): reason mismatch"
    );
    assert_eq!(
        *actual.flag_metadata, expected_meta,
        "{case_name} ({source_label}): metadata mismatch"
    );

    if let Some(ofrep) = &expected.ofrep {
        assert_eq!(
            ofrep.get("key").and_then(serde_json::Value::as_str),
            Some(flag_key),
            "{case_name}: recorded OFREP key"
        );
        assert_eq!(
            ofrep.get("reason").and_then(serde_json::Value::as_str),
            Some(actual.reason.as_str()),
            "{case_name}: recorded OFREP reason"
        );
        if actual.reason == EvaluationReason::Disabled {
            assert!(
                !ofrep.contains_key("value") && !ofrep.contains_key("variant"),
                "{case_name}: OFREP DISABLED must omit value and variant"
            );
        } else {
            assert_eq!(
                ofrep.get("value").cloned().map(Value::from),
                Some(actual.value.clone()),
                "{case_name}: recorded OFREP value"
            );
            assert_eq!(
                ofrep.get("variant").and_then(serde_json::Value::as_str),
                actual.variant.as_deref(),
                "{case_name}: recorded OFREP variant"
            );
        }
    }

    Ok(())
}

fn verify_single_evaluation_case(
    case: &EvaluationCase,
    default_account_id: &str,
) -> Result<(Option<EvaluationReason>, Option<&'static str>), String> {
    let account_id = case.account_id.as_deref().unwrap_or(default_account_id);
    let flag_key = case
        .flag
        .get("key")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{}: flag missing string key", case.name))?;

    let mut flags_map = serde_json::Map::new();
    flags_map.insert(flag_key.to_owned(), case.flag.clone());
    let envelope = json!({ "flags": flags_map });
    let envelope_json = serde_json::to_string(&envelope)
        .map_err(|e| format!("{}: serialize envelope: {e}", case.name))?;

    let snapshots = [
        (
            "from_json_value",
            ValidatedSnapshot::from_json_value(&envelope)
                .map_err(|e| format!("{}: from_json_value failed: {e}", case.name))?,
        ),
        (
            "from_json_str",
            ValidatedSnapshot::from_json_str(&envelope_json)
                .map_err(|e| format!("{}: from_json_str failed: {e}", case.name))?,
        ),
        (
            "from_json_bytes",
            ValidatedSnapshot::from_json_bytes(envelope_json.as_bytes())
                .map_err(|e| format!("{}: from_json_bytes failed: {e}", case.name))?,
        ),
    ];

    let btree_ctx = to_btree_context(&case.context);
    let borrowed_ctx = BorrowedViewContext { map: &btree_ctx };
    let mut observed_reason = None;
    let mut observed_kind = None;

    for (source, snapshot) in &snapshots {
        let mut rng_calls = 0_usize;
        let mut never_rng = || {
            rng_calls += 1;
            0.0
        };
        let res_btree =
            snapshot.evaluate_with_random(flag_key, &btree_ctx, account_id, &mut never_rng);
        assert_eq!(
            rng_calls, 0,
            "{} ({source}): deterministic fixture must not call RNG",
            case.name
        );

        let res_json = snapshot.evaluate(flag_key, &case.context, account_id);
        let res_view = snapshot.evaluate(flag_key, &borrowed_ctx, account_id);

        if !case.expected.ok {
            let expected_code = case.expected.error_code.as_deref().unwrap_or("PARSE_ERROR");
            for (ctx_kind, res) in [
                ("btree", res_btree),
                ("json_map", res_json),
                ("borrowed_view", res_view),
            ] {
                let Err(err) = res else {
                    return Err(format!(
                        "{} ({source}/{ctx_kind}): expected error {expected_code}, got Ok",
                        case.name
                    ));
                };
                assert_eq!(
                    err.code(),
                    expected_code,
                    "{} ({source}/{ctx_kind}): error code",
                    case.name
                );
            }
            continue;
        }

        for (ctx_kind, res) in [
            ("btree", res_btree),
            ("json_map", res_json),
            ("borrowed_view", res_view),
        ] {
            let outcome = res.map_err(|e| {
                format!("{} ({source}/{ctx_kind}): unexpected error: {e}", case.name)
            })?;
            let label = format!("{source}/{ctx_kind}");
            assert_outcome_matches(&case.name, &label, flag_key, &outcome, &case.expected)?;
            observed_reason = Some(outcome.reason);
            observed_kind = Some(match &outcome.value {
                Value::Bool(_) => "boolean",
                Value::String(_) => "string",
                Value::Int(_) | Value::Float(_) => "number",
                Value::Array(_) | Value::Object(_) => "json",
                Value::Null => "null",
            });
        }
    }

    Ok((observed_reason, observed_kind))
}

#[test]
fn murmurhash3_vectors_match_recorded_fixture() {
    let suite = load_suite().expect("load eval_parity fixture");
    assert!(!suite.murmur_vectors.is_empty());

    for vector in &suite.murmur_vectors {
        assert_eq!(
            murmurhash3(&vector.input, vector.seed),
            vector.expected,
            "murmur vector {} failed",
            vector.name
        );
    }
}

#[test]
fn float_stringification_matches_recorded_ecmascript_vectors() {
    let suite = load_suite().expect("load eval_parity fixture");
    assert!(suite.float_stringification.len() >= 50);

    for vector in &suite.float_stringification {
        let bits = u64::from_str_radix(&vector.bits_hex, 16).expect("valid hex float bits");
        let num = f64::from_bits(bits);
        let snap = ValidatedSnapshot::from_json_value(&json!({
            "flags": {
                "f": {
                    "key": "f",
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "off": false, "on": true },
                    "rules": [{
                        "conditions": [{
                            "attribute": "n",
                            "operator": "equals",
                            "value": vector.expected
                        }],
                        "serve_variation": "on"
                    }]
                }
            }
        }))
        .expect("compile float snapshot");

        let context = BTreeMap::from([("n".to_owned(), Value::Float(num))]);
        let outcome = snap
            .evaluate("f", &context, "acct")
            .expect("evaluate float");
        assert_eq!(
            outcome.value,
            Value::Bool(true),
            "float {num:?} (bits {}) did not stringify to {:?}",
            vector.bits_hex,
            vector.expected
        );
    }
}

#[test]
fn recorded_evaluation_cases_match_across_snapshot_and_context_types() {
    let suite = load_suite().expect("load eval_parity fixture");
    assert!(!suite.evaluation_cases.is_empty());

    let mut seen_categories = BTreeSet::new();
    let mut seen_reasons = BTreeSet::new();
    let mut seen_value_kinds = BTreeSet::new();

    for case in &suite.evaluation_cases {
        seen_categories.insert(case.category.as_str());
        let (reason, value_kind) =
            verify_single_evaluation_case(case, &suite.account_id).expect("eval parity");
        if let Some(r) = reason {
            seen_reasons.insert(r.as_str().to_owned());
        }
        if let Some(k) = value_kind {
            seen_value_kinds.insert(k);
        }
    }

    for required_category in [
        "operator",
        "static",
        "disabled",
        "logical",
        "rollout",
        "raw_wire_float",
    ] {
        assert!(
            seen_categories.contains(required_category),
            "missing fixture category {required_category}"
        );
    }
    for required_reason in ["STATIC", "DEFAULT", "TARGETING_MATCH", "SPLIT", "DISABLED"] {
        assert!(
            seen_reasons.contains(required_reason),
            "missing EvaluationReason coverage for {required_reason}"
        );
    }
    for required_kind in ["boolean", "string", "number", "json"] {
        assert!(
            seen_value_kinds.contains(required_kind),
            "missing value kind coverage for {required_kind}"
        );
    }
}

#[test]
fn recorded_targeting_vectors_cover_dotted_paths_coercions_and_case_sensitivity() {
    let suite = load_suite().expect("load eval_parity fixture");
    assert!(!suite.targeting_vectors.is_empty());

    let mut seen_categories = BTreeSet::new();
    for vec_case in &suite.targeting_vectors {
        seen_categories.insert(vec_case.category.as_str());

        let mut cond = serde_json::Map::new();
        cond.insert("attribute".to_owned(), json!(vec_case.attribute));
        cond.insert("operator".to_owned(), json!(vec_case.operator));
        cond.insert("value".to_owned(), vec_case.target.clone());
        if let Some(cs) = vec_case.case_sensitive {
            cond.insert("case_sensitive".to_owned(), json!(cs));
        }

        let envelope = json!({
            "flags": {
                "tv": {
                    "key": "tv",
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "off": false, "on": true },
                    "rules": [{
                        "conditions": [serde_json::Value::Object(cond)],
                        "serve_variation": "on"
                    }]
                }
            }
        });
        let snap = ValidatedSnapshot::from_json_value(&envelope).expect("compile vector snapshot");
        let btree_ctx = to_btree_context(&vec_case.context);
        let borrowed_ctx = BorrowedViewContext { map: &btree_ctx };

        for (label, outcome) in [
            (
                "btree",
                snap.evaluate("tv", &btree_ctx, &suite.account_id)
                    .expect("eval btree"),
            ),
            (
                "json_map",
                snap.evaluate("tv", &vec_case.context, &suite.account_id)
                    .expect("eval json_map"),
            ),
            (
                "borrowed_view",
                snap.evaluate("tv", &borrowed_ctx, &suite.account_id)
                    .expect("eval borrowed_view"),
            ),
        ] {
            assert_eq!(
                outcome.value,
                Value::Bool(vec_case.expected_match),
                "{} ({label}): match mismatch",
                vec_case.name
            );
            assert_eq!(
                outcome.reason.as_str(),
                vec_case.expected_reason.as_str(),
                "{} ({label}): reason mismatch",
                vec_case.name
            );
        }
    }

    for required in ["dotted_path", "coercion_date", "case_sensitive"] {
        assert!(
            seen_categories.contains(required),
            "missing targeting vector category {required}"
        );
    }
}

#[test]
fn legacy_routed_sub_100_year_date_forms_are_rejected() {
    let suite = load_suite().expect("load eval_parity fixture");
    assert_ne!(suite.legacy_sub_100_year_dates.len(), 0);

    let snap = ValidatedSnapshot::from_json_value(&json!({
        "flags": {
            "d": {
                "key": "d",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{
                        "attribute": "ts",
                        "operator": "less_than",
                        "value": "2023-06-01T00:00:00Z"
                    }],
                    "serve_variation": "on"
                }]
            }
        }
    }))
    .expect("snapshot");

    for legacy_input in &suite.legacy_sub_100_year_dates {
        let ctx = BTreeMap::from([("ts".to_owned(), Value::string(legacy_input.as_str()))]);
        let outcome = snap.evaluate("d", &ctx, &suite.account_id).expect("eval");
        assert_eq!(
            outcome.value,
            Value::Bool(false),
            "legacy-routed sub-100 year form {legacy_input:?} must not parse as ISO date"
        );
    }
}

#[test]
fn scalar_metadata_filtering_preserves_valid_primitives() {
    let suite = load_suite().expect("load eval_parity fixture");
    let raw_json = serde_json::to_string(&suite.metadata_filtering.definitions)
        .expect("serialize metadata definitions");
    let snapshot = ValidatedSnapshot::from_json_str(&raw_json).expect("compile snapshot");

    assert!(!suite.metadata_filtering.cases.is_empty());
    for case in &suite.metadata_filtering.cases {
        let outcome = snapshot
            .evaluate(&case.flag_key, &(), &suite.account_id)
            .expect("ValidatedSnapshot must accept malformed metadata by filtering");
        let expected_meta = to_btree_context(&case.expected_filtered_metadata);

        assert_eq!(
            outcome.value,
            Value::from(case.expected_value.clone()),
            "{}: value parity",
            case.flag_key
        );
        assert_eq!(
            outcome.variant.as_deref(),
            Some(case.expected_variant.as_str()),
            "{}: variant parity",
            case.flag_key
        );
        assert_eq!(
            outcome.reason.as_str(),
            case.expected_reason.as_str(),
            "{}: reason parity",
            case.flag_key
        );
        assert_eq!(
            *outcome.flag_metadata, expected_meta,
            "{}: filtered metadata must preserve valid primitives and drop non-scalars",
            case.flag_key
        );
    }
}

#[test]
fn malformed_flag_isolation_and_non_boolean_case_sensitive() {
    let suite = load_suite().expect("load eval_parity fixture");
    let raw_json = serde_json::to_string(&suite.malformed_isolation.definitions)
        .expect("serialize isolation definitions");
    let snapshot =
        ValidatedSnapshot::from_json_str(&raw_json).expect("compile mixed snapshot envelope");

    for sibling in &suite.malformed_isolation.valid_siblings {
        let ctx = to_btree_context(&sibling.context);
        let outcome = snapshot
            .evaluate(&sibling.flag_key, &ctx, &suite.account_id)
            .expect("valid sibling must remain evaluable");
        assert_eq!(outcome.value, Value::from(sibling.expected_value.clone()));
        assert_eq!(
            outcome.variant.as_deref(),
            Some(sibling.expected_variant.as_str())
        );
        assert_eq!(outcome.reason.as_str(), sibling.expected_reason.as_str());
    }

    assert_ne!(suite.malformed_isolation.parse_error_flags.len(), 0);
    for key in &suite.malformed_isolation.parse_error_flags {
        let res = snapshot.evaluate(key, &(), &suite.account_id);
        assert!(
            matches!(res, Err(EvalError::ParseError { .. })),
            "malformed flag `{key}` must isolate to EvalError::ParseError, got {res:?}"
        );
    }

    let lower_ctx = BTreeMap::from([("plan".to_owned(), Value::string("pro"))]);
    let exact_ctx = BTreeMap::from([("plan".to_owned(), Value::string("PRO"))]);
    for cs_case in &suite.malformed_isolation.non_boolean_case_sensitive_flags {
        let lower = snapshot
            .evaluate(&cs_case.flag_key, &lower_ctx, &suite.account_id)
            .expect("non-boolean case_sensitive evaluates case-sensitively");
        assert_eq!(
            lower.value,
            Value::from(cs_case.lower_outcome.value.clone())
        );
        assert_eq!(
            lower.variant.as_deref(),
            Some(cs_case.lower_outcome.variant.as_str())
        );
        assert_eq!(lower.reason.as_str(), cs_case.lower_outcome.reason.as_str());

        let exact = snapshot
            .evaluate(&cs_case.flag_key, &exact_ctx, &suite.account_id)
            .expect("non-boolean case_sensitive evaluates case-sensitively");
        assert_eq!(
            exact.value,
            Value::from(cs_case.exact_outcome.value.clone())
        );
        assert_eq!(
            exact.variant.as_deref(),
            Some(cs_case.exact_outcome.variant.as_str())
        );
        assert_eq!(exact.reason.as_str(), cs_case.exact_outcome.reason.as_str());
    }
}
