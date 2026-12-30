//! Comprehensive integration, boundary, chunk-invariance, redaction-canary,
//! randomized state-machine invariant, and cache tests for Milestone 3
//! (`crate::proto` and `crate::cache`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloudflare_flagship::cache::{EvaluationCache, SnapshotStore};
use cloudflare_flagship::eval::Value;
use cloudflare_flagship::openfeature::{ContextValue, EvaluationContext, ProviderEvent};
use cloudflare_flagship::proto::{
    AccountId, ApiPathStyle, AppId, AuthFailurePolicy, ClientStreamEffect, ClientStreamEvent,
    ClientStreamPhase, ClientStreamState, CodecError, ConfigStreamEvent, ConfigVersion,
    DEFAULT_CLIENT_POLL_INTERVAL, DefinitionsRequestParams, DefinitionsResponse, EndpointBase,
    Etag, EventTicket, ExpectedFlagType, MAX_CONTEXT_ATTRIBUTES, MAX_CONTEXT_DEPTH,
    MAX_CONTEXT_KEY_LEN, MAX_CONTEXT_PAYLOAD_BYTES, MAX_DEFINITIONS_BODY_BYTES, MAX_FLAGS_COUNT,
    MAX_RESPONSE_BODY_BYTES, MAX_RETRY_AFTER_CAP, MAX_SSE_EVENT_BYTES, MAX_SSE_LINE_BYTES,
    MIN_SSE_INACTIVITY_DELAY, OfrepBulkRequestParams, OfrepBulkResponse, OfrepFlagOutcome,
    PendingHint, PollingEffect, PollingEvent, PollingFetchOutcome, PollingPhase, PollingState,
    ProviderGeneration, ReconciliationState, RequestOptions, RetryPolicy, Secret,
    SseConnectOutcome, SseConnectionId, SseConnectionState, SseFeedError, SseFrame, SseParseError,
    SseParser, ValidationError, build_definitions_request, build_evaluate_get_request,
    build_evaluate_request, build_ofrep_bulk_request, build_ofrep_single_request,
    build_sse_connect_request, classify_sse_connect_response, escape_path_segment,
    is_retryable_status, merge_request_headers, normalize_context, normalize_map, parse_base_url,
    parse_configuration_event, parse_definitions_response, parse_evaluate_response,
    parse_ofrep_bulk_response, parse_ofrep_single_response, parse_retry_after, sanitize_error_body,
    sanitize_error_message, sanitize_text, sanitize_url_str, types::MAX_CONFIG_VERSION_LEN,
    validate_header_pair,
};
use cloudflare_flagship::runtime::clock::{Clock, ManualClock};
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use url::Url;

const CANARY_TOKEN: &str = "CANARY_TOKEN_9f8a";
/// Realistic 43-character base64url ticket (`^[A-Za-z0-9_-]{43}$`).
const CANARY_TICKET: &str = "CANARY_TICKET_7b2c0123456789abcdef012345678";
const TICKET_1: &str = "ticket_0001_abcdefghijklmnopqrstuvwxyz01234";
const TICKET_2: &str = "ticket_0002_abcdefghijklmnopqrstuvwxyz01234";
const TICKET_3: &str = "ticket_0003_abcdefghijklmnopqrstuvwxyz01234";
const CANARY_CTX: &str = "CANARY_CTX_4d1e";

const SHA256_V1: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SHA256_V2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const SHA256_V3: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA256_V4: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        let Ok(bound) = u64::try_from(upper) else {
            return 0;
        };
        usize::try_from(self.next_u64() % bound).unwrap_or(0)
    }

    fn gen_unit_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        #[allow(clippy::cast_precision_loss)]
        {
            bits as f64 / (1_u64 << 53) as f64
        }
    }
}

fn test_endpoint() -> Result<EndpointBase, Box<dyn std::error::Error>> {
    let base = parse_base_url("https://api.cloudflare.com", false)?;
    let acct = AccountId::new("acct-123")?;
    let app = AppId::new("app-456")?;
    Ok(EndpointBase::new(base, acct, app))
}

// ============================================================================
// 1. Redaction Canary Tests
// ============================================================================

#[test]
fn redaction_canaries_never_leak_through_secret_ticket_sanitizer_or_context() {
    // Secret<String>
    let secret = Secret::new(CANARY_TOKEN.to_owned());
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert_eq!(format!("{secret}"), "[REDACTED]");
    assert!(!format!("{secret:?}").contains(CANARY_TOKEN));
    assert!(!format!("{secret}").contains(CANARY_TOKEN));
    assert_eq!(secret.expose(), CANARY_TOKEN);

    // Move-only EventTicket
    let ticket = EventTicket::new(CANARY_TICKET).unwrap();
    assert_eq!(format!("{ticket:?}"), "[REDACTED]");
    assert_eq!(format!("{ticket}"), "[REDACTED]");
    assert!(!format!("{ticket:?}").contains(CANARY_TICKET));
    assert!(!format!("{ticket}").contains(CANARY_TICKET));
    assert_eq!(ticket.consume(), CANARY_TICKET);

    // Error & log sanitizer
    let dirty = format!(
        "\x1b[31mAuthorization: Bearer {CANARY_TOKEN}\r\nFailed connecting to \
         https://admin:{CANARY_TOKEN}@api.example.com/v1/a/apps/b/configuration-events?ticket={CANARY_TICKET}&mode=sse\x1b[0m\0\u{202e}"
    );
    let sanitized = sanitize_error_message(&dirty);
    assert!(
        !sanitized.contains(CANARY_TOKEN),
        "leaked token: {sanitized}"
    );
    assert!(
        !sanitized.contains(CANARY_TICKET),
        "leaked ticket: {sanitized}"
    );
    assert!(!sanitized.contains('\r'));
    assert!(!sanitized.contains('\n'));
    assert!(!sanitized.contains('\0'));
    assert!(!sanitized.contains('\x1b'));
    assert!(!sanitized.contains('\u{202e}'));
    assert!(sanitized.contains("[REDACTED]"));

    // URL sanitizer
    let url_sanitized = sanitize_url_str(&format!(
        "https://user:{CANARY_TOKEN}@stream.example.com/events?ticket={CANARY_TICKET}#frag"
    ));
    assert!(!url_sanitized.contains(CANARY_TOKEN));
    assert!(!url_sanitized.contains(CANARY_TICKET));
    assert!(!url_sanitized.contains("frag"));

    // Error body sanitizer with JSON errorDetails containing secrets
    let body = format!(
        r#"{{"errorDetails":"upstream rejected Bearer {CANARY_TOKEN} for ?ticket={CANARY_TICKET}\nnext"}}"#
    );
    let body_msg = sanitize_error_body(body.as_bytes()).unwrap();
    assert!(!body_msg.contains(CANARY_TOKEN));
    assert!(!body_msg.contains(CANARY_TICKET));
    assert!(!body_msg.contains('\n'));

    // Context value redaction in NormalizedContext, EvaluationCacheKey, and ContextError
    let valid_ctx = EvaluationContext::new()
        .with_targeting_key(CANARY_CTX)
        .with("secret_field", CANARY_CTX);
    let normalized = normalize_context(&valid_ctx).unwrap();
    assert!(!format!("{normalized:?}").contains(CANARY_CTX));
    assert!(!format!("{normalized:?}").contains("secret_field"));

    let cache_key = normalized
        .cache_key("my-flag", ExpectedFlagType::Bool)
        .unwrap();
    assert!(!format!("{cache_key:?}").contains(CANARY_CTX));
    assert!(!format!("{cache_key}").contains(CANARY_CTX));
    assert!(!format!("{cache_key:?}").contains("my-flag"));

    // ContextError on oversized payload must not leak value contents
    let oversized_str = format!("{}{}", CANARY_CTX, "a".repeat(MAX_CONTEXT_PAYLOAD_BYTES));
    let invalid_ctx = EvaluationContext::new().with("payload", oversized_str);
    let ctx_err = normalize_context(&invalid_ctx).unwrap_err();
    assert!(!ctx_err.to_string().contains(CANARY_CTX));
    assert!(!format!("{ctx_err:?}").contains(CANARY_CTX));

    // CodecError on 401/403 must never leak raw private response body
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let resp = Response::builder()
            .status(status)
            .body(format!(r#"{{"error":"denied {CANARY_TOKEN}"}}"#).into_bytes())
            .unwrap();
        let err = parse_ofrep_bulk_response(&resp, 1_700_000_000).unwrap_err();
        assert!(matches!(err, CodecError::Auth { .. }));
        assert!(!err.to_string().contains(CANARY_TOKEN));
        assert!(!format!("{err:?}").contains(CANARY_TOKEN));
    }
}

// ============================================================================
// 2. Move-Only EventTicket & Newtype Validation Tests
// ============================================================================

#[test]
fn move_only_event_ticket_and_sse_connect_request_redaction() {
    let stream_url = Url::parse(
        "https://api.cloudflare.com/v1/acct/apps/app/configuration-events?extra=dropme&foo=bar",
    )
    .unwrap();
    let ticket = EventTicket::new(TICKET_1).unwrap();
    let extra_headers = vec![
        ("authorization".to_owned(), "Bearer secret".to_owned()),
        ("x-auth-key".to_owned(), "secret-key".to_owned()),
        ("x-auth-email".to_owned(), "ops@example.com".to_owned()),
        ("x-api-key".to_owned(), "api-key-secret".to_owned()),
        ("cookie".to_owned(), "sid=secret".to_owned()),
        ("proxy-authorization".to_owned(), "Basic secret".to_owned()),
        ("cf-access-client-id".to_owned(), "id-secret".to_owned()),
        (
            "cf-access-client-secret".to_owned(),
            "client-secret".to_owned(),
        ),
        ("x-trace-id".to_owned(), "trace-42".to_owned()),
    ];
    let req = build_sse_connect_request(&stream_url, ticket, false, &extra_headers).unwrap();
    assert_eq!(req.method(), Method::GET);
    assert_eq!(
        req.redacted_url(),
        "https://api.cloudflare.com/v1/acct/apps/app/configuration-events?ticket=[REDACTED]"
    );
    // Debug and Display MUST NEVER expose the raw ticket (MF5).
    assert!(!format!("{req:?}").contains(TICKET_1));
    assert!(!format!("{req}").contains(TICKET_1));
    assert!(format!("{req:?}").contains("[REDACTED]"));
    assert_eq!(req.headers()["accept"], "text/event-stream");
    assert_eq!(req.headers()["cache-control"], "no-cache");
    assert_eq!(req.headers()["x-trace-id"], "trace-42");
    // All credential headers stripped (MF5).
    for stripped in [
        "authorization",
        "x-auth-key",
        "x-auth-email",
        "x-api-key",
        "cookie",
        "proxy-authorization",
        "cf-access-client-id",
        "cf-access-client-secret",
    ] {
        assert!(
            !req.headers().contains_key(stripped),
            "credential header {stripped} should have been stripped from SSE request"
        );
    }

    let raw_http = req.into_http_request();
    assert_eq!(
        raw_http.uri().to_string(),
        format!(
            "https://api.cloudflare.com/v1/acct/apps/app/configuration-events?ticket={TICKET_1}"
        )
    );
}

#[test]
fn protocol_newtype_validation_rules() {
    for bad in [
        "",
        "has space",
        "bad\nticket",
        "a&b=1",
        "a?b=1",
        "a#frag",
        "a/b",
        "a%20b",
    ] {
        assert!(
            EventTicket::new(bad).is_err(),
            "expected ticket rejection for {bad:?}"
        );
    }

    for bad in [
        "",
        " leading",
        "trailing ",
        "a/b",
        "a\\b",
        "a?b",
        "a#b",
        ".",
        "..",
        "foo..bar",
        "id\nline",
        "id\0null",
    ] {
        assert!(
            AccountId::new(bad).is_err(),
            "AccountId should reject {bad:?}"
        );
        assert!(AppId::new(bad).is_err(), "AppId should reject {bad:?}");
    }
    assert!(AccountId::new("acct_01-abc").is_ok());
    assert!(AppId::new("app_02-xyz").is_ok());

    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    assert!(v1.is_sha256_hex());
    let opaque = ConfigVersion::new("v1.2.3").unwrap();
    assert!(!opaque.is_sha256_hex());
    assert!(ConfigVersion::new("").is_err());
    assert!(ConfigVersion::new("bad version").is_err());
    assert!(ConfigVersion::new("bad\nversion").is_err());

    let strong = Etag::new("\"abc123\"").unwrap();
    let weak = Etag::new("W/\"abc123\"").unwrap();
    assert!(strong.matches_weak(&weak));
    assert!(Etag::new("").is_err());
    assert!(Etag::new(" \"abc\"").is_err());
    assert!(Etag::new("\"abc\"\r\n").is_err());
}

#[test]
fn opaque_config_version_validation() {
    let sha = ConfigVersion::new(SHA256_V1).unwrap();
    assert!(sha.is_sha256_hex());
    for opaque in [
        "v1.2.3",
        "etag:abc_123",
        "ver~1=2.3-4",
        &SHA256_V1.to_ascii_uppercase(),
        &"a".repeat(MAX_CONFIG_VERSION_LEN),
    ] {
        let ver = ConfigVersion::new(opaque).unwrap();
        assert_eq!(ver.as_str(), opaque);
        assert!(
            !ver.is_sha256_hex(),
            "expected is_sha256_hex() == false for {opaque:?}"
        );
    }
    assert_eq!(
        ConfigVersion::new(""),
        Err(ValidationError::Empty {
            field: "config_version",
        })
    );
    assert_eq!(
        ConfigVersion::new("a".repeat(MAX_CONFIG_VERSION_LEN + 1)),
        Err(ValidationError::TooLong {
            field: "config_version",
            max: MAX_CONFIG_VERSION_LEN,
        })
    );
    for ctrl in ["bad\nversion", "bad\rversion", "bad\0version"] {
        assert_eq!(
            ConfigVersion::new(ctrl),
            Err(ValidationError::ControlCharacter {
                field: "config_version",
            }),
            "expected ControlCharacter rejection for {ctrl:?}"
        );
    }
    for bad in [
        "bad version",
        "v1?a=1",
        "v1#frag",
        "v1/v2",
        "v1%20v2",
        "\"v1\"",
    ] {
        assert!(
            matches!(
                ConfigVersion::new(bad),
                Err(ValidationError::InvalidFormat {
                    field: "config_version",
                    ..
                })
            ),
            "expected InvalidFormat config_version rejection for {bad:?}"
        );
    }
}

#[test]
fn opaque_event_ticket_validation() {
    for good in [
        TICKET_1,
        "short-token",
        "hdr.payload.sig==",
        "token~v1_abc-def.ghi=",
        &"a".repeat(512),
    ] {
        let ticket = EventTicket::new(good).unwrap();
        assert_eq!(format!("{ticket:?}"), "[REDACTED]");
        assert_eq!(format!("{ticket}"), "[REDACTED]");
        assert_eq!(ticket.consume(), good);
    }
    assert_eq!(
        EventTicket::new(""),
        Err(ValidationError::Empty { field: "ticket" })
    );
    assert_eq!(
        EventTicket::new("a".repeat(513)),
        Err(ValidationError::TooLong {
            field: "ticket",
            max: 512,
        })
    );
    for ctrl in ["bad\nticket", "bad\rticket", "bad\0ticket"] {
        assert_eq!(
            EventTicket::new(ctrl),
            Err(ValidationError::ControlCharacter { field: "ticket" }),
            "expected ControlCharacter rejection for {ctrl:?}"
        );
    }
    for bad in [
        "has space",
        "a&b=1",
        "a?b=1",
        "a#frag",
        "a/b",
        "a%20b",
        "a\"b",
    ] {
        assert!(
            matches!(
                EventTicket::new(bad),
                Err(ValidationError::InvalidFormat {
                    field: "ticket",
                    ..
                })
            ),
            "expected InvalidFormat ticket rejection for {bad:?}"
        );
    }
}

// ============================================================================
// 3. Boundary Tests at `limit` and `limit + 1`
// ============================================================================

#[test]
fn context_boundaries_at_limit_and_limit_plus_one() {
    let mut ctx_at = EvaluationContext::new();
    for i in 0..MAX_CONTEXT_ATTRIBUTES {
        ctx_at.insert(format!("k{i}"), true);
    }
    assert!(normalize_context(&ctx_at).is_ok());
    ctx_at.insert("one_more", true);
    assert!(normalize_context(&ctx_at).is_err());

    let key_at = "k".repeat(MAX_CONTEXT_KEY_LEN);
    let key_over = "k".repeat(MAX_CONTEXT_KEY_LEN + 1);
    assert!(normalize_context(&EvaluationContext::new().with(key_at, 1_i64)).is_ok());
    assert!(normalize_context(&EvaluationContext::new().with(key_over, 1_i64)).is_err());
    assert!(normalize_context(&EvaluationContext::new().with("", 1_i64)).is_err());

    // Strings > 16 KiB are allowed up to the 32 KiB total serialized payload cap.
    let long_str = "s".repeat(20_000);
    assert!(normalize_context(&EvaluationContext::new().with("s", long_str)).is_ok());

    let make_nested = |levels: usize| -> ContextValue {
        let mut val = ContextValue::Bool(true);
        for _ in 1..levels {
            val = ContextValue::Array(vec![val]);
        }
        val
    };
    assert!(
        normalize_context(&EvaluationContext::new().with("d", make_nested(MAX_CONTEXT_DEPTH)))
            .is_ok()
    );
    assert!(
        normalize_context(&EvaluationContext::new().with("d", make_nested(MAX_CONTEXT_DEPTH + 1)))
            .is_err()
    );

    // Arrays > 1,000 elements are allowed up to the 5,000 visited-node and 32 KiB payload caps.
    let large_arr = ContextValue::Array(vec![ContextValue::Int(0); 1_500]);
    assert!(normalize_context(&EvaluationContext::new().with("a", large_arr)).is_ok());

    // Nested empty keys are allowed (1..=256 UTF-16 check applies only to top-level keys).
    let mut nested_obj = BTreeMap::new();
    nested_obj.insert(String::new(), ContextValue::Int(1));
    assert!(
        normalize_context(&EvaluationContext::new().with("a", ContextValue::Object(nested_obj)))
            .is_ok()
    );

    let chunk = "x".repeat(10_000);
    let probe = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk.clone())
        .with("c", "");
    let base_len = serde_json::to_string(normalize_context(&probe).unwrap().values())
        .unwrap()
        .len();
    let remaining = MAX_CONTEXT_PAYLOAD_BYTES - base_len;

    let at_payload = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk.clone())
        .with("c", "y".repeat(remaining));
    let norm = normalize_context(&at_payload).unwrap();
    assert_eq!(
        serde_json::to_string(norm.values()).unwrap().len(),
        MAX_CONTEXT_PAYLOAD_BYTES
    );

    let over_payload = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk)
        .with("c", "y".repeat(remaining + 1));
    assert!(normalize_context(&over_payload).is_err());

    assert!(normalize_context(&EvaluationContext::new().with("f", f64::NAN)).is_err());
    assert!(normalize_context(&EvaluationContext::new().with("f", f64::INFINITY)).is_err());

    let mut map = BTreeMap::new();
    map.insert("plan".to_owned(), Value::String("pro".to_owned()));
    let from_map = normalize_map(Some("user-1"), &map).unwrap();
    assert_eq!(from_map.targeting_key(), Some("user-1"));
    assert!(!from_map.requires_post());
}

#[test]
fn sse_line_and_event_byte_boundaries() {
    let prefix = "data: ";
    let at_line = format!(
        "{prefix}{}\n\n",
        "a".repeat(MAX_SSE_LINE_BYTES - prefix.len())
    );
    let mut parser = SseParser::new();
    let out = parser.feed(at_line.as_bytes()).unwrap();
    assert!(out.saw_activity);
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].data.len(), MAX_SSE_LINE_BYTES - prefix.len());

    let over_line = format!(
        "{prefix}{}\n\n",
        "a".repeat(MAX_SSE_LINE_BYTES - prefix.len() + 1)
    );
    let mut parser = SseParser::new();
    let err = parser.feed(over_line.as_bytes()).unwrap_err();
    assert_eq!(
        err.error,
        SseParseError::LineTooLong {
            limit: MAX_SSE_LINE_BYTES
        }
    );

    let line_chunk = 4_000;
    let mut at_event = String::new();
    let mut accounted = 0;
    while accounted + line_chunk + usize::from(accounted > 0) <= MAX_SSE_EVENT_BYTES {
        if accounted > 0 {
            accounted += 1;
        }
        at_event.push_str("data: ");
        at_event.push_str(&"b".repeat(line_chunk));
        at_event.push('\n');
        accounted += line_chunk;
    }
    let rem = MAX_SSE_EVENT_BYTES - accounted;
    if rem > 1 {
        at_event.push_str("data: ");
        at_event.push_str(&"c".repeat(rem - 1));
        at_event.push('\n');
    }
    at_event.push('\n');

    let mut parser = SseParser::new();
    let out = parser.feed(at_event.as_bytes()).unwrap();
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].data.len(), MAX_SSE_EVENT_BYTES);

    let over_event = at_event.replacen("\n\n", "z\n\n", 1);
    let mut parser = SseParser::new();
    let err = parser.feed(over_event.as_bytes()).unwrap_err();
    assert_eq!(
        err.error,
        SseParseError::EventTooLarge {
            limit: MAX_SSE_EVENT_BYTES
        }
    );
}

