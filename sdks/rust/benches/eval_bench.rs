#![forbid(unsafe_code)]
//! Criterion micro-benchmarks for `flagship-eval` pure local evaluation hot paths.

use std::collections::BTreeMap;
use std::hint::black_box;

use cloudflare_flagship::eval::{
    EvaluationReason, ValidatedSnapshot, Value, WireDefinitions, evaluate_bool, evaluate_string,
    evaluate_value,
};
use criterion::{Criterion, Throughput, criterion_main};
use serde_json::{Map as JsonMap, Value as JsonValue, json};

const ACCOUNT_ID: &str = "0123456789abcdef0123456789abcdef";

#[allow(clippy::expect_used, clippy::panic)]
fn build_single_flag_snapshot(flag_key: &str, flag_def: &JsonValue) -> ValidatedSnapshot {
    let mut flags = JsonMap::new();
    flags.insert(flag_key.to_owned(), flag_def.clone());
    let mut root = JsonMap::new();
    root.insert("flags".to_owned(), JsonValue::Object(flags));
    ValidatedSnapshot::from_json_value(&JsonValue::Object(root))
        .expect("benchmark flag fixture must compile into a ValidatedSnapshot")
}

fn build_targeting_10_rules_flag() -> JsonValue {
    json!({
        "key": "targeting_10_rules",
        "enabled": true,
        "default_variation": "control",
        "variations": {
            "control": "control",
            "tier_enterprise": "enterprise",
            "beta_match": "beta"
        },
        "rules": [
            {
                "conditions": [{ "attribute": "country", "operator": "equals", "value": "AQ" }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "role", "operator": "in", "value": ["superadmin", "ops", "secops"] }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "email", "operator": "contains", "value": "@internal-qa." }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "account_age_days", "operator": "less_than", "value": 7 }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "user.plan.tier", "operator": "equals", "value": "legacy_free" }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "region", "operator": "in", "value": ["ap-south-1", "sa-east-1", "af-south-1"] }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "monthly_spend", "operator": "greater_than", "value": 500_000 }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "email", "operator": "ends_with", "value": "@staging.example.com" }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [{ "attribute": "user.plan.tier", "operator": "in", "value": ["starter", "hobby"] }],
                "serve_variation": "beta_match"
            },
            {
                "conditions": [
                    { "attribute": "country", "operator": "in", "value": ["US", "CA", "GB", "DE"] },
                    { "attribute": "email", "operator": "contains", "value": "@cloudflare.com" },
                    { "attribute": "monthly_spend", "operator": "greater_than_or_equals", "value": 1000 },
                    { "attribute": "user.plan.tier", "operator": "equals", "value": "enterprise" }
                ],
                "serve_variation": "tier_enterprise"
            }
        ]
    })
}

fn build_targeting_context() -> BTreeMap<String, Value> {
    let mut plan = BTreeMap::new();
    plan.insert("tier".to_owned(), Value::String("enterprise".to_owned()));

    let mut user = BTreeMap::new();
    user.insert("plan".to_owned(), Value::Object(plan));

    let mut ctx = BTreeMap::new();
    ctx.insert(
        "targetingKey".to_owned(),
        Value::String("user-88421".to_owned()),
    );
    ctx.insert("country".to_owned(), Value::String("US".to_owned()));
    ctx.insert("role".to_owned(), Value::String("member".to_owned()));
    ctx.insert(
        "email".to_owned(),
        Value::String("alice@cloudflare.com".to_owned()),
    );
    ctx.insert("account_age_days".to_owned(), Value::Int(420));
    ctx.insert("region".to_owned(), Value::String("us-east-1".to_owned()));
    ctx.insert("monthly_spend".to_owned(), Value::Int(25_000));
    ctx.insert("user".to_owned(), Value::Object(user));
    ctx
}

