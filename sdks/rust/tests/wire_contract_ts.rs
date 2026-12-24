#![forbid(unsafe_code)]
//! Recorded-fixture HTTP wire-contract tests for `cloudflare_flagship::proto`.
//!
//! Covers:
//! 1. Request serialization and validation for `GET /evaluate`, `POST /evaluate`,
//!    `POST /ofrep/v1/evaluate/flags`, and `POST /ofrep/v1/evaluate/flags/{key}`,
//!    including context limits, `GET` query coercion vs. `POST` promotion, and
//!    rejection of invalid contexts and flag keys.
//! 2. `ConfigVersion` and `EventTicket` validation for canonical and opaque
//!    URL-safe tokens, rejecting empty strings, control characters, and whitespace.
//! 3. Response decoding for single and bulk OFREP evaluation (`200 OK`,
//!    `304 Not Modified`, `ETag`, `metadata.version`, `eventStreams`, `DISABLED`
//!    omission of `value`/`variant`, per-flag errors, non-scalar metadata
//!    passthrough, and `400`/`401`/`403`/`404`/`429`/`500`/`503` errors).
//! 4. SSE configuration-event handshake (`GET .../configuration-events?ticket=...`,
//!    `Accept: text/event-stream`, credential stripping, status classification)
//!    and WHATWG SSE stream framing (`: connected`, `: keepalive`, versioned,
//!    versionless, opaque, unparseable-etag graceful fallback, and `deleted`).
//!
//! All expected wire payloads are committed in `spec/fixtures/wire_contract.json`
//! so this suite runs standalone with zero skipped tests.

use std::collections::BTreeMap;
use std::time::Duration;

use cloudflare_flagship::eval::Value;
use cloudflare_flagship::openfeature::{ContextValue, EvaluationContext, Timestamp};
use cloudflare_flagship::proto::context::validate_context_view;
use cloudflare_flagship::proto::{
    AccountId, ApiPathStyle, AppId, CodecError, ConfigStreamEvent, ConfigVersion, EndpointBase,
    Etag, EventTicket, MAX_CONTEXT_ATTRIBUTES, MAX_CONTEXT_DEPTH, MAX_CONTEXT_KEY_LEN,
    MAX_CONTEXT_NODES, MAX_CONTEXT_PAYLOAD_BYTES, MAX_FLAG_KEY_LEN, OfrepBulkRequestParams,
    OfrepBulkResponse, OfrepFlagOutcome, RequestOptions, SseConnectOutcome, SseFrame, SseParser,
    build_evaluate_get_request, build_evaluate_request, build_ofrep_bulk_request,
    build_ofrep_single_request, build_sse_connect_request, classify_sse_connect_response,
    normalize_context, parse_base_url, parse_configuration_event, parse_ofrep_bulk_response,
    parse_ofrep_single_response,
};
use http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use url::Url;

const WIRE_CONTRACT_FIXTURE: &str = include_str!("../spec/fixtures/wire_contract.json");
const NOW_EPOCH_SECS: u64 = 1_700_000_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireContractSuite {
    version: u64,
    account_tag: String,
    app_id: String,
    canonical_version_1: String,
    canonical_version_2: String,
    opaque_version: String,
    canonical_ticket: String,
    opaque_ticket: String,
    context_limits: ContextLimitsFixture,
    valid_requests: Vec<ValidRequestFixture>,
    invalid_flag_keys: Vec<String>,
    whitespace_padded_flag_key: String,
    version_validation: TokenValidationFixture,
    ticket_validation: TokenValidationFixture,
    ofrep_bulk: OfrepBulkFixtures,
    ofrep_single: OfrepSingleFixtures,
    ofrep_errors: Vec<OfrepErrorFixture>,
    sse_handshake_responses: Vec<SseHandshakeFixture>,
    sse_streams: SseStreamsFixture,
}

