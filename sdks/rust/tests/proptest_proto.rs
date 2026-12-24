#![forbid(unsafe_code)]
//! Property-based (`proptest`) robustness and invariant suite for `cloudflare-flagship`
//! protocol codecs, SSE parsing, context normalization, LRU+TTL cache, and lifecycle reducer.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use cloudflare_flagship::cache::EvaluationCache;
use cloudflare_flagship::openfeature::{ContextValue, EvaluationContext};
use cloudflare_flagship::proto::{
    ClientStreamEffect, ClientStreamEvent, ClientStreamPhase, ClientStreamState, ConfigVersion,
    Etag, EventTicket, ExpectedFlagType, MAX_CONTEXT_PAYLOAD_BYTES, ProviderGeneration,
    RetryPolicy, SseConnectionId, SseConnectionState, SseFrame, SseParser,
    classify_sse_connect_response, normalize_context, parse_configuration_event,
    parse_definitions_response, parse_evaluate_response, parse_ofrep_bulk_response,
    parse_ofrep_single_response,
};
use cloudflare_flagship::runtime::clock::{Clock, ManualClock};
use http::header::{CONTENT_TYPE, ETAG, RETRY_AFTER};
use http::{HeaderValue, Response, StatusCode};
use proptest::prelude::*;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue, json};
use url::Url;

const VERSION_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VERSION_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const VERSION_C: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TEST_TICKET: &str = "ticket_proptest_abcdefghijklmnopqrstuvwxyz0";

// ============================================================================
// 1. SSE Chunk-Boundary Invariance Generators & Helpers
// ============================================================================

#[derive(Debug, Clone, Copy)]
enum SseLineEnding {
    Lf,
    CrLf,
    Cr,
}

#[derive(Debug, Clone)]
enum SseLineSpec {
    Comment {
        text: String,
        space_after_colon: bool,
    },
    Event {
        value: String,
        space_after_colon: bool,
    },
    Id {
        value: String,
        space_after_colon: bool,
    },
    Data {
        value: String,
        space_after_colon: bool,
    },
    Retry {
        ms: u64,
        space_after_colon: bool,
    },
    Unknown {
        name: String,
        value: String,
        space_after_colon: bool,
    },
    Colonless(String),
    Blank,
}

fn arb_sse_safe_text() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 _.:/{}\",\\-]{0,24}"
}

fn arb_sse_line_ending() -> impl Strategy<Value = SseLineEnding> {
    prop_oneof![
        Just(SseLineEnding::Lf),
        Just(SseLineEnding::CrLf),
        Just(SseLineEnding::Cr),
    ]
}

fn arb_sse_colonless_field() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("data".to_owned()),
        Just("event".to_owned()),
        Just("id".to_owned()),
        Just("retry".to_owned()),
        "[a-zA-Z0-9_-]{1,12}",
    ]
}

fn arb_sse_line() -> impl Strategy<Value = SseLineSpec> {
    prop_oneof![
        (arb_sse_safe_text(), any::<bool>()).prop_map(|(text, space_after_colon)| {
            SseLineSpec::Comment {
                text,
                space_after_colon,
            }
        }),
        ("[a-z_]{1,16}", any::<bool>()).prop_map(|(value, space_after_colon)| SseLineSpec::Event {
            value,
            space_after_colon,
        }),
        ("[a-zA-Z0-9_-]{0,16}", any::<bool>()).prop_map(|(value, space_after_colon)| {
            SseLineSpec::Id {
                value,
                space_after_colon,
            }
        }),
        (arb_sse_safe_text(), any::<bool>()).prop_map(|(value, space_after_colon)| {
            SseLineSpec::Data {
                value,
                space_after_colon,
            }
        }),
        (0_u64..120_000_u64, any::<bool>()).prop_map(|(ms, space_after_colon)| {
            SseLineSpec::Retry {
                ms,
                space_after_colon,
            }
        }),
        ("x-[a-z]{1,8}", arb_sse_safe_text(), any::<bool>()).prop_map(
            |(name, value, space_after_colon)| SseLineSpec::Unknown {
                name,
                value,
                space_after_colon,
            },
        ),
        arb_sse_colonless_field().prop_map(SseLineSpec::Colonless),
        Just(SseLineSpec::Blank),
    ]
}

fn encode_sse_stream(with_bom: bool, lines: &[(SseLineSpec, SseLineEnding)]) -> Vec<u8> {
    let mut out = Vec::new();
    if with_bom {
        out.extend_from_slice(&[0xef, 0xbb, 0xbf]);
    }
    for (spec, ending) in lines {
        match spec {
            SseLineSpec::Comment {
                text,
                space_after_colon,
            } => {
                out.push(b':');
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(text.as_bytes());
            }
            SseLineSpec::Event {
                value,
                space_after_colon,
            } => {
                out.extend_from_slice(b"event:");
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(value.as_bytes());
            }
            SseLineSpec::Id {
                value,
                space_after_colon,
            } => {
                out.extend_from_slice(b"id:");
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(value.as_bytes());
            }
            SseLineSpec::Data {
                value,
                space_after_colon,
            } => {
                out.extend_from_slice(b"data:");
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(value.as_bytes());
            }
            SseLineSpec::Retry {
                ms,
                space_after_colon,
            } => {
                out.extend_from_slice(b"retry:");
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(ms.to_string().as_bytes());
            }
            SseLineSpec::Unknown {
                name,
                value,
                space_after_colon,
            } => {
                out.extend_from_slice(name.as_bytes());
                out.push(b':');
                if *space_after_colon {
                    out.push(b' ');
                }
                out.extend_from_slice(value.as_bytes());
            }
            SseLineSpec::Colonless(field) => {
                out.extend_from_slice(field.as_bytes());
            }
            SseLineSpec::Blank => {}
        }
        match ending {
            SseLineEnding::Lf => out.push(b'\n'),
            SseLineEnding::CrLf => out.extend_from_slice(b"\r\n"),
            SseLineEnding::Cr => out.push(b'\r'),
        }
    }
    out
}

type ParsedSseSummary = (Vec<SseFrame>, bool, Option<String>, Option<u64>);

fn feed_chunks(stream: &[u8], split_points: &[usize]) -> Result<ParsedSseSummary, String> {
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    let mut saw_activity = false;

    let mut cuts: Vec<usize> = split_points
        .iter()
        .map(|&p| p % (stream.len() + 1))
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    let mut start = 0_usize;
    for end in cuts {
        if let Some(chunk) = stream.get(start..end) {
            let out = parser
                .feed(chunk)
                .map_err(|err| format!("valid generated SSE chunk failed: {err}"))?;
            frames.extend(out.frames);
            saw_activity |= out.saw_activity;
        }
        start = end;
    }
    if let Some(tail) = stream.get(start..) {
        let out = parser
            .feed(tail)
            .map_err(|err| format!("valid generated SSE tail failed: {err}"))?;
        frames.extend(out.frames);
        saw_activity |= out.saw_activity;
    }
    parser.finish();

    Ok((
        frames,
        saw_activity,
        parser.last_event_id().map(str::to_owned),
        parser.last_retry_ms(),
    ))
}

// ============================================================================
// 2. Structured JSON + HTTP Header Mutation Generators for Codec Fuzzing
// ============================================================================

