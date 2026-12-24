//! Property-based tests (`proptest`) covering panic freedom, determinism,
//! per-flag error isolation, and Murmur3 rollout bucketing invariants.

use std::collections::BTreeMap;

use cloudflare_flagship::eval::{
    EvaluationReason, ValidatedSnapshot, Value, WireDefinitions, format_js_number,
    format_js_number_len, murmurhash3, rollout_bucket, rollout_seed,
};
use proptest::prelude::*;
use serde_json::json;

fn arb_json_value() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::Bool),
        any::<i64>().prop_map(|n| serde_json::Value::Number(n.into())),
        (-1e12_f64..1e12_f64).prop_filter_map("finite f64", |f| {
            serde_json::Number::from_f64(f).map(serde_json::Value::Number)
        }),
        ".{0,24}".prop_map(serde_json::Value::String),
    ];

    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(serde_json::Value::Array),
            prop::collection::btree_map("[a-zA-Z0-9._-]{0,12}", inner, 0..6)
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
        ]
    })
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        any::<f64>().prop_map(Value::Float),
        ".{0,24}".prop_map(Value::String),
    ];

    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map("[a-zA-Z0-9._-]{0,12}", inner, 0..6)
                .prop_map(Value::Object),
        ]
    })
}

fn arb_context() -> impl Strategy<Value = BTreeMap<String, Value>> {
    prop::collection::btree_map("[a-zA-Z0-9._-]{0,12}", arb_value(), 0..8)
}

fn arb_scalar_json() -> impl Strategy<Value = serde_json::Value> {
    prop_oneof![
        Just(json!("pro")),
        Just(json!("PRO")),
        Just(json!("free")),
        Just(json!("beta_42")),
        Just(json!("alice@corp.com")),
        Just(json!("")),
        Just(json!("   ")),
        Just(json!("0x10")),
        Just(json!("2023-06-01T00:00:00Z")),
        Just(json!("2025-01-01T00:00:00Z")),
        Just(json!("2023-06-01")),
        Just(json!("ÄBC")),
        Just(json!("äbc")),
        any::<bool>().prop_map(serde_json::Value::Bool),
        (-1_000_i64..=1_000_i64).prop_map(|n| serde_json::Value::Number(n.into())),
        prop_oneof![
            Just(0.0_f64),
            Just(1.5_f64),
            Just(-2.25_f64),
            Just(0.900_719_925_474_099_3_f64),
            Just(1e15_f64 + 0.25),
            Just(1e21_f64),
        ]
        .prop_filter_map("finite f64", |f| {
            serde_json::Number::from_f64(f).map(serde_json::Value::Number)
        }),
    ]
}

fn arb_condition_target() -> impl Strategy<Value = serde_json::Value> {
    prop_oneof![
        Just(serde_json::Value::Null),
        arb_scalar_json(),
        prop::collection::vec(arb_scalar_json(), 0..4).prop_map(serde_json::Value::Array),
    ]
}

fn arb_valid_condition() -> impl Strategy<Value = serde_json::Value> {
    let attrs = prop::sample::select(vec![
        "plan",
        "email",
        "score",
        "tags",
        "ts",
        "targetingKey",
        "user.plan",
        "arr.0.x",
        "arr.length",
        "missing",
    ]);
    let ops = prop::sample::select(vec![
        "equals",
        "not_equals",
        "contains",
        "starts_with",
        "ends_with",
        "greater_than",
        "less_than",
        "greater_than_or_equals",
        "less_than_or_equals",
        "in",
        "not_in",
        "has",
        "not_has",
    ]);

    let leaf = (attrs, ops, arb_condition_target()).prop_map(|(attr, op, val)| {
        json!({
            "attribute": attr,
            "operator": op,
            "value": val,
        })
    });

    leaf.prop_recursive(3, 16, 3, |inner| {
        (
            prop::sample::select(vec!["AND", "OR"]),
            prop::collection::vec(inner, 0..3),
        )
            .prop_map(|(logical_op, clauses)| {
                json!({
                    "logical_operator": logical_op,
                    "clauses": clauses,
                })
            })
    })
}