#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextLimitsFixture {
    max_attributes: usize,
    max_key_utf16_len: usize,
    max_depth: usize,
    max_nodes: usize,
    max_payload_bytes: usize,
    max_evaluate_get_url_bytes: usize,
    max_flag_key_len: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidRequestFixture {
    name: String,
    flag_key: String,
    transport_mode: String,
    targeting_key: Option<String>,
    attributes: BTreeMap<String, ContextAttrSpec>,
    expected_context: BTreeMap<String, JsonValue>,
    expected_evaluate_post_body: JsonValue,
    expected_ofrep_post_body: JsonValue,
    expected_get_query_params: Option<Vec<(String, String)>>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ContextAttrSpec {
    Null,
    Bool {
        value: bool,
    },
    Int {
        value: i64,
    },
    Float {
        value: f64,
    },
    String {
        value: String,
    },
    Datetime {
        #[serde(default)]
        rfc3339: Option<String>,
        #[serde(default)]
        secs: Option<i64>,
        #[serde(default)]
        nanos: Option<u32>,
    },
    Json {
        value: JsonValue,
    },
}

#[derive(Deserialize)]
struct TokenValidationFixture {
    valid: Vec<String>,
    invalid: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfrepBulkFixtures {
    canonical_ok: RecordedBulkOk,
    opaque_version_and_ticket_ok: RecordedBulkOk,
    not_modified: RecordedNotModified,
}

#[derive(Deserialize)]
struct RecordedBulkOk {
    status: u16,
    etag: String,
    headers: BTreeMap<String, String>,
    body: JsonValue,
}

#[derive(Deserialize)]
struct RecordedNotModified {
    status: u16,
    etag: String,
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct OfrepSingleFixtures {
    success: RecordedSingleOk,
    disabled: RecordedSingleOk,
}

#[derive(Deserialize)]
struct RecordedSingleOk {
    status: u16,
    body: JsonValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfrepErrorFixture {
    name: String,
    status: u16,
    headers: BTreeMap<String, String>,
    body: JsonValue,
    expected_kind: String,
    #[serde(default)]
    expected_error_code: Option<String>,
    expected_retryable: bool,
    #[serde(default)]
    expected_retry_after_secs: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseHandshakeFixture {
    name: String,
    status: u16,
    headers: BTreeMap<String, String>,
    expected_outcome: String,
    #[serde(default)]
    expected_retry_after_secs: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseStreamsFixture {
    canonical_recorded_wire: String,
    canonical_expected_events: Vec<ExpectedStreamEvent>,
    extended_wire: String,
    extended_expected_events: Vec<ExpectedStreamEvent>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExpectedStreamEvent {
    Changed {
        version: Option<String>,
    },
    Deleted,
    Heartbeat,
    #[serde(rename_all = "camelCase")]
    Unknown {
        event_type: String,
    },
}

fn load_suite() -> Result<WireContractSuite, String> {
    let suite: WireContractSuite =
        serde_json::from_str(WIRE_CONTRACT_FIXTURE).map_err(|e| format!("parse fixture: {e}"))?;
    if suite.version != 1 {
        return Err(format!("unexpected fixture version: {}", suite.version));
    }
    Ok(suite)
}

fn endpoint_for(suite: &WireContractSuite) -> Result<EndpointBase, String> {
    let base = parse_base_url("https://api.cloudflare.com", false)
        .map_err(|e| format!("base url: {e}"))?;
    let account = AccountId::new(&suite.account_tag).map_err(|e| format!("account: {e}"))?;
    let app = AppId::new(&suite.app_id).map_err(|e| format!("app: {e}"))?;
    Ok(EndpointBase::new(base, account, app).with_path_style(ApiPathStyle::DataPlaneV1))
}

fn build_context_from_fixture(fixture: &ValidRequestFixture) -> Result<EvaluationContext, String> {
    let mut ctx = EvaluationContext::new();
    if let Some(tk) = &fixture.targeting_key {
        ctx = ctx.with_targeting_key(tk.clone());
    }
    for (key, spec) in &fixture.attributes {
        let val = match spec {
            ContextAttrSpec::Null => ContextValue::Null,
            ContextAttrSpec::Bool { value } => ContextValue::Bool(*value),
            ContextAttrSpec::Int { value } => ContextValue::Int(*value),
            ContextAttrSpec::Float { value } => ContextValue::Float(*value),
            ContextAttrSpec::String { value } => ContextValue::String(value.clone()),
            ContextAttrSpec::Datetime {
                rfc3339,
                secs,
                nanos,
            } => {
                let ts = if let Some(raw) = rfc3339 {
                    Timestamp::parse_rfc3339(raw)
                        .map_err(|e| format!("{}: parse timestamp {raw}: {e}", fixture.name))?
                } else {
                    let s = secs.ok_or_else(|| format!("{}: missing secs", fixture.name))?;
                    let n = nanos.ok_or_else(|| format!("{}: missing nanos", fixture.name))?;
                    Timestamp::new(s, n).map_err(|e| {
                        format!("{}: invalid timestamp ({s}, {n}): {e}", fixture.name)
                    })?
                };
                ContextValue::DateTime(ts)
            }
            ContextAttrSpec::Json { value } => ContextValue::from(Value::from(value.clone())),
        };
        ctx = ctx.with(key.clone(), val);
    }
    Ok(ctx)
}

fn build_nested_object_to_depth(depth: usize) -> ContextValue {
    let mut current = ContextValue::String("leaf".to_owned());
    for _ in 1..depth {
        let mut map = BTreeMap::new();
        map.insert("n".to_owned(), current);
        current = ContextValue::Object(map);
    }
    current
}

fn build_nested_array_to_depth(depth: usize) -> ContextValue {
    let mut current = ContextValue::Int(7);
    for _ in 1..depth {
        current = ContextValue::Array(vec![current]);
    }
    current
}

fn build_http_response(
    status: u16,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) -> Result<Response<Vec<u8>>, String> {
    let status_code =
        StatusCode::from_u16(status).map_err(|e| format!("invalid status {status}: {e}"))?;
    let mut builder = Response::builder().status(status_code);
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
        .body(body)
        .map_err(|e| format!("build http response: {e}"))
}

fn to_header_map(headers: &BTreeMap<String, String>) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let hn = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| format!("invalid header name {k}: {e}"))?;
        let hv = HeaderValue::from_str(v).map_err(|e| format!("invalid header value {v}: {e}"))?;
        map.insert(hn, hv);
    }
    Ok(map)
}

fn parse_sse_with_chunk_size(
    wire: &[u8],
    chunk_size: usize,
) -> Result<(Vec<SseFrame>, bool), String> {
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    let mut saw_activity = false;
    for chunk in wire.chunks(chunk_size) {
        let out = parser
            .feed(chunk)
            .map_err(|err| format!("SseParser::feed failed: {err:?}"))?;
        saw_activity |= out.saw_activity;
        frames.extend(out.frames);
    }
    parser.finish();
    Ok((frames, saw_activity))
}

fn expected_stream_events(items: &[ExpectedStreamEvent]) -> Result<Vec<ConfigStreamEvent>, String> {
    items
        .iter()
        .map(|item| match item {
            ExpectedStreamEvent::Changed { version } => {
                let ver = match version {
                    Some(raw) => Some(
                        ConfigVersion::new(raw)
                            .map_err(|e| format!("invalid expected version {raw}: {e}"))?,
                    ),
                    None => None,
                };
                Ok(ConfigStreamEvent::Changed { version: ver })
            }
            ExpectedStreamEvent::Deleted => Ok(ConfigStreamEvent::Deleted),
            ExpectedStreamEvent::Heartbeat => Ok(ConfigStreamEvent::Heartbeat),
            ExpectedStreamEvent::Unknown { event_type } => Ok(ConfigStreamEvent::Unknown {
                event_type: event_type.clone(),
            }),
        })
        .collect()
}

fn assert_valid_request_fixture(
    endpoint: &EndpointBase,
    opts: &RequestOptions,
    max_get_url_bytes: usize,
    case: &ValidRequestFixture,
) -> Result<(), String> {
    let ctx = build_context_from_fixture(case)?;
    validate_context_view(ctx.as_view()).map_err(|e| {
        format!(
            "{}: validate_context_view rejected valid context: {e}",
            case.name
        )
    })?;
    let normalized = normalize_context(&ctx)
        .map_err(|e| format!("{}: normalize_context failed: {e}", case.name))?;
    assert_eq!(
        normalized.values(),
        &case.expected_context,
        "{}: normalized context mismatch",
        case.name
    );

    let expect_post_by_value = case.transport_mode == "post_by_value";
    assert_eq!(
        normalized.requires_post(),
        expect_post_by_value,
        "{}: requires_post mismatch",
        case.name
    );

    let eval_post = build_evaluate_request(endpoint, &case.flag_key, &normalized, opts)
        .map_err(|e| format!("{}: build_evaluate_request: {e}", case.name))?;
    let eval_post_json: JsonValue = serde_json::from_slice(eval_post.body())
        .map_err(|e| format!("{}: parse eval POST body: {e}", case.name))?;
    assert_eq!(
        eval_post_json, case.expected_evaluate_post_body,
        "{}: POST /evaluate body mismatch",
        case.name
    );

    let ofrep_single = build_ofrep_single_request(endpoint, &case.flag_key, &normalized, opts)
        .map_err(|e| format!("{}: build_ofrep_single_request: {e}", case.name))?;
    let ofrep_single_json: JsonValue = serde_json::from_slice(ofrep_single.body())
        .map_err(|e| format!("{}: parse OFREP single body: {e}", case.name))?;
    assert_eq!(
        ofrep_single_json, case.expected_ofrep_post_body,
        "{}: OFREP single body mismatch",
        case.name
    );

    let ofrep_bulk = build_ofrep_bulk_request(
        endpoint,
        &normalized,
        &OfrepBulkRequestParams::default(),
        opts,
    )
    .map_err(|e| format!("{}: build_ofrep_bulk_request: {e}", case.name))?;
    let ofrep_bulk_json: JsonValue = serde_json::from_slice(ofrep_bulk.body())
        .map_err(|e| format!("{}: parse OFREP bulk body: {e}", case.name))?;
    assert_eq!(
        ofrep_bulk_json, case.expected_ofrep_post_body,
        "{}: OFREP bulk body mismatch",
        case.name
    );

    if let Some(expected_pairs) = &case.expected_get_query_params {
        let get_req = build_evaluate_get_request(endpoint, &case.flag_key, &normalized, opts)
            .map_err(|e| format!("{}: build_evaluate_get_request: {e}", case.name))?;
        let uri_str = get_req.uri().to_string();
        assert!(
            uri_str.len() <= max_get_url_bytes,
            "{}: GET-safe URI exceeded limit",
            case.name
        );
        let parsed_url =
            Url::parse(&uri_str).map_err(|e| format!("{}: parse GET url: {e}", case.name))?;
        let actual_pairs: Vec<(String, String)> = parsed_url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            &actual_pairs, expected_pairs,
            "{}: GET /evaluate query params mismatch",
            case.name
        );
    } else {
        assert!(
            build_evaluate_get_request(endpoint, &case.flag_key, &normalized, opts).is_err(),
            "{}: POST-promoted context must fail build_evaluate_get_request",
            case.name
        );
    }

    Ok(())
}

fn assert_valid_boundary_contexts(
    endpoint: &EndpointBase,
    opts: &RequestOptions,
    max_get_url_bytes: usize,
) -> Result<(), String> {
    let mut ctx_max_attrs = EvaluationContext::new();
    for i in 0..MAX_CONTEXT_ATTRIBUTES {
        ctx_max_attrs = ctx_max_attrs.with(format!("k{i:03}"), i64::try_from(i).unwrap_or(0));
    }

    let ctx_max_keys = EvaluationContext::new()
        .with("a".repeat(MAX_CONTEXT_KEY_LEN), "ascii256")
        .with("🚀".repeat(MAX_CONTEXT_KEY_LEN / 2), "emoji128_utf16_256");

    let ctx_max_depth = EvaluationContext::new()
        .with("deep_obj", build_nested_object_to_depth(MAX_CONTEXT_DEPTH))
        .with("deep_arr", build_nested_array_to_depth(MAX_CONTEXT_DEPTH));

    let ctx_max_nodes = EvaluationContext::new().with(
        "a",
        ContextValue::Array(vec![ContextValue::Int(0); MAX_CONTEXT_NODES - 1]),
    );

    let ctx_32k_ascii =
        EvaluationContext::new().with("p", "x".repeat(MAX_CONTEXT_PAYLOAD_BYTES - 8));
    let ctx_32k_utf8 =
        EvaluationContext::new().with("p", "日".repeat((MAX_CONTEXT_PAYLOAD_BYTES - 8) / 3));

    for (label, ctx, expect_post_by_value, expect_over_get_url_limit) in [
        ("boundary_max_attrs", ctx_max_attrs, false, false),
        ("boundary_max_utf16_keys", ctx_max_keys, false, false),
        ("boundary_max_depth", ctx_max_depth, true, false),
        ("boundary_max_nodes", ctx_max_nodes, true, false),
        ("boundary_32kib_ascii", ctx_32k_ascii, false, true),
        ("boundary_32kib_utf8", ctx_32k_utf8, false, true),
    ] {
        validate_context_view(ctx.as_view())
            .map_err(|e| format!("{label}: validate_context_view failed: {e}"))?;
        let normalized = normalize_context(&ctx)
            .map_err(|e| format!("{label}: normalize_context failed: {e}"))?;
        assert_eq!(
            normalized.requires_post(),
            expect_post_by_value,
            "{label}: requires_post mismatch"
        );
        let _ = build_evaluate_request(endpoint, "flag_bound", &normalized, opts)
            .map_err(|e| format!("{label}: build_evaluate_request failed: {e}"))?;
        let _ = build_ofrep_bulk_request(
            endpoint,
            &normalized,
            &OfrepBulkRequestParams::default(),
            opts,
        )
        .map_err(|e| format!("{label}: build_ofrep_bulk_request failed: {e}"))?;

        if expect_over_get_url_limit {
            let mut candidate_url = endpoint.endpoint_url("evaluate");
            let pairs = normalized
                .query_pairs("flag_bound")
                .map_err(|e| format!("{label}: query_pairs failed: {e}"))?;
            candidate_url.query_pairs_mut().extend_pairs(pairs);
            assert!(
                candidate_url.as_str().len() > max_get_url_bytes,
                "{label}: expected GET candidate URL > {max_get_url_bytes} bytes"
            );
        }
    }

    Ok(())
}

fn assert_canonical_bulk_flags(flags: &[OfrepFlagOutcome]) -> Result<(), String> {
    assert_eq!(flags.len(), 7);
    let by_key: BTreeMap<String, &OfrepFlagOutcome> = flags
        .iter()
        .map(|item| {
            let key = match item {
                OfrepFlagOutcome::Success(ok) => ok.key.clone(),
                OfrepFlagOutcome::Error(err) => err.key.clone().unwrap_or_default(),
            };
            (key, item)
        })
        .collect();

    let get = |k: &str| {
        by_key
            .get(k)
            .copied()
            .ok_or_else(|| format!("missing flag `{k}` in bulk response"))
    };

    match get("flag_static_bool")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "STATIC");
            assert_eq!(ok.value, Some(Value::Bool(true)));
            assert_eq!(ok.variant.as_deref(), Some("on"));
            assert_eq!(ok.metadata.get("owner"), Some(&json!("core")));
            assert_eq!(ok.metadata.get("tier"), Some(&json!(1)));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    match get("flag_targeting")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "TARGETING_MATCH");
            assert_eq!(ok.value, Some(Value::string("enterprise")));
            assert_eq!(ok.variant.as_deref(), Some("pro"));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    match get("flag_default")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "DEFAULT");
            assert_eq!(ok.variant.as_deref(), Some("def"));
            assert!(matches!(ok.value, Some(Value::Object(_))));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    match get("flag_split")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "SPLIT");
            assert_eq!(ok.value, Some(Value::Float(42.5)));
            assert_eq!(ok.variant.as_deref(), Some("v1"));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    match get("flag_disabled")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "DISABLED");
            assert_eq!(ok.value, None, "OFREP DISABLED must omit value");
            assert_eq!(ok.variant, None, "OFREP DISABLED must omit variant");
            assert_eq!(ok.metadata.get("owner"), Some(&json!("ops")));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    match get("flag_broken_variation")? {
        OfrepFlagOutcome::Error(err) => {
            assert_eq!(err.error_code, "PARSE_ERROR");
            assert!(
                err.error_details
                    .as_deref()
                    .is_some_and(|d| d.contains("missing_var"))
            );
        }
        OfrepFlagOutcome::Success(ok) => return Err(format!("expected PARSE_ERROR, got {ok:?}")),
    }
    match get("flag_malformed_meta")? {
        OfrepFlagOutcome::Success(ok) => {
            assert_eq!(ok.reason, "STATIC");
            assert_eq!(ok.value, Some(Value::string("ok")));
            assert_eq!(ok.metadata.get("owner"), Some(&json!("meta-team")));
            assert_eq!(ok.metadata.get("bad_null"), Some(&json!(null)));
            assert_eq!(ok.metadata.get("bad_obj"), Some(&json!({ "x": 1 })));
        }
        OfrepFlagOutcome::Error(err) => return Err(format!("unexpected error: {err:?}")),
    }
    Ok(())
}