fn arb_proto_json_key() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::sample::select(vec![
            "flags".to_owned(),
            "key".to_owned(),
            "enabled".to_owned(),
            "default_variation".to_owned(),
            "variations".to_owned(),
            "rules".to_owned(),
            "conditions".to_owned(),
            "metadata".to_owned(),
            "version".to_owned(),
            "eventStreams".to_owned(),
            "type".to_owned(),
            "url".to_owned(),
            "ticket".to_owned(),
            "etag".to_owned(),
            "inactivityDelaySec".to_owned(),
            "flagKey".to_owned(),
            "value".to_owned(),
            "variant".to_owned(),
            "reason".to_owned(),
            "errorCode".to_owned(),
            "errorDetails".to_owned(),
        ]),
        "[a-zA-Z0-9_-]{0,16}",
    ]
}

fn arb_json_value() -> impl Strategy<Value = JsonValue> {
    let leaf = prop_oneof![
        Just(JsonValue::Null),
        any::<bool>().prop_map(JsonValue::Bool),
        any::<i64>().prop_map(|i| JsonValue::Number(JsonNumber::from(i))),
        prop::sample::select(vec![0.0_f64, -1.5, 1e12, 90.5, -42.0])
            .prop_filter_map("finite float", |f| JsonNumber::from_f64(f)
                .map(JsonValue::Number)),
        prop_oneof![
            Just(VERSION_A.to_owned()),
            Just(TEST_TICKET.to_owned()),
            Just("refetchEvaluation".to_owned()),
            Just("changed".to_owned()),
            Just("deleted".to_owned()),
            Just("revoked".to_owned()),
            Just("sse".to_owned()),
            Just(format!(
                "https://api.cloudflare.com/client/v4/configuration-events?ticket={TEST_TICKET}"
            )),
            Just("http://user:pass@evil.example/events?ticket=abc".to_owned()),
            ".{0,32}",
        ]
        .prop_map(JsonValue::String),
    ];

    leaf.prop_recursive(3, 20, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(JsonValue::Array),
            prop::collection::vec((arb_proto_json_key(), inner), 0..4).prop_map(|pairs| {
                let mut map = JsonMap::new();
                for (k, v) in pairs {
                    map.insert(k, v);
                }
                JsonValue::Object(map)
            }),
        ]
    })
}

#[derive(Debug, Clone)]
enum JsonMutation {
    Keep,
    SetTopField {
        key: String,
        value: JsonValue,
    },
    RemoveTopField {
        index: usize,
    },
    MutateNestedField {
        top_index: usize,
        nested_key: String,
        value: JsonValue,
    },
    ReplaceRoot(JsonValue),
}

fn arb_json_mutation() -> impl Strategy<Value = JsonMutation> {
    prop_oneof![
        1 => Just(JsonMutation::Keep),
        3 => (arb_proto_json_key(), arb_json_value())
            .prop_map(|(key, value)| JsonMutation::SetTopField { key, value }),
        2 => (0_usize..8_usize).prop_map(|index| JsonMutation::RemoveTopField { index }),
        3 => (0_usize..8_usize, arb_proto_json_key(), arb_json_value()).prop_map(
            |(top_index, nested_key, value)| JsonMutation::MutateNestedField {
                top_index,
                nested_key,
                value,
            },
        ),
        1 => arb_json_value().prop_map(JsonMutation::ReplaceRoot),
    ]
}

fn apply_json_mutation(mut base: JsonValue, mutation: &JsonMutation) -> JsonValue {
    match mutation {
        JsonMutation::Keep => base,
        JsonMutation::SetTopField { key, value } => {
            if let Some(obj) = base.as_object_mut() {
                obj.insert(key.clone(), value.clone());
            }
            base
        }
        JsonMutation::RemoveTopField { index } => {
            if let Some(obj) = base.as_object_mut()
                && !obj.is_empty()
            {
                let target_idx = index % obj.len();
                if let Some(key) = obj.keys().nth(target_idx).cloned() {
                    obj.remove(&key);
                }
            }
            base
        }
        JsonMutation::MutateNestedField {
            top_index,
            nested_key,
            value,
        } => {
            if let Some(obj) = base.as_object_mut()
                && !obj.is_empty()
            {
                let target_idx = top_index % obj.len();
                if let Some((_, child)) = obj.iter_mut().nth(target_idx) {
                    match child {
                        JsonValue::Object(nested) => {
                            nested.insert(nested_key.clone(), value.clone());
                        }
                        JsonValue::Array(items) => {
                            if let Some(JsonValue::Object(first_obj)) = items.first_mut() {
                                first_obj.insert(nested_key.clone(), value.clone());
                            } else {
                                items.push(value.clone());
                            }
                        }
                        other => {
                            *other = value.clone();
                        }
                    }
                }
            }
            base
        }
        JsonMutation::ReplaceRoot(replacement) => replacement.clone(),
    }
}

fn valid_definitions_json() -> JsonValue {
    json!({
        "flags": {
            "checkout-v2": {
                "key": "checkout-v2",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "metadata": { "owner": "payments" },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "plan", "operator": "equals", "value": "enterprise" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            }
        },
        "metadata": { "version": VERSION_A },
        "eventStreams": [
            {
                "type": "sse",
                "url": format!("https://api.cloudflare.com/client/v4/configuration-events?ticket={TEST_TICKET}"),
                "inactivityDelaySec": 90
            }
        ]
    })
}

fn valid_ofrep_bulk_json() -> JsonValue {
    json!({
        "flags": [
            {
                "key": "checkout-v2",
                "value": true,
                "variant": "on",
                "reason": "TARGETING_MATCH",
                "metadata": { "owner": "payments" }
            },
            {
                "key": "broken-flag",
                "errorCode": "PARSE_ERROR",
                "errorDetails": "malformed flag definition"
            }
        ],
        "metadata": { "version": VERSION_A },
        "eventStreams": [
            {
                "type": "sse",
                "url": format!("https://api.cloudflare.com/client/v4/configuration-events?ticket={TEST_TICKET}"),
                "inactivityDelaySec": 60
            }
        ]
    })
}

fn valid_ofrep_single_json() -> JsonValue {
    json!({
        "key": "checkout-v2",
        "value": "treatment",
        "variant": "v2",
        "reason": "SPLIT",
        "metadata": { "tier": 2 }
    })
}

fn valid_evaluate_json() -> JsonValue {
    json!({
        "flagKey": "checkout-v2",
        "value": true,
        "variant": "on",
        "reason": "TARGETING_MATCH",
        "metadata": { "owner": "payments" }
    })
}

fn valid_config_event_json(variant: u8) -> JsonValue {
    match variant % 4 {
        0 => json!({ "type": "refetchEvaluation", "etag": VERSION_A }),
        1 => json!({ "type": "refetchEvaluation", "etag": null }),
        2 => json!({ "type": "changed", "version": VERSION_B }),
        _ => json!({ "type": "deleted" }),
    }
}

fn arb_sse_event_name() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        3 => Just(Some("configuration_changed".to_owned())),
        1 => Just(Some("refetchEvaluation".to_owned())),
        1 => Just(Some("changed".to_owned())),
        1 => Just(Some("deleted".to_owned())),
        1 => Just(Some("revoked".to_owned())),
        1 => Just(Some("heartbeat".to_owned())),
        1 => Just(Some("keepalive".to_owned())),
        1 => Just(Some("ping".to_owned())),
        2 => Just(None),
        2 => ".{0,32}".prop_map(Some),
    ]
}

