//! Comprehensive tests for leaf-level `case_sensitive` semantics across all 9
//! string/membership operators, mixed-type string-only folding, nested AND/OR groups,
//! Unicode lowercasing, ordering/rollout invariance, non-boolean/rule-level ignoring,
//! and snapshot diff detection.

use std::collections::BTreeMap;

use cloudflare_flagship::eval::{
    EvaluationReason, ValidatedSnapshot, Value, rollout_bucket, rollout_seed,
};
use serde_json::json;

const ACCOUNT_ID: &str = "aaaabbbbccccdddd1111222233334444";

fn snapshot_with_rule(
    rule: &serde_json::Value,
) -> Result<ValidatedSnapshot, cloudflare_flagship::eval::EvalError> {
    ValidatedSnapshot::from_json_value(&json!({
        "flags": {
            "f": {
                "key": "f",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [rule]
            }
        }
    }))
}

fn ctx(value: serde_json::Value) -> Result<BTreeMap<String, Value>, serde_json::Error> {
    serde_json::from_value(value)
}

fn assert_operator_case_sensitivity(
    op: &str,
    target: &serde_json::Value,
    attr_val: &serde_json::Value,
    expected_insensitive: bool,
    expected_sensitive: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ctx(json!({ "attr": attr_val }))?;

    for (label, rule, expected) in [
        (
            "leaf case_sensitive=false",
            json!({
                "conditions": [{
                    "attribute": "attr",
                    "operator": op,
                    "value": target,
                    "case_sensitive": false
                }],
                "serve_variation": "on"
            }),
            expected_insensitive,
        ),
        (
            "leaf case_sensitive=true",
            json!({
                "conditions": [{
                    "attribute": "attr",
                    "operator": op,
                    "value": target,
                    "case_sensitive": true
                }],
                "serve_variation": "on"
            }),
            expected_sensitive,
        ),
        (
            "leaf case_sensitive omitted",
            json!({
                "conditions": [{ "attribute": "attr", "operator": op, "value": target }],
                "serve_variation": "on"
            }),
            expected_sensitive,
        ),
        (
            "rule-level case_sensitive=false ignored",
            json!({
                "case_sensitive": false,
                "conditions": [{ "attribute": "attr", "operator": op, "value": target }],
                "serve_variation": "on"
            }),
            expected_sensitive,
        ),
    ] {
        let snap = snapshot_with_rule(&rule)?;
        let res = snap.evaluate("f", &context, ACCOUNT_ID)?;
        assert_eq!(
            res.value,
            Value::Bool(expected),
            "{label} op={op} target={target} attr={attr_val}"
        );
    }
    Ok(())
}

#[test]
fn all_nine_string_and_membership_operators_respect_leaf_case_sensitive_false() {
    let cases = [
        ("equals", json!("Pro"), json!("pro"), true, false),
        ("not_equals", json!("Pro"), json!("pro"), false, true),
        ("not_equals", json!("Pro"), json!("free"), true, true),
        (
            "contains",
            json!("@CORP.COM"),
            json!("alice@corp.com"),
            true,
            false,
        ),
        (
            "starts_with",
            json!("BETA_"),
            json!("beta_user"),
            true,
            false,
        ),
        (
            "ends_with",
            json!(".EDU"),
            json!("student@mit.edu"),
            true,
            false,
        ),
        ("in", json!(["US", "CA", "GB"]), json!("us"), true, false),
        ("not_in", json!(["US", "CA"]), json!("us"), false, true),
        ("not_in", json!(["US", "CA"]), json!("fr"), true, true),
        ("has", json!("BETA"), json!(["alpha", "beta"]), true, false),
        (
            "not_has",
            json!("BETA"),
            json!(["alpha", "beta"]),
            false,
            true,
        ),
        (
            "not_has",
            json!("GAMMA"),
            json!(["alpha", "beta"]),
            true,
            true,
        ),
    ];

    for (op, target, attr_val, expected_insensitive, expected_sensitive) in cases {
        assert_operator_case_sensitivity(
            op,
            &target,
            &attr_val,
            expected_insensitive,
            expected_sensitive,
        )
        .expect("case sensitivity check");
    }
}