#[test]
fn response_body_size_and_flags_count_boundaries() {
    // Single-flag `/evaluate` remains capped at MAX_RESPONSE_BODY_BYTES (1 MiB).
    let eval_json = br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#;
    let mut eval_at = eval_json.to_vec();
    eval_at.resize(MAX_RESPONSE_BODY_BYTES, b' ');
    let eval_ok = Response::builder()
        .status(StatusCode::OK)
        .body(eval_at.clone())
        .unwrap();
    assert!(parse_evaluate_response(&eval_ok, 1_700_000_000).is_ok());

    eval_at.push(b' ');
    let eval_over = Response::builder()
        .status(StatusCode::OK)
        .body(eval_at)
        .unwrap();
    assert_eq!(
        parse_evaluate_response(&eval_over, 1_700_000_000).unwrap_err(),
        CodecError::ResponseTooLarge {
            status: StatusCode::OK,
            limit: MAX_RESPONSE_BODY_BYTES,
        }
    );

    // `/definitions` accepts payloads up to MAX_DEFINITIONS_BODY_BYTES (32 MiB)
    // and rejects payloads at MAX_DEFINITIONS_BODY_BYTES + 1.
    let base_json = br#"{"flags":{}}"#;
    let mut at_body = base_json.to_vec();
    at_body.resize(MAX_DEFINITIONS_BODY_BYTES, b' ');
    let resp_ok = Response::builder()
        .status(StatusCode::OK)
        .body(at_body.clone())
        .unwrap();
    assert!(parse_definitions_response(&resp_ok, 1_700_000_000).is_ok());

    at_body.push(b' ');
    let resp_over = Response::builder()
        .status(StatusCode::OK)
        .body(at_body)
        .unwrap();
    assert_eq!(
        parse_definitions_response(&resp_over, 1_700_000_000).unwrap_err(),
        CodecError::ResponseTooLarge {
            status: StatusCode::OK,
            limit: MAX_DEFINITIONS_BODY_BYTES,
        }
    );

    let mut items = Vec::with_capacity(MAX_FLAGS_COUNT + 1);
    for i in 0..MAX_FLAGS_COUNT {
        items.push(format!(
            r#"{{"key":"f{i}","reason":"STATIC","value":true}}"#
        ));
    }
    let ok_bulk = format!(r#"{{"flags":[{}]}}"#, items.join(","));
    assert!(ok_bulk.len() <= MAX_RESPONSE_BODY_BYTES);
    let ok_resp = Response::builder()
        .status(StatusCode::OK)
        .body(ok_bulk.into_bytes())
        .unwrap();
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&ok_resp, 1_700_000_000).unwrap()
    else {
        panic!("expected evaluated bulk response");
    };
    assert_eq!(payload.flags.len(), MAX_FLAGS_COUNT);

    items.push(r#"{"key":"overflow","reason":"STATIC","value":true}"#.to_owned());
    let over_bulk = format!(r#"{{"flags":[{}]}}"#, items.join(","));
    assert!(over_bulk.len() <= MAX_RESPONSE_BODY_BYTES);
    let over_resp = Response::builder()
        .status(StatusCode::OK)
        .body(over_bulk.into_bytes())
        .unwrap();
    assert_eq!(
        parse_ofrep_bulk_response(&over_resp, 1_700_000_000).unwrap_err(),
        CodecError::TooManyFlags {
            count: MAX_FLAGS_COUNT + 1,
            limit: MAX_FLAGS_COUNT,
        }
    );
}

// ============================================================================
// 4. Codec, URL, Header Precedence, and Retry Tests
// ============================================================================

#[test]
fn codec_url_header_precedence_and_request_builders() {
    assert!(parse_base_url("https://api.cloudflare.com", false).is_ok());
    assert!(parse_base_url("http://127.0.0.1:8788", false).is_err());
    assert!(parse_base_url("http://127.0.0.1:8788", true).is_ok());
    assert!(parse_base_url("https://user:pass@api.cloudflare.com", false).is_err());
    assert!(parse_base_url("https://api.cloudflare.com?a=1", false).is_err());
    assert!(parse_base_url("https://api.cloudflare.com#frag", false).is_err());
    assert!(parse_base_url("ftp://api.cloudflare.com", true).is_err());

    assert!(validate_header_pair("x-test", "good").is_ok());
    assert!(validate_header_pair("x-test", "bad\r\nX-Injected: yes").is_err());
    assert!(validate_header_pair("x-test", "bad\nline").is_err());
    assert!(validate_header_pair("x-test\r\n", "val").is_err());
    assert!(validate_header_pair("x-test", "bad\0null").is_err());

    let opts = RequestOptions {
        auth_token: Some(Secret::new("tok-1".to_owned())),
        static_headers: vec![
            ("authorization".to_owned(), "Static auth".to_owned()),
            ("x-custom".to_owned(), "from-static".to_owned()),
        ],
        dynamic_headers: vec![("authorization".to_owned(), "Dynamic auth".to_owned())],
        user_agent: Some("custom-agent/1.0".to_owned()),
    };
    let merged = merge_request_headers(
        &opts,
        true,
        true,
        &[(
            http::header::IF_NONE_MATCH,
            HeaderValue::from_static("\"etag-1\""),
        )],
    )
    .unwrap();
    assert_eq!(merged["authorization"], "Dynamic auth");
    assert!(merged["authorization"].is_sensitive());
    assert_eq!(merged["x-custom"], "from-static");
    assert_eq!(merged["user-agent"], "custom-agent/1.0");
    assert_eq!(merged["content-type"], "application/json");
    assert_eq!(merged["if-none-match"], "\"etag-1\"");
    assert_eq!(escape_path_segment("flag-1_a/b c"), "flag-1_a%2Fb%20c");

    let endpoint = test_endpoint().unwrap();
    let ctx = normalize_context(
        &EvaluationContext::new()
            .with_targeting_key("user-42")
            .with("plan", "pro"),
    )
    .unwrap();

    let eval_post = build_evaluate_request(&endpoint, "dark-mode", &ctx, &opts).unwrap();
    assert_eq!(eval_post.method(), Method::POST);
    assert_eq!(
        eval_post.uri().to_string(),
        "https://api.cloudflare.com/client/v4/accounts/acct-123/flagship/apps/app-456/evaluate"
    );
    let eval_get = build_evaluate_get_request(&endpoint, "dark-mode", &ctx, &opts).unwrap();
    assert_eq!(eval_get.method(), Method::GET);
    assert!(eval_get.uri().to_string().contains("flagKey=dark-mode"));

    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let etag1 = Etag::new("\"e1\"").unwrap();
    let defs_req = build_definitions_request(
        &endpoint,
        &DefinitionsRequestParams {
            if_none_match: Some(etag1.clone()),
            flag_config_etag: Some(v1.clone()),
            enable_event_stream: true,
        },
        &opts,
    )
    .unwrap();
    assert!(
        defs_req
            .uri()
            .to_string()
            .ends_with(&format!("/definitions?flagConfigEtag={SHA256_V1}"))
    );
    assert_eq!(defs_req.headers()["flagship-event-stream"], "sse");

    let dp_endpoint = endpoint.clone().with_path_style(ApiPathStyle::DataPlaneV1);
    let bulk_req = build_ofrep_bulk_request(
        &dp_endpoint,
        &ctx,
        &OfrepBulkRequestParams {
            if_none_match: Some(etag1),
            flag_config_etag: Some(v1),
            enable_event_stream: true,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(
        bulk_req.uri().to_string(),
        format!(
            "https://api.cloudflare.com/v1/acct-123/apps/app-456/ofrep/v1/evaluate/flags?flagConfigEtag={SHA256_V1}"
        )
    );
    let single_req = build_ofrep_single_request(&endpoint, "my-flag", &ctx, &opts).unwrap();
    assert!(
        single_req
            .uri()
            .to_string()
            .ends_with("/ofrep/v1/evaluate/flags/my-flag")
    );
}

#[test]
fn codec_response_parsers_handle_200_304_429_and_event_streams() {
    let bulk_body = format!(
        r#"{{
            "flags": [
                {{"key": "dark-mode", "value": true, "variant": "on", "reason": "TARGETING_MATCH"}},
                {{"key": "disabled-flag", "reason": "DISABLED"}},
                {{"key": "broken-flag", "errorCode": "PARSE_ERROR", "errorDetails": "bad rule"}}
            ],
            "metadata": {{"version": "{SHA256_V1}"}},
            "eventStreams": [{{
                "type": "sse",
                "url": "https://api.cloudflare.com/v1/acct-123/apps/app-456/configuration-events?ticket={CANARY_TICKET}",
                "inactivityDelaySec": 120
            }}]
        }}"#
    );
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header("etag", "\"bulk-etag-1\"")
        .body(bulk_body.into_bytes())
        .unwrap();
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&resp, 1_700_000_000).unwrap()
    else {
        panic!("expected evaluated payload");
    };
    assert_eq!(payload.flags.len(), 3);
    assert!(matches!(payload.flags[0], OfrepFlagOutcome::Success(_)));
    assert!(matches!(payload.flags[1], OfrepFlagOutcome::Success(ref s) if s.value.is_none()));
    assert!(
        matches!(payload.flags[2], OfrepFlagOutcome::Error(ref e) if e.error_code == "PARSE_ERROR")
    );
    assert_eq!(
        payload.version.as_ref().map(ConfigVersion::as_str),
        Some(SHA256_V1)
    );
    assert_eq!(
        payload.etag.as_ref().map(Etag::as_str),
        Some("\"bulk-etag-1\"")
    );

    let adv = payload.event_stream.unwrap();
    assert!(!adv.stream_url.as_str().contains(CANARY_TICKET));
    assert!(!format!("{adv:?}").contains(CANARY_TICKET));
    assert_eq!(adv.inactivity_delay, Some(Duration::from_secs(120)));
    assert_eq!(adv.ticket.consume(), CANARY_TICKET);

    let resp_304 = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header("etag", "\"bulk-etag-1\"")
        .body(Vec::new())
        .unwrap();
    assert!(matches!(
        parse_ofrep_bulk_response(&resp_304, 1_700_000_000).unwrap(),
        OfrepBulkResponse::NotModified { etag: Some(_) }
    ));

    let resp_429 = Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("retry-after", "45")
        .body(Vec::new())
        .unwrap();
    let err_429 = parse_ofrep_bulk_response(&resp_429, 1_700_000_000).unwrap_err();
    assert!(err_429.is_retryable());
    assert_eq!(err_429.retry_after(), Some(Duration::from_secs(45)));

    let eval_resp = Response::builder()
        .status(StatusCode::OK)
        .body(br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#.to_vec())
        .unwrap();
    let eval_ok = parse_evaluate_response(&eval_resp, 1_700_000_000).unwrap();
    assert_eq!(eval_ok.flag_key, "dark-mode");
    assert_eq!(eval_ok.value, Some(Value::Bool(true)));

    let ofrep_single_resp = Response::builder()
        .status(StatusCode::OK)
        .body(
            br#"{"key":"dark-mode","value":"blue","variant":"v1","reason":"TARGETING_MATCH"}"#
                .to_vec(),
        )
        .unwrap();
    let single_ok = parse_ofrep_single_response(&ofrep_single_resp, 1_700_000_000).unwrap();
    assert_eq!(single_ok.value, Some(Value::String("blue".to_owned())));

    let defs_resp = Response::builder()
        .status(StatusCode::OK)
        .header("etag", "\"defs-etag\"")
        .body(
            format!(
                r#"{{"flags":{{"f":{{"key":"f","enabled":true,"default_variation":"on","variations":{{"on":true}},"rules":[]}}}},"metadata":{{"version":"{SHA256_V2}"}}}}"#
            )
            .into_bytes(),
        )
        .unwrap();
    let DefinitionsResponse::Updated {
        snapshot,
        etag,
        version,
        ..
    } = parse_definitions_response(&defs_resp, 1_700_000_000).unwrap()
    else {
        panic!("expected updated definitions");
    };
    assert!(snapshot.contains_flag("f"));
    assert_eq!(etag.unwrap().as_str(), "\"defs-etag\"");
    assert_eq!(version.unwrap().as_str(), SHA256_V2);
}

#[test]
fn retry_policy_and_retry_after_parsing() {
    for code in [408, 429, 500, 502, 503, 504] {
        assert!(is_retryable_status(StatusCode::from_u16(code).unwrap()));
    }
    for code in [200, 204, 304, 400, 401, 403, 404, 405, 422] {
        assert!(!is_retryable_status(StatusCode::from_u16(code).unwrap()));
    }

    assert_eq!(parse_retry_after("0", 1_700_000_000), Some(Duration::ZERO));
    assert_eq!(
        parse_retry_after(" 42 ", 1_700_000_000),
        Some(Duration::from_secs(42))
    );
    assert_eq!(
        parse_retry_after("9999999", 1_700_000_000),
        Some(MAX_RETRY_AFTER_CAP)
    );
    assert_eq!(parse_retry_after("", 1_700_000_000), None);
    assert_eq!(parse_retry_after("-5", 1_700_000_000), None);
    assert_eq!(parse_retry_after("not-a-date", 1_700_000_000), None);

    let target_epoch = 1_445_412_480;
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", target_epoch - 25),
        Some(Duration::from_secs(25))
    );
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", target_epoch + 100),
        Some(Duration::ZERO)
    );
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", target_epoch - 5_000),
        Some(MAX_RETRY_AFTER_CAP)
    );

    let policy = RetryPolicy::new(
        3,
        Duration::from_millis(100),
        Duration::from_millis(350),
        0.5,
    );
    let d0_low = policy.next_delay(0, None, 0.0).unwrap();
    let d0_high = policy.next_delay(0, None, 0.999_999).unwrap();
    assert_eq!(d0_low, Duration::from_millis(50));
    assert!(d0_high <= Duration::from_millis(100) && d0_high > Duration::from_millis(99));

    let no_jitter = RetryPolicy::new(
        3,
        Duration::from_millis(100),
        Duration::from_millis(350),
        0.0,
    );
    assert_eq!(
        no_jitter.next_delay(0, None, 0.0),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        no_jitter.next_delay(1, None, 0.0),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        no_jitter.next_delay(2, None, 0.0),
        Some(Duration::from_millis(350))
    );
    assert_eq!(no_jitter.next_delay(3, None, 0.0), None);

    assert_eq!(
        no_jitter.next_delay(0, Some(Duration::from_secs(12)), 0.0),
        Some(Duration::from_secs(12))
    );
    assert_eq!(
        no_jitter.next_delay(0, Some(Duration::from_secs(999)), 0.0),
        Some(MAX_RETRY_AFTER_CAP)
    );
}

// ============================================================================
// 5. SSE Chunk-Boundary Invariance Tests
// ============================================================================

fn build_complex_sse_stream() -> Vec<u8> {
    let mut stream = Vec::new();
    stream.extend_from_slice(&[0xef, 0xbb, 0xbf]);
    stream.extend_from_slice(
        format!(
            ": keepalive comment 🚀\r\n\
             id: evt-1\r\n\
             retry: 2500\r\n\
             data: {{\"type\":\"refetchEvaluation\",\"etag\":\"{SHA256_V1}\"}}\r\n\
             \r\n"
        )
        .as_bytes(),
    );
    stream.extend_from_slice(
        b"event: custom\r\
          id: bad\0id\n\
          retry: notanumber\n\
          data: line1 caf\xc3\xa9\r\n\
          data:  indented \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e\n\
          \n",
    );
    stream.extend_from_slice(b"data: {\"type\":\"refetchEvaluation\"}\r\n\r\n");
    stream.extend_from_slice(b"data: {\"type\":\"futureSignal\",\"x\":1}\n\n");
    stream.extend_from_slice(b"event: heartbeat\ndata:\n\n");
    stream
}

fn parse_sse_with_splits(stream: &[u8], splits: &[usize]) -> Result<Vec<SseFrame>, SseFeedError> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    let mut pos = 0;
    for &size in splits {
        if pos >= stream.len() {
            break;
        }
        let end = (pos + size).min(stream.len());
        if let Some(chunk) = stream.get(pos..end) {
            out.extend(parser.feed(chunk)?.frames);
        }
        pos = end;
    }
    if let Some(rest) = stream.get(pos..)
        && !rest.is_empty()
    {
        out.extend(parser.feed(rest)?.frames);
    }
    parser.finish();
    Ok(out)
}

#[test]
fn sse_parser_is_strictly_chunk_boundary_invariant() {
    let stream = build_complex_sse_stream();
    let baseline = parse_sse_with_splits(&stream, &[stream.len()]).unwrap();
    assert_eq!(baseline.len(), 5);
    assert_eq!(baseline[0].id.as_deref(), Some("evt-1"));
    assert_eq!(baseline[0].retry, Some(2500));
    assert_eq!(
        parse_configuration_event(&baseline[0]).unwrap(),
        ConfigStreamEvent::Changed {
            version: Some(ConfigVersion::new(SHA256_V1).unwrap())
        }
    );
    assert_eq!(baseline[1].id.as_deref(), Some("evt-1"));
    assert_eq!(baseline[1].retry, None);
    assert_eq!(baseline[1].event.as_deref(), Some("custom"));
    assert_eq!(baseline[1].data, "line1 café\n indented 日本語");
    // Versionless refetchEvaluation is an unversioned Changed hint, NOT Deleted!
    assert_eq!(
        parse_configuration_event(&baseline[2]).unwrap(),
        ConfigStreamEvent::Changed { version: None }
    );
    assert_eq!(
        parse_configuration_event(&baseline[3]).unwrap(),
        ConfigStreamEvent::Unknown {
            event_type: "futureSignal".to_owned()
        }
    );
    assert_eq!(
        parse_configuration_event(&baseline[4]).unwrap(),
        ConfigStreamEvent::Heartbeat
    );

    // Explicit deleted / revoked still decode as ConfigStreamEvent::Deleted.
    let explicit_deleted = SseFrame {
        event: None,
        data: r#"{"type":"deleted"}"#.to_owned(),
        id: None,
        retry: None,
    };
    assert_eq!(
        parse_configuration_event(&explicit_deleted).unwrap(),
        ConfigStreamEvent::Deleted
    );
    let explicit_revoked = SseFrame {
        event: None,
        data: r#"{"type":"revoked"}"#.to_owned(),
        id: None,
        retry: None,
    };
    assert_eq!(
        parse_configuration_event(&explicit_revoked).unwrap(),
        ConfigStreamEvent::Deleted
    );

    for chunk_size in [1, 2, 3, 7] {
        let splits = vec![chunk_size; (stream.len() / chunk_size) + 1];
        assert_eq!(
            parse_sse_with_splits(&stream, &splits).unwrap(),
            baseline,
            "mismatch for chunk_size={chunk_size}"
        );
    }

    let mut rng = XorShift64::new(0x55ee_cafe_1234_5678);
    for trial in 0..100 {
        let mut splits = Vec::new();
        let mut remaining = stream.len();
        while remaining > 0 {
            let step = (rng.gen_range(11) + 1).min(remaining);
            splits.push(step);
            remaining -= step;
        }
        assert_eq!(
            parse_sse_with_splits(&stream, &splits).unwrap(),
            baseline,
            "mismatch for random split trial {trial}"
        );
    }

    let mut bad_utf8 = SseParser::new();
    let err = bad_utf8.feed(b"data: \xff\xfe\n\n").unwrap_err();
    assert_eq!(err.error, SseParseError::InvalidUtf8);

    let trunc = sanitize_text("abc\n\n\n", 6);
    assert!(trunc.len() <= 6);
    assert!(!trunc.ends_with('\\'));
}

// ============================================================================
// 6. Lifecycle Reducer Invariant Tests (Focused + Randomized)
// ============================================================================

#[test]
fn polling_state_focused_scenarios() {
    let policy = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(8), 0.0);
    let state = PollingState::new(Duration::from_secs(30), policy);

    let (state, fx) = state.transition(PollingEvent::Start);
    let g1 = state.generation();
    assert!(state.in_flight());
    assert_eq!(
        fx,
        vec![PollingEffect::FetchDefinitions {
            generation: g1,
            if_none_match: None,
        }]
    );

    let (state, fx) = state.transition(PollingEvent::Start);
    assert_eq!(fx, Vec::new());

    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: ProviderGeneration::INITIAL,
        response: PollingFetchOutcome::Updated {
            etag: None,
            version: None,
            flags_changed: true,
        },
    });
    assert_eq!(fx, Vec::new());

    let etag1 = Etag::new("\"e1\"").unwrap();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g1,
        response: PollingFetchOutcome::Updated {
            etag: Some(etag1.clone()),
            version: Some(v1),
            flags_changed: true,
        },
    });
    assert_eq!(state.phase(), PollingPhase::Ready);
    assert!(fx.contains(&PollingEffect::EmitStatus {
        event: ProviderEvent::Ready,
        fatal: false
    }));

    let (state, fx) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    assert_eq!(
        fx,
        vec![PollingEffect::FetchDefinitions {
            generation: g2,
            if_none_match: Some(etag1),
        }]
    );
    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g2,
        response: PollingFetchOutcome::NotModified { etag: None },
    });
    assert_eq!(state.phase(), PollingPhase::Ready);
    assert_eq!(
        fx,
        vec![PollingEffect::ScheduleTimer {
            delay: Duration::from_secs(30)
        }]
    );

    let now = ManualClock::default().now().into_std();
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g3 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g3,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: Some(Duration::from_secs(7)),
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.phase(), PollingPhase::Stale);
    assert!(fx.contains(&PollingEffect::ScheduleTimer {
        delay: Duration::from_secs(7)
    }));

    let state = state.with_auth_failure_policy(AuthFailurePolicy::ImmediateFatal);
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g4 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g4,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.phase(), PollingPhase::Fatal);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, PollingEffect::ScheduleTimer { .. }))
    );

    let (state, fx) = state.transition(PollingEvent::Shutdown);
    assert_eq!(state.phase(), PollingPhase::ShutDown);
    assert_eq!(fx, vec![PollingEffect::CancelTimers]);
    let (state, fx) = state.transition(PollingEvent::Start);
    assert_eq!(state.phase(), PollingPhase::ShutDown);
    assert_eq!(fx, Vec::new());
}