#[allow(clippy::expect_used, clippy::panic)]
fn build_50_flag_definitions_json() -> String {
    let mut flags = JsonMap::new();
    for idx in 0..50_u32 {
        let key = format!("feature_flag_{idx:02}");
        let flag = match idx % 4 {
            0 => json!({
                "key": key,
                "enabled": false,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": []
            }),
            1 => json!({
                "key": key,
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "user.plan.tier", "operator": "in", "value": ["pro", "business", "enterprise"] },
                            { "attribute": "country", "operator": "equals", "value": "US" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            }),
            2 => json!({
                "key": key,
                "enabled": true,
                "default_variation": "control",
                "variations": { "control": "v1", "treatment": "v2" },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "email", "operator": "contains", "value": "@cloudflare.com" }
                        ],
                        "serve_variation": "treatment",
                        "rollout": { "percentage": 50.0, "attribute": "targetingKey" }
                    }
                ]
            }),
            _ => json!({
                "key": key,
                "enabled": true,
                "default_variation": "legacy",
                "variations": { "legacy": 1, "modern": 2 },
                "metadata": { "owner": "edge-platform", "tier": idx },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "created_at", "operator": "greater_than_or_equals", "value": "2025-01-01T00:00:00Z" },
                            { "attribute": "app_version", "operator": "starts_with", "value": "2." }
                        ],
                        "serve_variation": "modern"
                    }
                ]
            }),
        };
        flags.insert(key, flag);
    }

    let payload = json!({
        "flags": flags,
        "metadata": {
            "version": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        }
    });
    serde_json::to_string(&payload).expect("benchmark 50-flag definitions fixture must serialize")
}

#[allow(clippy::expect_used, clippy::panic)]
fn bench_eval_default_variant(c: &mut Criterion) {
    let flag_def = json!({
        "key": "disabled_default_flag",
        "enabled": false,
        "default_variation": "off",
        "variations": { "off": false, "on": true },
        "rules": []
    });
    let snapshot = build_single_flag_snapshot("disabled_default_flag", &flag_def);
    let empty_ctx: BTreeMap<String, Value> = BTreeMap::new();

    let check = evaluate_bool(&snapshot, "disabled_default_flag", &empty_ctx, ACCOUNT_ID)
        .expect("disabled default flag fixture must evaluate cleanly");
    assert!(!check.value);
    assert_eq!(check.reason, EvaluationReason::Disabled);

    c.bench_function("eval_default_variant", |b| {
        b.iter(|| {
            let outcome = evaluate_bool(
                black_box(&snapshot),
                black_box("disabled_default_flag"),
                black_box(&empty_ctx),
                black_box(ACCOUNT_ID),
            );
            black_box(outcome)
        });
    });
}

#[allow(clippy::expect_used, clippy::panic)]
fn bench_eval_targeting_10_rules(c: &mut Criterion) {
    let flag_def = build_targeting_10_rules_flag();
    let snapshot = build_single_flag_snapshot("targeting_10_rules", &flag_def);
    let ctx = build_targeting_context();

    let check = evaluate_string(&snapshot, "targeting_10_rules", &ctx, ACCOUNT_ID)
        .expect("targeting 10-rule flag fixture must evaluate cleanly");
    assert_eq!(check.value, "enterprise");
    assert_eq!(check.reason, EvaluationReason::TargetingMatch);

    c.bench_function("eval_targeting_10_rules", |b| {
        b.iter(|| {
            let outcome = evaluate_string(
                black_box(&snapshot),
                black_box("targeting_10_rules"),
                black_box(&ctx),
                black_box(ACCOUNT_ID),
            );
            black_box(outcome)
        });
    });
}

// `flagship-eval` uses MurmurHash3 x86_32 for deterministic rollout bucketing.
#[allow(clippy::expect_used, clippy::panic)]
fn bench_eval_rollout_hash_murmur3(c: &mut Criterion) {
    let flag_def = json!({
        "key": "gradual_rollout_flag",
        "enabled": true,
        "default_variation": "off",
        "variations": { "off": false, "on": true },
        "rules": [
            {
                "conditions": [],
                "serve_variation": "on",
                "rollout": {
                    "percentage": 50.0,
                    "attribute": "targetingKey"
                }
            }
        ]
    });
    let snapshot = build_single_flag_snapshot("gradual_rollout_flag", &flag_def);
    let mut ctx = BTreeMap::new();
    ctx.insert(
        "targetingKey".to_owned(),
        Value::String("user-rollout-99123".to_owned()),
    );

    let check = evaluate_bool(&snapshot, "gradual_rollout_flag", &ctx, ACCOUNT_ID)
        .expect("gradual rollout flag fixture must evaluate cleanly");
    assert!(check.value);
    assert_eq!(check.reason, EvaluationReason::Split);

    c.bench_function("eval_rollout_hash_murmur3", |b| {
        b.iter(|| {
            let outcome = evaluate_bool(
                black_box(&snapshot),
                black_box("gradual_rollout_flag"),
                black_box(&ctx),
                black_box(ACCOUNT_ID),
            );
            black_box(outcome)
        });
    });
}