#[test]
fn mixed_type_pairs_never_case_fold_under_case_sensitive_false() {
    // Only string-to-string pairs ignore case; booleans and numbers keep exact comparison.
    let cases = [
        // String operators: bool(true) vs "TRUE" (does NOT fold) and vs "true" (exact match).
        ("equals", json!("TRUE"), json!(true), false),
        ("equals", json!("true"), json!(true), true),
        ("not_equals", json!("TRUE"), json!(true), true),
        ("not_equals", json!("true"), json!(true), false),
        ("contains", json!("RU"), json!(true), false),
        ("contains", json!("ru"), json!(true), true),
        ("starts_with", json!("TR"), json!(true), false),
        ("starts_with", json!("tr"), json!(true), true),
        ("ends_with", json!("UE"), json!(true), false),
        ("ends_with", json!("ue"), json!(true), true),
        // Reverse: string attr "TRUE" vs bool(true) target (target is non-string -> no fold).
        ("equals", json!(true), json!("TRUE"), false),
        ("equals", json!(true), json!("true"), true),
        ("not_equals", json!(true), json!("TRUE"), true),
        ("contains", json!(true), json!("is TRUE!"), false),
        ("contains", json!(true), json!("is true!"), true),
        // Number scientific notation: 1e21 -> "1e+21" vs "1E+21".
        ("equals", json!("1E+21"), json!(1e21), false),
        ("equals", json!("1e+21"), json!(1e21), true),
        ("equals", json!(1e21), json!("1E+21"), false),
        ("equals", json!(1e21), json!("1e+21"), true),
        // `in` / `not_in`: bool(true) attr never folds against string targets.
        ("in", json!(["TRUE", "FALSE"]), json!(true), false),
        ("in", json!(["true", "FALSE"]), json!(true), true),
        ("not_in", json!(["TRUE", "FALSE"]), json!(true), true),
        ("not_in", json!(["true", "FALSE"]), json!(true), false),
        // `in` / `not_in`: string attr folds against string elements, NOT non-string elements.
        ("in", json!([true, "FOO"]), json!("TRUE"), false),
        ("in", json!([true, "FOO"]), json!("true"), true),
        ("in", json!([true, "FOO"]), json!("foo"), true),
        ("not_in", json!([true, "FOO"]), json!("TRUE"), true),
        ("not_in", json!([true, "FOO"]), json!("foo"), false),
        ("in", json!([1e21, "BAR"]), json!("1E+21"), false),
        ("in", json!([1e21, "BAR"]), json!("1e+21"), true),
        // `has` / `not_has`: string target folds against string elements, NOT non-string scalars.
        ("has", json!("TRUE"), json!([true, 1]), false),
        ("has", json!("true"), json!([true, 1]), true),
        ("has", json!("TRUE"), json!([true, "tRuE"]), true),
        ("not_has", json!("TRUE"), json!([true, 1]), true),
        ("not_has", json!("true"), json!([true, 1]), false),
        // `has` / `not_has`: non-string target (bool/number/null) NEVER folds against string elements.
        ("has", json!(true), json!(["TRUE"]), false),
        ("has", json!(true), json!(["true"]), true),
        ("not_has", json!(true), json!(["TRUE"]), true),
        ("not_has", json!(true), json!(["true"]), false),
        ("has", json!(1e21), json!(["1E+21"]), false),
        ("has", json!(1e21), json!(["1e+21"]), true),
    ];

    for (op, target, attr_val, expected) in cases {
        let snap = snapshot_with_rule(&json!({
            "conditions": [{
                "attribute": "attr",
                "operator": op,
                "value": target,
                "case_sensitive": false
            }],
            "serve_variation": "on"
        }))
        .expect("snapshot");

        let actual = snap
            .evaluate(
                "f",
                &ctx(json!({ "attr": attr_val })).expect("ctx"),
                ACCOUNT_ID,
            )
            .expect("eval")
            .value;
        assert_eq!(
            actual,
            Value::Bool(expected),
            "mixed-type case_sensitive=false op={op} target={target} attr={attr_val}"
        );
    }
}