#[test]
fn client_stream_hints_and_coalescing() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let v3 = ConfigVersion::new(SHA256_V3).unwrap();
    let v4 = ConfigVersion::new(SHA256_V4).unwrap();

    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1.clone()),
        etag: Some(Etag::new("\"e1\"").unwrap()),
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(stream_url),
    });
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    let conn1 = fx
        .iter()
        .find_map(|e| match e {
            ClientStreamEffect::ConnectSse { connection_id, .. } => Some(*connection_id),
            _ => None,
        })
        .expect("expected ConnectSse");
    assert_eq!(conn1, state.active_sse_connection_id());
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connected);

    // Matching hint version skips fetch
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v1),
    });
    assert!(fx.is_empty());

    // Rapid hints coalesce while in flight
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let g2 = state.generation();
    assert_eq!(fx.len(), 1);
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v3),
    });
    assert!(fx.is_empty());
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v4.clone()),
    });
    assert!(fx.is_empty());
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v4.clone()))
    );

    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g2,
        context_rev: 0,
        version: Some(v2),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(state.refresh_in_flight());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            ..
        } if ver == &v4
    )));
}

#[test]
fn client_stream_three_state_reconciliation() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();

    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(ConfigVersion::new(SHA256_V1).unwrap()),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(stream_url),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });

    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gc1 = state.generation();
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::Running {
            target_context_rev: 1
        }
    );
    let (state, fx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert!(fx.is_empty());
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::RunningDirty {
            active_context_rev: 1,
            pending_context_rev: 2
        }
    );
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gc1,
        context_rev: 1,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    let gc2 = state.generation();
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::Running {
            target_context_rev: 2
        }
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { context_rev: 2, .. }))
    );
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gc2,
        context_rev: 2,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.reconciliation(), ReconciliationState::Idle);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::ContextChanged,
            ..
        }
    )));
}

#[test]
fn client_stream_pause_resume_retry_after_auth_and_shutdown() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();

    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(ConfigVersion::new(SHA256_V1).unwrap()),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(stream_url.clone()),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });

    let now = ManualClock::default().now().into_std();
    let (state, fx) = state.transition(ClientStreamEvent::Pause { now });
    assert!(state.is_paused());
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse))
    );
    assert!(!fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error | ProviderEvent::Stale,
            ..
        }
    )));
    let (state, fx) = state.transition(ClientStreamEvent::Resume { now });
    let gr = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gr,
        context_rev: 0,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_2).unwrap()),
        stream_url: Some(stream_url),
    });
    let conn2 = state.active_sse_connection_id();

    // SSE 429 respects Retry-After and enters Backoff.
    let (state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn2,
        retryable: true,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(42)),
        jitter_unit: 0.0,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleReconnectTimer { delay } if *delay == Duration::from_secs(42)
    )));

    // Bulk API 401/403 permanently revokes provider auth under ImmediateFatal (MF1).
    let state = state.with_auth_failure_policy(AuthFailurePolicy::ImmediateFatal);
    let (state, _) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    let g_auth = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_auth,
        context_rev: 0,
        status: Some(StatusCode::FORBIDDEN),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now,
    });
    assert!(state.is_auth_stopped());
    assert_eq!(state.phase(), ClientStreamPhase::Fatal);
    assert_eq!(state.sse_state(), SseConnectionState::Stopped);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: true
        }
    )));
    assert!(!fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleReconnectTimer { .. }
            | ClientStreamEffect::SchedulePollTimer { .. }
            | ClientStreamEffect::ConnectSse { .. }
    )));
    let (state, fx) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    assert!(fx.is_empty());

    let (state, _) = state.transition(ClientStreamEvent::Shutdown);
    assert_eq!(state.phase(), ClientStreamPhase::ShutDown);
    let (state, fx) = state.transition(ClientStreamEvent::Start);
    assert_eq!(state.phase(), ClientStreamPhase::ShutDown);
    assert!(fx.is_empty());
}

fn assert_polling_invariants(
    prev_phase: PollingPhase,
    prev_in_flight: bool,
    was_shutdown: bool,
    is_stale_response: bool,
    next: &PollingState,
    fx: &[PollingEffect],
) {
    if was_shutdown {
        assert_eq!(next.phase(), PollingPhase::ShutDown);
        assert_eq!(fx, []);
    }
    let fetches = fx
        .iter()
        .filter(|e| matches!(e, PollingEffect::FetchDefinitions { .. }))
        .count();
    assert!(fetches <= 1);
    if prev_in_flight {
        assert_eq!(fetches, 0, "overlapping fetch emitted while in flight");
    }
    if fx.iter().any(|e| {
        matches!(
            e,
            PollingEffect::EmitStatus {
                event: ProviderEvent::Ready,
                ..
            }
        )
    }) {
        assert!(next.has_snapshot(), "Ready emitted before snapshot existed");
    }
    if is_stale_response && prev_phase != PollingPhase::ShutDown {
        assert_eq!(fx, []);
        assert_eq!(next.in_flight(), prev_in_flight);
    }
    if next.phase() == PollingPhase::Fatal {
        assert_eq!(fetches, 0);
        assert!(
            !fx.iter()
                .any(|e| matches!(e, PollingEffect::ScheduleTimer { .. }))
        );
    }
}

#[test]
fn randomized_polling_state_machine_invariants() {
    let mut rng = XorShift64::new(0x1111_2222_3333_4444);
    let versions = [
        ConfigVersion::new(SHA256_V1).unwrap(),
        ConfigVersion::new(SHA256_V2).unwrap(),
        ConfigVersion::new(SHA256_V3).unwrap(),
    ];
    let etags = [Etag::new("\"e1\"").unwrap(), Etag::new("\"e2\"").unwrap()];
    let statuses = [
        None,
        Some(StatusCode::REQUEST_TIMEOUT),
        Some(StatusCode::TOO_MANY_REQUESTS),
        Some(StatusCode::INTERNAL_SERVER_ERROR),
        Some(StatusCode::SERVICE_UNAVAILABLE),
        Some(StatusCode::BAD_REQUEST),
        Some(StatusCode::NOT_FOUND),
        Some(StatusCode::UNAUTHORIZED),
        Some(StatusCode::FORBIDDEN),
    ];

    let base_now = ManualClock::default().now().into_std();
    for _seed in 0..300 {
        let policy = RetryPolicy::new(4, Duration::from_millis(50), Duration::from_secs(5), 0.25);
        let mut state = PollingState::new(Duration::from_secs(10), policy);
        let mut was_shutdown = false;
        let mut elapsed_secs = 0_u64;

        for _step in 0..80 {
            elapsed_secs += u64::try_from(rng.gen_range(60)).unwrap();
            let now = base_now + Duration::from_secs(elapsed_secs);
            let prev_in_flight = state.in_flight();
            let prev_gen = state.generation();
            let prev_phase = state.phase();
            let gen_token = if rng.gen_range(10) < 7 {
                prev_gen
            } else {
                ProviderGeneration::new(prev_gen.value().saturating_sub(1))
            };

            let event = match rng.gen_range(8) {
                0 => PollingEvent::Start,
                1 | 2 => PollingEvent::TimerFired,
                3 => PollingEvent::FetchSucceeded {
                    generation: gen_token,
                    response: PollingFetchOutcome::Updated {
                        etag: Some(etags[rng.gen_range(etags.len())].clone()),
                        version: Some(versions[rng.gen_range(versions.len())].clone()),
                        flags_changed: rng.gen_range(2) == 1,
                    },
                },
                4 => PollingEvent::FetchSucceeded {
                    generation: gen_token,
                    response: PollingFetchOutcome::NotModified { etag: None },
                },
                5 | 6 => {
                    let status = statuses[rng.gen_range(statuses.len())];
                    let retry_after = (status == Some(StatusCode::TOO_MANY_REQUESTS)).then(|| {
                        Duration::from_secs(u64::try_from(rng.gen_range(30) + 1).unwrap())
                    });
                    PollingEvent::FetchFailed {
                        generation: gen_token,
                        status,
                        retry_after,
                        retryable: status.is_none_or(is_retryable_status),
                        jitter_unit: rng.gen_unit_f64(),
                        now,
                    }
                }
                _ => PollingEvent::Shutdown,
            };

            let is_stale_response = matches!(
                &event,
                PollingEvent::FetchSucceeded { generation, .. }
                    | PollingEvent::FetchFailed { generation, .. }
                    if !prev_in_flight || *generation != prev_gen
            );

            let (next, fx) = state.transition(event);
            assert_polling_invariants(
                prev_phase,
                prev_in_flight,
                was_shutdown,
                is_stale_response,
                &next,
                &fx,
            );
            if next.phase() == PollingPhase::ShutDown {
                was_shutdown = true;
            }
            state = next;
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
struct ClientStepSnapshot {
    prev_phase: ClientStreamPhase,
    prev_in_flight: bool,
    prev_auth_stopped: bool,
    was_shutdown: bool,
    is_pause_event: bool,
    is_matching_hint: bool,
    is_stale_response: bool,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct SimulatedClientTimers {
    retry_armed: bool,
    reconnect_armed: bool,
    poll_armed: bool,
    in_flight_ctx_rev: u64,
    in_flight_requested_sse: bool,
    applied_ctx_rev: u64,
}

impl SimulatedClientTimers {
    fn apply_effects(&mut self, fx: &[ClientStreamEffect]) {
        for effect in fx {
            match effect {
                ClientStreamEffect::FetchBulk {
                    context_rev,
                    request_event_stream,
                    ..
                } => {
                    self.in_flight_ctx_rev = *context_rev;
                    self.in_flight_requested_sse = *request_event_stream;
                }
                ClientStreamEffect::ScheduleRetryTimer { .. } => {
                    self.retry_armed = true;
                }
                ClientStreamEffect::ScheduleReconnectTimer { .. } => {
                    self.reconnect_armed = true;
                }
                ClientStreamEffect::SchedulePollTimer { .. } => {
                    self.poll_armed = true;
                }
                ClientStreamEffect::CancelRetryTimer => {
                    self.retry_armed = false;
                }
                ClientStreamEffect::CancelReconnectTimer => {
                    self.reconnect_armed = false;
                }
                ClientStreamEffect::CancelPollTimer => {
                    self.poll_armed = false;
                }
                ClientStreamEffect::CancelTimers => {
                    self.retry_armed = false;
                    self.reconnect_armed = false;
                    self.poll_armed = false;
                }
                ClientStreamEffect::ConnectSse { .. }
                | ClientStreamEffect::DisconnectSse
                | ClientStreamEffect::EmitStatus { .. } => {}
            }
        }
    }
}

fn assert_client_stream_liveness_invariants(
    timers: &SimulatedClientTimers,
    next: &ClientStreamState,
    fx: &[ClientStreamEffect],
) {
    if next.sse_state() == SseConnectionState::Backoff {
        assert!(
            timers.reconnect_armed,
            "SSE in Backoff must always have a reconnect timer armed"
        );
        assert!(
            !timers.in_flight_requested_sse,
            "SSE in Backoff must never have an in-flight SSE discovery fetch"
        );
        assert!(
            !fx.iter().any(|e| matches!(
                e,
                ClientStreamEffect::FetchBulk {
                    request_event_stream: true,
                    ..
                } | ClientStreamEffect::ConnectSse { .. }
            )),
            "SSE in Backoff must never start SSE discovery or connect a ticket"
        );
    }
    if next.phase() == ClientStreamPhase::Ready && !next.is_paused() && !next.refresh_in_flight() {
        assert_eq!(
            next.reconciliation(),
            ReconciliationState::Idle,
            "Ready + idle + unpaused must have Idle reconciliation"
        );
        assert_eq!(
            timers.applied_ctx_rev,
            next.context_revision(),
            "Ready + idle + unpaused must have applied latest context revision"
        );
        assert!(
            next.pending_hint().is_none(),
            "Ready + idle + unpaused must have drained pending_hint"
        );
        assert!(
            !next.pending_sse_reconnect(),
            "Ready + idle + unpaused must not strand pending_sse_reconnect"
        );
    }
    if matches!(
        next.phase(),
        ClientStreamPhase::Ready | ClientStreamPhase::Stale
    ) && !next.is_paused()
        && !next.is_context_invalid()
        && !next.is_auth_stopped()
        && !next.refresh_in_flight()
        && next.sse_state() == SseConnectionState::Disconnected
    {
        assert!(
            timers.retry_armed || timers.poll_armed,
            "Disconnected SSE when active & idle must have a retry or poll timer armed"
        );
    }
    if next.reconciliation() == ReconciliationState::Pending
        && !matches!(
            next.phase(),
            ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
        )
        && !next.is_paused()
        && !next.is_context_invalid()
        && !next.is_auth_stopped()
        && !next.refresh_in_flight()
    {
        assert!(
            timers.retry_armed || timers.poll_armed,
            "Pending reconciliation when active & idle must have a retry or poll timer armed"
        );
    }
}

fn assert_client_stream_invariants(
    snap: &ClientStepSnapshot,
    timers: &SimulatedClientTimers,
    next: &ClientStreamState,
    fx: &[ClientStreamEffect],
) {
    if snap.was_shutdown {
        assert_eq!(next.phase(), ClientStreamPhase::ShutDown);
        assert!(fx.is_empty());
    }
    let fetches = fx
        .iter()
        .filter(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
        .count();
    assert!(fetches <= 1, "more than 1 FetchBulk in single step");
    if snap.prev_in_flight && snap.is_stale_response {
        assert_eq!(fetches, 0);
    }
    if fetches == 1 {
        assert!(next.refresh_in_flight());
    }
    if fx.iter().any(|e| {
        matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::Ready,
                ..
            }
        )
    }) {
        assert!(next.has_snapshot(), "Ready emitted before snapshot");
    }
    if snap.is_matching_hint {
        assert_eq!(fetches, 0, "matching version hint must skip fetch");
    }
    if snap.prev_auth_stopped || next.is_auth_stopped() {
        assert!(next.is_auth_stopped());
        assert!(!fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::ConnectSse { .. }
                | ClientStreamEffect::ScheduleReconnectTimer { .. }
                | ClientStreamEffect::SchedulePollTimer { .. }
        )));
    }
    if snap.is_pause_event {
        assert!(!fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::Error | ProviderEvent::Stale,
                ..
            }
        )));
    }
    if next.is_paused() {
        assert!(!fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::ConnectSse { .. }
                | ClientStreamEffect::ScheduleRetryTimer { .. }
                | ClientStreamEffect::ScheduleReconnectTimer { .. }
                | ClientStreamEffect::SchedulePollTimer { .. }
        )));
        assert!(!timers.retry_armed);
        assert!(!timers.reconnect_armed);
        assert!(!timers.poll_armed);
    }
    if snap.is_stale_response && snap.prev_phase != ClientStreamPhase::ShutDown {
        assert!(fx.is_empty());
        assert_eq!(next.refresh_in_flight(), snap.prev_in_flight);
    }
    assert_client_stream_liveness_invariants(timers, next, fx);
}

fn random_status_and_retry_after(
    rng: &mut XorShift64,
    statuses: &[Option<StatusCode>],
) -> (Option<StatusCode>, Option<Duration>, bool) {
    let status = statuses
        .get(rng.gen_range(statuses.len()))
        .copied()
        .flatten();
    let retry_after = (status == Some(StatusCode::TOO_MANY_REQUESTS))
        .then(|| Duration::from_secs(u64::try_from(rng.gen_range(20) + 1).unwrap_or(1)));
    let retryable = status.is_none_or(is_retryable_status);
    (status, retry_after, retryable)
}

#[allow(clippy::too_many_arguments)]
fn next_random_client_event(
    rng: &mut XorShift64,
    state: &ClientStreamState,
    timers: &mut SimulatedClientTimers,
    ctx_counter: &mut u64,
    versions: &[ConfigVersion],
    etags: &[Etag],
    statuses: &[Option<StatusCode>],
    stream_url: &Url,
    now: Instant,
) -> ClientStreamEvent {
    let prev_gen = state.generation();
    let gen_token = if rng.gen_range(10) < 7 {
        prev_gen
    } else {
        ProviderGeneration::new(prev_gen.value().saturating_sub(1))
    };
    let active_cid = state.active_sse_connection_id();
    let sse_cid = if rng.gen_range(10) < 8 {
        active_cid
    } else {
        SseConnectionId::new(active_cid.value().saturating_sub(1))
    };

    match rng.gen_range(17) {
        0 => ClientStreamEvent::Start,
        1 | 2 => {
            let with_ticket = rng.gen_range(2) == 0;
            ClientStreamEvent::BulkFetchSucceeded {
                generation: gen_token,
                context_rev: timers.in_flight_ctx_rev,
                version: versions.get(rng.gen_range(versions.len())).cloned(),
                etag: etags.get(rng.gen_range(etags.len())).cloned(),
                flags_changed: false,
                ticket: with_ticket
                    .then(|| EventTicket::new(TICKET_1).ok())
                    .flatten(),
                stream_url: with_ticket.then(|| stream_url.clone()),
            }
        }
        3 => ClientStreamEvent::BulkFetchNotModified {
            generation: gen_token,
            context_rev: timers.in_flight_ctx_rev,
            etag: None,
        },
        4 => {
            let (status, retry_after, retryable) = random_status_and_retry_after(rng, statuses);
            ClientStreamEvent::BulkFetchFailed {
                generation: gen_token,
                context_rev: timers.in_flight_ctx_rev,
                status,
                retry_after,
                retryable,
                jitter_unit: rng.gen_unit_f64(),
                now,
            }
        }
        5 => ClientStreamEvent::SseConnected {
            connection_id: sse_cid,
        },
        6 | 7 => ClientStreamEvent::SseHintReceived {
            connection_id: sse_cid,
            version: if rng.gen_range(4) == 0 {
                None
            } else {
                versions.get(rng.gen_range(versions.len())).cloned()
            },
        },
        8 => ClientStreamEvent::SseDeleted {
            connection_id: sse_cid,
        },
        9 => {
            let (status, retry_after, retryable) = random_status_and_retry_after(rng, statuses);
            ClientStreamEvent::SseDisconnected {
                connection_id: sse_cid,
                retryable,
                status,
                retry_after,
                jitter_unit: rng.gen_unit_f64(),
            }
        }
        10 if timers.reconnect_armed => {
            timers.reconnect_armed = false;
            ClientStreamEvent::ReconnectTimerFired
        }
        11 if timers.retry_armed => {
            timers.retry_armed = false;
            ClientStreamEvent::RetryTimerFired
        }
        12 if timers.poll_armed => {
            timers.poll_armed = false;
            ClientStreamEvent::PollTimerFired
        }
        13 => {
            *ctx_counter += 1;
            ClientStreamEvent::ContextChanged {
                context_rev: *ctx_counter,
                clear_snapshot: rng.gen_range(2) == 0,
                now,
            }
        }
        14 if state.is_paused() => ClientStreamEvent::Resume { now },
        14 => ClientStreamEvent::Pause { now },
        15 if rng.gen_range(10) == 0 => ClientStreamEvent::Shutdown,
        _ => ClientStreamEvent::Resume { now },
    }
}

fn accepted_bulk_context_rev(state: &ClientStreamState, event: &ClientStreamEvent) -> Option<u64> {
    if !state.refresh_in_flight()
        || matches!(
            state.phase(),
            ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
        )
    {
        return None;
    }
    match event {
        ClientStreamEvent::BulkFetchSucceeded {
            generation,
            context_rev,
            ..
        } if *generation == state.generation() && *context_rev == state.context_revision() => {
            Some(*context_rev)
        }
        ClientStreamEvent::BulkFetchNotModified {
            generation,
            context_rev,
            ..
        } if state.has_snapshot()
            && *generation == state.generation()
            && *context_rev == state.context_revision() =>
        {
            Some(*context_rev)
        }
        _ => None,
    }
}