fn arb_valid_rule() -> impl Strategy<Value = serde_json::Value> {
    let serve = prop::sample::select(vec!["on", "alt", "off"]);
    let rollout_attr = prop::sample::select(vec!["targetingKey", "plan", "score", "missing"]);
    let rollout = prop::option::of((0.0_f64..=100.0_f64, rollout_attr).prop_map(
        |(percentage, attr)| {
            json!({
                "percentage": percentage,
                "attribute": attr,
            })
        },
    ));

    (
        prop::collection::vec(arb_valid_condition(), 0..4),
        serve,
        prop::option::of(any::<bool>()),
        rollout,
    )
        .prop_map(|(conditions, serve_variation, case_sensitive, rollout)| {
            let mut rule = serde_json::Map::new();
            rule.insert(
                "conditions".to_owned(),
                serde_json::Value::Array(conditions),
            );
            rule.insert("serve_variation".to_owned(), json!(serve_variation));
            if let Some(cs) = case_sensitive {
                rule.insert("case_sensitive".to_owned(), json!(cs));
            }
            if let Some(r) = rollout {
                rule.insert("rollout".to_owned(), r);
            }
            serde_json::Value::Object(rule)
        })
}

fn arb_valid_flag_definition() -> impl Strategy<Value = serde_json::Value> {
    let default_var = prop::sample::select(vec!["off", "on", "alt"]);
    (
        any::<bool>(),
        default_var,
        prop::collection::vec(arb_valid_rule(), 0..5),
        prop::option::of(arb_scalar_json()),
    )
        .prop_map(|(enabled, default_variation, rules, owner_meta)| {
            let mut flag = serde_json::Map::new();
            flag.insert("key".to_owned(), json!("flag"));
            flag.insert("enabled".to_owned(), json!(enabled));
            flag.insert("default_variation".to_owned(), json!(default_variation));
            flag.insert(
                "variations".to_owned(),
                json!({
                    "off": false,
                    "on": true,
                    "alt": { "tier": "pro", "limit": 100 }
                }),
            );
            flag.insert("rules".to_owned(), serde_json::Value::Array(rules));
            if let Some(meta_val) = owner_meta {
                flag.insert("metadata".to_owned(), json!({ "owner": meta_val }));
            }
            serde_json::Value::Object(flag)
        })
}