#[test]
fn nested_and_or_groups_apply_leaf_level_case_sensitive_independently() {
    let snap = snapshot_with_rule(&json!({
        "conditions": [{
            "logical_operator": "AND",
            "clauses": [
                { "attribute": "role", "operator": "equals", "value": "ADMIN", "case_sensitive": false },
                {
                    "logical_operator": "OR",
                    "clauses": [
                        { "attribute": "region", "operator": "in", "value": ["US-EAST", "EU-WEST"], "case_sensitive": false },
                        { "attribute": "tags", "operator": "has", "value": "VIP" }
                    ]
                }
            ]
        }],
        "serve_variation": "on"
    }))
    .expect("snapshot");

    // `role` and `region` are case-insensitive.
    let c1 = ctx(json!({ "role": "admin", "region": "eu-west", "tags": [] })).expect("ctx");
    assert_eq!(
        snap.evaluate("f", &c1, ACCOUNT_ID).expect("eval").reason,
        EvaluationReason::TargetingMatch
    );

    // `tags` omitted `case_sensitive`, so `"vip"` does NOT match `"VIP"`.
    let c2 = ctx(json!({ "role": "Admin", "region": "ap-south", "tags": ["vip"] })).expect("ctx");
    assert_eq!(
        snap.evaluate("f", &c2, ACCOUNT_ID).expect("eval").reason,
        EvaluationReason::Default
    );

    // Exact `"VIP"` matches the case-sensitive leaf.
    let c3 = ctx(json!({ "role": "Admin", "region": "ap-south", "tags": ["VIP"] })).expect("ctx");
    assert_eq!(
        snap.evaluate("f", &c3, ACCOUNT_ID).expect("eval").reason,
        EvaluationReason::TargetingMatch
    );
}