fn arb_etag_header() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![
        Just("\"etag-v1\"".to_owned()),
        Just("W/\"weak-etag-v2\"".to_owned()),
        Just(String::new()),
        Just("  \"padded\"  ".to_owned()),
        "[ -~]{0,40}",
    ])
}

fn arb_retry_after_header() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![
        Just("0".to_owned()),
        Just("30".to_owned()),
        Just("999999999999".to_owned()),
        Just("-5".to_owned()),
        Just("Wed, 21 Oct 2015 07:28:00 GMT".to_owned()),
        Just("Wed, 16 Dec 2026 12:00:00 GMT".to_owned()),
        Just("not-a-valid-retry-after".to_owned()),
        "[ -~]{0,40}",
    ])
}

fn arb_content_type_header() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![
        Just("application/json".to_owned()),
        Just("application/json; charset=utf-8".to_owned()),
        Just("text/event-stream".to_owned()),
        Just("text/event-stream; charset=utf-8".to_owned()),
        Just("TEXT/EVENT-STREAM".to_owned()),
        Just("text/plain".to_owned()),
        Just(String::new()),
        "[ -~]{0,40}",
    ])
}

fn build_response_with_headers(
    status: StatusCode,
    etag: Option<&str>,
    retry_after: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Option<Response<Vec<u8>>> {
    let mut builder = Response::builder().status(status);
    if let Some(raw) = etag
        && let Ok(val) = HeaderValue::from_str(raw)
    {
        builder = builder.header(ETAG, val);
    }
    if let Some(raw) = retry_after
        && let Ok(val) = HeaderValue::from_str(raw)
    {
        builder = builder.header(RETRY_AFTER, val);
    }
    if let Some(raw) = content_type
        && let Ok(val) = HeaderValue::from_str(raw)
    {
        builder = builder.header(CONTENT_TYPE, val);
    }
    builder.body(body).ok()
}

// ============================================================================
// 3. Context Normalization Generators & Exact JS Byte-Length Checker
// ============================================================================

fn arb_context_key() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9_.-]{1,16}",
        prop::sample::select(vec![
            "café".to_owned(),
            "日本語キー".to_owned(),
            "emoji_🚀".to_owned(),
            "quote\"key".to_owned(),
            "slash\\key".to_owned(),
        ]),
    ]
}

fn arb_edge_float() -> impl Strategy<Value = f64> {
    prop_oneof![
        Just(0.0_f64),
        Just(-0.0_f64),
        Just(1.0_f64),
        Just(-1.5_f64),
        Just(1e20_f64),
        Just(1e-7_f64),
        Just(9_007_199_254_740_991.0_f64),
        Just(f64::NAN),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        -1e12_f64..1e12_f64,
    ]
}

fn arb_finite_edge_float() -> impl Strategy<Value = f64> {
    prop::sample::select(vec![
        0.0_f64,
        -0.0_f64,
        1.0_f64,
        -1.5_f64,
        0.1_f64 + 0.2_f64,
        1e-7_f64,
        1e-6_f64,
        1e20_f64,
        1e21_f64,
        1e15_f64 + 0.25_f64,
        9_007_199_254_740_991.0_f64,
    ])
}

fn arb_context_value() -> impl Strategy<Value = ContextValue> {
    let leaf = prop_oneof![
        Just(ContextValue::Null),
        any::<bool>().prop_map(ContextValue::Bool),
        any::<i64>().prop_map(ContextValue::Int),
        arb_edge_float().prop_map(ContextValue::Float),
        prop_oneof![
            ".{0,32}",
            Just("hello \"world\" \\\n\t🚀 日本語".to_owned()),
            Just("true".to_owned()),
            Just("42".to_owned()),
        ]
        .prop_map(ContextValue::String),
    ];

    leaf.prop_recursive(3, 24, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(ContextValue::Array),
            prop::collection::btree_map(arb_context_key(), inner, 0..5)
                .prop_map(ContextValue::Object),
        ]
    })
}

fn js_string_byte_len(value: &str) -> usize {
    let mut total = 2_usize; // surrounding quotes
    for ch in value.chars() {
        total += match ch {
            '"' | '\\' | '\u{0008}' | '\t' | '\n' | '\u{000C}' | '\r' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
    }
    total
}

fn js_number_byte_len(num: &JsonNumber) -> usize {
    const MAX_SAFE_I64: i64 = (1_i64 << 53) - 1;
    const MAX_SAFE_U64: u64 = (1_u64 << 53) - 1;
    if let Some(i) = num.as_i64()
        && (-MAX_SAFE_I64..=MAX_SAFE_I64).contains(&i)
    {
        return i.to_string().len();
    }
    if let Some(u) = num.as_u64()
        && u <= MAX_SAFE_U64
    {
        return u.to_string().len();
    }
    if let Some(f) = num.as_f64() {
        return cloudflare_flagship::eval::format_js_number(f).len();
    }
    num.to_string().len()
}

fn js_value_byte_len(val: &JsonValue) -> usize {
    match val {
        JsonValue::Null | JsonValue::Bool(true) => 4,
        JsonValue::Bool(false) => 5,
        JsonValue::Number(n) => js_number_byte_len(n),
        JsonValue::String(s) => js_string_byte_len(s),
        JsonValue::Array(items) => {
            let inner: usize = items.iter().map(js_value_byte_len).sum();
            let commas = items.len().saturating_sub(1);
            2 + inner + commas
        }
        JsonValue::Object(map) => {
            let inner: usize = map
                .iter()
                .map(|(k, v)| js_string_byte_len(k) + 1 + js_value_byte_len(v))
                .sum();
            let commas = map.len().saturating_sub(1);
            2 + inner + commas
        }
    }
}

fn js_map_byte_len(map: &BTreeMap<String, JsonValue>) -> usize {
    let inner: usize = map
        .iter()
        .map(|(k, v)| js_string_byte_len(k) + 1 + js_value_byte_len(v))
        .sum();
    let commas = map.len().saturating_sub(1);
    2 + inner + commas
}

fn context_value_to_json(val: &ContextValue) -> Option<JsonValue> {
    match val {
        ContextValue::Null => Some(JsonValue::Null),
        ContextValue::Bool(b) => Some(JsonValue::Bool(*b)),
        ContextValue::Int(i) => Some(JsonValue::Number(JsonNumber::from(*i))),
        ContextValue::Float(f) => JsonNumber::from_f64(*f).map(JsonValue::Number),
        ContextValue::String(s) => Some(JsonValue::String(s.clone())),
        ContextValue::DateTime(ts) => Some(JsonValue::String(ts.to_js_iso_string())),
        ContextValue::Array(items) => {
            let mut arr = Vec::with_capacity(items.len());
            for item in items {
                arr.push(context_value_to_json(item)?);
            }
            Some(JsonValue::Array(arr))
        }
        ContextValue::Object(entries) => {
            let mut map = JsonMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), context_value_to_json(v)?);
            }
            Some(JsonValue::Object(map))
        }
    }
}

