//! Pure, Sans-I/O wire protocol types, codecs, SSE parsing, and lifecycle reducers
//! for Cloudflare Flagship.
//!
//! Every module under `proto` is strictly free of network I/O, async task spawning,
//! and direct wall/monotonic clock calls so protocol logic can be exhaustively
//! property-tested and driven deterministically by any runtime.

pub mod codec;
pub mod context;
pub mod lifecycle;
pub mod retry;
pub mod sanitize;
pub mod sse;
pub mod types;

pub use codec::{
    ApiPathStyle, CodecError, DEFAULT_BASE_URL, DEFAULT_USER_AGENT, DefinitionsRequestParams,
    DefinitionsResponse, EVENT_STREAM_CAPABILITY_HEADER, EVENT_STREAM_CAPABILITY_SSE, EndpointBase,
    EventStreamAdvertisement, FLAG_CONFIG_ETAG_PARAM, MAX_SSE_INACTIVITY_DELAY,
    MIN_SSE_INACTIVITY_DELAY, OfrepBulkPayload, OfrepBulkRequestParams, OfrepBulkResponse,
    OfrepFlagError, OfrepFlagOutcome, OfrepFlagSuccess, RemoteEvaluationResponse, RequestOptions,
    SseConnectOutcome, SseConnectRequest, build_definitions_request, build_evaluate_get_request,
    build_evaluate_request, build_ofrep_bulk_request, build_ofrep_single_request,
    build_sse_connect_request, classify_sse_connect_response, escape_path_segment,
    merge_request_headers, parse_base_url, parse_definitions_response,
    parse_definitions_response_with_scheme_policy, parse_evaluate_response,
    parse_ofrep_bulk_response, parse_ofrep_bulk_response_with_scheme_policy,
    parse_ofrep_single_response, validate_header_pair,
};
pub use context::{
    ContextError, EvaluationCacheKey, ExpectedFlagType, NormalizedContext, normalize_context,
    normalize_context_view, normalize_map,
};
pub use lifecycle::{
    AuthFailurePolicy, ClientStreamEffect, ClientStreamEvent, ClientStreamPhase, ClientStreamState,
    DEFAULT_AUTH_GRACE_MIN_FAILURES, DEFAULT_AUTH_GRACE_PERIOD, DEFAULT_CLIENT_POLL_INTERVAL,
    PendingHint, PollingEffect, PollingEvent, PollingFetchOutcome, PollingPhase, PollingState,
    ReconciliationState, SseConnectionId, SseConnectionState,
};
pub use retry::{MAX_RETRY_AFTER_CAP, RetryPolicy, is_retryable_status, parse_retry_after};
pub use sanitize::{
    DEFAULT_MAX_SANITIZED_LEN, REDACTED, sanitize_error_body, sanitize_error_message,
    sanitize_text, sanitize_url, sanitize_url_str,
};
pub use sse::{
    ConfigEventDecodeError, ConfigStreamEvent, SseFeedError, SseFeedOutput, SseFrame,
    SseParseError, SseParser, parse_configuration_event,
};
pub use types::{
    AccountId, AppId, CONFIG_VERSION_LEN, ConfigVersion, EVENT_TICKET_LEN, Etag, EventTicket,
    MAX_CONTEXT_ATTRIBUTES, MAX_CONTEXT_DEPTH, MAX_CONTEXT_KEY_LEN, MAX_CONTEXT_NODES,
    MAX_CONTEXT_PAYLOAD_BYTES, MAX_DEFINITIONS_BODY_BYTES, MAX_ERROR_BODY_BYTES, MAX_FLAG_KEY_LEN,
    MAX_FLAGS_COUNT, MAX_RESPONSE_BODY_BYTES, MAX_SSE_EVENT_BYTES, MAX_SSE_LINE_BYTES,
    ProviderGeneration, Secret, ValidationError,
};
#[allow(deprecated)]
pub use types::{MAX_CONTEXT_ARRAY_LEN, MAX_CONTEXT_STRING_LEN};