#[allow(clippy::expect_used, clippy::panic)]
fn bench_eval_version_and_date_rules(c: &mut Criterion) {
    let flag_def = json!({
        "key": "version_and_date_flag",
        "enabled": true,
        "default_variation": "off",
        "variations": { "off": false, "on": true },
        "rules": [
            {
                "conditions": [
                    {
                        "logical_operator": "AND",
                        "clauses": [
                            { "attribute": "sdk_version", "operator": "starts_with", "value": "2." },
                            { "attribute": "sdk_minor", "operator": "greater_than_or_equals", "value": 4 },
                            { "attribute": "released_at", "operator": "greater_than_or_equals", "value": "2025-01-01T00:00:00Z" },
                            { "attribute": "released_at", "operator": "less_than", "value": "2027-01-01T00:00:00Z" }
                        ]
                    }
                ],
                "serve_variation": "on"
            }
        ]
    });
    let snapshot = build_single_flag_snapshot("version_and_date_flag", &flag_def);

    let mut ctx = BTreeMap::new();
    ctx.insert("sdk_version".to_owned(), Value::String("2.5.1".to_owned()));
    ctx.insert("sdk_minor".to_owned(), Value::Int(5));
    ctx.insert(
        "released_at".to_owned(),
        Value::String("2026-06-15T12:30:00Z".to_owned()),
    );

    let check = evaluate_bool(&snapshot, "version_and_date_flag", &ctx, ACCOUNT_ID)
        .expect("version and ISO-date rule fixture must evaluate cleanly");
    assert!(check.value);
    assert_eq!(check.reason, EvaluationReason::TargetingMatch);

    c.bench_function("eval_version_and_date_rules", |b| {
        b.iter(|| {
            let outcome = evaluate_bool(
                black_box(&snapshot),
                black_box("version_and_date_flag"),
                black_box(&ctx),
                black_box(ACCOUNT_ID),
            );
            black_box(outcome)
        });
    });
}

#[allow(clippy::expect_used, clippy::panic)]
fn bench_validate_snapshot_50_flags(c: &mut Criterion) {
    let raw_json = build_50_flag_definitions_json();
    let wire = WireDefinitions::from_json_str(&raw_json)
        .expect("50-flag definitions fixture must parse as WireDefinitions");
    let compiled = wire.compile();
    assert_eq!(compiled.len(), 50);
    let empty_ctx: BTreeMap<String, Value> = BTreeMap::new();
    for idx in 0..50_u32 {
        let key = format!("feature_flag_{idx:02}");
        let outcome = evaluate_value(&compiled, &key, &empty_ctx, ACCOUNT_ID)
            .expect("compiled 50-flag fixture entry must evaluate cleanly");
        if idx == 0 {
            assert_eq!(outcome.value, Value::Bool(false));
        }
    }

    let mut group = c.benchmark_group("validate_snapshot_50_flags");
    group.throughput(Throughput::Bytes(raw_json.len() as u64));
    group.bench_function("parse_and_compile_50_flags", |b| {
        b.iter(|| {
            let compiled =
                WireDefinitions::from_json_str(black_box(&raw_json)).map(WireDefinitions::compile);
            black_box(compiled)
        });
    });
    group.finish();
}

#[allow(missing_docs)]
mod bench_group {
    use criterion::criterion_group;

    use super::{
        bench_eval_default_variant, bench_eval_rollout_hash_murmur3, bench_eval_targeting_10_rules,
        bench_eval_version_and_date_rules, bench_validate_snapshot_50_flags,
    };

    criterion_group!(
        benches,
        bench_eval_default_variant,
        bench_eval_targeting_10_rules,
        bench_eval_rollout_hash_murmur3,
        bench_eval_version_and_date_rules,
        bench_validate_snapshot_50_flags
    );
}

use bench_group::benches;
criterion_main!(benches);