fn arb_targeted_json_context() -> impl Strategy<Value = serde_json::Map<String, serde_json::Value>>
{
    (
        prop::option::of(arb_scalar_json()),
        prop::option::of(arb_scalar_json()),
        prop::option::of(arb_scalar_json()),
        prop::option::of(arb_condition_target()),
        prop::option::of(arb_scalar_json()),
        prop::option::of(arb_scalar_json()),
        prop::option::of(arb_scalar_json()),
    )
        .prop_map(|(tk, plan, score, tags, ts, nested_plan, arr_val)| {
            let mut map = serde_json::Map::new();
            if let Some(v) = tk {
                map.insert("targetingKey".to_owned(), v);
            }
            if let Some(v) = plan {
                map.insert("plan".to_owned(), v);
            }
            if let Some(v) = score {
                map.insert("score".to_owned(), v);
            }
            if let Some(v) = tags {
                map.insert("tags".to_owned(), v);
            }
            if let Some(v) = ts {
                map.insert("ts".to_owned(), v);
            }
            if let Some(v) = nested_plan {
                map.insert("user".to_owned(), json!({ "plan": v }));
            }
            if let Some(v) = arr_val {
                map.insert("arr".to_owned(), json!([{ "x": v }, 1]));
            }
            map
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn arbitrary_raw_strings_never_panic_during_wire_parsing(raw in ".*") {
        let _ = WireDefinitions::from_json_str(&raw).map(WireDefinitions::compile);
    }

    #[test]
    fn arbitrary_malformed_flag_definitions_and_contexts_never_panic(
        flag_val in arb_json_value(),
        context in arb_context(),
        account_id in "[a-zA-Z0-9]{0,32}",
    ) {
        let envelope = json!({
            "flags": {
                "target": flag_val,
                "healthy": {
                    "key": "healthy",
                    "enabled": true,
                    "default_variation": "ok",
                    "variations": { "ok": true },
                    "rules": []
                }
            }
        });

        let snapshot = ValidatedSnapshot::from_json_value(&envelope)
            .expect("envelope with object flags must parse");

        // Arbitrary malformed flag may return Ok or Err(ParseError), but MUST NEVER panic.
        let mut fixed_rng = || 42.0;
        let _ = snapshot.evaluate_with_random("target", &context, &account_id, &mut fixed_rng);

        // Valid sibling flag must ALWAYS remain unaffected.
        let healthy = snapshot.evaluate("healthy", &context, &account_id)
            .expect("valid sibling flag must succeed");
        prop_assert_eq!(healthy.value, Value::Bool(true));
        prop_assert_eq!(healthy.reason, EvaluationReason::Static);
    }

    #[test]
    fn evaluation_is_deterministic_for_identical_snapshot_and_context(
        flag_val in arb_json_value(),
        context in arb_context(),
        account_id in "[a-z0-9]{1,16}",
        fixed_bucket in 0.0_f64..100.0_f64,
    ) {
        let envelope = json!({ "flags": { "flag": flag_val } });
        let snapshot = ValidatedSnapshot::from_json_value(&envelope).expect("envelope");

        let mut rng1 = || fixed_bucket;
        let mut rng2 = || fixed_bucket;
        let first = snapshot.evaluate_with_random("flag", &context, &account_id, &mut rng1);
        let second = snapshot.evaluate_with_random("flag", &context, &account_id, &mut rng2);

        // Compare structurally (handle NaN values cleanly by checking JSON/Debug equivalence).
        prop_assert_eq!(format!("{first:?}"), format!("{second:?}"));
    }

    #[test]
    fn valid_flag_definitions_evaluate_deterministically_across_constructors_and_contexts(
        flag_val in arb_valid_flag_definition(),
        json_ctx in arb_targeted_json_context(),
        account_id in "[a-z0-9]{1,16}",
        fixed_bucket in 0.0_f64..100.0_f64,
    ) {
        let envelope = json!({ "flags": { "flag": flag_val } });
        let raw_json = serde_json::to_string(&envelope).expect("serialize valid envelope");

        let snap_value = ValidatedSnapshot::from_json_value(&envelope).expect("from_json_value");
        let snap_str = ValidatedSnapshot::from_json_str(&raw_json).expect("from_json_str");
        let snap_bytes =
            ValidatedSnapshot::from_json_bytes(raw_json.as_bytes()).expect("from_json_bytes");

        let btree_ctx: BTreeMap<String, Value> = json_ctx
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(v.clone())))
            .collect();

        let mut rng_val = || fixed_bucket;
        let out_value = snap_value
            .evaluate_with_random("flag", &btree_ctx, &account_id, &mut rng_val)
            .expect("valid flag must evaluate without error");

        let mut rng_str = || fixed_bucket;
        let out_str = snap_str
            .evaluate_with_random("flag", &btree_ctx, &account_id, &mut rng_str)
            .expect("from_json_str eval");

        let mut rng_bytes = || fixed_bucket;
        let out_bytes = snap_bytes
            .evaluate_with_random("flag", &btree_ctx, &account_id, &mut rng_bytes)
            .expect("from_json_bytes eval");

        let mut rng_json_ctx = || fixed_bucket;
        let out_json_ctx = snap_value
            .evaluate_with_random("flag", &json_ctx, &account_id, &mut rng_json_ctx)
            .expect("serde_json::Map context eval");

        prop_assert_eq!(&out_value, &out_str);
        prop_assert_eq!(&out_value, &out_bytes);
        prop_assert_eq!(&out_value, &out_json_ctx);

        let enabled = flag_val
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let rules_empty = flag_val
            .get("rules")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty);

        if !enabled {
            prop_assert_eq!(out_value.reason, EvaluationReason::Disabled);
        } else if rules_empty {
            prop_assert_eq!(out_value.reason, EvaluationReason::Static);
        } else {
            prop_assert!(matches!(
                out_value.reason,
                EvaluationReason::TargetingMatch
                    | EvaluationReason::Split
                    | EvaluationReason::Default
            ));
        }
    }

    #[test]
    fn murmur3_bucketing_stays_strictly_within_0_to_100(
        account_id in ".*",
        flag_key in ".*",
        attribute in ".*",
        seed in any::<u32>(),
    ) {
        let _ = murmurhash3(&attribute, seed);

        let derived_seed = rollout_seed(&account_id, &flag_key);
        prop_assert!(derived_seed < 100);

        let bucket = rollout_bucket(&attribute, derived_seed);
        prop_assert!(bucket.is_finite());
        prop_assert!(bucket >= 0.0);
        prop_assert!(bucket < 100.0);

        // Deterministic across calls.
        prop_assert_eq!(bucket.to_bits(), rollout_bucket(&attribute, derived_seed).to_bits());
    }

    #[test]
    fn rollout_matching_is_monotonic_with_increasing_percentage(
        account_id in "[a-z0-9]{1,20}",
        flag_key in "[a-z0-9_-]{1,20}",
        targeting_key in ".{0,32}",
        p1 in 0.0_f64..=100.0_f64,
        p2 in 0.0_f64..=100.0_f64,
    ) {
        let (low_pct, high_pct) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };

        let make_snap = |pct: f64| {
            let mut flags_map = serde_json::Map::new();
            flags_map.insert(
                flag_key.clone(),
                json!({
                    "key": flag_key,
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "off": false, "on": true },
                    "rules": [{
                        "conditions": [],
                        "serve_variation": "on",
                        "rollout": { "percentage": pct, "attribute": "targetingKey" }
                    }]
                }),
            );
            ValidatedSnapshot::from_json_value(&serde_json::Value::Object(
                serde_json::Map::from_iter([(
                    "flags".to_owned(),
                    serde_json::Value::Object(flags_map),
                )]),
            ))
            .expect("rollout snapshot")
        };

        let mut context = BTreeMap::new();
        context.insert("targetingKey".to_owned(), Value::String(targeting_key));

        let mut never = || panic!("scalar rollout must never call RNG");
        let low_outcome = make_snap(low_pct)
            .evaluate_with_random(&flag_key, &context, &account_id, &mut never)
            .expect("low eval");
        let high_outcome = make_snap(high_pct)
            .evaluate_with_random(&flag_key, &context, &account_id, &mut never)
            .expect("high eval");

        let matched_low = low_outcome.value == Value::Bool(true);
        let matched_high = high_outcome.value == Value::Bool(true);

        if matched_low {
            prop_assert!(
                matched_high,
                "monotonicity violated: matched at {low_pct}% but missed at {high_pct}%"
            );
        }
        if low_pct.to_bits() == 0.0_f64.to_bits() {
            prop_assert!(!matched_low);
        }
        if high_pct.to_bits() == 100.0_f64.to_bits() {
            prop_assert!(matched_high);
            prop_assert_eq!(high_outcome.reason, EvaluationReason::TargetingMatch);
        }
    }

    #[test]
    fn js_number_stringification_and_coercion_match_ryu_js(bits in any::<u64>()) {
        let value = f64::from_bits(bits);
        prop_assume!(value.is_finite());
        assert_js_number_matches_ryu(value)?;
    }
}