fn assert_ofrep_error_fixture(fixture: &OfrepErrorFixture) -> Result<(), String> {
    let body = serde_json::to_vec(&fixture.body)
        .map_err(|e| format!("{}: serialize error body: {e}", fixture.name))?;
    let resp = build_http_response(fixture.status, &fixture.headers, body)?;

    let single_err = parse_ofrep_single_response(&resp, NOW_EPOCH_SECS)
        .err()
        .ok_or_else(|| format!("{}: expected single parse error", fixture.name))?;
    let bulk_err = parse_ofrep_bulk_response(&resp, NOW_EPOCH_SECS)
        .err()
        .ok_or_else(|| format!("{}: expected bulk parse error", fixture.name))?;

    for (surface, err) in [("single", single_err), ("bulk", bulk_err)] {
        assert_eq!(
            err.is_retryable(),
            fixture.expected_retryable,
            "{} ({surface}): retryable mismatch",
            fixture.name
        );
        assert_eq!(
            err.retry_after(),
            fixture.expected_retry_after_secs.map(Duration::from_secs),
            "{} ({surface}): retry_after mismatch",
            fixture.name
        );
        match fixture.expected_kind.as_str() {
            "auth" => match err {
                CodecError::Auth { status, .. } => assert_eq!(status.as_u16(), fixture.status),
                other => {
                    return Err(format!(
                        "{} ({surface}): expected Auth, got {other:?}",
                        fixture.name
                    ));
                }
            },
            "rate_limited" => match err {
                CodecError::RateLimited { retry_after, .. } => {
                    assert_eq!(
                        retry_after,
                        fixture.expected_retry_after_secs.map(Duration::from_secs)
                    );
                }
                other => {
                    return Err(format!(
                        "{} ({surface}): expected RateLimited, got {other:?}",
                        fixture.name
                    ));
                }
            },
            "http_status" => match err {
                CodecError::HttpStatus {
                    status,
                    error_code,
                    retryable,
                    retry_after,
                    ..
                } => {
                    assert_eq!(status.as_u16(), fixture.status);
                    assert_eq!(error_code, fixture.expected_error_code);
                    assert_eq!(retryable, fixture.expected_retryable);
                    assert_eq!(
                        retry_after,
                        fixture.expected_retry_after_secs.map(Duration::from_secs)
                    );
                }
                other => {
                    return Err(format!(
                        "{} ({surface}): expected HttpStatus, got {other:?}",
                        fixture.name
                    ));
                }
            },
            other => return Err(format!("unknown expected_kind {other}")),
        }
    }

    Ok(())
}