#[test]
fn randomized_client_stream_state_machine_invariants() {
    let mut rng = XorShift64::new(0xdead_beef_cafe_babe);
    let versions = [
        ConfigVersion::new(SHA256_V1).unwrap(),
        ConfigVersion::new(SHA256_V2).unwrap(),
        ConfigVersion::new(SHA256_V3).unwrap(),
        ConfigVersion::new(SHA256_V4).unwrap(),
    ];
    let etags = [Etag::new("\"c1\"").unwrap(), Etag::new("\"c2\"").unwrap()];
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();
    let statuses = [
        None,
        Some(StatusCode::TOO_MANY_REQUESTS),
        Some(StatusCode::SERVICE_UNAVAILABLE),
        Some(StatusCode::BAD_GATEWAY),
        Some(StatusCode::BAD_REQUEST),
        Some(StatusCode::UNAUTHORIZED),
        Some(StatusCode::FORBIDDEN),
    ];

    let base_now = ManualClock::default().now().into_std();
    for _seed in 0..300 {
        let retry = RetryPolicy::new(4, Duration::from_millis(50), Duration::from_secs(5), 0.2);
        let sse_retry =
            RetryPolicy::new(4, Duration::from_millis(100), Duration::from_secs(10), 0.2);
        let mut state = ClientStreamState::new(retry, sse_retry);
        let mut timers = SimulatedClientTimers::default();
        let mut was_shutdown = false;
        let mut ctx_counter: u64 = 0;
        let mut elapsed_secs: u64 = 0;

        for _step in 0..100 {
            elapsed_secs += u64::try_from(rng.gen_range(60)).unwrap();
            let now = base_now + Duration::from_secs(elapsed_secs);
            let prev_in_flight = state.refresh_in_flight();
            let prev_gen = state.generation();
            let event = next_random_client_event(
                &mut rng,
                &state,
                &mut timers,
                &mut ctx_counter,
                &versions,
                &etags,
                &statuses,
                &stream_url,
                now,
            );
            let snap = ClientStepSnapshot {
                prev_phase: state.phase(),
                prev_in_flight,
                prev_auth_stopped: state.is_auth_stopped(),
                was_shutdown,
                is_pause_event: matches!(event, ClientStreamEvent::Pause { .. }),
                is_matching_hint: matches!(
                    &event,
                    ClientStreamEvent::SseHintReceived {
                        connection_id,
                        version: Some(version),
                    } if *connection_id == state.active_sse_connection_id()
                        && state.sse_state() == SseConnectionState::Connected
                        && state.version() == Some(version)
                ),
                is_stale_response: matches!(
                    &event,
                    ClientStreamEvent::BulkFetchSucceeded { generation, .. }
                        | ClientStreamEvent::BulkFetchNotModified { generation, .. }
                        | ClientStreamEvent::BulkFetchFailed { generation, .. }
                        if !prev_in_flight || *generation != prev_gen
                ),
            };
            let applied_rev = accepted_bulk_context_rev(&state, &event);
            let (next, fx) = state.transition(event);
            if let Some(rev) = applied_rev {
                timers.applied_ctx_rev = rev;
            }
            if !next.refresh_in_flight() {
                timers.in_flight_requested_sse = false;
            }
            timers.apply_effects(&fx);
            assert_client_stream_invariants(&snap, &timers, &next, &fx);
            if next.phase() == ClientStreamPhase::ShutDown {
                was_shutdown = true;
            }
            state = next;
        }
    }
}

// ============================================================================
// 7. LRU + TTL Cache Tests
// ============================================================================

#[test]
fn lru_ttl_cache_semantics_and_boundaries() {
    let mut disabled: EvaluationCache<String, i32> =
        EvaluationCache::new(0, Duration::from_secs(10));
    disabled.insert("a".to_owned(), 1, Duration::ZERO);
    assert!(disabled.is_empty());
    assert_eq!(disabled.get(&"a".to_owned(), Duration::ZERO), None);

    let mut zero_ttl: EvaluationCache<String, i32> = EvaluationCache::new(4, Duration::ZERO);
    zero_ttl.insert("a".to_owned(), 1, Duration::from_secs(5));
    assert!(zero_ttl.is_empty());
    assert_eq!(zero_ttl.get(&"a".to_owned(), Duration::from_secs(5)), None);

    let mut cache = EvaluationCache::new(2, Duration::from_secs(10));
    cache.insert("k1".to_owned(), 100, Duration::from_secs(5));

    let just_before = Duration::from_secs(15) - Duration::from_nanos(1);
    assert_eq!(cache.get(&"k1".to_owned(), just_before), Some(&100));
    assert_eq!(cache.get(&"k1".to_owned(), Duration::from_secs(15)), None);
    assert!(cache.is_empty());

    let t0 = Duration::from_secs(1);
    cache.insert("a".to_owned(), 1, t0);
    cache.insert("b".to_owned(), 2, t0);
    assert_eq!(cache.get(&"a".to_owned(), t0), Some(&1));
    cache.insert("c".to_owned(), 3, t0);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get(&"b".to_owned(), t0), None);
    assert_eq!(cache.get(&"a".to_owned(), t0), Some(&1));
    assert_eq!(cache.get(&"c".to_owned(), t0), Some(&3));

    cache.insert("a".to_owned(), 10, Duration::from_secs(8));
    assert_eq!(
        cache.get(&"a".to_owned(), Duration::from_secs(12)),
        Some(&10)
    );
    assert_eq!(cache.get(&"c".to_owned(), Duration::from_secs(12)), None);

    cache.insert("x".to_owned(), 1, Duration::from_secs(10));
    cache.insert("y".to_owned(), 2, Duration::from_secs(20));
    assert_eq!(cache.remove(&"a".to_owned()), None);
    assert_eq!(cache.prune_expired(Duration::from_secs(20)), 1);
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.get(&"y".to_owned(), Duration::from_secs(25)),
        Some(&2)
    );
    cache.clear();
    assert!(cache.is_empty());

    let mut stress = EvaluationCache::new(8, Duration::from_secs(5));
    let mut rng = XorShift64::new(0x9999_8888_7777_6666);
    let mut now = Duration::ZERO;
    for i in 0..2_000 {
        now += Duration::from_millis(u64::try_from(rng.gen_range(500)).unwrap());
        let key = format!("k-{}", rng.gen_range(16));
        match rng.gen_range(4) {
            0 => stress.insert(key, i, now),
            1 => {
                let _ = stress.get(&key, now);
            }
            2 => {
                let _ = stress.remove(&key);
            }
            _ => {
                let _ = stress.prune_expired(now);
            }
        }
        assert!(stress.len() <= 8);
    }

    let store: SnapshotStore<u64> = SnapshotStore::empty();
    assert!(store.load().is_none());
    let s1 = Arc::new(42);
    store.store(Arc::clone(&s1));
    assert!(Arc::ptr_eq(&store.load().unwrap(), &s1));
    store.clear();
    assert!(store.load().is_none());
}

// ============================================================================
// 8. Opus 5.5 MF1–MF6, TLA+ Bugs 1–5, and Should-Fix Regression Tests
// ============================================================================

fn test_stream_url() -> Result<Url, url::ParseError> {
    Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events")
}

fn boot_connected_client_stream(
    version: &ConfigVersion,
) -> Result<(ClientStreamState, SseConnectionId), String> {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let ticket = EventTicket::new(TICKET_1).map_err(|e| e.to_string())?;
    let stream_url = test_stream_url().map_err(|e| e.to_string())?;
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(version.clone()),
        etag: None,
        flags_changed: false,
        ticket: Some(ticket),
        stream_url: Some(stream_url),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });
    Ok((state, conn1))
}

#[test]
fn mf1_sse_401_rediscovers_fresh_ticket_without_revoking_auth() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    let (state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: false,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert!(!state.is_auth_stopped(), "SSE 401 must NOT revoke auth");
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::EmitStatus { .. })),
        "SSE 401 with valid snapshot must not emit ProviderEvent::Error"
    );
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleReconnectTimer { delay } if *delay == Duration::from_secs(2)
    )));

    let (state, fx) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    let g2 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g2,
        context_rev: 0,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_2).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connecting);
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ConnectSse { .. }))
    );
    let conn2 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn2,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connected);
}

#[test]
fn mf1_sse_403_falls_back_to_polling_and_recovers_later() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    let (state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: false,
        status: Some(StatusCode::FORBIDDEN),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert!(!state.is_auth_stopped(), "SSE 403 must NOT revoke auth");
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::EmitStatus { .. }))
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::SchedulePollTimer { .. }))
    );

    let (state, fx) = state.transition(ClientStreamEvent::PollTimerFired);
    let g2 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));
    // Server still disabled (no ticket) -> stays Disconnected and schedules another poll.
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g2,
        context_rev: 0,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::SchedulePollTimer { .. }))
    );

    // Later poll receives a ticket once rollback ends -> SSE recovers!
    let (state, _) = state.transition(ClientStreamEvent::PollTimerFired);
    let g3 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g3,
        context_rev: 0,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_3).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connecting);
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ConnectSse { .. }))
    );
}

#[test]
fn mf2_stale_sse_connection_id_events_are_ignored() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();

    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(stream_url.clone()),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });

    let now = ManualClock::default().now().into_std();
    // Pause -> Resume -> open conn2
    let (state, _) = state.transition(ClientStreamEvent::Pause { now });
    // Late SseConnected from conn1 while paused is ignored.
    let (state, fx) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });
    assert!(fx.is_empty());

    let (state, _) = state.transition(ClientStreamEvent::Resume { now });
    let g2 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g2,
        context_rev: 0,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_2).unwrap()),
        stream_url: Some(stream_url),
    });
    let conn2 = state.active_sse_connection_id();
    assert!(conn2 > conn1);

    // Late SseDisconnected, SseHintReceived, and SseDeleted from conn1 MUST be ignored!
    let (state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: true,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert!(fx.is_empty());
    assert_eq!(state.sse_state(), SseConnectionState::Connecting);

    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn2,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connected);

    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2),
    });
    assert!(fx.is_empty());
    assert!(!state.refresh_in_flight());

    let (state, fx) = state.transition(ClientStreamEvent::SseDeleted {
        connection_id: conn1,
    });
    assert!(fx.is_empty());
    assert_eq!(state.sse_state(), SseConnectionState::Connected);
}

#[test]
#[allow(clippy::too_many_lines)]
fn mf3_running_dirty_preserves_pending_hint_and_respects_retry_after() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url =
        Url::parse("https://api.cloudflare.com/v1/a/apps/b/configuration-events").unwrap();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();

    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1.clone()),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(stream_url),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });

    let now = ManualClock::default().now().into_std();
    // Context 1 starts reconciling; while in flight, hint v2 and Context 2 both arrive.
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gc1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v2.clone()))
    );

    // Context 1 succeeds with old v1 -> RunningDirty carries flag_config_etag = Some(v2)!
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gc1,
        context_rev: 1,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 2,
            flag_config_etag: Some(ver),
            ..
        } if ver == &v2
    )));

    // Now test RunningDirty + BulkFetchFailed(429, Retry-After: 17s):
    // must NOT tight-loop; must schedule RetryTimer(17s) and preserve pending_hint!
    let gc2 = state.generation();
    let v3 = ConfigVersion::new(SHA256_V3).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v3.clone()),
    });
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 3,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gc2,
        context_rev: 2,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(17)),
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert!(!state.refresh_in_flight());
    assert_eq!(state.reconciliation(), ReconciliationState::Pending);
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v3.clone()))
    );
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleRetryTimer { delay } if *delay == Duration::from_secs(17)
    )));
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );

    // RetryTimerFired picks up context_rev 3 AND carries flag_config_etag = Some(v3)!
    let (state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::Running {
            target_context_rev: 3
        }
    );
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 3,
            flag_config_etag: Some(ver),
            ..
        } if ver == &v3
    )));
}

#[test]
fn mf4_evaluate_get_rejects_coerce_query_param_corruption_and_unsafe_ints() {
    let endpoint = test_endpoint().unwrap();
    let opts = RequestOptions::default();

    // Strings that Flagship's coerceQueryParam would turn into bool or number MUST force POST.
    for (attr, val) in [
        ("flag", "true"),
        ("flag", "false"),
        ("num_str", "12345"),
        ("zero", "0"),
        ("neg", "-42"),
        ("flt", "3.14"),
    ] {
        let ctx = normalize_context(&EvaluationContext::new().with(attr, val)).unwrap();
        assert!(
            ctx.requires_post(),
            "expected requires_post() for {attr}={val:?}"
        );
        assert!(
            build_evaluate_get_request(&endpoint, "dark-mode", &ctx, &opts).is_err(),
            "expected GET rejection for {attr}={val:?}"
        );
    }

    // targetingKey is ALSO coerced by coerceQueryParam on GET!
    for tk in ["true", "false", "12345", "0"] {
        let ctx = normalize_context(&EvaluationContext::new().with_targeting_key(tk)).unwrap();
        assert!(
            ctx.requires_post(),
            "expected requires_post() for targetingKey={tk:?}"
        );
        assert!(build_evaluate_get_request(&endpoint, "dark-mode", &ctx, &opts).is_err());
    }

    // Integers outside JS safe integer range (2^53 - 1) MUST force POST so server doesn't leave them as strings.
    for unsafe_int in [9_007_199_254_740_992_i64, -9_007_199_254_740_992_i64] {
        let ctx = normalize_context(&EvaluationContext::new().with("big", unsafe_int)).unwrap();
        assert!(ctx.requires_post());
        assert!(build_evaluate_get_request(&endpoint, "dark-mode", &ctx, &opts).is_err());
    }

    // Safe values (non-coerced strings like "007", "user-42", and safe integer 2^53 - 1) remain GET-eligible.
    let safe_ctx = normalize_context(
        &EvaluationContext::new()
            .with_targeting_key("user-42")
            .with("padded", "007")
            .with("max_safe", 9_007_199_254_740_991_i64)
            .with("enabled", true),
    )
    .unwrap();
    assert!(!safe_ctx.requires_post());
    assert!(build_evaluate_get_request(&endpoint, "dark-mode", &safe_ctx, &opts).is_ok());
}

#[test]
fn mf6_permissive_event_streams_and_metadata_version_parsing() {
    // Malformed first/second/third entries (non-object, missing url, missing ticket)
    // must NOT abort parsing before reaching the valid 4th entry; inactivityDelaySec=0
    // clamps to MIN_SSE_INACTIVITY_DELAY (10s); non-string metadata.version is ignored.
    let bulk_body = format!(
        r#"{{
            "flags": [{{"key": "f1", "value": true, "reason": "STATIC"}}],
            "metadata": {{"version": 12345}},
            "eventStreams": [
                "not-an-object",
                {{"type": "websocket", "url": "wss://example.com"}},
                {{"type": "sse", "url": "https://api.cloudflare.com/no-ticket"}},
                {{"type": "sse", "url": "https://api.cloudflare.com/bad-ticket?ticket=bad%20ticket"}},
                {{
                    "type": "sse",
                    "url": "https://api.cloudflare.com/v1/a/apps/b/configuration-events?ticket={TICKET_1}&extra=1",
                    "inactivityDelaySec": 0
                }}
            ]
        }}"#
    );
    let resp = Response::builder()
        .status(StatusCode::OK)
        .body(bulk_body.into_bytes())
        .unwrap();
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&resp, 1_700_000_000).unwrap()
    else {
        panic!("expected evaluated payload");
    };
    assert_eq!(payload.flags.len(), 1);
    assert!(payload.version.is_none());
    let adv = payload
        .event_stream
        .expect("should skip malformed entries and find valid SSE");
    assert_eq!(adv.inactivity_delay, Some(MIN_SSE_INACTIVITY_DELAY));
    assert_eq!(
        adv.stream_url.as_str(),
        "https://api.cloudflare.com/v1/a/apps/b/configuration-events"
    );
    assert_eq!(adv.ticket.consume(), TICKET_1);

    // Float inactivityDelaySec also parses permissively on definitions response!
    let defs_body = format!(
        r#"{{
            "flags": {{}},
            "metadata": {{"version": ["not-a-string"]}},
            "eventStreams": [{{
                "type": "sse",
                "url": "https://api.cloudflare.com/v1/a/apps/b/configuration-events?ticket={TICKET_2}",
                "inactivityDelaySec": 45.5
            }}]
        }}"#
    );
    let defs_resp = Response::builder()
        .status(StatusCode::OK)
        .body(defs_body.into_bytes())
        .unwrap();
    let DefinitionsResponse::Updated {
        version,
        event_stream,
        ..
    } = parse_definitions_response(&defs_resp, 1_700_000_000).unwrap()
    else {
        panic!("expected updated definitions");
    };
    assert!(version.is_none());
    let adv2 = event_stream.expect("expected valid SSE advertisement");
    assert_eq!(adv2.inactivity_delay, Some(Duration::from_millis(45_500)));
    assert_eq!(adv2.ticket.consume(), TICKET_2);
}

#[test]
fn tla_bug1_and_bug2_reconciliation_pending_promotion_and_clearing() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();

    let now = ManualClock::default().now().into_std();
    // TLA+ Bug 1: Pause -> ContextChanged -> Resume while bulk fetch is in flight
    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::Pause { now });
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert_eq!(state.reconciliation(), ReconciliationState::Pending);
    let (state, _) = state.transition(ClientStreamEvent::Resume { now });
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::RunningDirty {
            active_context_rev: 0,
            pending_context_rev: 1,
        }
    );
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { context_rev: 1, .. }))
    );
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::Running {
            target_context_rev: 1
        }
    );

    // TLA+ Bug 2: Pending clears to Idle on non-retry/non-resume fetch (SseHintReceived
    // when not in RetryArmed backoff, e.g. after a non-retryable 400 failure).
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ctx = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_ctx,
        context_rev: 1,
        status: Some(StatusCode::BAD_REQUEST),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.reconciliation(), ReconciliationState::Pending);
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    assert_eq!(
        state.reconciliation(),
        ReconciliationState::Running {
            target_context_rev: 1
        }
    );
    let gen_hint = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_hint,
        context_rev: 1,
        version: Some(v2),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    assert_eq!(state.reconciliation(), ReconciliationState::Idle);
}

#[test]
fn tla_bug3_and_bug4_pending_sse_reconnect_during_in_flight_fetch() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();

    // TLA+ Bug 3: ReconnectTimerFired while refresh_in_flight == true
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let gen_hint = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: true,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    let (state, fx) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    assert!(fx.is_empty());
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(state.pending_sse_reconnect());
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_hint,
        context_rev: 0,
        version: Some(v2.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(state.refresh_in_flight());
    assert!(!state.pending_sse_reconnect());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));

    let now = ManualClock::default().now().into_std();
    // TLA+ Bug 4: Pause -> Resume during a non-SSE fetch triggers SSE discovery on completion
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let gen_non_sse = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::Pause { now });
    let (state, _) = state.transition(ClientStreamEvent::Resume { now });
    assert!(state.pending_sse_reconnect());
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_non_sse,
        context_rev: 0,
        version: Some(v2),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(state.refresh_in_flight());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));
}

#[test]
fn tla_bug5_stale_pending_hint_after_failed_fetch_does_not_fetch_backward() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let v3 = ConfigVersion::new(SHA256_V3).unwrap();

    let now = ManualClock::default().now().into_std();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_failed = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2),
    });
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_failed,
        context_rev: 1,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });

    // Newer hint v3 arrives while RetryArmed -> queues v3 (overwriting stale v2) without
    // bypassing retry backoff; then RetryTimerFired launches v3 and never fetches backward!
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v3.clone()),
    });
    assert!(
        fx.is_empty(),
        "SseHintReceived while RetryArmed must queue without storming"
    );
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v3.clone()))
    );
    let (state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    let gen_v3 = state.generation();
    assert!(state.pending_hint().is_none());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            ..
        } if ver == &v3
    )));

    // When v3 succeeds, NO backward fetch for v2 is emitted!
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_v3,
        context_rev: 1,
        version: Some(v3),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(!state.refresh_in_flight());
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );

    // Versionless refetchEvaluation keeps SSE alive and triggers unversioned fetch.
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connected);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: None,
            ..
        }
    )));
}

#[test]
fn unversioned_hint_preserves_sse_discovery_and_non_retryable_failure_arms_poll() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Queue a versionless hint while a fetch is in flight, then drop SSE via 403 ->
    // when the in-flight fetch completes, draining PendingHint::Unversioned MUST keep
    // request_event_stream: true (unlike PendingHint::Deleted).
    let now = ManualClock::default().now().into_std();
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ctx = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert_eq!(state.pending_hint(), Some(&PendingHint::Unversioned));
    let (state, _) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: false,
        status: Some(StatusCode::FORBIDDEN),
        retry_after: None,
        jitter_unit: 0.0,
    });
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_ctx,
        context_rev: 1,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: None,
            request_event_stream: true,
            ..
        }
    )));

    // Non-retryable BulkFetchFailed (e.g. HTTP 400) schedules PollTimer so the client
    // never strands Disconnected SSE or Pending reconciliation.
    let gen_bad = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_bad,
        context_rev: 1,
        status: Some(StatusCode::BAD_REQUEST),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.phase(), ClientStreamPhase::Stale);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::SchedulePollTimer { delay } if *delay == DEFAULT_CLIENT_POLL_INTERVAL
    )));
}

#[test]
fn sse_parser_whatwg_finish_retry_keepalive_and_partial_errors() {
    // 1. WHATWG finish() MUST discard an incomplete event without closing blank line!
    let mut parser = SseParser::new();
    let out = parser.feed(b"data: incomplete-no-blank-line\n").unwrap();
    assert_eq!(out.frames, Vec::new());
    assert!(out.saw_activity);
    parser.finish();
    // Subsequent feed starts cleanly without leaking the discarded incomplete event.
    let out2 = parser.feed(b"data: fresh\n\n").unwrap();
    assert_eq!(out2.frames.len(), 1);
    assert_eq!(out2.frames[0].data, "fresh");

    // 2. retry:-only block updates last_retry_ms() and output.retry_ms immediately!
    let mut parser = SseParser::new();
    let out = parser.feed(b"retry: 4500\n\n").unwrap();
    assert_eq!(out.frames, Vec::new());
    assert!(out.saw_activity);
    assert_eq!(out.retry_ms, Some(4500));
    assert_eq!(parser.last_retry_ms(), Some(4500));

    // 3. `: keepalive\n\n` sets saw_activity = true with no frames!
    let mut parser = SseParser::new();
    let out = parser.feed(b": keepalive\n\n").unwrap();
    assert_eq!(out.frames, Vec::new());
    assert!(out.saw_activity);
    assert_eq!(out.retry_ms, None);

    // 4. Parse error partway through chunk preserves earlier valid frames!
    let mut parser = SseParser::with_limits(32, 64);
    let chunk = b"data: valid-frame\n\ndata: this-line-is-way-too-long-for-32-byte-limit\n\n";
    let err = parser.feed(chunk).unwrap_err();
    assert_eq!(err.error, SseParseError::LineTooLong { limit: 32 });
    assert_eq!(err.partial.frames.len(), 1);
    assert_eq!(err.partial.frames[0].data, "valid-frame");
}