fn js_json_utf8_bytes(ctx: &EvaluationContext) -> Option<usize> {
    let mut map = BTreeMap::new();
    let targeting_key = ctx.targeting_key();
    if let Some(tk) = targeting_key {
        map.insert("targetingKey".to_owned(), JsonValue::String(tk.to_owned()));
    }
    for (k, v) in ctx.fields() {
        if targeting_key.is_some() && k == "targetingKey" {
            continue;
        }
        map.insert(k.clone(), context_value_to_json(v)?);
    }
    Some(js_map_byte_len(&map))
}

fn expected_payload_too_large_message() -> String {
    format!(
        "evaluation context exceeds the maximum serialized size of {MAX_CONTEXT_PAYLOAD_BYTES} bytes"
    )
}

// ============================================================================
// 4. EvaluationCache Operation Generator & Exact LRU+TTL Shadow Model
// ============================================================================

#[derive(Debug, Clone)]
enum CacheOp {
    Insert { key: u8, value: u64 },
    Get { key: u8 },
    Remove { key: u8 },
    PruneExpired,
    Clear,
    AdvanceMillis(u64),
}

fn arb_cache_op() -> impl Strategy<Value = CacheOp> {
    prop_oneof![
        (0_u8..24, any::<u64>()).prop_map(|(key, value)| CacheOp::Insert { key, value }),
        (0_u8..24).prop_map(|key| CacheOp::Get { key }),
        (0_u8..24).prop_map(|key| CacheOp::Remove { key }),
        Just(CacheOp::PruneExpired),
        Just(CacheOp::Clear),
        (0_u64..1_500_u64).prop_map(CacheOp::AdvanceMillis),
    ]
}

#[derive(Debug, Clone, Copy)]
struct CacheModelEntry {
    key: u8,
    value: u64,
    expires_at: Duration,
}

// ============================================================================
// 5. ClientStreamState Random Event Sequence Generator
// ============================================================================

#[derive(Debug, Clone)]
enum StreamAction {
    Start,
    BulkSucceeded {
        use_current_gen: bool,
        use_current_ctx: bool,
        version_idx: u8,
        with_etag: bool,
        flags_changed: bool,
        with_ticket: bool,
    },
    BulkNotModified {
        use_current_gen: bool,
        use_current_ctx: bool,
        with_etag: bool,
    },
    BulkFailed {
        use_current_gen: bool,
        use_current_ctx: bool,
        status_kind: u8,
        retryable: bool,
        retry_after_secs: Option<u64>,
    },
    SseConnected {
        use_current_conn: bool,
    },
    SseRefetchHint {
        use_current_conn: bool,
        version_idx: u8,
    },
    SseDeleted {
        use_current_conn: bool,
    },
    SseDisconnected {
        use_current_conn: bool,
        status_kind: u8,
        retryable: bool,
    },
    ReconnectTimerFired,
    RetryTimerFired,
    PollTimerFired,
    ContextChanged,
    Pause,
    Resume,
    Shutdown,
}

fn arb_stream_action() -> impl Strategy<Value = StreamAction> {
    prop_oneof![
        2 => Just(StreamAction::Start),
        4 => (
            any::<bool>(),
            any::<bool>(),
            0_u8..4,
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(
                    use_current_gen,
                    use_current_ctx,
                    version_idx,
                    with_etag,
                    flags_changed,
                    with_ticket,
                )| {
                    StreamAction::BulkSucceeded {
                        use_current_gen,
                        use_current_ctx,
                        version_idx,
                        with_etag,
                        flags_changed,
                        with_ticket,
                    }
                },
            ),
        2 => (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(use_current_gen, use_current_ctx, with_etag)| StreamAction::BulkNotModified {
                use_current_gen,
                use_current_ctx,
                with_etag,
            },
        ),
        3 => (
            any::<bool>(),
            any::<bool>(),
            0_u8..6,
            any::<bool>(),
            prop::option::of(1_u64..15_u64),
        )
            .prop_map(
                |(use_current_gen, use_current_ctx, status_kind, retryable, retry_after_secs)| {
                    StreamAction::BulkFailed {
                        use_current_gen,
                        use_current_ctx,
                        status_kind,
                        retryable,
                        retry_after_secs,
                    }
                },
            ),
        3 => any::<bool>().prop_map(|use_current_conn| StreamAction::SseConnected {
            use_current_conn,
        }),
        3 => (any::<bool>(), 0_u8..4).prop_map(|(use_current_conn, version_idx)| {
            StreamAction::SseRefetchHint {
                use_current_conn,
                version_idx,
            }
        }),
        1 => any::<bool>().prop_map(|use_current_conn| StreamAction::SseDeleted {
            use_current_conn,
        }),
        3 => (any::<bool>(), 0_u8..5, any::<bool>()).prop_map(
            |(use_current_conn, status_kind, retryable)| StreamAction::SseDisconnected {
                use_current_conn,
                status_kind,
                retryable,
            },
        ),
        2 => Just(StreamAction::ReconnectTimerFired),
        2 => Just(StreamAction::RetryTimerFired),
        2 => Just(StreamAction::PollTimerFired),
        3 => Just(StreamAction::ContextChanged),
        2 => Just(StreamAction::Pause),
        2 => Just(StreamAction::Resume),
        1 => Just(StreamAction::Shutdown),
    ]
}

fn version_from_idx(idx: u8) -> Option<ConfigVersion> {
    let raw = match idx {
        0 => VERSION_A,
        1 => VERSION_B,
        2 => VERSION_C,
        _ => return None,
    };
    ConfigVersion::new(raw).ok()
}

fn bulk_status_from_kind(kind: u8) -> Option<StatusCode> {
    match kind {
        0 => Some(StatusCode::SERVICE_UNAVAILABLE),
        1 => Some(StatusCode::TOO_MANY_REQUESTS),
        2 => Some(StatusCode::BAD_REQUEST),
        3 => Some(StatusCode::UNAUTHORIZED),
        4 => Some(StatusCode::FORBIDDEN),
        _ => None,
    }
}

fn sse_status_from_kind(kind: u8) -> Option<StatusCode> {
    match kind {
        0 => Some(StatusCode::UNAUTHORIZED),
        1 => Some(StatusCode::FORBIDDEN),
        2 => Some(StatusCode::SERVICE_UNAVAILABLE),
        3 => Some(StatusCode::TOO_MANY_REQUESTS),
        _ => None,
    }
}

/// Selects either the current generation or a strictly older generation (`< current`)
/// whenever `current > ProviderGeneration::INITIAL`.
fn select_generation(use_current: bool, state: &ClientStreamState) -> ProviderGeneration {
    let current = state.generation();
    if use_current || current == ProviderGeneration::INITIAL {
        current
    } else {
        ProviderGeneration::new(current.value() - 1)
    }
}

/// Selects either the current context revision or a strictly older revision (`< current`)
/// whenever `current > 0`.
fn select_context_rev(use_current: bool, state: &ClientStreamState) -> u64 {
    let current = state.context_revision();
    if use_current || current == 0 {
        current
    } else {
        current - 1
    }
}

/// Selects either the active SSE connection ID or a strictly older ID (`< current`)
/// whenever `current > SseConnectionId::INITIAL` (falling back to a non-matching ID
/// when `current == SseConnectionId::INITIAL`).
fn select_conn_id(use_current: bool, state: &ClientStreamState) -> SseConnectionId {
    let current = state.active_sse_connection_id();
    if use_current {
        current
    } else if current > SseConnectionId::INITIAL {
        SseConnectionId::new(current.value() - 1)
    } else {
        SseConnectionId::new(999_999)
    }
}