fn assert_sse_handshake_fixture(handshake: &SseHandshakeFixture) -> Result<(), String> {
    let status = StatusCode::from_u16(handshake.status)
        .map_err(|e| format!("{}: invalid status: {e}", handshake.name))?;
    let headers = to_header_map(&handshake.headers)?;
    let outcome = classify_sse_connect_response(status, &headers, NOW_EPOCH_SECS);

    match handshake.expected_outcome.as_str() {
        "connected" => assert_eq!(outcome, SseConnectOutcome::Connected, "{}", handshake.name),
        "ticket_rejected" => assert!(
            matches!(outcome, SseConnectOutcome::TicketRejected { .. }),
            "{}: got {outcome:?}",
            handshake.name
        ),
        "notifications_disabled" => assert!(
            matches!(outcome, SseConnectOutcome::NotificationsDisabled { .. }),
            "{}: got {outcome:?}",
            handshake.name
        ),
        "retryable" => assert!(
            matches!(
                outcome,
                SseConnectOutcome::RetryableError {
                    status: s,
                    retry_after,
                    ..
                } if s == status
                    && retry_after == handshake.expected_retry_after_secs.map(Duration::from_secs)
            ),
            "{}: got {outcome:?}",
            handshake.name
        ),
        "non_retryable" => assert!(
            matches!(
                outcome,
                SseConnectOutcome::NonRetryableError { status: s, .. } if s == status
            ),
            "{}: got {outcome:?}",
            handshake.name
        ),
        other => return Err(format!("unknown expected_outcome {other}")),
    }

    Ok(())
}