#[test]
fn codec_classify_sse_connect_response_and_forbidden_headers() {
    let mut sse_headers = HeaderMap::new();
    sse_headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    assert_eq!(
        classify_sse_connect_response(StatusCode::OK, &sse_headers, 1_700_000_000),
        SseConnectOutcome::Connected
    );

    let mut json_headers = HeaderMap::new();
    json_headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    assert!(matches!(
        classify_sse_connect_response(StatusCode::OK, &json_headers, 1_700_000_000),
        SseConnectOutcome::NonRetryableError {
            status: StatusCode::OK,
            ..
        }
    ));

    let empty = HeaderMap::new();
    assert!(matches!(
        classify_sse_connect_response(StatusCode::UNAUTHORIZED, &empty, 1_700_000_000),
        SseConnectOutcome::TicketRejected { .. }
    ));
    assert!(matches!(
        classify_sse_connect_response(StatusCode::FORBIDDEN, &empty, 1_700_000_000),
        SseConnectOutcome::NotificationsDisabled { .. }
    ));
    for status in [
        StatusCode::NOT_FOUND,
        StatusCode::METHOD_NOT_ALLOWED,
        StatusCode::UPGRADE_REQUIRED,
        StatusCode::FOUND,
    ] {
        assert!(matches!(
            classify_sse_connect_response(status, &empty, 1_700_000_000),
            SseConnectOutcome::NonRetryableError { status: s, .. } if s == status
        ));
    }

    let mut ra_headers = HeaderMap::new();
    ra_headers.insert(http::header::RETRY_AFTER, HeaderValue::from_static("60"));
    assert!(matches!(
        classify_sse_connect_response(StatusCode::TOO_MANY_REQUESTS, &ra_headers, 1_700_000_000),
        SseConnectOutcome::RetryableError {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some(d),
            ..
        } if d == Duration::from_secs(60)
    ));
    assert!(matches!(
        classify_sse_connect_response(StatusCode::SERVICE_UNAVAILABLE, &empty, 1_700_000_000),
        SseConnectOutcome::RetryableError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            ..
        }
    ));

    // Unsafe user-supplied headers and flagship-event-stream override are rejected.
    for forbidden in [
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "te",
        "upgrade",
        "trailer",
        "flagship-event-stream",
    ] {
        let opts = RequestOptions {
            static_headers: vec![(forbidden.to_owned(), "evil".to_owned())],
            ..RequestOptions::default()
        };
        assert!(
            merge_request_headers(&opts, false, false, &[]).is_err(),
            "expected forbidden user header {forbidden} to be rejected"
        );
    }
}

#[test]
fn sanitizer_underscore_keys_json_fields_and_plain_english() {
    let input = "client_secret=s1&refresh_token=s2&id_token=s3&x_api_key=s4&sig=s5&signature=s6&jwt=s7&session=s8&flag_key=keepme";
    let out = sanitize_text(input, 512);
    for secret in ["s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8"] {
        assert!(
            !out.contains(secret),
            "expected {secret} to be redacted in {out}"
        );
    }
    assert!(
        out.contains("flag_key=keepme"),
        "flag_key should stay intact: {out}"
    );

    let json_input = r#"{"token":"sec-t","secret":"sec-s","ticket":"sec-tk","client_secret":"sec-cs","key":"dark-mode"}"#;
    let json_out = sanitize_text(json_input, 512);
    for secret in ["sec-t", "sec-s", "sec-tk", "sec-cs"] {
        assert!(
            !json_out.contains(secret),
            "expected JSON {secret} to be redacted in {json_out}"
        );
    }
    assert!(
        json_out.contains(r#""key":"dark-mode""#),
        "OFREP flag key should not be redacted: {json_out}"
    );

    // Plain English "invalid token provided" must NOT be mangled!
    assert_eq!(
        sanitize_text("invalid token provided", 512),
        "invalid token provided"
    );
}

#[test]
fn context_key_utf16_astral_length_and_cache_prunes_expired_before_live_eviction() {
    // Each '😀' is 1 Unicode scalar value, 4 UTF-8 bytes, and 2 UTF-16 code units.
    // 128 * 2 = 256 UTF-16 code units (at limit -> OK); 129 * 2 = 258 (over limit -> Err).
    let astral_ok = "😀".repeat(128);
    let astral_over = "😀".repeat(129);
    assert!(normalize_context(&EvaluationContext::new().with(astral_ok, true)).is_ok());
    assert!(normalize_context(&EvaluationContext::new().with(astral_over, true)).is_err());

    // Cache: at full capacity, prune expired entry at head before evicting a live tail entry!
    let mut cache = EvaluationCache::new(2, Duration::from_secs(10));
    cache.insert("old".to_owned(), 1, Duration::from_secs(0)); // expires at 10s
    cache.insert("new".to_owned(), 2, Duration::from_secs(5)); // expires at 15s
    // Touch "old" at t=9s so "old" moves to head and "new" becomes LRU tail!
    assert_eq!(
        cache.get(&"old".to_owned(), Duration::from_secs(9)),
        Some(&1)
    );
    // At t=11s, "old" (head) is EXPIRED while "new" (tail) is LIVE.
    // Inserting "third" must prune "old" instead of evicting live "new"!
    cache.insert("third".to_owned(), 3, Duration::from_secs(11));
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.get(&"new".to_owned(), Duration::from_secs(11)),
        Some(&2)
    );
    assert_eq!(
        cache.get(&"third".to_owned(), Duration::from_secs(11)),
        Some(&3)
    );
    assert_eq!(cache.get(&"old".to_owned(), Duration::from_secs(11)), None);
}

#[test]
fn polling_state_deduplicates_unchanged_200_and_consecutive_init_errors() {
    let policy = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(8), 0.0);
    let state = PollingState::new(Duration::from_secs(30), policy);

    let now = ManualClock::default().now().into_std();
    // Consecutive pre-snapshot failures emit ProviderEvent::Error only ONCE.
    let (state, _) = state.transition(PollingEvent::Start);
    let g1 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g1,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert!(fx.contains(&PollingEffect::EmitStatus {
        event: ProviderEvent::Error,
        fatal: false,
    }));

    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g2,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert!(
        !fx.iter()
            .any(|e| matches!(e, PollingEffect::EmitStatus { .. })),
        "consecutive pre-snapshot failure should not repeat Error"
    );

    // First success emits Ready.
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let e1 = Etag::new("\"e1\"").unwrap();
    let e2 = Etag::new("\"e2\"").unwrap();
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g3 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g3,
        response: PollingFetchOutcome::Updated {
            etag: Some(e1.clone()),
            version: Some(v1),
            flags_changed: true,
        },
    });
    assert!(fx.contains(&PollingEffect::EmitStatus {
        event: ProviderEvent::Ready,
        fatal: false,
    }));

    // Subsequent 200 with changed version/etag but flags_changed == false must NOT emit ConfigurationChanged!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g4 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g4,
        response: PollingFetchOutcome::Updated {
            etag: Some(e2.clone()),
            version: Some(v2.clone()),
            flags_changed: false,
        },
    });
    assert!(
        !fx.iter().any(|e| matches!(
            e,
            PollingEffect::EmitStatus {
                event: ProviderEvent::ConfigurationChanged,
                ..
            }
        )),
        "200 with flags_changed == false must not emit ConfigurationChanged even when version/etag changed"
    );

    // Subsequent 200 with identical version/etag but flags_changed == true MUST emit ConfigurationChanged!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g5 = state.generation();
    let (_state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g5,
        response: PollingFetchOutcome::Updated {
            etag: Some(e2),
            version: Some(v2),
            flags_changed: true,
        },
    });
    assert!(
        fx.contains(&PollingEffect::EmitStatus {
            event: ProviderEvent::ConfigurationChanged,
            fatal: false,
        }),
        "200 with flags_changed == true must emit ConfigurationChanged even when version/etag stayed identical"
    );
    let _ = e1;
}

// ============================================================================
// 9. Opus 5.5 Milestone 3 Re-Review Regression Tests (MF-A, SF1–SF4, Nits)
// ============================================================================

fn assert_sse_backoff_escalates_and_resets_after_connected(
    status: StatusCode,
    retryable: bool,
) -> Result<(), String> {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let stream_url = test_stream_url().map_err(|e| e.to_string())?;
    let v1 = ConfigVersion::new(SHA256_V1).map_err(|e| e.to_string())?;

    let mut state = ClientStreamState::new(retry, sse_retry);
    let (next, _) = state.transition(ClientStreamEvent::Start);
    state = next;

    let mut delays = Vec::new();
    for ticket_raw in [TICKET_1, TICKET_2, TICKET_3] {
        let g = state.generation();
        let ticket = EventTicket::new(ticket_raw).map_err(|e| e.to_string())?;
        let (next, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
            generation: g,
            context_rev: 0,
            version: Some(v1.clone()),
            etag: None,
            flags_changed: false,
            ticket: Some(ticket),
            stream_url: Some(stream_url.clone()),
        });
        state = next;
        let conn_id = fx
            .iter()
            .find_map(|e| match e {
                ClientStreamEffect::ConnectSse { connection_id, .. } => Some(*connection_id),
                _ => None,
            })
            .ok_or("expected ConnectSse")?;

        let (next, fx) = state.transition(ClientStreamEvent::SseDisconnected {
            connection_id: conn_id,
            retryable,
            status: Some(status),
            retry_after: None,
            jitter_unit: 0.0,
        });
        state = next;
        let delay = fx
            .iter()
            .find_map(|e| match e {
                ClientStreamEffect::ScheduleReconnectTimer { delay } => Some(*delay),
                _ => None,
            })
            .ok_or("expected ScheduleReconnectTimer")?;
        delays.push(delay);

        let (next, _) = state.transition(ClientStreamEvent::ReconnectTimerFired);
        state = next;
    }
    assert_eq!(
        delays,
        vec![
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
        ],
        "SSE {status} reconnect delays must grow exponentially across ConnectSse cycles"
    );

    // Real SseConnected resets consecutive_sse_failures back to 0.
    let g = state.generation();
    let ticket = EventTicket::new(TICKET_1).map_err(|e| e.to_string())?;
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g,
        context_rev: 0,
        version: Some(v1),
        etag: None,
        flags_changed: false,
        ticket: Some(ticket),
        stream_url: Some(stream_url),
    });
    let conn_ok = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn_ok,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connected);
    let (_state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn_ok,
        retryable,
        status: Some(status),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleReconnectTimer { delay } if *delay == Duration::from_secs(2)
    )));
    Ok(())
}

#[test]
fn mfa_sse_backoff_escalates_across_repeated_503_and_401_until_sse_connected() {
    assert_sse_backoff_escalates_and_resets_after_connected(StatusCode::SERVICE_UNAVAILABLE, true)
        .unwrap();
    assert_sse_backoff_escalates_and_resets_after_connected(StatusCode::UNAUTHORIZED, false)
        .unwrap();
}

#[test]
fn sf1_unversioned_hint_does_not_overwrite_queued_versioned_hint() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let v3 = ConfigVersion::new(SHA256_V3).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Start an in-flight fetch via v2 hint.
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let g_v2 = state.generation();
    assert!(state.refresh_in_flight());

    // Queue a versioned v3 hint while in flight, then receive a versionless None hint.
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v3.clone()),
    });
    assert!(fx.is_empty());
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v3.clone()))
    );

    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert!(fx.is_empty());
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v3.clone())),
        "unversioned hint must NOT downgrade queued Versioned hint"
    );

    // Completing the in-flight fetch must preserve flag_config_etag = Some(v3).
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g_v2,
        context_rev: 0,
        version: Some(v2),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(state.refresh_in_flight());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            ..
        } if ver == &v3
    )));

    // Conversely, an Unversioned hint CAN still be upgraded by a subsequent Versioned hint.
    let v4 = ConfigVersion::new(SHA256_V4).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert_eq!(state.pending_hint(), Some(&PendingHint::Unversioned));
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v4.clone()),
    });
    assert_eq!(state.pending_hint(), Some(&PendingHint::Versioned(v4)));
}

#[test]
fn sf3_cache_min_expires_at_skips_live_scan_and_prunes_once_expired() {
    let mut cache = EvaluationCache::new(2, Duration::from_secs(10));
    assert_eq!(cache.min_expires_at(), None);

    cache.insert("k1".to_owned(), 1, Duration::from_secs(0)); // expires at 10s
    cache.insert("k2".to_owned(), 2, Duration::from_secs(5)); // expires at 15s
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(10)));

    // At t=6s (< min_expires_at=10s), inserting at capacity must skip `prune_expired`
    // and evict LRU tail ("k1") in O(1). Because `prune_expired` was skipped,
    // `min_expires_at()` remains the conservative lower bound 10s (rather than recomputing 15s).
    cache.insert("k3".to_owned(), 3, Duration::from_secs(6)); // expires at 16s
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(10)));
    assert_eq!(cache.get(&"k1".to_owned(), Duration::from_secs(6)), None);
    assert_eq!(
        cache.get(&"k2".to_owned(), Duration::from_secs(6)),
        Some(&2)
    );
    assert_eq!(
        cache.get(&"k3".to_owned(), Duration::from_secs(6)),
        Some(&3)
    );

    // At t=10s (>= min_expires_at=10s), capacity insert triggers `prune_expired(10s)`,
    // refreshing `min_expires_at` to 15s before evicting LRU tail "k2".
    cache.insert("k4".to_owned(), 4, Duration::from_secs(10)); // expires at 20s
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(15)));

    // Once `now >= min_expires_at` and an expired entry sits at the MRU head while a
    // live entry sits at the LRU tail, `insert()` prunes the expired head instead of
    // evicting the live tail!
    cache.clear();
    assert_eq!(cache.min_expires_at(), None);
    cache.insert("early".to_owned(), 10, Duration::from_secs(0)); // expires at 10s
    cache.insert("late".to_owned(), 20, Duration::from_secs(5)); // expires at 15s
    // Promote "early" to MRU head so "late" becomes LRU tail.
    assert_eq!(
        cache.get(&"early".to_owned(), Duration::from_secs(9)),
        Some(&10)
    );
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(10)));
    // At t=10s (exact expiry boundary `now >= min_expires_at`), "early" is pruned and "late" survives!
    cache.insert("fresh".to_owned(), 30, Duration::from_secs(10)); // expires at 20s
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(15)));
    assert_eq!(
        cache.get(&"early".to_owned(), Duration::from_secs(10)),
        None
    );
    assert_eq!(
        cache.get(&"late".to_owned(), Duration::from_secs(10)),
        Some(&20)
    );
    assert_eq!(
        cache.get(&"fresh".to_owned(), Duration::from_secs(10)),
        Some(&30)
    );

    // Updating the sole entry updates `min_expires_at` directly; removing it resets to None.
    cache.clear();
    cache.insert("only".to_owned(), 1, Duration::from_secs(1));
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(11)));
    cache.insert("only".to_owned(), 2, Duration::from_secs(4));
    assert_eq!(cache.min_expires_at(), Some(Duration::from_secs(14)));
    assert_eq!(cache.remove(&"only".to_owned()), Some(2));
    assert_eq!(cache.min_expires_at(), None);
}

#[test]
fn sf4_context_with_flag_key_forces_post_and_rejects_get() {
    let endpoint = test_endpoint().unwrap();
    let opts = RequestOptions::default();

    let ctx = normalize_context(
        &EvaluationContext::new()
            .with_targeting_key("user-1")
            .with("flagKey", "custom-context-attr"),
    )
    .unwrap();
    assert!(ctx.requires_post());
    assert!(ctx.query_pairs("dark-mode").is_err());
    assert!(build_evaluate_get_request(&endpoint, "dark-mode", &ctx, &opts).is_err());

    let post_req = build_evaluate_request(&endpoint, "dark-mode", &ctx, &opts).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(post_req.body()).unwrap();
    assert_eq!(parsed["flagKey"], "dark-mode");
    assert_eq!(parsed["context"]["flagKey"], "custom-context-attr");
}

#[test]
fn nits_non_string_json_redaction_and_ofrep_bulk_isolation() {
    // 1. Non-string sensitive JSON values are redacted.
    let json_non_str = r#"{"token":12345,"secret":true,"ticket":false,"api_key":null,"credentials":{"pin":9876},"auth_key":[1,2,3],"count":42}"#;
    let sanitized = sanitize_text(json_non_str, 512);
    for field in [
        r#""token":"[REDACTED]""#,
        r#""secret":"[REDACTED]""#,
        r#""ticket":"[REDACTED]""#,
        r#""api_key":"[REDACTED]""#,
        r#""credentials":"[REDACTED]""#,
        r#""auth_key":"[REDACTED]""#,
    ] {
        assert!(sanitized.contains(field), "missing {field} in {sanitized}");
    }
    assert!(!sanitized.contains("12345"));
    assert!(!sanitized.contains("9876"));
    assert!(
        sanitized.contains(r#""count":42"#),
        "non-sensitive numeric field should remain intact: {sanitized}"
    );

    // 2. Per-flag malformed OFREP items in bulk responses are isolated without failing sibling flags.
    let bulk_body = br#"{
        "flags": [
            {"key": "good-a", "value": true, "reason": "STATIC"},
            "not-an-object",
            {"value": 123, "reason": "STATIC"},
            {"key": "bad-code", "errorCode": 500},
            {"key": "good-b", "value": "ok", "reason": "TARGETING_MATCH"}
        ]
    }"#;
    let resp = Response::builder()
        .status(StatusCode::OK)
        .body(bulk_body.to_vec())
        .unwrap();
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&resp, 1_700_000_000).unwrap()
    else {
        panic!("expected evaluated bulk response");
    };
    assert_eq!(payload.flags.len(), 5);
    assert!(matches!(
        &payload.flags[0],
        OfrepFlagOutcome::Success(s) if s.key == "good-a" && s.value == Some(Value::Bool(true))
    ));
    assert!(matches!(
        &payload.flags[1],
        OfrepFlagOutcome::Error(e) if e.key.is_none() && e.error_code == "PARSE_ERROR"
    ));
    assert!(matches!(
        &payload.flags[2],
        OfrepFlagOutcome::Error(e) if e.key.is_none() && e.error_code == "PARSE_ERROR"
    ));
    assert!(matches!(
        &payload.flags[3],
        OfrepFlagOutcome::Error(e) if e.key.as_deref() == Some("bad-code") && e.error_code == "GENERAL"
    ));
    assert!(matches!(
        &payload.flags[4],
        OfrepFlagOutcome::Success(s) if s.key == "good-b" && s.value == Some(Value::String("ok".to_owned()))
    ));
}

#[test]
fn nits_retry_timer_cancelled_on_out_of_band_bulk_success_and_not_modified() {
    let now = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();

    // Case 1: Out-of-band ContextChanged BulkFetchSucceeded cancels armed retry timer.
    let (state, _conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let g_fail = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail,
        context_rev: 1,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. }))
    );

    let (state, fx_ctx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert!(
        fx_ctx
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelRetryTimer)),
        "expected CancelRetryTimer when out-of-band ContextChanged preempts ordinary retry backoff"
    );
    let g_ok = state.generation();
    let (state, _fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g_ok,
        context_rev: 2,
        version: Some(v2),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    let (_state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(
        fx.is_empty(),
        "stale RetryTimerFired after CancelRetryTimer must be ignored"
    );

    // Case 2: Out-of-band ContextChanged preempting ordinary retry backoff also cancels retry timer on 304 path.
    let (state, conn2) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: None,
    });
    let g_fail2 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail2,
        context_rev: 0,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    let (state, fx_ctx2) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert!(
        fx_ctx2
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelRetryTimer)),
        "expected CancelRetryTimer when out-of-band ContextChanged preempts ordinary retry backoff"
    );
    let g_304 = state.generation();
    let (state, _fx) = state.transition(ClientStreamEvent::BulkFetchNotModified {
        generation: g_304,
        context_rev: 1,
        etag: None,
    });
    let (_state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(fx.is_empty());
}

// ============================================================================
// 10. Astra 6.3 Milestone 3 Regression Tests (MF1–MF4, Should-Fix, and Nits)
// ============================================================================

#[test]
fn astra_mf1_rollback_hint_during_in_flight_fetch_is_not_dropped() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let ver_b = ConfigVersion::new(SHA256_V2).unwrap();

    // Exact trace: loaded A -> hint B -> fetch B -> hint A -> response B -> follow-up fetch A -> response A
    let (state, conn1) = boot_connected_client_stream(&ver_a).unwrap();
    assert_eq!(state.version(), Some(&ver_a));

    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(ver_b.clone()),
    });
    let gen_b = state.generation();
    assert!(state.refresh_in_flight());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_b
    )));

    // Rollback hint A arrives while fetch B is in flight (even though state.version() == Some(A))!
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(ver_a.clone()),
    });
    assert!(fx.is_empty());
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(ver_a.clone())),
        "rollback hint A while fetch B is in flight must be queued, not dropped"
    );

    // Response B arrives -> updates state.version() to B and IMMEDIATELY launches follow-up fetch A!
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_b,
        context_rev: 0,
        version: Some(ver_b.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    let gen_a = state.generation();
    assert!(state.refresh_in_flight());
    assert!(state.pending_hint().is_none());
    assert_eq!(state.version(), Some(&ver_b));
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_a
    )));

    // Response A arrives -> settles cleanly on A with no further fetch.
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_a,
        context_rev: 0,
        version: Some(ver_a.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(!state.refresh_in_flight());
    assert_eq!(state.version(), Some(&ver_a));
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );
}