fn assert_js_number_matches_ryu(value: f64) -> Result<(), TestCaseError> {
    let mut ryu_buf = ryu_js::Buffer::new();
    let expected = ryu_buf.format(value);

    let formatted = format_js_number(value);
    prop_assert_eq!(formatted.as_str(), expected);
    prop_assert_eq!(format_js_number_len(value), expected.len());

    // Verify evaluator numeric-to-string coercion matches `ryu_js` on the live `equals` path.
    let envelope = json!({
        "flags": {
            "num-eq": {
                "key": "num-eq",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{
                        "attribute": "n",
                        "operator": "equals",
                        "value": expected
                    }],
                    "serve_variation": "on"
                }]
            }
        }
    });
    let Ok(snapshot) = ValidatedSnapshot::from_json_value(&envelope) else {
        return Err(TestCaseError::fail("valid num-eq snapshot must compile"));
    };

    let mut ctx = BTreeMap::new();
    ctx.insert("n".to_owned(), Value::Float(value));
    let Ok(outcome) = snapshot.evaluate("num-eq", &ctx, "acct") else {
        return Err(TestCaseError::fail("num-eq evaluation must succeed"));
    };
    prop_assert_eq!(outcome.value, Value::Bool(true));
    prop_assert_eq!(outcome.reason, EvaluationReason::TargetingMatch);

    // For finite numbers, also verify JSON rule target numeric stringification parity.
    if let Some(json_num) = serde_json::Number::from_f64(value) {
        let target_envelope = json!({
            "flags": {
                "target-eq": {
                    "key": "target-eq",
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "off": false, "on": true },
                    "rules": [{
                        "conditions": [{
                            "attribute": "s",
                            "operator": "equals",
                            "value": serde_json::Value::Number(json_num)
                        }],
                        "serve_variation": "on"
                    }]
                }
            }
        });
        let Ok(target_snapshot) = ValidatedSnapshot::from_json_value(&target_envelope) else {
            return Err(TestCaseError::fail("valid target-eq snapshot must compile"));
        };

        let mut str_ctx = BTreeMap::new();
        str_ctx.insert("s".to_owned(), Value::String(expected.to_owned()));
        let Ok(target_outcome) = target_snapshot.evaluate("target-eq", &str_ctx, "acct") else {
            return Err(TestCaseError::fail("target-eq evaluation must succeed"));
        };
        prop_assert_eq!(target_outcome.value, Value::Bool(true));
        prop_assert_eq!(target_outcome.reason, EvaluationReason::TargetingMatch);
    }

    Ok(())
}