#[test]
fn valid_evaluate_and_ofrep_request_fixtures() {
    let suite = load_suite().expect("load wire_contract fixture");
    assert_eq!(suite.context_limits.max_attributes, MAX_CONTEXT_ATTRIBUTES);
    assert_eq!(suite.context_limits.max_key_utf16_len, MAX_CONTEXT_KEY_LEN);
    assert_eq!(suite.context_limits.max_depth, MAX_CONTEXT_DEPTH);
    assert_eq!(suite.context_limits.max_nodes, MAX_CONTEXT_NODES);
    assert_eq!(
        suite.context_limits.max_payload_bytes,
        MAX_CONTEXT_PAYLOAD_BYTES
    );
    assert_eq!(suite.context_limits.max_flag_key_len, MAX_FLAG_KEY_LEN);

    let endpoint = endpoint_for(&suite).expect("endpoint");
    let opts = RequestOptions::default();

    for case in &suite.valid_requests {
        assert_valid_request_fixture(
            &endpoint,
            &opts,
            suite.context_limits.max_evaluate_get_url_bytes,
            case,
        )
        .expect("valid request fixture");
    }

    assert_valid_boundary_contexts(
        &endpoint,
        &opts,
        suite.context_limits.max_evaluate_get_url_bytes,
    )
    .expect("valid boundary contexts");
}