#[test]
fn astra_mf1_rollback_hint_deduplicates_when_already_satisfied_or_idle() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let ver_b = ConfigVersion::new(SHA256_V2).unwrap();

    // If fetch B already returned A (configuration had already rolled back),
    // drain_pending_hint deduplicates against new_version == A and skips redundant fetch.
    let (state, conn2) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(ver_b.clone()),
    });
    let gen_b2 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(ver_a.clone()),
    });
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_b2,
        context_rev: 0,
        version: Some(ver_a.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(!state.refresh_in_flight());
    assert_eq!(state.version(), Some(&ver_a));
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "when in-flight fetch already returned A, queued rollback hint A must not trigger a redundant fetch"
    );

    let now = ManualClock::default().now().into_std();
    // When idle (not in RetryArmed backoff) with a failed pending_hint(B), an idle
    // rollback hint A matching loaded version A clears stale pending_hint(B) without fetching.
    let (state, conn3) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn3,
        version: Some(ver_b.clone()),
    });
    let gen_fail = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_fail,
        context_rev: 0,
        status: Some(StatusCode::BAD_REQUEST),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.pending_hint(), Some(&PendingHint::Versioned(ver_b)));
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn3,
        version: Some(ver_a),
    });
    assert!(fx.is_empty());
    assert!(
        state.pending_hint().is_none(),
        "idle rollback hint matching loaded version must clear superseded pending_hint"
    );
}

#[test]
fn astra_mf2_failed_hinted_refresh_preserves_version_across_retry_without_if_none_match() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let ver_b = ConfigVersion::new(SHA256_V2).unwrap();
    let etag_a = Etag::new("\"etag-a\"").unwrap();

    // Boot with version A and an ETag validator so we verify retry omits stale If-None-Match!
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(ver_a),
        etag: Some(etag_a),
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });

    // Hint B launches versioned fetch (no If-None-Match).
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(ver_b.clone()),
    });
    let gen_first = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_b
    )));

    let now = ManualClock::default().now().into_std();
    // Fetch B fails with 503 -> pending_hint MUST preserve Versioned(B) and arm RetryTimer!
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_first,
        context_rev: 0,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.phase(), ClientStreamPhase::Stale);
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(ver_b.clone())),
        "failed hinted fetch must restore its hinted version into pending_hint"
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. }))
    );

    // RetryTimerFired MUST still carry flag_config_etag = Some(B) and if_none_match = None!
    let (state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    let gen_retry = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_b
    )));

    // Response B succeeds -> settles on B in Ready.
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_retry,
        context_rev: 0,
        version: Some(ver_b.clone()),
        etag: Some(Etag::new("\"etag-b\"").unwrap()),
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    assert_eq!(state.version(), Some(&ver_b));
    assert!(state.pending_hint().is_none());
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );
}

#[test]
fn astra_mf2_failed_hinted_refresh_respects_newer_hint_and_resists_unversioned_downgrade() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let ver_b = ConfigVersion::new(SHA256_V2).unwrap();
    let ver_c = ConfigVersion::new(SHA256_V3).unwrap();

    // If a newer hint C arrives while fetch B is in flight and B fails,
    // C MUST NOT be overwritten by older B!
    let (state, conn2) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(ver_b.clone()),
    });
    let gen_superseded = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(ver_c.clone()),
    });
    let now = ManualClock::default().now().into_std();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_superseded,
        context_rev: 0,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(ver_c.clone()))
    );
    let (_state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_c
    )));

    // An unversioned hint arriving while B is in flight must NOT downgrade B on failure.
    let (state, conn3) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn3,
        version: Some(ver_b.clone()),
    });
    let gen_unversioned_fail = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn3,
        version: None,
    });
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_unversioned_fail,
        context_rev: 0,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.pending_hint(), Some(&PendingHint::Versioned(ver_b)));
}

#[test]
fn astra_mf2_context_changed_guards_hinted_version_floor_and_handles_in_flight_hint() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let ver_b = ConfigVersion::new(SHA256_V2).unwrap();

    // 1. After applying a hinted refresh B, an immediate ContextChanged passes
    // flag_config_etag = Some(B) so the hinted refresh avoids regressing to an
    // older cached configuration holding A.
    let (state, conn1) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(ver_b.clone()),
    });
    let gen_b = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_b,
        context_rev: 0,
        version: Some(ver_b.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.version(), Some(&ver_b));

    let now = ManualClock::default().now().into_std();
    let (state, fx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ctx1 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_b
    )));

    // 2. If that floor-guarded context fetch fails with 503, retry clears the floor so
    // the retry can fall back to ordinary unhinted reads (whereas unapplied SSE hints stay pinned).
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_ctx1,
        context_rev: 1,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert!(state.pending_hint().is_none());
    let (_state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            flag_config_etag: None,
            ..
        }
    )));

    // 3. Ordinary unhinted ContextChanged returns older cached A while hint B arrived
    // in flight -> post-fetch drain immediately launches follow-up versioned fetch B!
    let (state, conn2) = boot_connected_client_stream(&ver_a).unwrap();
    let (state, fx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ord = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            flag_config_etag: None,
            ..
        }
    )));
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(ver_b.clone()),
    });
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_ord,
        context_rev: 1,
        version: Some(ver_a),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(state.refresh_in_flight());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            flag_config_etag: Some(ver),
            if_none_match: None,
            ..
        } if ver == &ver_b
    )));
}

#[test]
fn astra_mf3_es262_midpoint_float_formatting_matches_v8_for_get_and_post() {
    let endpoint = test_endpoint().unwrap();
    let opts = RequestOptions::default();

    // Direct check of the shared ES262 round-ties-to-even formatter in flagship-eval.
    let midpoint_tie = 1e15_f64 + 0.25;
    assert_eq!(
        cloudflare_flagship::eval::format_js_number(midpoint_tie),
        "1000000000000000.2"
    );

    // 1. String attribute "1000000000000000.2": in V8, String(Number("1000000000000000.2"))
    // is "1000000000000000.2", so Flagship's GET coerceQueryParam WOULD coerce it into a
    // number -> MUST force POST and reject GET!
    let str_coerced =
        normalize_context(&EvaluationContext::new().with("id", "1000000000000000.2")).unwrap();
    assert!(
        str_coerced.requires_post(),
        "string \"1000000000000000.2\" is coerced by V8 coerceQueryParam and must force POST"
    );
    assert!(build_evaluate_get_request(&endpoint, "dark-mode", &str_coerced, &opts).is_err());

    // Conversely, "1000000000000000.3" is NOT coerced by V8 (String(Number(...)) === "...2"),
    // so it stays GET-safe!
    let str_uncoerced =
        normalize_context(&EvaluationContext::new().with("id", "1000000000000000.3")).unwrap();
    assert!(!str_uncoerced.requires_post());
    assert!(build_evaluate_get_request(&endpoint, "dark-mode", &str_uncoerced, &opts).is_ok());

    // 2. Numeric float attribute 1000000000000000.25: V8 stringifies it as
    // "1000000000000000.2" (whereas Rust `{}` gives ".3"). GET encoding MUST emit ".2"
    // so Flagship's coerceQueryParam round-trips it back to the exact float!
    let num_ctx = normalize_context(&EvaluationContext::new().with("n", midpoint_tie)).unwrap();
    assert!(!num_ctx.requires_post());
    let pairs = num_ctx.query_pairs("dark-mode").unwrap();
    assert!(
        pairs
            .iter()
            .any(|(k, v)| k == "n" && v == "1000000000000000.2"),
        "expected ES262 round-ties-to-even encoding \".2\", got {pairs:?}"
    );
    let get_req = build_evaluate_get_request(&endpoint, "dark-mode", &num_ctx, &opts).unwrap();
    assert!(
        get_req.uri().to_string().contains("n=1000000000000000.2"),
        "unexpected GET URI: {}",
        get_req.uri()
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn astra_mf4_sse_discovery_forbidden_during_backoff_until_reconnect_timer() {
    let ver_a = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&ver_a).unwrap();

    // SSE disconnects with 429 Retry-After: 30s -> Backoff + 30s reconnect timer.
    let (state, fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: true,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(30)),
        jitter_unit: 0.0,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleReconnectTimer { delay } if *delay == Duration::from_secs(30)
    )));

    let now = ManualClock::default().now().into_std();
    // ContextChanged during Backoff triggers a bulk fetch with request_event_stream == false!
    let (state, fx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ctx1 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            request_event_stream: false,
            ..
        }
    )));
    assert!(
        !fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::CancelTimers | ClientStreamEffect::ScheduleReconnectTimer { .. }
        )),
        "ContextChanged during Backoff must preserve the existing reconnect timer"
    );

    // Even if a response arrives with a ticket while still in Backoff, it MUST NOT connect SSE early!
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_ctx1,
        context_rev: 1,
        version: Some(ver_a.clone()),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_2).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ConnectSse { .. })),
        "must not accept/connect an SSE ticket while in Backoff"
    );

    // A bulk retry while still in Backoff MUST ALSO keep request_event_stream == false!
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let gen_ctx2 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: gen_ctx2,
        context_rev: 2,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    let (state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    let gen_retry = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 2,
            request_event_stream: false,
            ..
        }
    )));
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_retry,
        context_rev: 2,
        version: Some(ver_a.clone()),
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);

    // Only once ReconnectTimerFired runs does SSE transition to Disconnected and request discovery!
    let (state, fx) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    let gen_disc = state.generation();
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));

    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: gen_disc,
        context_rev: 2,
        version: Some(ver_a),
        etag: None,
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_3).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    assert_eq!(state.sse_state(), SseConnectionState::Connecting);
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ConnectSse { .. }))
    );
}

#[test]
fn sf_polling_200_ok_without_validators_clears_etag_and_version_while_304_preserves_them() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let e1 = Etag::new("\"e1\"").unwrap();

    let policy = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(8), 0.0);
    let state = PollingState::new(Duration::from_secs(30), policy);
    let (state, _) = state.transition(PollingEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g1,
        response: PollingFetchOutcome::Updated {
            etag: Some(e1.clone()),
            version: Some(v1.clone()),
            flags_changed: true,
        },
    });
    assert_eq!(state.etag(), Some(&e1));
    assert_eq!(state.version(), Some(&v1));

    // 304 NotModified without ETag preserves both validators.
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g2,
        response: PollingFetchOutcome::NotModified { etag: None },
    });
    assert_eq!(state.etag(), Some(&e1));
    assert_eq!(state.version(), Some(&v1));

    // 200 OK omitting etag/version MUST clear old validators!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g3 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g3,
        response: PollingFetchOutcome::Updated {
            etag: None,
            version: None,
            flags_changed: false,
        },
    });
    assert_eq!(state.etag(), None);
    assert_eq!(state.version(), None);
    let (_state, fx) = state.transition(PollingEvent::TimerFired);
    assert!(fx.iter().any(|e| matches!(
        e,
        PollingEffect::FetchDefinitions {
            if_none_match: None,
            ..
        }
    )));
}

#[test]
fn sf_client_stream_200_ok_without_validators_clears_etag_and_version_while_304_preserves_them() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let e1 = Etag::new("\"e1\"").unwrap();

    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let state = ClientStreamState::new(retry, sse_retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1.clone()),
        etag: Some(e1.clone()),
        flags_changed: false,
        ticket: Some(EventTicket::new(TICKET_1).unwrap()),
        stream_url: Some(test_stream_url().unwrap()),
    });
    let conn1 = state.active_sse_connection_id();
    let (state, _) = state.transition(ClientStreamEvent::SseConnected {
        connection_id: conn1,
    });
    assert_eq!(state.etag(), Some(&e1));
    assert_eq!(state.version(), Some(&v1));

    // 304 NotModified preserves validators.
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    let g2 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            if_none_match: Some(et),
            ..
        } if et == &e1
    )));
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchNotModified {
        generation: g2,
        context_rev: 0,
        etag: None,
    });
    assert_eq!(state.etag(), Some(&e1));
    assert_eq!(state.version(), Some(&v1));

    // 200 OK omitting etag/version MUST clear old validators!
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    let g3 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g3,
        context_rev: 0,
        version: None,
        etag: None,
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.etag(), None);
    assert_eq!(state.version(), None);
    let (_state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            if_none_match: None,
            ..
        }
    )));
}

#[test]
fn sf_context_payload_byte_budget_matches_js_json_stringify_for_floats() {
    // 1. 1e20_f64: V8 JSON.stringify writes "100000000000000000000" (21 bytes),
    // whereas serde_json writes "1e20" (4 bytes). Verify exact 32 KiB boundary
    // matches V8's 21-byte serialization!
    let chunk = "x".repeat(10_000);
    // Exact JSON layout with sorted BTreeMap keys:
    // {"a":"<10000>","b":"<10000>","c":"<pad>","f":100000000000000000000}
    let js_fixed_len = r#"{"a":"","b":"","c":"","f":100000000000000000000}"#.len() + 20_000;
    let pad_at_limit = MAX_CONTEXT_PAYLOAD_BYTES - js_fixed_len;

    let at_limit = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk.clone())
        .with("c", "y".repeat(pad_at_limit))
        .with("f", 1e20_f64);
    let norm = normalize_context(&at_limit).expect("exact 32 KiB in JS JSON.stringify must pass");
    // Confirm serde_json would have undercounted this payload by 17 bytes.
    assert!(
        serde_json::to_string(norm.values()).unwrap().len() < MAX_CONTEXT_PAYLOAD_BYTES,
        "serde_json serializes 1e20 shorter than V8 JSON.stringify"
    );

    let over_limit = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk.clone())
        .with("c", "y".repeat(pad_at_limit + 1))
        .with("f", 1e20_f64);
    assert!(
        normalize_context(&over_limit).is_err(),
        "32 KiB + 1 in JS JSON.stringify must be rejected even though serde_json is shorter"
    );

    // 2. 1.0_f64: V8 JSON.stringify writes "1" (1 byte), whereas serde_json writes "1.0" (3 bytes).
    // Exact 32 KiB in JS JSON.stringify must PASS even though serde_json is 32,770 bytes!
    let js_fixed_len_one = r#"{"a":"","b":"","c":"","f":1}"#.len() + 20_000;
    let pad_one = MAX_CONTEXT_PAYLOAD_BYTES - js_fixed_len_one;
    let at_limit_one = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk.clone())
        .with("c", "z".repeat(pad_one))
        .with("f", 1.0_f64);
    let norm_one = normalize_context(&at_limit_one).expect("exact 32 KiB with 1.0 in JS must pass");
    assert_eq!(
        serde_json::to_string(norm_one.values()).unwrap().len(),
        MAX_CONTEXT_PAYLOAD_BYTES + 2
    );

    let over_limit_one = EvaluationContext::new()
        .with("a", chunk.clone())
        .with("b", chunk)
        .with("c", "z".repeat(pad_one + 1))
        .with("f", 1.0_f64);
    assert!(normalize_context(&over_limit_one).is_err());
}

// ============================================================================
// 11. AuthFailurePolicy, Hardening Fixes, and RunningDirty Stale-Publish Guard
// ============================================================================