fn build_stream_event(
    action: &StreamAction,
    state: &ClientStreamState,
    ctx_counter: &mut u64,
    stream_url: &Url,
    now: Instant,
) -> ClientStreamEvent {
    match action {
        StreamAction::Start => ClientStreamEvent::Start,
        StreamAction::BulkSucceeded {
            use_current_gen,
            use_current_ctx,
            version_idx,
            with_etag,
            flags_changed,
            with_ticket,
        } => {
            let generation = select_generation(*use_current_gen, state);
            let (ticket, url) = if *with_ticket {
                (EventTicket::new(TEST_TICKET).ok(), Some(stream_url.clone()))
            } else {
                (None, None)
            };
            ClientStreamEvent::BulkFetchSucceeded {
                generation,
                context_rev: select_context_rev(*use_current_ctx, state),
                version: version_from_idx(*version_idx),
                etag: with_etag
                    .then(|| Etag::new(format!("\"etag-{}\"", generation.value())).ok())
                    .flatten(),
                flags_changed: *flags_changed,
                ticket,
                stream_url: url,
            }
        }
        StreamAction::BulkNotModified {
            use_current_gen,
            use_current_ctx,
            with_etag,
        } => ClientStreamEvent::BulkFetchNotModified {
            generation: select_generation(*use_current_gen, state),
            context_rev: select_context_rev(*use_current_ctx, state),
            etag: with_etag.then(|| Etag::new("\"etag-304\"").ok()).flatten(),
        },
        StreamAction::BulkFailed {
            use_current_gen,
            use_current_ctx,
            status_kind,
            retryable,
            retry_after_secs,
        } => ClientStreamEvent::BulkFetchFailed {
            generation: select_generation(*use_current_gen, state),
            context_rev: select_context_rev(*use_current_ctx, state),
            status: bulk_status_from_kind(*status_kind),
            retry_after: retry_after_secs.map(Duration::from_secs),
            retryable: *retryable,
            jitter_unit: 0.5,
            now,
        },
        StreamAction::SseConnected { use_current_conn } => ClientStreamEvent::SseConnected {
            connection_id: select_conn_id(*use_current_conn, state),
        },
        StreamAction::SseRefetchHint {
            use_current_conn,
            version_idx,
        } => ClientStreamEvent::SseHintReceived {
            connection_id: select_conn_id(*use_current_conn, state),
            version: version_from_idx(*version_idx),
        },
        StreamAction::SseDeleted { use_current_conn } => ClientStreamEvent::SseDeleted {
            connection_id: select_conn_id(*use_current_conn, state),
        },
        StreamAction::SseDisconnected {
            use_current_conn,
            status_kind,
            retryable,
        } => ClientStreamEvent::SseDisconnected {
            connection_id: select_conn_id(*use_current_conn, state),
            retryable: *retryable,
            status: sse_status_from_kind(*status_kind),
            retry_after: None,
            jitter_unit: 0.25,
        },
        StreamAction::ReconnectTimerFired => ClientStreamEvent::ReconnectTimerFired,
        StreamAction::RetryTimerFired => ClientStreamEvent::RetryTimerFired,
        StreamAction::PollTimerFired => ClientStreamEvent::PollTimerFired,
        StreamAction::ContextChanged => {
            *ctx_counter = ctx_counter.saturating_add(1);
            ClientStreamEvent::ContextChanged {
                context_rev: *ctx_counter,
                clear_snapshot: (*ctx_counter).is_multiple_of(2),
                now,
            }
        }
        StreamAction::Pause => ClientStreamEvent::Pause { now },
        StreamAction::Resume => ClientStreamEvent::Resume { now },
        StreamAction::Shutdown => ClientStreamEvent::Shutdown,
    }
}