#[test]
fn invalid_context_and_flag_key_rejection_fixtures() {
    let suite = load_suite().expect("load wire_contract fixture");
    let mut ctx_over_attrs = EvaluationContext::new();
    for i in 0..=MAX_CONTEXT_ATTRIBUTES {
        ctx_over_attrs = ctx_over_attrs.with(format!("k{i:03}"), 1_i64);
    }

    let invalid_contexts = [
        ("over_max_attributes", ctx_over_attrs),
        (
            "over_max_ascii_key",
            EvaluationContext::new().with("a".repeat(MAX_CONTEXT_KEY_LEN + 1), 1_i64),
        ),
        (
            "over_max_utf16_emoji_key",
            EvaluationContext::new().with("🚀".repeat(MAX_CONTEXT_KEY_LEN / 2 + 1), 1_i64),
        ),
        (
            "empty_top_level_key",
            EvaluationContext::new().with("", 1_i64),
        ),
        (
            "over_max_depth_object",
            EvaluationContext::new().with("d", build_nested_object_to_depth(MAX_CONTEXT_DEPTH + 1)),
        ),
        (
            "over_max_depth_array",
            EvaluationContext::new().with("d", build_nested_array_to_depth(MAX_CONTEXT_DEPTH + 1)),
        ),
        (
            "over_32kib_ascii",
            EvaluationContext::new().with("p", "x".repeat(MAX_CONTEXT_PAYLOAD_BYTES - 7)),
        ),
        (
            "over_32kib_utf8",
            EvaluationContext::new().with(
                "p",
                format!("{}a", "日".repeat((MAX_CONTEXT_PAYLOAD_BYTES - 8) / 3)),
            ),
        ),
        (
            "over_max_nodes",
            EvaluationContext::new().with(
                "a",
                ContextValue::Array(vec![ContextValue::Int(0); MAX_CONTEXT_NODES]),
            ),
        ),
    ];

    for (name, ctx) in &invalid_contexts {
        assert!(
            normalize_context(ctx).is_err(),
            "normalize_context must reject {name}"
        );
        assert!(
            validate_context_view(ctx.as_view()).is_err(),
            "validate_context_view must reject {name}"
        );
    }

    let endpoint = endpoint_for(&suite).expect("endpoint");
    let empty_norm = normalize_context(&EvaluationContext::new()).expect("empty context");
    let opts = RequestOptions::default();

    for bad_key in &suite.invalid_flag_keys {
        assert!(
            build_evaluate_request(&endpoint, bad_key, &empty_norm, &opts).is_err(),
            "build_evaluate_request must reject flagKey {bad_key:?}"
        );
        assert!(
            build_ofrep_single_request(&endpoint, bad_key, &empty_norm, &opts).is_err(),
            "build_ofrep_single_request must reject flagKey {bad_key:?}"
        );
    }
    assert!(
        build_evaluate_request(
            &endpoint,
            &suite.whitespace_padded_flag_key,
            &empty_norm,
            &opts
        )
        .is_err(),
        "SDK must reject whitespace-padded flagKey instead of trimming"
    );
}

#[test]
fn config_version_and_event_ticket_accept_canonical_and_opaque_tokens() {
    let suite = load_suite().expect("load wire_contract fixture");

    for raw in &suite.version_validation.valid {
        let ver = ConfigVersion::new(raw).expect("valid canonical or opaque ConfigVersion");
        assert_eq!(ver.as_str(), raw);
    }
    for raw in &suite.version_validation.invalid {
        assert!(
            ConfigVersion::new(raw).is_err(),
            "ConfigVersion::new must reject invalid token {raw:?}"
        );
    }

    for raw in &suite.ticket_validation.valid {
        let ticket = EventTicket::new(raw).expect("valid canonical or opaque EventTicket");
        assert!(!format!("{ticket:?}").contains(raw.as_str()));
        assert!(!format!("{ticket}").contains(raw.as_str()));
        assert_eq!(ticket.consume(), *raw);
    }
    for raw in &suite.ticket_validation.invalid {
        assert!(
            EventTicket::new(raw).is_err(),
            "EventTicket::new must reject invalid ticket {raw:?}"
        );
    }
}