#[test]
#[allow(clippy::too_many_lines)]
fn polling_state_auth_grace_default_immediate_never_and_neutral_errors() {
    let policy = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let base = ManualClock::default().now().into_std();

    // 1. Initial (!has_snapshot) 401/403 is ALWAYS immediate Fatal, even under Grace or NeverFatal.
    for auth_policy in [
        AuthFailurePolicy::default(),
        AuthFailurePolicy::NeverFatal,
        AuthFailurePolicy::ImmediateFatal,
    ] {
        let state = PollingState::new(Duration::from_secs(30), policy)
            .with_auth_failure_policy(auth_policy);
        let (state, _) = state.transition(PollingEvent::Start);
        let g = state.generation();
        let (state, fx) = state.transition(PollingEvent::FetchFailed {
            generation: g,
            status: Some(StatusCode::UNAUTHORIZED),
            retry_after: None,
            retryable: false,
            jitter_unit: 0.0,
            now: base,
        });
        assert_eq!(state.phase(), PollingPhase::Fatal);
        assert!(fx.contains(&PollingEffect::CancelTimers));
        assert!(fx.contains(&PollingEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: true,
        }));
    }

    // 2. Post-init default Grace { min_consecutive_failures: 3, active_grace_period: 120s }:
    //    requires BOTH >= 3 auth failures AND >= 120s elapsed; 5xx/429 are strictly neutral;
    //    200/304 strictly reset the streak.
    let state = PollingState::new(Duration::from_secs(30), policy);
    assert_eq!(state.auth_failure_policy(), AuthFailurePolicy::default());
    let (state, _) = state.transition(PollingEvent::Start);
    let g0 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g0,
        response: PollingFetchOutcome::Updated {
            etag: Some(Etag::new("\"e1\"").unwrap()),
            version: Some(ConfigVersion::new(SHA256_V1).unwrap()),
            flags_changed: true,
        },
    });
    assert_eq!(state.phase(), PollingPhase::Ready);

    // 401 #1 at t=0 -> Stale (non-fatal), retry timer armed with backoff (1s, not 30s poll).
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g1 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert_eq!(state.phase(), PollingPhase::Stale);
    assert_eq!(state.consecutive_auth_failures(), 1);
    assert!(fx.contains(&PollingEffect::EmitStatus {
        event: ProviderEvent::Stale,
        fatal: false,
    }));
    assert!(fx.contains(&PollingEffect::ScheduleTimer {
        delay: Duration::from_secs(1),
    }));

    // Interleaved 503 and 429 are strictly neutral on consecutive_auth_failures.
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g_503 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchFailed {
        generation: g_503,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(10),
    });
    assert_eq!(state.consecutive_auth_failures(), 1);
    assert_eq!(state.phase(), PollingPhase::Stale);

    // 403 #2 at t=60s -> count=2, elapsed=60s -> still Stale.
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchFailed {
        generation: g2,
        status: Some(StatusCode::FORBIDDEN),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(60),
    });
    assert_eq!(state.consecutive_auth_failures(), 2);
    assert_eq!(state.phase(), PollingPhase::Stale);

    // 401 #3 at t=119s -> count=3 >= 3, BUT elapsed=119s < 120s -> still Stale!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g3 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchFailed {
        generation: g3,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(119),
    });
    assert_eq!(state.consecutive_auth_failures(), 3);
    assert_eq!(state.phase(), PollingPhase::Stale);

    // 304 NotModified resets auth grace counter and restores Ready!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g_ok = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g_ok,
        response: PollingFetchOutcome::NotModified { etag: None },
    });
    assert_eq!(state.phase(), PollingPhase::Ready);
    assert_eq!(state.consecutive_auth_failures(), 0);

    // New streak: 3 failures spanning >= 120s -> escalates to Fatal on #3!
    let t_start = base + Duration::from_secs(200);
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let ga = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchFailed {
        generation: ga,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: t_start,
    });
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let gb = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchFailed {
        generation: gb,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: t_start + Duration::from_secs(60),
    });
    assert_eq!(state.phase(), PollingPhase::Stale);

    let (state, _) = state.transition(PollingEvent::TimerFired);
    let gc = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: gc,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: t_start + Duration::from_secs(120),
    });
    assert_eq!(state.phase(), PollingPhase::Fatal);
    assert!(fx.contains(&PollingEffect::CancelTimers));
    assert!(fx.contains(&PollingEffect::EmitStatus {
        event: ProviderEvent::Error,
        fatal: true,
    }));

    // 3. NeverFatal stays non-fatal across arbitrary post-init 401s and elapsed time.
    let mut state = PollingState::new(Duration::from_secs(30), policy)
        .with_auth_failure_policy(AuthFailurePolicy::NeverFatal);
    let (s, _) = state.transition(PollingEvent::Start);
    let g_init = s.generation();
    let (s, _) = s.transition(PollingEvent::FetchSucceeded {
        generation: g_init,
        response: PollingFetchOutcome::Updated {
            etag: None,
            version: None,
            flags_changed: true,
        },
    });
    state = s;
    for i in 0_u64..5 {
        let (s, _) = state.transition(PollingEvent::TimerFired);
        let g = s.generation();
        let (s, _) = s.transition(PollingEvent::FetchFailed {
            generation: g,
            status: Some(StatusCode::UNAUTHORIZED),
            retry_after: None,
            retryable: false,
            jitter_unit: 0.0,
            now: base + Duration::from_secs(i * 120),
        });
        assert_eq!(s.phase(), PollingPhase::Stale);
        state = s;
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn client_stream_auth_grace_pause_freeze_sse_disconnect_and_cleared_snapshot_ever_loaded() {
    let retry = RetryPolicy::new(5, Duration::from_secs(1), Duration::from_secs(16), 0.0);
    let sse_retry = RetryPolicy::new(5, Duration::from_secs(2), Duration::from_secs(30), 0.0);
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let base = ManualClock::default().now().into_std();

    // 1. Initial (!ever_loaded) 401 is always immediate Fatal.
    let state = ClientStreamState::new(retry, sse_retry).with_poll_interval(None);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g0 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g0,
        context_rev: 0,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(!state.ever_loaded());
    assert_eq!(state.phase(), ClientStreamPhase::Fatal);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: true
        }
    )));

    // 2. Post-init Grace with poll_interval == None:
    //    - 401 #1 disconnects SSE + emits CancelReconnectTimer + arms ScheduleRetryTimer (no stranding!)
    //    - Pause freezes active elapsed grace time
    //    - SSE 401/403 never touch consecutive_auth_failures
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let state = state.with_poll_interval(None);
    assert!(state.ever_loaded());

    // Trigger bulk fetch via context change (keeping snapshot).
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    let g1 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g1,
        context_rev: 1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert_eq!(state.phase(), ClientStreamPhase::Stale);
    assert_eq!(state.consecutive_auth_failures(), 1);
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "bulk auth-grace entry must immediately disconnect SSE"
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelReconnectTimer)),
        "bulk auth-grace entry must cancel any reconnect timer"
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. })),
        "post-init auth-grace failure must arm RetryTimer even when poll_interval == None"
    );
    // Old SSE connection ID events after disconnect are ignored and don't touch auth grace.
    let (state, stale_fx) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: false,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert!(stale_fx.is_empty());
    assert_eq!(state.consecutive_auth_failures(), 1);

    // Pause at t+30s -> stays paused 600s -> Resume at t+630s.
    let (state, _) = state.transition(ClientStreamEvent::Pause {
        now: base + Duration::from_secs(30),
    });
    let (state, fx) = state.transition(ClientStreamEvent::Resume {
        now: base + Duration::from_secs(630),
    });
    let g2 = state.generation();
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            request_event_stream: true,
            ..
        }
    )));

    // 401 #2 at t+640s -> active elapsed is 30 + 10 = 40s (NOT 640s!) -> non-fatal.
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g2,
        context_rev: 1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(640),
    });
    assert_eq!(state.phase(), ClientStreamPhase::Stale);
    assert_eq!(state.consecutive_auth_failures(), 2);

    // 401 #3 at t+700s -> active elapsed is 30 + 70 = 100s < 120s -> STILL non-fatal!
    let (state, _) = state.transition(ClientStreamEvent::RetryTimerFired);
    let g3 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g3,
        context_rev: 1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(700),
    });
    assert_eq!(state.phase(), ClientStreamPhase::Stale);
    assert_eq!(state.consecutive_auth_failures(), 3);

    // 401 #4 at t+720s -> active elapsed is 30 + 90 = 120s >= 120s AND count 4 >= 3 -> Fatal!
    let (state, _) = state.transition(ClientStreamEvent::RetryTimerFired);
    let g4 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g4,
        context_rev: 1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(720),
    });
    assert_eq!(state.phase(), ClientStreamPhase::Fatal);
    assert!(!state.has_snapshot());
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: true
        }
    )));

    // 3. Cleared snapshot (clear_snapshot: true) preserves ever_loaded == true so
    //    a subsequent 401 enters auth grace instead of immediate Fatal!
    let (state, _conn) = boot_connected_client_stream(&v1).unwrap();
    let state = state.with_poll_interval(None);
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: true,
        now: ManualClock::default().now().into_std(),
    });
    assert!(!state.has_snapshot());
    assert!(state.ever_loaded());
    let g_cleared = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_cleared,
        context_rev: 1,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert_ne!(
        state.phase(),
        ClientStreamPhase::Fatal,
        "post-init cleared snapshot must still use AuthFailurePolicy::Grace, not immediate Fatal"
    );
    assert_eq!(state.consecutive_auth_failures(), 1);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: false
        }
    )));
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. }))
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn client_stream_sse_hint_queued_while_retry_armed_and_running_dirty_stale_publish_guard() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let v3 = ConfigVersion::new(SHA256_V3).unwrap();
    let base = ManualClock::default().now().into_std();

    // 1. SSE hint arriving while RetryArmed queues instead of bypassing backoff.
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    let g_fail = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail,
        context_rev: 0,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(10)),
        retryable: true,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(
        fx.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. }))
    );

    // Hint v3 arrives while RetryArmed -> MUST queue without launching FetchBulk.
    let (state, fx) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v3.clone()),
    });
    assert!(fx.is_empty());
    assert!(!state.refresh_in_flight());
    assert_eq!(
        state.pending_hint(),
        Some(&PendingHint::Versioned(v3.clone()))
    );

    // RetryTimerFired launches FetchBulk carrying the latest queued hint v3.
    let (_state, fx) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            flag_config_etag: Some(ver),
            ..
        } if ver == &v3
    )));

    // 2. RunningDirty stale-publish guard:
    //    clear_snapshot on u0 -> u1, then u1 -> u2 while u1 is in flight.
    //    When u1's BulkFetchSucceeded returns, ClientStreamState MUST NOT mark
    //    has_snapshot == true, MUST NOT overwrite version, and MUST NOT emit Ready.
    let (state, conn2) = boot_connected_client_stream(&v1).unwrap();
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: true,
        now: ManualClock::default().now().into_std(),
    });
    let g_u1 = state.generation();
    assert!(!state.has_snapshot());
    // Also queue a versioned hint while u1 is in flight and switch to u2.
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn2,
        version: Some(v2.clone()),
    });
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: true,
        now: ManualClock::default().now().into_std(),
    });
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g_u1,
        context_rev: 1,
        version: Some(v1),
        etag: Some(Etag::new("\"stale-u1\"").unwrap()),
        flags_changed: true,
        ticket: None,
        stream_url: None,
    });
    assert!(
        !state.has_snapshot(),
        "superseded RunningDirty completion must never mark snapshot loaded"
    );
    assert!(state.version().is_none());
    assert!(!fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Ready,
            ..
        }
    )));
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 2,
            flag_config_etag: Some(ver),
            ..
        } if ver == &v2
    )));

    // When u2 completes, snapshot is finally marked loaded and ContextChanged fires
    // without a duplicate Ready event.
    let g_u2 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g_u2,
        context_rev: 2,
        version: Some(v2),
        etag: Some(Etag::new("\"fresh-u2\"").unwrap()),
        flags_changed: true,
        ticket: None,
        stream_url: None,
    });
    assert!(state.has_snapshot());
    assert_eq!(state.phase(), ClientStreamPhase::Ready);
    assert!(fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::ContextChanged,
            ..
        }
    )));
    assert!(!fx.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Ready,
            ..
        }
    )));
}

#[test]
fn nit_sse_parser_commits_last_event_id_only_on_dispatch() {
    let mut parser = SseParser::new();
    assert_eq!(parser.last_event_id(), None);

    // 1. Dispatched event commits id "evt-1".
    let out1 = parser.feed(b"id: evt-1\ndata: first\n\n").unwrap();
    assert_eq!(out1.frames.len(), 1);
    assert_eq!(out1.frames[0].id.as_deref(), Some("evt-1"));
    assert_eq!(parser.last_event_id(), Some("evt-1"));

    // 2. Incomplete block without closing blank line MUST NOT commit "evt-uncommitted".
    let out2 = parser
        .feed(b"id: evt-uncommitted\ndata: partial\n")
        .unwrap();
    assert_eq!(out2.frames, Vec::new());
    assert_eq!(
        parser.last_event_id(),
        Some("evt-1"),
        "pending id must not commit before blank-line dispatch"
    );

    // 3. finish() at EOF discards the incomplete block AND its pending id.
    parser.finish();
    assert_eq!(
        parser.last_event_id(),
        Some("evt-1"),
        "EOF finish() must discard uncommitted pending id"
    );

    // 4. Subsequent frame inherits committed "evt-1", never "evt-uncommitted".
    let out3 = parser.feed(b"data: second\n\n").unwrap();
    assert_eq!(out3.frames.len(), 1);
    assert_eq!(out3.frames[0].id.as_deref(), Some("evt-1"));

    // 5. Terminated id-only block commits per WHATWG §9.2.6 Step 1 without dispatching a frame.
    let out4 = parser.feed(b"id: evt-2\n\n").unwrap();
    assert_eq!(out4.frames, Vec::new());
    assert_eq!(parser.last_event_id(), Some("evt-2"));
    let out5 = parser.feed(b"data: third\n\n").unwrap();
    assert_eq!(out5.frames.len(), 1);
    assert_eq!(out5.frames[0].id.as_deref(), Some("evt-2"));
}

fn assert_validate_matches_normalize(
    label: &str,
    view: cloudflare_flagship::openfeature::ContextView<'_>,
) {
    let norm_res = cloudflare_flagship::proto::normalize_context_view(view);
    let val_res = cloudflare_flagship::proto::context::validate_context_view(view);
    assert_eq!(
        val_res.is_ok(),
        norm_res.is_ok(),
        "case `{label}` mismatch: validate={val_res:?}, normalize={norm_res:?}"
    );
}

#[test]
fn validate_context_view_matches_normalize_across_layers_and_shadowing() {
    use cloudflare_flagship::openfeature::ContextView;

    // 1. Empty and single-layer contexts.
    assert_validate_matches_normalize("empty", ContextView::empty());
    let single = EvaluationContext::new()
        .with_targeting_key("user-1")
        .with("plan", "enterprise")
        .with("seats", 42_i64)
        .with("score", 3.25_f64)
        .with("beta", true);
    assert_validate_matches_normalize("single_valid", single.as_view());

    let single_bad_float = EvaluationContext::new().with("bad", f64::NAN);
    assert_validate_matches_normalize("single_nan", single_bad_float.as_view());

    // 2. Multi-layer shadowed contexts: invalid value in lower layer shadowed by valid higher layer.
    let lower_invalid = EvaluationContext::new()
        .with("bad_key_val", f64::INFINITY)
        .with("huge", "x".repeat(MAX_CONTEXT_PAYLOAD_BYTES + 10))
        .with("shared", "from-global");
    let mid = EvaluationContext::new()
        .with("bad_key_val", 123_i64)
        .with("mid_only", true);
    let upper_valid = EvaluationContext::new()
        .with("huge", "short")
        .with("shared", "from-invocation");
    assert_validate_matches_normalize(
        "shadowed_invalid_becomes_valid",
        ContextView::from_layers(
            Some(&lower_invalid),
            None,
            Some(&mid),
            Some(&upper_valid),
            None,
        ),
    );
    let upper_invalid = EvaluationContext::new().with("shared", f64::NAN);
    assert_validate_matches_normalize(
        "shadowed_valid_becomes_invalid",
        ContextView::from_layers(Some(&mid), None, None, Some(&upper_invalid), None),
    );

    // 3. Dedicated `targetingKey` (including `Some("")`) shadows an invalid custom `"targetingKey"` field across layers.
    let custom_bad_tk = EvaluationContext::new()
        .with("targetingKey", "x".repeat(MAX_CONTEXT_PAYLOAD_BYTES + 5))
        .with("plan", "pro");
    let dedicated_tk = EvaluationContext::new().with_targeting_key("user-override");
    assert_validate_matches_normalize(
        "dedicated_tk_shadows_invalid_custom_tk",
        ContextView::from_layers(Some(&custom_bad_tk), None, None, Some(&dedicated_tk), None),
    );
    let empty_dedicated_tk = EvaluationContext::new().with_targeting_key("");
    assert_validate_matches_normalize(
        "empty_dedicated_tk_shadows_invalid_custom_tk",
        ContextView::from_layers(
            Some(&custom_bad_tk),
            None,
            None,
            Some(&empty_dedicated_tk),
            None,
        ),
    );
    let huge_dedicated_tk =
        EvaluationContext::new().with_targeting_key("u".repeat(MAX_CONTEXT_PAYLOAD_BYTES + 1));
    assert_validate_matches_normalize(
        "oversized_dedicated_tk",
        ContextView::from_layers(
            Some(&dedicated_tk),
            None,
            None,
            Some(&huge_dedicated_tk),
            None,
        ),
    );
}

#[test]
fn validate_context_view_matches_normalize_at_attribute_and_payload_limits() {
    use cloudflare_flagship::openfeature::ContextView;
    use cloudflare_flagship::proto::context::validate_context_view;
    use cloudflare_flagship::proto::normalize_context_view;

    // 1. Attribute count limit across merged layers (64 ok, 65 err; overlapping keys deduplicated).
    let mut layer_a = EvaluationContext::new();
    let mut layer_b = EvaluationContext::new();
    for i in 0..40 {
        layer_a.insert(format!("k{i:02}"), true);
    }
    for i in 24..64 {
        layer_b.insert(format!("k{i:02}"), false);
    }
    assert_validate_matches_normalize(
        "merged_64_attrs_at_limit",
        ContextView::from_layers(Some(&layer_a), None, Some(&layer_b), None, None),
    );
    let extra_attr = EvaluationContext::new().with("k64", true);
    assert_validate_matches_normalize(
        "merged_65_attrs_over_limit",
        ContextView::from_layers(
            Some(&layer_a),
            None,
            Some(&layer_b),
            Some(&extra_attr),
            None,
        ),
    );

    // 2. Exact 32,768-byte and 32,769-byte JS JSON.stringify UTF-8 budgets across multiple layers.
    let chunk = "x".repeat(10_000);
    // JS length of 1e20 is 21 bytes ("100000000000000000000"), whereas serde_json is 4 bytes ("1e20").
    let js_base_len = r#"{"a":"","b":"","c":"","f":100000000000000000000,"targetingKey":"user-1"}"#
        .len()
        + 20_000;
    let pad_exact = MAX_CONTEXT_PAYLOAD_BYTES - js_base_len;

    let g_layer = EvaluationContext::new()
        .with_targeting_key("shadowed-global")
        .with("a", chunk.clone())
        .with("c", "will-be-shadowed")
        .with(
            "targetingKey",
            "shadowed-custom-field-that-would-overflow-if-counted".repeat(10),
        );
    let c_layer = EvaluationContext::new()
        .with("b", chunk)
        .with("f", 1e20_f64);
    let i_layer_exact = EvaluationContext::new()
        .with_targeting_key("user-1")
        .with("c", "y".repeat(pad_exact));
    let i_layer_over = EvaluationContext::new()
        .with_targeting_key("user-1")
        .with("c", "y".repeat(pad_exact + 1));

    let view_exact = ContextView::from_layers(
        Some(&g_layer),
        None,
        Some(&c_layer),
        Some(&i_layer_exact),
        None,
    );
    let view_over = ContextView::from_layers(
        Some(&g_layer),
        None,
        Some(&c_layer),
        Some(&i_layer_over),
        None,
    );

    assert!(normalize_context_view(view_exact).is_ok());
    assert!(validate_context_view(view_exact).is_ok());
    assert!(normalize_context_view(view_over).is_err());
    assert!(validate_context_view(view_over).is_err());
}

#[test]
fn mf3_client_stream_reconciling_resets_init_error_emitted_while_unloaded() {
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let base = ManualClock::default().now().into_std();

    let (state, _conn) = boot_connected_client_stream(&v1).unwrap();
    let state = state.with_poll_interval(None);

    // 1. Identity clear (rev=1) -> fetch fails (503) -> emits Error #1.
    let (state, fx1) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: true,
        now: ManualClock::default().now().into_std(),
    });
    assert!(fx1.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Reconciling,
            fatal: false,
        }
    )));
    let g1 = state.generation();
    let (state, fx1_fail) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g1,
        context_rev: 1,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(fx1_fail.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: false,
        }
    )));

    // 2. Second context change (rev=2, clear_snapshot=false) emits Reconciling ->
    //    must reset init_error_emitted so subsequent 503 emits Error #2!
    let (state, fx2) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: false,
        now: ManualClock::default().now().into_std(),
    });
    assert!(fx2.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Reconciling,
            fatal: false,
        }
    )));
    let g2 = state.generation();
    let (state, fx2_fail) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g2,
        context_rev: 2,
        status: Some(StatusCode::SERVICE_UNAVAILABLE),
        retry_after: None,
        retryable: true,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(1),
    });
    assert!(
        fx2_fail.iter().any(|e| matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::Error,
                fatal: false,
            }
        )),
        "second failed reconciliation while unloaded must re-emit ProviderEvent::Error"
    );

    // 3. Pause -> Resume while Pending and unloaded emits Reconciling ->
    //    subsequent grace 401 must also emit Error #3!
    let (state, _) = state.transition(ClientStreamEvent::Pause {
        now: base + Duration::from_secs(2),
    });
    let (state, fx_resume) = state.transition(ClientStreamEvent::Resume {
        now: base + Duration::from_secs(3),
    });
    assert!(fx_resume.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Reconciling,
            fatal: false,
        }
    )));
    let g3 = state.generation();
    let (state, fx3_fail) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g3,
        context_rev: 2,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base + Duration::from_secs(4),
    });
    assert_ne!(state.phase(), ClientStreamPhase::Fatal);
    assert!(
        fx3_fail.iter().any(|e| matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::Error,
                fatal: false,
            }
        )),
        "grace 401 after Resume Reconciling while unloaded must emit ProviderEvent::Error"
    );
}

#[test]
fn sf4_client_stream_unsolicited_304_without_snapshot_fails_and_schedules_retry() {
    // 1. Before initial load: unsolicited 304 must fail (Error + ScheduleRetryTimer), never Ready.
    let state = ClientStreamState::new(RetryPolicy::default(), RetryPolicy::default())
        .with_poll_interval(None);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g0 = state.generation();
    let (state, fx0) = state.transition(ClientStreamEvent::BulkFetchNotModified {
        generation: g0,
        context_rev: 0,
        etag: Some(Etag::new("\"bogus-0\"").unwrap()),
    });
    assert!(!state.has_snapshot());
    assert_eq!(state.phase(), ClientStreamPhase::Uninitialized);
    assert!(state.etag().is_none());
    assert!(fx0.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: false,
        }
    )));
    assert!(
        fx0.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. })),
        "unsolicited initial 304 must schedule retry"
    );

    // 2. After identity clear: unsolicited 304 must NOT settle to Idle/Ready.
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, _conn) = boot_connected_client_stream(&v1).unwrap();
    let state = state.with_poll_interval(None);
    let (state, _) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: true,
        now: ManualClock::default().now().into_std(),
    });
    let g1 = state.generation();
    let (state, fx1) = state.transition(ClientStreamEvent::BulkFetchNotModified {
        generation: g1,
        context_rev: 1,
        etag: Some(Etag::new("\"bogus-1\"").unwrap()),
    });
    assert!(!state.has_snapshot());
    assert_ne!(state.phase(), ClientStreamPhase::Ready);
    assert_eq!(state.reconciliation(), ReconciliationState::Pending);
    assert!(fx1.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Error,
            fatal: false,
        }
    )));
    assert!(!fx1.iter().any(|e| matches!(
        e,
        ClientStreamEffect::EmitStatus {
            event: ProviderEvent::ContextChanged | ProviderEvent::Ready,
            ..
        }
    )));
    assert!(
        fx1.iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleRetryTimer { .. }))
    );
}

#[test]
fn sf6_polling_auth_grace_transitions_to_stale_immediately_when_stale_threshold_gt_1() {
    let base = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let state = PollingState::new(Duration::from_secs(30), RetryPolicy::default())
        .with_stale_after_failures(3)
        .with_auth_failure_policy(AuthFailurePolicy::grace(3, Duration::from_secs(120)));

    let (state, _) = state.transition(PollingEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g1,
        response: PollingFetchOutcome::Updated {
            etag: None,
            version: Some(v1),
            flags_changed: true,
        },
    });
    assert_eq!(state.phase(), PollingPhase::Ready);

    // First post-init 401 in grace must transition to Stale immediately even with stale_after_failures == 3.
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchFailed {
        generation: g2,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert_eq!(state.phase(), PollingPhase::Stale);
    assert_eq!(state.consecutive_auth_failures(), 1);
    assert!(fx.iter().any(|e| matches!(
        e,
        PollingEffect::EmitStatus {
            event: ProviderEvent::Stale,
            fatal: false,
        }
    )));
}

#[test]
fn sf6_client_stream_omits_redundant_disconnect_sse_when_already_disconnected_or_stopped() {
    let base = ManualClock::default().now().into_std();

    // 1. SSE disabled (Stopped): Pause and Shutdown must NOT emit DisconnectSse.
    let state = ClientStreamState::new(RetryPolicy::default(), RetryPolicy::default())
        .with_sse_enabled(false);
    assert_eq!(state.sse_state(), SseConnectionState::Stopped);
    let (state, fx_pause) = state.transition(ClientStreamEvent::Pause { now: base });
    assert!(
        !fx_pause
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "Pause while Stopped must not emit redundant DisconnectSse"
    );
    let (_, fx_shutdown) = state.transition(ClientStreamEvent::Shutdown);
    assert!(
        !fx_shutdown
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "Shutdown while Stopped must not emit redundant DisconnectSse"
    );

    // 2. SSE Disconnected: Pause, auth-grace 401, and Shutdown must NOT emit DisconnectSse.
    let state = ClientStreamState::new(RetryPolicy::default(), RetryPolicy::default())
        .with_auth_failure_policy(AuthFailurePolicy::grace(2, Duration::from_secs(60)));
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    // Succeed without SSE ticket -> sse_state stays Disconnected.
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: None,
        etag: None,
        flags_changed: true,
        ticket: None,
        stream_url: None,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);

    // Poll -> 401 grace #1 while already Disconnected -> no DisconnectSse.
    let (state, _) = state.transition(ClientStreamEvent::PollTimerFired);
    let g2 = state.generation();
    let (state, fx_grace) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g2,
        context_rev: 0,
        status: Some(StatusCode::UNAUTHORIZED),
        retry_after: None,
        retryable: false,
        jitter_unit: 0.0,
        now: base,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(
        !fx_grace
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "auth-grace failure while already Disconnected must not emit redundant DisconnectSse"
    );

    let (state, fx_pause2) = state.transition(ClientStreamEvent::Pause {
        now: base + Duration::from_secs(1),
    });
    assert!(
        !fx_pause2
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "Pause while already Disconnected must not emit redundant DisconnectSse"
    );
    let (_, fx_shutdown2) = state.transition(ClientStreamEvent::Shutdown);
    assert!(
        !fx_shutdown2
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::DisconnectSse)),
        "Shutdown while already Disconnected must not emit redundant DisconnectSse"
    );
}