#[test]
fn js_number_edge_cases_match_ryu_js() {
    let cases = [
        (0.0_f64, "0"),
        (-0.0_f64, "0"),
        (f64::NAN, "NaN"),
        (f64::from_bits(0xfff8_0000_0000_0000), "NaN"),
        (f64::INFINITY, "Infinity"),
        (f64::NEG_INFINITY, "-Infinity"),
        (f64::from_bits(1), "5e-324"),
        (-f64::from_bits(1), "-5e-324"),
        (
            f64::from_bits(0x000f_ffff_ffff_ffff),
            "2.225073858507201e-308",
        ),
        (f64::MAX, "1.7976931348623157e+308"),
        (-f64::MAX, "-1.7976931348623157e+308"),
        (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
        (-f64::MIN_POSITIVE, "-2.2250738585072014e-308"),
        (1_000_000_000_000_000.0_f64 + 0.25, "1000000000000000.2"),
        (-(1_000_000_000_000_000.0_f64 + 0.25), "-1000000000000000.2"),
        (1e21, "1e+21"),
        (-1e21, "-1e+21"),
        (1e-6, "0.000001"),
        (-1e-6, "-0.000001"),
        (1e-7, "1e-7"),
        (-1e-7, "-1e-7"),
    ];

    for (value, expected) in cases {
        let mut ryu_buf = ryu_js::Buffer::new();
        assert_eq!(ryu_buf.format(value), expected, "ryu_js for {value:?}");
        let res = assert_js_number_matches_ryu(value);
        assert!(res.is_ok(), "eval coercion mismatch for {value:?}: {res:?}");
    }
}