fn assert_ofrep_bulk_request_shape(
    endpoint: &EndpointBase,
    canonical_version: &str,
) -> Result<(), String> {
    let ctx = EvaluationContext::new()
        .with_targeting_key("ofrep-user-42")
        .with("plan", "pro");
    let norm = normalize_context(&ctx).map_err(|e| format!("normalize: {e}"))?;
    let bulk_req = build_ofrep_bulk_request(
        endpoint,
        &norm,
        &OfrepBulkRequestParams {
            if_none_match: Some(Etag::new("\"prev-etag\"").map_err(|e| format!("etag: {e}"))?),
            flag_config_etag: Some(
                ConfigVersion::new(canonical_version).map_err(|e| format!("v1: {e}"))?,
            ),
            enable_event_stream: true,
        },
        &RequestOptions::default(),
    )
    .map_err(|e| format!("build_ofrep_bulk_request: {e}"))?;

    assert_eq!(bulk_req.method(), http::Method::POST);
    assert!(bulk_req.uri().path().ends_with("/ofrep/v1/evaluate/flags"));
    assert_eq!(
        bulk_req.uri().query(),
        Some(format!("flagConfigEtag={canonical_version}").as_str())
    );
    assert_eq!(
        bulk_req
            .headers()
            .get("flagship-event-stream")
            .and_then(|v| v.to_str().ok()),
        Some("sse")
    );
    assert_eq!(
        bulk_req
            .headers()
            .get("if-none-match")
            .and_then(|v| v.to_str().ok()),
        Some("\"prev-etag\"")
    );
    Ok(())
}

#[test]
fn ofrep_bulk_responses_roundtrip() {
    let suite = load_suite().expect("load wire_contract fixture");
    let endpoint = endpoint_for(&suite).expect("endpoint");
    assert_ofrep_bulk_request_shape(&endpoint, &suite.canonical_version_1)
        .expect("bulk request shape");

    let canonical = &suite.ofrep_bulk.canonical_ok;
    let bulk_http = build_http_response(
        canonical.status,
        &canonical.headers,
        serde_json::to_vec(&canonical.body).expect("serialize bulk body"),
    )
    .expect("bulk http");
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&bulk_http, NOW_EPOCH_SECS).expect("parse canonical bulk")
    else {
        panic!("expected Evaluated bulk payload");
    };
    assert_eq!(
        payload.etag,
        Some(Etag::new(&canonical.etag).expect("etag"))
    );
    assert_eq!(
        payload.version,
        Some(ConfigVersion::new(&suite.canonical_version_1).expect("version"))
    );
    let stream = payload.event_stream.expect("advertised eventStream");
    assert_eq!(
        stream.stream_url.as_str(),
        format!(
            "https://api.cloudflare.com/v1/{}/apps/{}/configuration-events",
            suite.account_tag, suite.app_id
        )
    );
    assert!(stream.stream_url.query().is_none());
    assert_eq!(stream.inactivity_delay, Some(Duration::from_secs(120)));
    assert_eq!(stream.ticket.consume(), suite.canonical_ticket);
    assert_canonical_bulk_flags(&payload.flags).expect("canonical bulk flags");

    let opaque = &suite.ofrep_bulk.opaque_version_and_ticket_ok;
    let opaque_http = build_http_response(
        opaque.status,
        &opaque.headers,
        serde_json::to_vec(&opaque.body).expect("serialize opaque bulk body"),
    )
    .expect("opaque bulk http");
    let OfrepBulkResponse::Evaluated(opaque_payload) =
        parse_ofrep_bulk_response(&opaque_http, NOW_EPOCH_SECS).expect("parse opaque bulk")
    else {
        panic!("expected Evaluated opaque bulk payload");
    };
    assert_eq!(
        opaque_payload.etag,
        Some(Etag::new(&opaque.etag).expect("opaque etag"))
    );
    assert_eq!(
        opaque_payload.version,
        Some(ConfigVersion::new(&suite.opaque_version).expect("opaque version"))
    );
    let opaque_stream = opaque_payload
        .event_stream
        .expect("opaque advertised eventStream");
    assert_eq!(
        opaque_stream.inactivity_delay,
        Some(Duration::from_secs(300))
    );
    assert_eq!(opaque_stream.ticket.consume(), suite.opaque_ticket);

    let nm = &suite.ofrep_bulk.not_modified;
    let nm_http = build_http_response(nm.status, &nm.headers, Vec::new()).expect("304 http");
    match parse_ofrep_bulk_response(&nm_http, NOW_EPOCH_SECS).expect("parse 304") {
        OfrepBulkResponse::NotModified { etag } => {
            assert_eq!(etag, Some(Etag::new(&nm.etag).expect("nm etag")));
        }
        OfrepBulkResponse::Evaluated(_) => panic!("expected NotModified"),
    }
}

#[test]
fn ofrep_single_and_error_responses_roundtrip() {
    let suite = load_suite().expect("load wire_contract fixture");

    let ok_single_http = build_http_response(
        suite.ofrep_single.success.status,
        &BTreeMap::new(),
        serde_json::to_vec(&suite.ofrep_single.success.body).expect("serialize single ok"),
    )
    .expect("single ok http");
    let single_ok =
        parse_ofrep_single_response(&ok_single_http, NOW_EPOCH_SECS).expect("parse single ok");
    assert_eq!(single_ok.key, "flag_targeting");
    assert_eq!(single_ok.reason, "TARGETING_MATCH");
    assert_eq!(single_ok.value, Some(Value::string("enterprise")));
    assert_eq!(single_ok.variant.as_deref(), Some("pro"));

    let dis_single_http = build_http_response(
        suite.ofrep_single.disabled.status,
        &BTreeMap::new(),
        serde_json::to_vec(&suite.ofrep_single.disabled.body).expect("serialize single disabled"),
    )
    .expect("single disabled http");
    let single_disabled = parse_ofrep_single_response(&dis_single_http, NOW_EPOCH_SECS)
        .expect("parse single disabled");
    assert_eq!(single_disabled.key, "flag_disabled");
    assert_eq!(single_disabled.reason, "DISABLED");
    assert_eq!(single_disabled.value, None);
    assert_eq!(single_disabled.variant, None);

    assert!(!suite.ofrep_errors.is_empty());
    for err_case in &suite.ofrep_errors {
        assert_ofrep_error_fixture(err_case).expect("OFREP error fixture");
    }
}