#[test]
fn astra63_p1_2_retry_after_and_retry_armed_block_reconnect_and_context_changed() {
    let base = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Trigger a bulk fetch via SSE hint, then fail with 429 Retry-After: 60s.
    let (state, fx_hint) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    assert!(
        fx_hint
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );
    let g_fail = state.generation();
    let (state, fx_429) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail,
        context_rev: 0,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(60)),
        retryable: true,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(fx_429.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleRetryTimer { delay } if *delay == Duration::from_secs(60)
    )));
    assert!(state.is_retry_after_active());
    assert!(!state.refresh_in_flight());

    // SSE disconnects while 60s Retry-After is active -> arms short reconnect timer.
    let (state, fx_disc) = state.transition(ClientStreamEvent::SseDisconnected {
        connection_id: conn1,
        retryable: true,
        status: None,
        retry_after: None,
        jitter_unit: 0.0,
    });
    assert_eq!(state.sse_state(), SseConnectionState::Backoff);
    assert!(
        fx_disc
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::ScheduleReconnectTimer { .. }))
    );

    // ReconnectTimerFired fires early (e.g. 200ms) while RetryArmed is active:
    // MUST NOT start a bulk fetch; MUST set pending_sse_reconnect and stay Disconnected.
    let (state, fx_reconn) = state.transition(ClientStreamEvent::ReconnectTimerFired);
    assert!(
        !fx_reconn
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "ReconnectTimerFired MUST NOT bypass active bulk Retry-After / RetryArmed timer"
    );
    assert_eq!(state.sse_state(), SseConnectionState::Disconnected);
    assert!(state.pending_sse_reconnect());
    assert!(!state.refresh_in_flight());
    assert!(state.is_retry_after_active());

    // Static ContextChanged arrives during authoritative Retry-After:
    // MUST clear snapshot when requested, set ReconciliationState::Pending,
    // and MUST NOT bypass the Retry-After deadline with an immediate FetchBulk!
    let (state, fx_ctx) = state.transition(ClientStreamEvent::ContextChanged {
        context_rev: 1,
        clear_snapshot: true,
        now: base + Duration::from_secs(1),
    });
    assert!(
        !fx_ctx
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "ContextChanged MUST NOT bypass active authoritative Retry-After deadline"
    );
    assert!(!state.has_snapshot());
    assert_eq!(state.reconciliation(), ReconciliationState::Pending);
    assert!(!state.refresh_in_flight());
    assert!(state.is_retry_after_active());

    // Once RetryTimerFired finally elapses, it issues a single bulk fetch for rev=1
    // with SSE discovery re-enabled and clears retry_after_active.
    let (state, fx_retry) = state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(!state.is_retry_after_active());
    assert!(state.refresh_in_flight());
    assert!(fx_retry.iter().any(|e| matches!(
        e,
        ClientStreamEffect::FetchBulk {
            context_rev: 1,
            request_event_stream: true,
            ..
        }
    )));
}

#[test]
fn fix5_retry_after_persists_across_pause_resume_and_rearms_remaining_delay() {
    let base = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Trigger bulk fetch -> 429 Retry-After: 60s at base.
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    let g_fail = state.generation();
    let (state, fx_429) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail,
        context_rev: 0,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(60)),
        retryable: true,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(fx_429.iter().any(|e| matches!(
        e,
        ClientStreamEffect::ScheduleRetryTimer { delay } if *delay == Duration::from_secs(60)
    )));
    assert!(state.is_retry_after_active());
    assert_eq!(
        state.rate_limit_until(),
        Some(base + Duration::from_secs(60))
    );

    // Pause at t+10s cancels active timers but preserves rate_limit_until!
    let (paused_state, fx_pause) = state.transition(ClientStreamEvent::Pause {
        now: base + Duration::from_secs(10),
    });
    assert!(
        fx_pause
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelTimers))
    );
    assert!(paused_state.is_retry_after_active());
    assert_eq!(
        paused_state.rate_limit_until(),
        Some(base + Duration::from_secs(60))
    );

    // Branch A: Resume at t+25s (35s still remaining) MUST NOT issue FetchBulk;
    // MUST re-arm ScheduleRetryTimer for the exact remaining 35s!
    let (resumed_early, fx_resume_early) =
        paused_state.clone().transition(ClientStreamEvent::Resume {
            now: base + Duration::from_secs(25),
        });
    assert!(
        !fx_resume_early
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "Resume before Retry-After deadline MUST NOT bypass rate limit"
    );
    assert!(
        fx_resume_early.iter().any(|e| matches!(
            e,
            ClientStreamEffect::ScheduleRetryTimer { delay } if *delay == Duration::from_secs(35)
        )),
        "Resume before Retry-After deadline must re-arm retry timer for remaining 35s"
    );
    assert!(!resumed_early.refresh_in_flight());
    assert!(resumed_early.is_retry_after_active());

    // Once the re-armed retry timer fires, fetch runs and clears rate_limit_until.
    let (after_retry, fx_retry) = resumed_early.transition(ClientStreamEvent::RetryTimerFired);
    assert!(!after_retry.is_retry_after_active());
    assert_eq!(after_retry.rate_limit_until(), None);
    assert!(after_retry.refresh_in_flight());
    assert!(
        fx_retry
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );

    // Branch B: Resume at t+65s (deadline already elapsed while paused) fetches immediately!
    let (resumed_late, fx_resume_late) = paused_state.transition(ClientStreamEvent::Resume {
        now: base + Duration::from_secs(65),
    });
    assert!(!resumed_late.is_retry_after_active());
    assert_eq!(resumed_late.rate_limit_until(), None);
    assert!(resumed_late.refresh_in_flight());
    assert!(
        fx_resume_late
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. }))
    );
}

#[test]
fn fix5_retry_after_persists_across_context_invalidated_and_context_changed() {
    let base = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Trigger bulk fetch -> 429 Retry-After: 60s at base.
    let (state, _) = state.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: None,
    });
    let g_fail = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchFailed {
        generation: g_fail,
        context_rev: 0,
        status: Some(StatusCode::TOO_MANY_REQUESTS),
        retry_after: Some(Duration::from_secs(60)),
        retryable: true,
        jitter_unit: 0.0,
        now: base,
    });
    assert!(state.is_retry_after_active());

    // ContextInvalidated(clear_snapshot = true) at t+10s preserves Retry-After timer
    // (cancelling only poll + reconnect timers, NOT CancelTimers/CancelRetryTimer).
    let (inv_state, fx_inv) = state.transition(ClientStreamEvent::ContextInvalidated {
        context_rev: 1,
        clear_snapshot: true,
        now: base + Duration::from_secs(10),
    });
    assert!(inv_state.is_context_invalid());
    assert!(inv_state.is_retry_after_active());
    assert!(!inv_state.has_snapshot());
    assert!(
        !fx_inv.iter().any(|e| matches!(
            e,
            ClientStreamEffect::CancelTimers
                | ClientStreamEffect::CancelRetryTimer
                | ClientStreamEffect::FetchBulk { .. }
        )),
        "ContextInvalidated must preserve active Retry-After timer and never fetch"
    );
    assert!(
        fx_inv
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelPollTimer))
    );
    assert!(
        fx_inv
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::CancelReconnectTimer))
    );

    // Branch A: Valid ContextChanged at t+20s (before Retry-After expires) MUST NOT
    // bypass Retry-After; it clears context_invalid, enters Pending, and waits for RetryTimerFired.
    let (valid_before_expiry, fx_ctx) =
        inv_state
            .clone()
            .transition(ClientStreamEvent::ContextChanged {
                context_rev: 2,
                clear_snapshot: true,
                now: base + Duration::from_secs(20),
            });
    assert!(!valid_before_expiry.is_context_invalid());
    assert!(valid_before_expiry.is_retry_after_active());
    assert_eq!(
        valid_before_expiry.reconciliation(),
        ReconciliationState::Pending
    );
    assert!(
        !fx_ctx
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "ContextChanged after ContextInvalidated must still honor unexpired Retry-After"
    );

    // RetryTimerFired launches the fetch for rev=2.
    let (after_retry, fx_retry) =
        valid_before_expiry.transition(ClientStreamEvent::RetryTimerFired);
    assert!(!after_retry.is_retry_after_active());
    assert!(after_retry.refresh_in_flight());
    assert!(
        fx_retry
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { context_rev: 2, .. }))
    );

    // Branch B: RetryTimerFired fires WHILE context_invalid is still true ->
    // MUST issue ZERO FetchBulk and clear retry_after_active, so a subsequent valid
    // ContextChanged fetches immediately!
    let (inv_after_expiry, fx_inv_retry) = inv_state.transition(ClientStreamEvent::RetryTimerFired);
    assert!(inv_after_expiry.is_context_invalid());
    assert!(!inv_after_expiry.is_retry_after_active());
    assert!(!inv_after_expiry.refresh_in_flight());
    assert!(
        !fx_inv_retry
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "RetryTimerFired while context_invalid must NEVER issue FetchBulk"
    );
    let (recovered, fx_rec) = inv_after_expiry.transition(ClientStreamEvent::ContextChanged {
        context_rev: 2,
        clear_snapshot: true,
        now: base + Duration::from_secs(65),
    });
    assert!(!recovered.is_context_invalid());
    assert!(recovered.refresh_in_flight());
    assert!(
        fx_rec
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { context_rev: 2, .. }))
    );
}

#[test]
fn fix1_context_invalid_blocks_resume_timers_and_sse_events_until_valid_context() {
    let base = ManualClock::default().now().into_std();
    let v1 = ConfigVersion::new(SHA256_V1).unwrap();
    let v2 = ConfigVersion::new(SHA256_V2).unwrap();
    let (state, conn1) = boot_connected_client_stream(&v1).unwrap();

    // Case 1: clear_snapshot = true -> Pause -> Resume -> PollTimerFired -> Start -> ZERO FetchBulk!
    let (state_c, _) = state
        .clone()
        .transition(ClientStreamEvent::ContextInvalidated {
            context_rev: 1,
            clear_snapshot: true,
            now: base,
        });
    assert!(state_c.is_context_invalid());
    let (state_c, _) = state_c.transition(ClientStreamEvent::Pause {
        now: base + Duration::from_secs(1),
    });
    let (state_c, fx_resume) = state_c.transition(ClientStreamEvent::Resume {
        now: base + Duration::from_secs(2),
    });
    let (state_c, fx_poll) = state_c.transition(ClientStreamEvent::PollTimerFired);
    let (state_c, fx_start) = state_c.transition(ClientStreamEvent::Start);
    for fx in [&fx_resume, &fx_poll, &fx_start] {
        assert!(
            !fx.iter()
                .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
            "no event may issue FetchBulk while context_invalid == true"
        );
    }
    assert!(!state_c.refresh_in_flight());

    // Case 2: clear_snapshot = false (same-identity invalid) -> SSE hint & SSE deleted
    // MUST NOT issue FetchBulk while context_invalid == true!
    let (state_keep, _) = state.transition(ClientStreamEvent::ContextInvalidated {
        context_rev: 1,
        clear_snapshot: false,
        now: base,
    });
    assert!(state_keep.is_context_invalid());
    let (state_keep, fx_hint) = state_keep.transition(ClientStreamEvent::SseHintReceived {
        connection_id: conn1,
        version: Some(v2.clone()),
    });
    assert!(
        !fx_hint
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "SseHintReceived must not issue FetchBulk while context_invalid"
    );
    assert_eq!(state_keep.pending_hint(), Some(&PendingHint::Versioned(v2)));
    let (state_keep, fx_del) = state_keep.transition(ClientStreamEvent::SseDeleted {
        connection_id: conn1,
    });
    assert!(
        !fx_del
            .iter()
            .any(|e| matches!(e, ClientStreamEffect::FetchBulk { .. })),
        "SseDeleted must not issue FetchBulk while context_invalid"
    );
    assert!(!state_keep.refresh_in_flight());
}

#[test]
fn opaque_versions_and_tickets_flow_through_codec_and_sse() {
    let signed_ticket = "hdr.payload.sig==";
    let opaque_version = "etag:abc_123";

    let bulk_body = format!(
        r#"{{
            "flags": [{{"key": "f1", "value": true, "reason": "STATIC"}}],
            "metadata": {{"version": "{opaque_version}"}},
            "eventStreams": [{{
                "type": "sse",
                "url": "https://api.cloudflare.com/v1/a/apps/b/configuration-events?ticket={signed_ticket}",
                "inactivityDelaySec": 60
            }}]
        }}"#
    );
    let bulk_resp = Response::builder()
        .status(StatusCode::OK)
        .body(bulk_body.into_bytes())
        .unwrap();
    let OfrepBulkResponse::Evaluated(payload) =
        parse_ofrep_bulk_response(&bulk_resp, 1_700_000_000).unwrap()
    else {
        panic!("expected evaluated bulk response");
    };
    let ver = payload.version.expect("expected opaque version");
    assert_eq!(ver.as_str(), opaque_version);
    assert!(!ver.is_sha256_hex());
    let adv = payload
        .event_stream
        .expect("expected SSE advertisement with opaque signed ticket");
    assert_eq!(adv.ticket.consume(), signed_ticket);

    let defs_body = r#"{
        "flags": {},
        "metadata": {"version": "v1.2.3"},
        "eventStreams": [{
            "type": "sse",
            "url": "https://api.cloudflare.com/v1/a/apps/b/configuration-events?ticket=opaque_token~1.2="
        }]
    }"#;
    let defs_resp = Response::builder()
        .status(StatusCode::OK)
        .body(defs_body.as_bytes().to_vec())
        .unwrap();
    let DefinitionsResponse::Updated {
        version,
        event_stream,
        ..
    } = parse_definitions_response(&defs_resp, 1_700_000_000).unwrap()
    else {
        panic!("expected updated definitions response");
    };
    let defs_ver = version.expect("expected opaque definitions version");
    assert_eq!(defs_ver.as_str(), "v1.2.3");
    assert!(!defs_ver.is_sha256_hex());
    assert_eq!(
        event_stream
            .expect("expected SSE advertisement")
            .ticket
            .consume(),
        "opaque_token~1.2="
    );
}

#[test]
fn sse_parse_configuration_event_degrades_invalid_versions_to_unhinted_changed() {
    // Valid opaque etag/version strings decode cleanly.
    for (event_type, field, raw) in [
        ("refetchEvaluation", "etag", "v1.2.3"),
        ("refetchEvaluation", "etag", "etag:abc_123"),
        ("changed", "version", "v2.0.0"),
        ("changed", "etag", SHA256_V1),
    ] {
        let frame = SseFrame {
            event: None,
            data: format!(r#"{{"type":"{event_type}","{field}":"{raw}"}}"#),
            id: None,
            retry: None,
        };
        let expected = ConfigVersion::new(raw).unwrap();
        assert_eq!(
            parse_configuration_event(&frame).unwrap(),
            ConfigStreamEvent::Changed {
                version: Some(expected),
            }
        );
    }

    // Invalid etag/version on refetchEvaluation or changed degrades to unhinted Changed { version: None }
    // instead of returning Err(ConfigEventDecodeError) and tearing down the SSE stream.
    for payload in [
        r#"{"type":"refetchEvaluation","etag":"has space"}"#,
        r#"{"type":"refetchEvaluation","etag":"has\nnewline"}"#,
        r#"{"type":"refetchEvaluation","etag":"v1?query=1"}"#,
        r#"{"type":"refetchEvaluation","etag":"v1#frag"}"#,
        r#"{"type":"refetchEvaluation","etag":"v1/v2"}"#,
        r#"{"type":"refetchEvaluation","etag":""}"#,
        r#"{"type":"refetchEvaluation","etag":123}"#,
        r#"{"type":"refetchEvaluation","etag":true}"#,
        r#"{"type":"refetchEvaluation","etag":["v1"]}"#,
        r#"{"type":"refetchEvaluation","etag":{"v":1}}"#,
        r#"{"type":"refetchEvaluation","etag":null,"version":"bad version"}"#,
        r#"{"type":"refetchEvaluation","version":456}"#,
        r#"{"type":"changed"}"#,
        r#"{"type":"changed","version":null}"#,
        r#"{"type":"changed","version":"bad version"}"#,
        r#"{"type":"changed","version":"bad\nversion"}"#,
        r#"{"type":"changed","version":789}"#,
        r#"{"type":"changed","etag":""}"#,
    ] {
        let frame = SseFrame {
            event: None,
            data: payload.to_owned(),
            id: None,
            retry: None,
        };
        assert_eq!(
            parse_configuration_event(&frame).unwrap(),
            ConfigStreamEvent::Changed { version: None },
            "expected graceful fallback to unhinted Changed for {payload}"
        );
    }

    // Malformed JSON, non-object JSON, and missing string `type` still return Err(ConfigEventDecodeError).
    for malformed in [
        "not-json",
        "[1, 2, 3]",
        "\"just-a-string\"",
        "42",
        r#"{"etag":"v1.2.3"}"#,
        r#"{"type":123,"etag":"v1.2.3"}"#,
    ] {
        let frame = SseFrame {
            event: None,
            data: malformed.to_owned(),
            id: None,
            retry: None,
        };
        assert!(
            parse_configuration_event(&frame).is_err(),
            "expected ConfigEventDecodeError for {malformed}"
        );
    }
}

#[test]
fn codec_rejects_positional_json_array_envelopes_for_evaluate_and_ofrep_bulk() {
    let single_resp = http::Response::builder()
        .status(200)
        .body(br#"["flag_a",true,"on","STATIC",{}]"#.to_vec())
        .unwrap();
    let single_failure = parse_evaluate_response(&single_resp, 1_700_000_000)
        .expect_err("positional JSON array must not decode as evaluate response");
    assert!(matches!(single_failure, CodecError::ParseError { .. }));

    let ofrep_resp = http::Response::builder()
        .status(200)
        .body(br"[[],null,null]".to_vec())
        .unwrap();
    let ofrep_failure = parse_ofrep_bulk_response(&ofrep_resp, 1_700_000_000)
        .expect_err("positional JSON array must not decode as empty OFREP bulk snapshot");
    assert!(matches!(ofrep_failure, CodecError::ParseError { .. }));
}

#[test]
fn sse_discovery_skips_disallowed_http_entry_and_selects_subsequent_https_entry() {
    use cloudflare_flagship::proto::parse_ofrep_bulk_response_with_scheme_policy;

    let body = serde_json::json!({
        "flags": [],
        "metadata": { "version": "v1" },
        "eventStreams": [
            {
                "type": "sse",
                "url": "http://insecure.example.com/events?ticket=http-ticket-1234567890"
            },
            {
                "type": "sse",
                "url": "https://secure.example.com/events?ticket=https-ticket-1234567890"
            }
        ]
    });
    let resp = http::Response::builder()
        .status(200)
        .body(serde_json::to_vec(&body).unwrap())
        .unwrap();

    // When insecure HTTP is disallowed, the preceding http:// entry is skipped and the
    // subsequent valid https:// entry is selected.
    let parsed_strict = parse_ofrep_bulk_response_with_scheme_policy(&resp, 1_700_000_000, false)
        .expect("parse strict");
    let OfrepBulkResponse::Evaluated(payload_strict) = parsed_strict else {
        panic!("expected Evaluated");
    };
    let adv = payload_strict
        .event_stream
        .expect("must fall through to valid https:// SSE advertisement");
    assert_eq!(adv.stream_url.as_str(), "https://secure.example.com/events");
    assert_eq!(adv.ticket.consume(), "https-ticket-1234567890");

    // When insecure HTTP is allowed, the first entry is selected.
    let parsed_relaxed = parse_ofrep_bulk_response_with_scheme_policy(&resp, 1_700_000_000, true)
        .expect("parse relaxed");
    let OfrepBulkResponse::Evaluated(payload_relaxed) = parsed_relaxed else {
        panic!("expected Evaluated");
    };
    let adv_http = payload_relaxed
        .event_stream
        .expect("expected http:// entry when allow_insecure_http is true");
    assert_eq!(
        adv_http.stream_url.as_str(),
        "http://insecure.example.com/events"
    );
}

#[test]
fn requests_identify_the_sdk_and_its_version() {
    let headers = merge_request_headers(&RequestOptions::default(), true, true, &[]).unwrap();
    assert_eq!(
        headers["flagship-sdk"],
        concat!("rust/", env!("CARGO_PKG_VERSION"))
    );

    let options = RequestOptions {
        static_headers: vec![("Flagship-SDK".to_owned(), "wrapper/1.0.0".to_owned())],
        ..RequestOptions::default()
    };
    let headers = merge_request_headers(&options, true, true, &[]).unwrap();
    assert_eq!(headers["flagship-sdk"], "wrapper/1.0.0");
}