#[test]
fn unicode_js_compatible_lowercasing_semantics() {
    let umlaut = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "s", "operator": "equals", "value": "ÄBC", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        umlaut
            .evaluate("f", &ctx(json!({ "s": "äbc" })).expect("ctx"), ACCOUNT_ID)
            .expect("eval")
            .value,
        Value::Bool(true)
    );

    // JS `toLowerCase()` maps "STRASSE" -> "strasse" and "straße" -> "straße" (not full case folding).
    let sharp_s_mismatch = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "s", "operator": "equals", "value": "STRASSE", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        sharp_s_mismatch
            .evaluate(
                "f",
                &ctx(json!({ "s": "straße" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(false)
    );

    // Capital sharp S (U+1E9E 'ẞ') lowercases to 'ß' in both JS and Rust.
    let capital_sharp_s = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "s", "operator": "equals", "value": "STRAẞE", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        capital_sharp_s
            .evaluate(
                "f",
                &ctx(json!({ "s": "straße" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(true)
    );

    // Greek final sigma: "ΟΣ".toLowerCase() === "ος", standalone "Σ".toLowerCase() === "σ".
    let final_sigma = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "s", "operator": "equals", "value": "ΟΣ", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        final_sigma
            .evaluate("f", &ctx(json!({ "s": "ος" })).expect("ctx"), ACCOUNT_ID)
            .expect("eval")
            .value,
        Value::Bool(true)
    );
    assert_eq!(
        final_sigma
            .evaluate("f", &ctx(json!({ "s": "οσ" })).expect("ctx"), ACCOUNT_ID)
            .expect("eval")
            .value,
        Value::Bool(false)
    );

    let standalone_sigma = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "s", "operator": "in", "value": ["Σ"], "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        standalone_sigma
            .evaluate("f", &ctx(json!({ "s": "σ" })).expect("ctx"), ACCOUNT_ID)
            .expect("eval")
            .value,
        Value::Bool(true)
    );
    assert_eq!(
        standalone_sigma
            .evaluate("f", &ctx(json!({ "s": "ς" })).expect("ctx"), ACCOUNT_ID)
            .expect("eval")
            .value,
        Value::Bool(false)
    );
}

#[test]
fn ordering_is_unaffected_by_case_sensitive_false() {
    let ordering_snap = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "n", "operator": "greater_than", "value": 10, "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        ordering_snap
            .evaluate(
                "f",
                &ctx(json!({ "n": "Infinity" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(true)
    );
    assert_eq!(
        ordering_snap
            .evaluate(
                "f",
                &ctx(json!({ "n": "infinity" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(false)
    );

    let iso_snap = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "ts", "operator": "less_than", "value": "2030-01-01T00:00:00Z", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        iso_snap
            .evaluate(
                "f",
                &ctx(json!({ "ts": "2025-01-01T00:00:00Z" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(true)
    );
    // V8 Date.parse accepts lowercase `t` and `z` in context values regardless of case_sensitive.
    assert_eq!(
        iso_snap
            .evaluate(
                "f",
                &ctx(json!({ "ts": "2025-01-01t00:00:00z" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(true)
    );

    // Lowercase target does NOT match Flagship's uppercase ISO_8601_REGEX even under case_sensitive=false.
    let lower_iso_target_snap = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "ts", "operator": "less_than", "value": "2030-01-01t00:00:00z", "case_sensitive": false }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        lower_iso_target_snap
            .evaluate(
                "f",
                &ctx(json!({ "ts": "2025-01-01T00:00:00Z" })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(false)
    );
}

#[test]
fn rollout_bucketing_is_unaffected_by_case_sensitive_false() {
    let seed = rollout_seed(ACCOUNT_ID, "f");
    let upper_bucket = rollout_bucket("USER-ALPHA", seed);
    let lower_bucket = rollout_bucket("user-alpha", seed);
    assert_ne!(upper_bucket.to_bits(), lower_bucket.to_bits());

    let (low, high) = if upper_bucket < lower_bucket {
        (upper_bucket, lower_bucket)
    } else {
        (lower_bucket, upper_bucket)
    };
    let midpoint = f64::midpoint(low, high);

    let rollout_snap = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "plan", "operator": "equals", "value": "PRO", "case_sensitive": false }],
        "serve_variation": "on",
        "rollout": { "percentage": midpoint, "attribute": "targetingKey" }
    }))
    .expect("snapshot");

    let upper_res = rollout_snap
        .evaluate(
            "f",
            &ctx(json!({ "plan": "pro", "targetingKey": "USER-ALPHA" })).expect("ctx"),
            ACCOUNT_ID,
        )
        .expect("eval");
    let lower_res = rollout_snap
        .evaluate(
            "f",
            &ctx(json!({ "plan": "pro", "targetingKey": "user-alpha" })).expect("ctx"),
            ACCOUNT_ID,
        )
        .expect("eval");

    assert_ne!(upper_res.value, lower_res.value);
    assert_eq!(
        upper_res.reason == EvaluationReason::Split,
        upper_bucket < midpoint
    );
    assert_eq!(
        lower_res.reason == EvaluationReason::Split,
        lower_bucket < midpoint
    );
}

#[test]
fn non_boolean_and_rule_level_case_sensitive_values_are_ignored() {
    // Only boolean `false` disables case sensitivity; any other value is treated as case-sensitive.
    for non_bool in [
        json!("false"),
        json!("true"),
        json!(0),
        json!(1),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let leaf_snap = snapshot_with_rule(&json!({
            "conditions": [{
                "attribute": "plan",
                "operator": "equals",
                "value": "PRO",
                "case_sensitive": non_bool
            }],
            "serve_variation": "on"
        }))
        .expect("snapshot");

        // Exact case matches; mismatched case does NOT match (treated as case-sensitive).
        assert_eq!(
            leaf_snap
                .evaluate(
                    "f",
                    &ctx(json!({ "plan": "PRO" })).expect("ctx"),
                    ACCOUNT_ID,
                )
                .expect("eval")
                .value,
            Value::Bool(true),
            "non-bool leaf case_sensitive={non_bool} should match exact case"
        );
        assert_eq!(
            leaf_snap
                .evaluate(
                    "f",
                    &ctx(json!({ "plan": "pro" })).expect("ctx"),
                    ACCOUNT_ID,
                )
                .expect("eval")
                .value,
            Value::Bool(false),
            "non-bool leaf case_sensitive={non_bool} must remain case-sensitive"
        );

        let rule_snap = snapshot_with_rule(&json!({
            "case_sensitive": non_bool,
            "conditions": [{
                "attribute": "plan",
                "operator": "equals",
                "value": "PRO"
            }],
            "serve_variation": "on"
        }))
        .expect("snapshot");
        assert_eq!(
            rule_snap
                .evaluate(
                    "f",
                    &ctx(json!({ "plan": "pro" })).expect("ctx"),
                    ACCOUNT_ID,
                )
                .expect("eval")
                .value,
            Value::Bool(false),
            "rule-level case_sensitive={non_bool} must be ignored"
        );
    }
}

#[test]
fn null_semantics_remain_preserved_under_case_sensitive_false() {
    let ctx_null = ctx(json!({ "x": null })).expect("ctx");

    for (op, target, expected) in [
        ("equals", json!("NULL"), false),
        ("not_equals", json!("NULL"), true),
        ("contains", json!("ul"), false),
        ("in", json!(["NULL"]), false),
        ("not_in", json!(["NULL"]), true),
    ] {
        let snap = snapshot_with_rule(&json!({
            "conditions": [{
                "attribute": "x",
                "operator": op,
                "value": target,
                "case_sensitive": false
            }],
            "serve_variation": "on"
        }))
        .expect("snapshot");
        assert_eq!(
            snap.evaluate("f", &ctx_null, ACCOUNT_ID)
                .expect("eval")
                .value,
            Value::Bool(expected),
            "null attr with op={op} under case_sensitive=false"
        );
    }

    // `null` target is not a string (`typeof null !== 'string'`), so `has` does NOT case-fold `"NULL"`.
    let snap_has = snapshot_with_rule(&json!({
        "conditions": [{
            "attribute": "tags",
            "operator": "has",
            "value": null,
            "case_sensitive": false
        }],
        "serve_variation": "on"
    }))
    .expect("snapshot");
    assert_eq!(
        snap_has
            .evaluate(
                "f",
                &ctx(json!({ "tags": ["NULL"] })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(false)
    );
    assert_eq!(
        snap_has
            .evaluate(
                "f",
                &ctx(json!({ "tags": ["null"] })).expect("ctx"),
                ACCOUNT_ID
            )
            .expect("eval")
            .value,
        Value::Bool(true)
    );
}

#[test]
fn diff_flag_keys_detects_case_sensitive_only_mutation() {
    let before = snapshot_with_rule(&json!({
        "conditions": [{ "attribute": "plan", "operator": "equals", "value": "pro" }],
        "serve_variation": "on"
    }))
    .expect("before");
    let after = snapshot_with_rule(&json!({
        "conditions": [{
            "attribute": "plan",
            "operator": "equals",
            "value": "pro",
            "case_sensitive": false
        }],
        "serve_variation": "on"
    }))
    .expect("after");

    assert_eq!(after.diff_flag_keys(Some(&before)), vec!["f".to_owned()]);
    assert_eq!(before.diff_flag_keys(Some(&after)), vec!["f".to_owned()]);
}