// ============================================================================
// Property Tests (64 cases each -> fast < 0.5s total runtime)
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// 1. SSE chunk-boundary invariance across whole-buffer, arbitrary random splits,
    ///    and 1-byte-at-a-time streaming (including LF, CRLF, lone CR, colonless field
    ///    lines, and `field:value` with no space after colon).
    #[test]
    fn sse_chunk_boundary_invariance(
        with_bom in any::<bool>(),
        lines in prop::collection::vec((arb_sse_line(), arb_sse_line_ending()), 0..40),
        split_points in prop::collection::vec(0_usize..2048, 0..32),
    ) {
        let stream = encode_sse_stream(with_bom, &lines);

        // Whole stream at once.
        let whole = feed_chunks(&stream, &[]).expect("whole stream must parse");

        // Split at arbitrary random byte offsets.
        let random_chunked = feed_chunks(&stream, &split_points).expect("chunked stream must parse");

        // Byte-by-byte streaming.
        let one_byte_cuts: Vec<usize> = (1..stream.len()).collect();
        let byte_by_byte = feed_chunks(&stream, &one_byte_cuts).expect("1-byte stream must parse");

        prop_assert_eq!(&random_chunked, &whole);
        prop_assert_eq!(&byte_by_byte, &whole);
    }

    /// 2. Panic-freedom fuzz property for SSE parser, config event decoder,
    ///    and all HTTP response codecs on raw bytes, arbitrary structured JSON,
    ///    mutated valid Flagship payloads, and randomized HTTP headers.
    #[test]
    fn sse_and_response_codecs_never_panic(
        raw_bytes in prop::collection::vec(any::<u8>(), 0..512),
        split_idx in 0_usize..512,
        event_name in arb_sse_event_name(),
        data_text in ".{0,256}",
        arb_json in arb_json_value(),
        mutation in arb_json_mutation(),
        config_event_variant in 0_u8..4_u8,
        etag_header in arb_etag_header(),
        retry_after_header in arb_retry_after_header(),
        content_type_header in arb_content_type_header(),
        status_code in prop::sample::select(vec![
            StatusCode::OK,
            StatusCode::NOT_MODIFIED,
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ]),
    ) {
        // Default-limit SSE parser on arbitrary invalid UTF-8 / control chars.
        let mut parser = SseParser::new();
        let cut = split_idx.min(raw_bytes.len());
        if let Some(first) = raw_bytes.get(..cut) {
            let _ = parser.feed(first);
        }
        if let Some(second) = raw_bytes.get(cut..) {
            let _ = parser.feed(second);
        }
        parser.finish();

        // Tight-limit SSE parser to exercise LineTooLong and EventTooLarge paths.
        let mut tight_parser = SseParser::with_limits(16, 32);
        let _ = tight_parser.feed(&raw_bytes);
        tight_parser.finish();

        // Configuration event decoder on arbitrary text, structured JSON, and
        // mutated valid `configuration_changed` event frames.
        let arb_json_text = serde_json::to_string(&arb_json).expect("JsonValue serializes");
        let mutated_event_json = apply_json_mutation(
            valid_config_event_json(config_event_variant),
            &mutation,
        );
        let mutated_event_text =
            serde_json::to_string(&mutated_event_json).expect("mutated config event serializes");

        for (ev, payload) in [
            (event_name.clone(), data_text.clone()),
            (event_name, arb_json_text.clone()),
            (Some("configuration_changed".to_owned()), mutated_event_text),
        ] {
            let frame = SseFrame {
                event: ev,
                data: payload,
                id: None,
                retry: None,
            };
            let _ = parse_configuration_event(&frame);
        }

        // Mutated copies of valid definitions, OFREP bulk/single, and /evaluate payloads.
        let mutated_defs = serde_json::to_vec(&apply_json_mutation(
            valid_definitions_json(),
            &mutation,
        ))
        .expect("mutated definitions serializes");
        let mutated_bulk = serde_json::to_vec(&apply_json_mutation(
            valid_ofrep_bulk_json(),
            &mutation,
        ))
        .expect("mutated OFREP bulk serializes");
        let mutated_single = serde_json::to_vec(&apply_json_mutation(
            valid_ofrep_single_json(),
            &mutation,
        ))
        .expect("mutated OFREP single serializes");
        let mutated_eval = serde_json::to_vec(&apply_json_mutation(
            valid_evaluate_json(),
            &mutation,
        ))
        .expect("mutated evaluate serializes");

        // Wire response parsers and SSE connect classifier on raw bytes, structured JSON,
        // and mutated valid payloads paired with randomized ETag / Retry-After / Content-Type.
        for body in [
            raw_bytes,
            data_text.into_bytes(),
            arb_json_text.into_bytes(),
            mutated_defs,
            mutated_bulk,
            mutated_single,
            mutated_eval,
        ] {
            if let Some(resp) = build_response_with_headers(
                status_code,
                etag_header.as_deref(),
                retry_after_header.as_deref(),
                content_type_header.as_deref(),
                body,
            ) {
                let _ = parse_definitions_response(&resp, 1_700_000_000);
                let _ = parse_ofrep_bulk_response(&resp, 1_700_000_000);
                let _ = parse_ofrep_single_response(&resp, 1_700_000_000);
                let _ = parse_evaluate_response(&resp, 1_700_000_000);
                let _ = classify_sse_connect_response(
                    status_code,
                    resp.headers(),
                    1_700_000_000,
                );
            }
        }
    }

    /// 3a. `EvaluationContext` normalization determinism, insertion-order independence,
    ///     and strict <= 32 KiB JS JSON byte budget enforcement.
    #[test]
    fn context_normalization_determinism_and_budget(
        targeting_key in prop::option::of(".{0,32}"),
        entries in prop::collection::vec((arb_context_key(), arb_context_value()), 0..16),
    ) {
        // Build forward context and reverse-insertion-order context (deduplicating
        // keys with last-write-wins matching `EvaluationContext::insert`).
        let mut dedup: BTreeMap<String, ContextValue> = BTreeMap::new();
        for (k, v) in &entries {
            dedup.insert(k.clone(), v.clone());
        }

        let mut forward_ctx = EvaluationContext::new();
        if let Some(ref tk) = targeting_key {
            forward_ctx.set_targeting_key(tk.clone());
        }
        for (k, v) in &dedup {
            forward_ctx.insert(k.clone(), v.clone());
        }

        let mut reverse_ctx = EvaluationContext::new();
        if let Some(ref tk) = targeting_key {
            reverse_ctx.set_targeting_key(tk.clone());
        }
        for (k, v) in dedup.iter().rev() {
            reverse_ctx.insert(k.clone(), v.clone());
        }

        let res_a = normalize_context(&forward_ctx);
        let res_b = normalize_context(&forward_ctx);
        let res_rev = normalize_context(&reverse_ctx);

        prop_assert_eq!(res_a.is_ok(), res_b.is_ok());
        prop_assert_eq!(res_a.is_ok(), res_rev.is_ok());

        if let (Ok(norm_a), Ok(norm_b), Ok(norm_rev)) = (res_a, res_b, res_rev) {
            prop_assert_eq!(norm_a.values(), norm_b.values());
            prop_assert_eq!(norm_a.values(), norm_rev.values());

            let body_a = norm_a.to_ofrep_body().expect("ofrep body");
            let body_b = norm_b.to_ofrep_body().expect("ofrep body");
            let body_rev = norm_rev.to_ofrep_body().expect("ofrep body");
            prop_assert_eq!(&body_a, &body_b);
            prop_assert_eq!(&body_a, &body_rev);

            let key_a = norm_a
                .cache_key("flag-a", ExpectedFlagType::Bool)
                .expect("cache key");
            let key_b = norm_b
                .cache_key("flag-a", ExpectedFlagType::Bool)
                .expect("cache key");
            let key_rev = norm_rev
                .cache_key("flag-a", ExpectedFlagType::Bool)
                .expect("cache key");
            prop_assert_eq!(key_a.fingerprint(), key_b.fingerprint());
            prop_assert_eq!(key_a.fingerprint(), key_rev.fingerprint());
            prop_assert_eq!(key_a.byte_len(), key_rev.byte_len());
            prop_assert_eq!(key_a, key_rev);

            // Strict 32 KiB JS `JSON.stringify` UTF-8 byte budget invariant.
            let js_bytes = js_map_byte_len(norm_a.values());
            prop_assert!(
                js_bytes <= MAX_CONTEXT_PAYLOAD_BYTES,
                "normalized context exceeded 32 KiB budget: {js_bytes} > {MAX_CONTEXT_PAYLOAD_BYTES}"
            );
        }
    }

    /// 3b. Contexts whose JS JSON byte length exceeds 32,768 bytes are ALWAYS rejected
    ///     with the specific payload-size-exceeded `ContextError`.
    #[test]
    fn context_exceeding_32kib_budget_is_always_rejected(
        attr_count in 34_usize..=50_usize,
        use_multibyte in any::<bool>(),
    ) {
        let mut ctx = EvaluationContext::new();
        // Aggregate JS `JSON.stringify` UTF-8 bytes exceed `MAX_CONTEXT_PAYLOAD_BYTES` (32,768).
        let chunk = if use_multibyte {
            "é".repeat(600) // 600 chars, 1,200 UTF-8 bytes
        } else {
            "a".repeat(1_000) // 1,000 chars, 1,000 UTF-8 bytes
        };
        for i in 0..attr_count {
            ctx.insert(format!("k_{i:02}"), chunk.clone());
        }

        let err = normalize_context(&ctx)
            .expect_err("context exceeding 32 KiB payload budget must be rejected");
        prop_assert_eq!(err.message(), expected_payload_too_large_message());
    }

    /// 3c. Exact 32 KiB boundary property: payloads landing across `32_740..=32_800` bytes
    ///     (mixing JSON escapes, control chars, multibyte UTF-8, and edge floats) must be
    ///     accepted iff `js_json_utf8_bytes(&ctx) <= MAX_CONTEXT_PAYLOAD_BYTES`.
    #[test]
    fn context_exact_32kib_boundary_matches_js_json_utf8_bytes(
        target_bytes in prop_oneof![
            3 => 32_766_usize..=32_770_usize,
            2 => 32_740_usize..=32_800_usize,
        ],
        with_targeting_key in any::<bool>(),
        edge_float in arb_finite_edge_float(),
        edge_int in prop::sample::select(vec![
            0_i64,
            -1_i64,
            42_i64,
            9_007_199_254_740_991_i64,
            -9_007_199_254_740_991_i64,
            i64::MAX,
            i64::MIN,
        ]),
        escape_repeats in 1_usize..=12_usize,
        utf8_repeats in 1_usize..=12_usize,
        pad_style in 0_u8..4_u8,
    ) {
        let mut ctx = EvaluationContext::new();
        if with_targeting_key {
            ctx.set_targeting_key("user-\"edge\"-🚀");
        }
        ctx.insert(
            "esc",
            "\"\\\n\r\t\u{0008}\u{000C}\u{0001}\u{001F}".repeat(escape_repeats),
        );
        ctx.insert("utf8", "é日🚀".repeat(utf8_repeats));
        ctx.insert("flt", edge_float);
        ctx.insert("int", edge_int);

        let base_bytes = js_json_utf8_bytes(&ctx).expect("finite boundary context has byte length");
        prop_assert!(base_bytes + 64 < target_bytes);

        let mut remaining = target_bytes - base_bytes;
        let mut pad_idx = 0_usize;
        // Each `"p_N":"<chunk>"` adds `,` (1) + `"p_N"` (5) + `:` (1) + `""` (2) + chunk_js_bytes = 9 + chunk_js_bytes.
        let (chunk_str, chunk_js_bytes) = match pad_style {
            0 => ("a".repeat(8_000), 8_000_usize),
            1 => ("é".repeat(4_000), 8_000_usize),          // 2 UTF-8 bytes per char
            2 => ("🚀".repeat(2_000), 8_000_usize),         // 4 UTF-8 bytes per char
            _ => ("\"\u{0001}".repeat(1_000), 8_000_usize), // 2 + 6 = 8 JSON bytes per pair
        };
        while remaining > chunk_js_bytes + 18 {
            ctx.insert(format!("p_{pad_idx}"), chunk_str.clone());
            remaining -= 9 + chunk_js_bytes;
            pad_idx += 1;
        }

        // Add exact-length tail attribute `"p_z"` (key overhead = 9 bytes: `,"p_z":""`).
        prop_assert!(remaining >= 9);
        let tail_len = remaining - 9;
        ctx.insert("p_z", "x".repeat(tail_len));

        let actual_bytes = js_json_utf8_bytes(&ctx).expect("padded context has byte length");
        prop_assert_eq!(actual_bytes, target_bytes);

        let res = normalize_context(&ctx);
        prop_assert_eq!(
            res.is_ok(),
            actual_bytes <= MAX_CONTEXT_PAYLOAD_BYTES,
            "32 KiB boundary mismatch at {} bytes (limit {}): {:?}",
            actual_bytes,
            MAX_CONTEXT_PAYLOAD_BYTES,
            res
        );
        if let Err(err) = res {
            prop_assert_eq!(err.message(), expected_payload_too_large_message());
        }
    }

    /// 4. `EvaluationCache` exact LRU eviction, positive-hit, TTL expiration, and `clear()`
    ///    shadow-model equivalence under random operation sequences driven by `ManualClock`.
    #[test]
    fn evaluation_cache_capacity_and_ttl_invariants(
        max_entries in 0_usize..=16_usize,
        ttl_millis in 0_u64..=2_000_u64,
        ops in prop::collection::vec(arb_cache_op(), 1..80),
    ) {
        let ttl = Duration::from_millis(ttl_millis);
        let mut cache: EvaluationCache<u8, u64> = EvaluationCache::new(max_entries, ttl);
        let clock = ManualClock::at_epoch(1_700_000_000);
        let origin = clock.now();

        // Exact LRU + TTL shadow model: front = MRU, back = LRU.
        let mut model: VecDeque<CacheModelEntry> = VecDeque::new();

        for op in ops {
            let now = clock.now().saturating_duration_since(origin);
            match op {
                CacheOp::Insert { key, value } => {
                    cache.insert(key, value, now);
                    if max_entries > 0 && !ttl.is_zero() {
                        let expires_at = now.saturating_add(ttl);
                        if let Some(pos) = model.iter().position(|e| e.key == key) {
                            let _ = model.remove(pos);
                        } else if model.len() >= max_entries {
                            if model.back().is_some_and(|e| now >= e.expires_at) {
                                let _ = model.pop_back();
                            }
                            if model.len() >= max_entries {
                                model.retain(|e| now < e.expires_at);
                            }
                            while model.len() >= max_entries {
                                let _ = model.pop_back();
                            }
                        }
                        model.push_front(CacheModelEntry {
                            key,
                            value,
                            expires_at,
                        });

                        // Positive hit check: an Insert followed immediately by Get at the
                        // same `now` MUST return `Some(value)` (and touching MRU head keeps
                        // LRU order unchanged).
                        prop_assert_eq!(
                            cache.get(&key, now).copied(),
                            Some(value),
                            "cache must return freshly inserted value for key {} at now={:?}",
                            key,
                            now
                        );
                    } else {
                        prop_assert_eq!(cache.get(&key, now), None);
                    }
                }
                CacheOp::Get { key } => {
                    let actual = cache.get(&key, now).copied();
                    let expected = if let Some(pos) = model.iter().position(|e| e.key == key) {
                        if let Some(entry) = model.remove(pos) {
                            if now >= entry.expires_at {
                                None
                            } else {
                                model.push_front(entry);
                                Some(entry.value)
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    prop_assert_eq!(
                        actual,
                        expected,
                        "LRU+TTL shadow model mismatch on Get({}) at now={:?}",
                        key,
                        now
                    );
                }
                CacheOp::Remove { key } => {
                    let actual = cache.remove(&key);
                    let expected = model
                        .iter()
                        .position(|e| e.key == key)
                        .and_then(|pos| model.remove(pos))
                        .map(|e| e.value);
                    prop_assert_eq!(actual, expected);
                }
                CacheOp::PruneExpired => {
                    let actual_removed = cache.prune_expired(now);
                    let before = model.len();
                    model.retain(|e| now < e.expires_at);
                    let expected_removed = before - model.len();
                    prop_assert_eq!(actual_removed, expected_removed);
                }
                CacheOp::Clear => {
                    cache.clear();
                    model.clear();
                    prop_assert!(cache.is_empty());
                    prop_assert_eq!(cache.len(), 0);
                }
                CacheOp::AdvanceMillis(ms) => {
                    clock.advance(Duration::from_millis(ms));
                }
            }

            // Exact entry count and capacity invariants must ALWAYS hold after every operation.
            prop_assert_eq!(cache.len(), model.len());
            prop_assert!(
                cache.len() <= max_entries,
                "cache length {} exceeded max_entries {}",
                cache.len(),
                max_entries
            );
            if max_entries == 0 || ttl.is_zero() {
                prop_assert!(cache.is_empty());
            }
        }
    }

    /// 5. `ClientStreamState` random event sequence safety invariants, including explicit
    ///    stale-event rejection (zero state change + zero effects) and non-overlapping
    ///    `FetchBulk` enforcement.
    #[test]
    fn client_stream_state_random_sequence_invariants(
        sse_enabled in any::<bool>(),
        poll_enabled in any::<bool>(),
        actions in prop::collection::vec(arb_stream_action(), 1..60),
    ) {
        let retry = RetryPolicy::default();
        let sse_retry = RetryPolicy::default();
        let poll_interval = poll_enabled.then_some(Duration::from_secs(30));
        let mut state = ClientStreamState::new(retry, sse_retry)
            .with_sse_enabled(sse_enabled)
            .with_poll_interval(poll_interval);

        let stream_url = Url::parse("https://api.cloudflare.com/client/v4/configuration-events")
            .expect("valid test stream URL");
        let mut ctx_counter = 0_u64;
        let clock = ManualClock::default();

        for action in &actions {
            clock.advance(Duration::from_secs(45));
            let now = clock.now().into_std();
            let pre_state = state.clone();
            let pre_phase = state.phase();
            let pre_paused = state.is_paused();
            let pre_sse_state = state.sse_state();
            let pre_sse_enabled = state.sse_enabled();
            let pre_gen = state.generation();
            let pre_ctx_rev = state.context_revision();
            let pre_conn_id = state.active_sse_connection_id();
            let pre_in_flight = state.refresh_in_flight();
            let is_resume = matches!(action, StreamAction::Resume);
            let is_reconnect_timer = matches!(action, StreamAction::ReconnectTimerFired);

            let event = build_stream_event(action, &state, &mut ctx_counter, &stream_url, now);
            let is_stale_event = match &event {
                ClientStreamEvent::BulkFetchSucceeded { generation, .. }
                | ClientStreamEvent::BulkFetchNotModified { generation, .. }
                | ClientStreamEvent::BulkFetchFailed { generation, .. } => *generation < pre_gen,
                ClientStreamEvent::SseConnected { connection_id }
                | ClientStreamEvent::SseHintReceived { connection_id, .. }
                | ClientStreamEvent::SseDeleted { connection_id }
                | ClientStreamEvent::SseDisconnected { connection_id, .. } => {
                    *connection_id != pre_conn_id
                }
                _ => false,
            };
            let completes_in_flight = pre_in_flight
                && matches!(
                    &event,
                    ClientStreamEvent::BulkFetchSucceeded { generation, .. }
                        | ClientStreamEvent::BulkFetchNotModified { generation, .. }
                        | ClientStreamEvent::BulkFetchFailed { generation, .. }
                        if *generation == pre_gen
                );

            let (next, effects) = state.transition(event);

            // Genuinely stale bulk/SSE events MUST NOT alter state and MUST emit zero effects.
            if is_stale_event {
                prop_assert_eq!(
                    &next,
                    &pre_state,
                    "stale event must leave ClientStreamState completely unchanged"
                );
                prop_assert!(
                    effects.is_empty(),
                    "stale event must emit zero effects, got {effects:?}"
                );
            }

            // Monotonicity of generation and SSE connection IDs.
            prop_assert!(next.generation() >= pre_gen);
            prop_assert!(next.active_sse_connection_id() >= pre_conn_id);

            // Shutdown is strictly absorbing: no state change and zero effects.
            if pre_phase == ClientStreamPhase::ShutDown {
                prop_assert_eq!(&next, &pre_state);
                prop_assert_eq!(next.phase(), ClientStreamPhase::ShutDown);
                prop_assert_eq!(next.sse_state(), SseConnectionState::Stopped);
                prop_assert!(!next.refresh_in_flight());
                prop_assert!(effects.is_empty());
            }

            // Fatal can only stay Fatal or transition to ShutDown, never resuming traffic.
            if pre_phase == ClientStreamPhase::Fatal {
                prop_assert!(matches!(
                    next.phase(),
                    ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
                ));
                prop_assert!(next.is_auth_stopped());
                prop_assert_eq!(next.sse_state(), SseConnectionState::Stopped);
                for effect in &effects {
                    prop_assert!(
                        !matches!(
                            effect,
                            ClientStreamEffect::FetchBulk { .. }
                                | ClientStreamEffect::ConnectSse { .. }
                        ),
                        "fatal state must never emit FetchBulk or ConnectSse: {effect:?}"
                    );
                }
            }

            // SSE disabled mode must NEVER request SSE discovery or open SSE streams.
            if !pre_sse_enabled {
                prop_assert!(!next.sse_enabled());
                prop_assert_eq!(next.sse_state(), SseConnectionState::Stopped);
            }

            let mut fetch_bulk_count = 0_usize;
            for effect in &effects {
                match effect {
                    ClientStreamEffect::FetchBulk {
                        generation,
                        context_rev,
                        if_none_match,
                        flag_config_etag,
                        request_event_stream,
                    } => {
                        fetch_bulk_count += 1;
                        prop_assert!(next.refresh_in_flight());
                        prop_assert!(
                            *generation > pre_gen,
                            "FetchBulk must strictly advance generation ({generation:?} <= {pre_gen:?})"
                        );
                        if pre_in_flight {
                            prop_assert!(
                                !(*generation == pre_gen && *context_rev == pre_ctx_rev),
                                "must never launch a second FetchBulk for the same generation and context while refresh_in_flight() is true"
                            );
                        }

                        // Flagship protocol rule: hinted refresh or SSE discovery must not
                        // attach If-None-Match (which would allow a 304 without ticket/body).
                        if flag_config_etag.is_some() || *request_event_stream {
                            prop_assert!(
                                if_none_match.is_none(),
                                "FetchBulk with hint or SSE discovery must not carry If-None-Match"
                            );
                        }

                        if *request_event_stream {
                            prop_assert!(next.sse_enabled());
                            prop_assert!(!next.is_paused());
                            prop_assert_ne!(next.sse_state(), SseConnectionState::Backoff);
                            prop_assert_ne!(next.sse_state(), SseConnectionState::Connected);
                            prop_assert_ne!(next.sse_state(), SseConnectionState::Connecting);
                            prop_assert_ne!(next.phase(), ClientStreamPhase::Fatal);
                            prop_assert_ne!(next.phase(), ClientStreamPhase::ShutDown);
                            prop_assert!(
                                !pre_paused || is_resume,
                                "must never request SSE discovery while paused"
                            );
                            prop_assert!(
                                pre_sse_state != SseConnectionState::Backoff || is_reconnect_timer,
                                "must never request SSE discovery during Backoff"
                            );
                        }
                    }
                    ClientStreamEffect::ConnectSse { .. } => {
                        prop_assert!(pre_sse_enabled);
                        prop_assert!(!pre_paused);
                        prop_assert_eq!(pre_sse_state, SseConnectionState::Disconnected);
                        prop_assert_eq!(next.sse_state(), SseConnectionState::Connecting);
                    }
                    _ => {}
                }
            }

            // Never launch an overlapping FetchBulk while one is already in flight unless
            // this transition completed the active in-flight fetch.
            if pre_in_flight && !completes_in_flight {
                prop_assert_eq!(
                    fetch_bulk_count,
                    0,
                    "must never launch an overlapping FetchBulk while refresh_in_flight() is true"
                );
            }

            // At most one FetchBulk is launched per transition.
            prop_assert!(fetch_bulk_count <= 1);

            state = next;
        }

        // Explicitly verify Shutdown transitions cleanly and absorbs any follow-up event.
        let (shut_down, _) = state.transition(ClientStreamEvent::Shutdown);
        prop_assert_eq!(shut_down.phase(), ClientStreamPhase::ShutDown);
        prop_assert_eq!(shut_down.sse_state(), SseConnectionState::Stopped);
        let (still_down, after_effects) = shut_down.transition(ClientStreamEvent::Start);
        prop_assert_eq!(still_down.phase(), ClientStreamPhase::ShutDown);
        prop_assert!(after_effects.is_empty());
    }
}