#[test]
fn sse_connect_request_and_handshake_fixtures() {
    let suite = load_suite().expect("load wire_contract fixture");
    let raw_stream_url = Url::parse(&format!(
        "https://api.cloudflare.com/v1/{}/apps/{}/configuration-events?junk=1&foo=bar#frag",
        suite.account_tag, suite.app_id
    ))
    .expect("stream url");

    for raw_ticket in [&suite.canonical_ticket, &suite.opaque_ticket] {
        let ticket = EventTicket::new(raw_ticket).expect("ticket");
        let sse_req = build_sse_connect_request(
            &raw_stream_url,
            ticket,
            false,
            &[
                ("Authorization".to_owned(), "Bearer must-strip".to_owned()),
                ("Cookie".to_owned(), "session=must-strip".to_owned()),
                ("X-Api-Key".to_owned(), "key-must-strip".to_owned()),
                (
                    "CF-Access-Jwt-Assertion".to_owned(),
                    "jwt-must-strip".to_owned(),
                ),
                ("X-Custom-Safe".to_owned(), "keep-me".to_owned()),
            ],
        )
        .expect("build_sse_connect_request");

        assert!(!format!("{sse_req:?}").contains(raw_ticket.as_str()));
        assert!(!format!("{sse_req}").contains(raw_ticket.as_str()));
        assert!(!sse_req.redacted_url().contains(raw_ticket.as_str()));

        let http_req = sse_req.into_http_request();
        assert_eq!(http_req.method(), http::Method::GET);
        assert_eq!(
            http_req.uri().query(),
            Some(format!("ticket={raw_ticket}").as_str())
        );
        assert_eq!(
            http_req
                .headers()
                .get("accept")
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(
            http_req
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            http_req
                .headers()
                .get("x-custom-safe")
                .and_then(|v| v.to_str().ok()),
            Some("keep-me")
        );
        assert!(!http_req.headers().contains_key("authorization"));
        assert!(!http_req.headers().contains_key("cookie"));
        assert!(!http_req.headers().contains_key("x-api-key"));
        assert!(!http_req.headers().contains_key("cf-access-jwt-assertion"));
        assert!(!http_req.headers().contains_key("upgrade"));
    }

    for handshake in &suite.sse_handshake_responses {
        assert_sse_handshake_fixture(handshake).expect("SSE handshake fixture");
    }
}

#[test]
fn sse_event_stream_framing_and_decoding_fixtures() {
    let suite = load_suite().expect("load wire_contract fixture");

    let canonical_wire = suite.sse_streams.canonical_recorded_wire.as_bytes();
    assert!(
        suite
            .sse_streams
            .canonical_recorded_wire
            .starts_with(": connected\n\n: keepalive\n\n")
    );
    let (whole_frames, whole_active) =
        parse_sse_with_chunk_size(canonical_wire, canonical_wire.len()).expect("whole sse");
    let (one_byte_frames, one_byte_active) =
        parse_sse_with_chunk_size(canonical_wire, 1).expect("1-byte sse");
    let (seven_byte_frames, seven_byte_active) =
        parse_sse_with_chunk_size(canonical_wire, 7).expect("7-byte sse");
    assert!(whole_active && one_byte_active && seven_byte_active);
    assert_eq!(whole_frames, one_byte_frames);
    assert_eq!(whole_frames, seven_byte_frames);

    let decoded_canonical: Vec<ConfigStreamEvent> = whole_frames
        .iter()
        .map(|f| parse_configuration_event(f).expect("decode canonical event"))
        .collect();
    let expected_canonical =
        expected_stream_events(&suite.sse_streams.canonical_expected_events).expect("expected");
    assert_eq!(decoded_canonical, expected_canonical);
    let expected_v2 = ConfigVersion::new(&suite.canonical_version_2).expect("v2");
    assert!(decoded_canonical.contains(&ConfigStreamEvent::Changed {
        version: Some(expected_v2)
    }));

    let mut utf8_prefixed = ": 日本語🚀\n\n".as_bytes().to_vec();
    utf8_prefixed.extend_from_slice(canonical_wire);
    let (utf8_1b, _) = parse_sse_with_chunk_size(&utf8_prefixed, 1).expect("utf8 1-byte sse");
    assert_eq!(utf8_1b, whole_frames);

    let extended_wire = suite.sse_streams.extended_wire.as_bytes();
    let (ext_whole, ext_active) =
        parse_sse_with_chunk_size(extended_wire, extended_wire.len()).expect("extended whole");
    let (ext_1b, _) = parse_sse_with_chunk_size(extended_wire, 1).expect("extended 1-byte");
    assert!(ext_active);
    assert_eq!(ext_whole, ext_1b);

    let decoded_extended: Vec<ConfigStreamEvent> = ext_whole
        .iter()
        .map(|f| parse_configuration_event(f).expect("decode extended event"))
        .collect();
    let expected_extended =
        expected_stream_events(&suite.sse_streams.extended_expected_events).expect("expected");
    assert_eq!(decoded_extended, expected_extended);
}
