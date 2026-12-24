#![forbid(unsafe_code)]
//! Milestone 6 Public API Boundary, Trait Bounds, Workspace-Wide Redaction
//! Canary Sweep, and Spec Artifact Integrity Verification.

use std::fmt::{self, Write as _};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::eval::{
    EvalError, EvalOutcome, EvaluationReason as EvalEngineReason, InlineStr, ValidatedSnapshot,
    Value, ValueDeserializeError, WireDefinitions,
};
use cloudflare_flagship::hooks::{LoggingHook, TelemetryHook};
use cloudflare_flagship::openfeature::{
    ClientMetadata, ContextView, DynamicClient, EvaluationContext, EvaluationDetails,
    EvaluationError, EvaluationErrorCode, EvaluationOptions, EvaluationReason, EventDetails,
    EventStream, FlagMetadata, FlagType, HookContext, HookData, HookHints, InMemoryFlag,
    InMemoryProvider, NoOpProvider, OpenFeature, ProviderEvent, ProviderKind, ProviderMetadata,
    ProviderStatus, Resolution, ResolutionDetails, StaticClient, StaticOpenFeature, Subscription,
    Timestamp, TimestampError, context, with_transaction_context,
};
use cloudflare_flagship::proto::{
    AccountId, ApiPathStyle, AppId, AuthFailurePolicy, CodecError, ConfigEventDecodeError,
    ConfigVersion, ContextError, Etag, EventTicket, MAX_CONTEXT_PAYLOAD_BYTES, OfrepFlagError,
    RequestOptions, RetryPolicy, Secret, SseConnectRequest, SseFeedError, SseFrame, SseParseError,
    SseParser, ValidationError, build_sse_connect_request, normalize_context, parse_base_url,
    parse_configuration_event, parse_definitions_response, parse_evaluate_response,
    parse_ofrep_bulk_response, parse_ofrep_single_response, sanitize_error_body,
    sanitize_error_message, sanitize_url_str,
};
use cloudflare_flagship::providers::{
    ClientConfigError, FlagshipClientConfig, FlagshipClientConfigBuilder, FlagshipClientProvider,
    FlagshipServerConfig, FlagshipServerConfigBuilder, FlagshipServerProvider, HeaderFactory,
    HttpTransport, HttpTransportConfig, ReconcileSnapshotPolicy, ServerConfigError,
    ServerEvaluationMode, SseResponseStream, TransportError,
};
use cloudflare_flagship::runtime::clock::{
    Clock, ManualClock, SystemClock, sleep, sleep_until, timeout,
};
use cloudflare_flagship::runtime::tasks::{self, RuntimeError, TaskTracker};
use cloudflare_flagship::{FlagshipClient, FlagshipError, FlagshipStaticClient};
use http::{Request, Response, StatusCode};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};
use url::Url;

const CANARY_SECRET_TOKEN: &str = "CANARY_SECRET_TOKEN_991827";
const CANARY_SSE_TICKET: &str = "CANARY_SSE_TICKET_43chars_abcdefghijklmnopq";
const CANARY_TARGETING_KEY: &str = "CANARY_TARGETING_KEY_773311";
const CANARY_CONTEXT_EMAIL: &str = "CANARY_CONTEXT_EMAIL_user_at_secret_domain";
const CANARY_HINT_VALUE: &str = "CANARY_HINT_VALUE_554433";
const POSITIVE_CONTROL_VAL: &str = "POSITIVE_CONTROL_VAL_881122";

const ALL_CANARIES: [&str; 5] = [
    CANARY_SECRET_TOKEN,
    CANARY_SSE_TICKET,
    CANARY_TARGETING_KEY,
    CANARY_CONTEXT_EMAIL,
    CANARY_HINT_VALUE,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

// ============================================================================
// 1. Static Send + Sync + 'static Assertions for All Core Public Types
// ============================================================================

const fn assert_send_sync_static<T: Send + Sync + 'static>() {}

// Deprecated legacy context constants remain exported for compatibility.
#[allow(deprecated)]
const _: (usize, usize) = (
    cloudflare_flagship::proto::MAX_CONTEXT_STRING_LEN,
    cloudflare_flagship::proto::MAX_CONTEXT_ARRAY_LEN,
);

#[test]
fn core_public_types_are_send_sync_static() {
    // flagship-eval core & error types
    assert_send_sync_static::<Value>();
    assert_send_sync_static::<InlineStr>();
    assert_send_sync_static::<ValidatedSnapshot>();
    assert_send_sync_static::<WireDefinitions>();
    assert_send_sync_static::<EvalOutcome>();
    assert_send_sync_static::<EvalError>();
    assert_send_sync_static::<EvalEngineReason>();
    assert_send_sync_static::<ValueDeserializeError>();

    // OpenFeature core, data & error types
    assert_send_sync_static::<EvaluationContext>();
    assert_send_sync_static::<EvaluationDetails<bool>>();
    assert_send_sync_static::<ResolutionDetails<bool>>();
    assert_send_sync_static::<EvaluationError>();
    assert_send_sync_static::<EvaluationErrorCode>();
    assert_send_sync_static::<EvaluationReason>();
    assert_send_sync_static::<FlagMetadata>();
    assert_send_sync_static::<FlagType>();
    assert_send_sync_static::<Timestamp>();
    assert_send_sync_static::<TimestampError>();
    assert_send_sync_static::<ProviderStatus>();
    assert_send_sync_static::<ProviderEvent>();
    assert_send_sync_static::<EventDetails>();
    assert_send_sync_static::<Subscription>();
    assert_send_sync_static::<EventStream>();
    assert_send_sync_static::<OpenFeature>();
    assert_send_sync_static::<StaticOpenFeature>();
    assert_send_sync_static::<DynamicClient>();
    assert_send_sync_static::<StaticClient>();
    assert_send_sync_static::<InMemoryProvider>();
    assert_send_sync_static::<NoOpProvider>();
    assert_send_sync_static::<ProviderKind>();
    assert_send_sync_static::<HookHints>();
    assert_send_sync_static::<HookData>();
    assert_send_sync_static::<EvaluationOptions>();
    assert_send_sync_static::<ProviderMetadata>();
    assert_send_sync_static::<ClientMetadata>();

    // Providers, Facades, Transport, Errors & Hooks
    assert_send_sync_static::<FlagshipServerConfig>();
    assert_send_sync_static::<FlagshipServerConfigBuilder>();
    assert_send_sync_static::<FlagshipServerProvider>();
    assert_send_sync_static::<ServerConfigError>();
    assert_send_sync_static::<FlagshipClientConfig>();
    assert_send_sync_static::<FlagshipClientConfigBuilder>();
    assert_send_sync_static::<FlagshipClientProvider>();
    assert_send_sync_static::<ClientConfigError>();
    assert_send_sync_static::<FlagshipClient>();
    assert_send_sync_static::<FlagshipStaticClient>();
    assert_send_sync_static::<FlagshipError>();
    assert_send_sync_static::<HttpTransport>();
    assert_send_sync_static::<HttpTransportConfig>();
    assert_send_sync_static::<TransportError>();
    assert_send_sync_static::<HeaderFactory>();
    assert_send_sync_static::<ServerEvaluationMode>();
    assert_send_sync_static::<LoggingHook>();
    assert_send_sync_static::<TelemetryHook>();

    // Proto, Error & Runtime primitives
    assert_send_sync_static::<Secret<String>>();
    assert_send_sync_static::<EventTicket>();
    assert_send_sync_static::<SseConnectRequest>();
    assert_send_sync_static::<ConfigVersion>();
    assert_send_sync_static::<Etag>();
    assert_send_sync_static::<AccountId>();
    assert_send_sync_static::<AppId>();
    assert_send_sync_static::<RetryPolicy>();
    assert_send_sync_static::<AuthFailurePolicy>();
    assert_send_sync_static::<ReconcileSnapshotPolicy>();
    assert_send_sync_static::<cloudflare_flagship::AuthFailurePolicy>();
    assert_send_sync_static::<cloudflare_flagship::ReconcileSnapshotPolicy>();
    assert_send_sync_static::<ApiPathStyle>();
    assert_send_sync_static::<RequestOptions>();
    assert_send_sync_static::<CodecError>();
    assert_send_sync_static::<ValidationError>();
    assert_send_sync_static::<SseParseError>();
    assert_send_sync_static::<SseFeedError>();
    assert_send_sync_static::<ConfigEventDecodeError>();
    assert_send_sync_static::<ContextError>();
    assert_send_sync_static::<OfrepFlagError>();
    assert_send_sync_static::<TaskTracker>();
    assert_send_sync_static::<RuntimeError>();
    assert_send_sync_static::<SystemClock>();
    assert_send_sync_static::<ManualClock>();
}

// ============================================================================
// 2. Compile-Time Send (and 'static on Owned Constructors) Future Assertions
// ============================================================================

fn assert_send_future<F: Future + Send>(_: F) {}
fn assert_send_static_future<F: Future + Send + 'static>(_: F) {}

struct FutureCheckFixture {
    server_cfg: FlagshipServerConfig,
    client_cfg: FlagshipClientConfig,
    server_provider: Arc<FlagshipServerProvider>,
    client_provider: Arc<FlagshipClientProvider>,
    flagship_client: FlagshipClient,
    static_client: FlagshipStaticClient,
    openfeature: OpenFeature,
    static_openfeature: StaticOpenFeature,
    dynamic_of_client: DynamicClient,
    static_of_client: StaticClient,
    event_stream: EventStream,
    transport: HttpTransport,
    sse_request: SseConnectRequest,
    sse_stream: SseResponseStream,
    tracker: TaskTracker,
    ctx: EvaluationContext,
    opts: EvaluationOptions,
}

fn compile_time_send_openfeature_clients(
    dyn_c: &DynamicClient,
    static_c: &StaticClient,
    ctx: &EvaluationContext,
    opts: &EvaluationOptions,
) {
    // DynamicClient *_async and *_with_options_async
    assert_send_future(dyn_c.bool_value_async("k", false, ctx));
    assert_send_future(dyn_c.bool_value_with_options_async("k", false, ctx, opts));
    assert_send_future(dyn_c.bool_details_async("k", false, ctx));
    assert_send_future(dyn_c.bool_details_with_options_async("k", false, ctx, opts));
    assert_send_future(dyn_c.string_value_async("k", "d", ctx));
    assert_send_future(dyn_c.string_value_with_options_async("k", "d", ctx, opts));
    assert_send_future(dyn_c.string_details_async("k", "d", ctx));
    assert_send_future(dyn_c.string_details_with_options_async("k", "d", ctx, opts));
    assert_send_future(dyn_c.int_value_async("k", 0, ctx));
    assert_send_future(dyn_c.int_value_with_options_async("k", 0, ctx, opts));
    assert_send_future(dyn_c.int_details_async("k", 0, ctx));
    assert_send_future(dyn_c.int_details_with_options_async("k", 0, ctx, opts));
    assert_send_future(dyn_c.float_value_async("k", 0.0, ctx));
    assert_send_future(dyn_c.float_value_with_options_async("k", 0.0, ctx, opts));
    assert_send_future(dyn_c.float_details_async("k", 0.0, ctx));
    assert_send_future(dyn_c.float_details_with_options_async("k", 0.0, ctx, opts));
    assert_send_future(dyn_c.value_async("k", Value::Null, ctx));
    assert_send_future(dyn_c.value_with_options_async("k", Value::Null, ctx, opts));
    assert_send_future(dyn_c.value_details_async("k", Value::Null, ctx));
    assert_send_future(dyn_c.value_details_with_options_async("k", Value::Null, ctx, opts));
    assert_send_future(dyn_c.object_value_async("k", serde_json::Value::Null, ctx));
    assert_send_future(dyn_c.object_value_with_options_async(
        "k",
        serde_json::Value::Null,
        ctx,
        opts,
    ));
    assert_send_future(dyn_c.object_details_async("k", serde_json::Value::Null, ctx));
    assert_send_future(dyn_c.object_details_with_options_async(
        "k",
        serde_json::Value::Null,
        ctx,
        opts,
    ));

    // StaticClient *_async and *_with_options_async
    assert_send_future(static_c.bool_value_async("k", false));
    assert_send_future(static_c.bool_value_with_options_async("k", false, opts));
    assert_send_future(static_c.bool_details_async("k", false));
    assert_send_future(static_c.bool_details_with_options_async("k", false, opts));
    assert_send_future(static_c.string_value_async("k", "d"));
    assert_send_future(static_c.string_value_with_options_async("k", "d", opts));
    assert_send_future(static_c.string_details_async("k", "d"));
    assert_send_future(static_c.string_details_with_options_async("k", "d", opts));
    assert_send_future(static_c.int_value_async("k", 0));
    assert_send_future(static_c.int_value_with_options_async("k", 0, opts));
    assert_send_future(static_c.int_details_async("k", 0));
    assert_send_future(static_c.int_details_with_options_async("k", 0, opts));
    assert_send_future(static_c.float_value_async("k", 0.0));
    assert_send_future(static_c.float_value_with_options_async("k", 0.0, opts));
    assert_send_future(static_c.float_details_async("k", 0.0));
    assert_send_future(static_c.float_details_with_options_async("k", 0.0, opts));
    assert_send_future(static_c.value_async("k", Value::Null));
    assert_send_future(static_c.value_with_options_async("k", Value::Null, opts));
    assert_send_future(static_c.value_details_async("k", Value::Null));
    assert_send_future(static_c.value_details_with_options_async("k", Value::Null, opts));
    assert_send_future(static_c.object_value_async("k", serde_json::Value::Null));
    assert_send_future(static_c.object_value_with_options_async(
        "k",
        serde_json::Value::Null,
        opts,
    ));
    assert_send_future(static_c.object_details_async("k", serde_json::Value::Null));
    assert_send_future(static_c.object_details_with_options_async(
        "k",
        serde_json::Value::Null,
        opts,
    ));
}

fn compile_time_send_facades(
    flagship_client: &FlagshipClient,
    static_client: &FlagshipStaticClient,
    ctx: &EvaluationContext,
) {
    assert_send_future(flagship_client.bool_value_async("k", false, ctx));
    assert_send_future(flagship_client.bool_details_async("k", false, ctx));
    assert_send_future(flagship_client.string_value_async("k", "d", ctx));
    assert_send_future(flagship_client.string_details_async("k", "d", ctx));
    assert_send_future(flagship_client.int_value_async("k", 0, ctx));
    assert_send_future(flagship_client.int_details_async("k", 0, ctx));
    assert_send_future(flagship_client.float_value_async("k", 0.0, ctx));
    assert_send_future(flagship_client.float_details_async("k", 0.0, ctx));
    assert_send_future(flagship_client.value_async("k", Value::Null, ctx));
    assert_send_future(flagship_client.value_details_async("k", Value::Null, ctx));
    assert_send_future(flagship_client.object_value_async("k", serde_json::Value::Null, ctx));
    assert_send_future(flagship_client.object_details_async("k", serde_json::Value::Null, ctx));
    assert_send_future(flagship_client.shutdown());

    assert_send_future(static_client.set_context(ctx.clone()));
    assert_send_future(static_client.bool_value_async("k", false));
    assert_send_future(static_client.bool_details_async("k", false));
    assert_send_future(static_client.string_value_async("k", "d"));
    assert_send_future(static_client.string_details_async("k", "d"));
    assert_send_future(static_client.int_value_async("k", 0));
    assert_send_future(static_client.int_details_async("k", 0));
    assert_send_future(static_client.float_value_async("k", 0.0));
    assert_send_future(static_client.float_details_async("k", 0.0));
    assert_send_future(static_client.value_async("k", Value::Null));
    assert_send_future(static_client.value_details_async("k", Value::Null));
    assert_send_future(static_client.object_value_async("k", serde_json::Value::Null));
    assert_send_future(static_client.object_details_async("k", serde_json::Value::Null));
    assert_send_future(static_client.shutdown());
}

fn compile_time_send_future_checks(mut f: FutureCheckFixture) {
    // Owned constructors must be Send + 'static (spawnable directly on Tokio)
    assert_send_static_future(FlagshipClient::new_server(f.server_cfg));
    assert_send_static_future(FlagshipClient::from_server_provider(Arc::clone(
        &f.server_provider,
    )));
    assert_send_static_future(FlagshipClient::from_provider(NoOpProvider::new()));
    assert_send_static_future(FlagshipClient::new_client(
        f.client_cfg.clone(),
        f.ctx.clone(),
    ));
    assert_send_static_future(FlagshipStaticClient::new(f.client_cfg, f.ctx.clone()));
    assert_send_static_future(FlagshipStaticClient::from_client_provider(
        Arc::clone(&f.client_provider),
        f.ctx.clone(),
    ));
    assert_send_static_future(FlagshipStaticClient::from_provider(
        NoOpProvider::new(),
        f.ctx.clone(),
    ));

    // High-level facades & OpenFeature clients
    compile_time_send_facades(&f.flagship_client, &f.static_client, &f.ctx);
    compile_time_send_openfeature_clients(
        &f.dynamic_of_client,
        &f.static_of_client,
        &f.ctx,
        &f.opts,
    );

    // OpenFeature & StaticOpenFeature async lifecycle + EventStream + Transaction context
    assert_send_future(f.openfeature.set_provider_and_wait(NoOpProvider::new()));
    assert_send_future(
        f.openfeature
            .set_domain_provider_and_wait("d", NoOpProvider::new()),
    );
    assert_send_future(f.openfeature.shutdown());

    assert_send_future(
        f.static_openfeature
            .set_provider_and_wait(NoOpProvider::new()),
    );
    assert_send_future(
        f.static_openfeature
            .set_domain_provider_and_wait("d", NoOpProvider::new()),
    );
    assert_send_future(f.static_openfeature.set_context(f.ctx.clone()));
    assert_send_future(f.static_openfeature.set_domain_context("d", f.ctx.clone()));
    assert_send_future(f.static_openfeature.remove_domain_context("d"));
    assert_send_future(f.static_openfeature.shutdown());
    assert_send_future(f.event_stream.next());
    assert_send_future(with_transaction_context(f.ctx.clone(), async {}));

    // Transport, SSE stream, TaskTracker, Resolution & runtime::clock async APIs
    assert_send_future(f.transport.execute_buffered(Request::new(Vec::<u8>::new())));
    assert_send_future(
        f.transport
            .execute_with_retry(|| Ok(Request::new(Vec::<u8>::new())), None),
    );
    assert_send_future(
        f.transport
            .open_sse_stream(f.sse_request, Duration::from_secs(5)),
    );
    assert_send_future(f.sse_stream.next_chunk());
    assert_send_future(f.tracker.wait());
    assert_send_future(f.tracker.close_and_wait());
    assert_send_static_future(Resolution::Ready(Ok(ResolutionDetails::new(true))).resolve());
    assert_send_static_future(
        ProviderKind::from(NoOpProvider::new())
            .resolve_bool("k", false, &f.ctx.as_view())
            .resolve(),
    );
    assert_send_static_future(sleep(Duration::from_millis(1)));
    assert_send_static_future(sleep_until(SystemClock.now()));
    assert_send_static_future(timeout(Duration::from_millis(1), async {}));

    // FlagshipServerProvider & FlagshipClientProvider async methods
    assert_send_future(f.server_provider.initialize());
    assert_send_future(f.server_provider.shutdown());
    assert_send_future(async move {
        let view = f.ctx.as_view();
        let _ = f.server_provider.resolve_bool("k", &view).await;
        let _ = f.server_provider.resolve_int("k", &view).await;
        let _ = f.server_provider.resolve_float("k", &view).await;
        let _ = f.server_provider.resolve_string("k", &view).await;
        let _ = f.server_provider.resolve_value("k", &view).await;
        let _ = f.client_provider.initialize(&f.ctx).await;
        let _ = f.client_provider.on_context_changed(&f.ctx, &f.ctx).await;
        f.client_provider.shutdown().await;
    });
}

#[test]
fn async_futures_compile_as_send() {
    let check_fn: fn(FutureCheckFixture) = compile_time_send_future_checks;
    assert_ne!(check_fn as usize, 0);
}

// ============================================================================
// 3. Workspace-Wide Redaction Canary Sweep (Debug, Display, Errors, Tracing)
// ============================================================================

fn check_no_canaries(label: &str, text: &str) -> Result<(), String> {
    for canary in ALL_CANARIES {
        if text.contains(canary) {
            return Err(format!(
                "SECURITY REDACTION FAILURE: canary `{canary}` leaked in {label}: {text}"
            ));
        }
    }
    Ok(())
}

struct CapturedTracing {
    events: Arc<Mutex<Vec<String>>>,
    spans: Arc<Mutex<Vec<String>>>,
}

struct TracingCapture {
    next_span_id: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
    spans: Arc<Mutex<Vec<String>>>,
}

impl TracingCapture {
    fn new() -> (Self, CapturedTracing) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let spans = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                next_span_id: AtomicU64::new(1),
                events: Arc::clone(&events),
                spans: Arc::clone(&spans),
            },
            CapturedTracing { events, spans },
        )
    }
}

struct FieldRecorder {
    buf: String,
}

impl Visit for FieldRecorder {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = write!(self.buf, " {}={value:?}", field.name());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let _ = write!(self.buf, " {}={value}", field.name());
    }
}

impl Subscriber for TracingCapture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &span::Attributes<'_>) -> span::Id {
        let id = self.next_span_id.fetch_add(1, Ordering::Relaxed);
        let meta = span.metadata();
        let mut recorder = FieldRecorder {
            buf: format!("NEW_SPAN#{id} {} {}", meta.level(), meta.name()),
        };
        span.record(&mut recorder);
        self.spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorder.buf);
        span::Id::from_u64(id)
    }

    fn record(&self, span: &span::Id, values: &span::Record<'_>) {
        let mut recorder = FieldRecorder {
            buf: format!("RECORD_SPAN#{}", span.into_u64()),
        };
        values.record(&mut recorder);
        self.spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorder.buf);
    }

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let mut recorder = FieldRecorder {
            buf: format!("{} {}", meta.level(), meta.name()),
        };
        event.record(&mut recorder);
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorder.buf);
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

fn sweep_proto_and_providers() -> Result<(), String> {
    let secret = Secret::new(CANARY_SECRET_TOKEN.to_owned());
    check_no_canaries("Secret Debug", &format!("{secret:?}"))?;
    check_no_canaries("Secret Display", &format!("{secret}"))?;

    let ticket = EventTicket::new(CANARY_SSE_TICKET).map_err(|e| e.to_string())?;
    check_no_canaries("EventTicket Debug", &format!("{ticket:?}"))?;
    check_no_canaries("EventTicket Display", &format!("{ticket}"))?;

    let sse_base =
        Url::parse("https://api.cloudflare.com/configuration-events").map_err(|e| e.to_string())?;
    let sse_req = build_sse_connect_request(
        &sse_base,
        ticket,
        false,
        &[
            ("x-secret".to_owned(), CANARY_SECRET_TOKEN.to_owned()),
            ("x-hint".to_owned(), CANARY_HINT_VALUE.to_owned()),
        ],
    )
    .map_err(|e| e.to_string())?;
    check_no_canaries("SseConnectRequest Debug", &format!("{sse_req:?}"))?;
    check_no_canaries("SseConnectRequest Display", &format!("{sse_req}"))?;
    check_no_canaries("SseConnectRequest redacted_url", sse_req.redacted_url())?;

    let req_opts = RequestOptions {
        auth_token: Some(Secret::new(CANARY_SECRET_TOKEN.to_owned())),
        static_headers: vec![("x-secret".to_owned(), CANARY_SECRET_TOKEN.to_owned())],
        dynamic_headers: vec![("x-hint".to_owned(), CANARY_HINT_VALUE.to_owned())],
        user_agent: None,
    };
    check_no_canaries("RequestOptions Debug", &format!("{req_opts:?}"))?;

    let server_builder = FlagshipServerConfig::builder("acct-canary", "app-canary")
        .api_token(CANARY_SECRET_TOKEN)
        .static_header("x-api-secret", CANARY_SECRET_TOKEN)
        .base_url("https://api.cloudflare.com")
        .poll_interval(Duration::from_secs(30));
    check_no_canaries(
        "FlagshipServerConfigBuilder Debug",
        &format!("{server_builder:?}"),
    )?;

    let server_config = server_builder.build().map_err(|e| e.to_string())?;
    check_no_canaries("FlagshipServerConfig Debug", &format!("{server_config:?}"))?;

    let server_provider = FlagshipServerProvider::new(server_config).map_err(|e| e.to_string())?;
    check_no_canaries(
        "FlagshipServerProvider Debug",
        &format!("{server_provider:?}"),
    )?;

    let client_builder = FlagshipClientConfig::builder("acct-canary", "app-canary")
        .api_token(CANARY_SECRET_TOKEN)
        .static_header("x-api-secret", CANARY_SECRET_TOKEN)
        .base_url("https://api.cloudflare.com");
    check_no_canaries(
        "FlagshipClientConfigBuilder Debug",
        &format!("{client_builder:?}"),
    )?;

    let client_config = client_builder.build().map_err(|e| e.to_string())?;
    check_no_canaries("FlagshipClientConfig Debug", &format!("{client_config:?}"))?;

    let client_provider = FlagshipClientProvider::new(client_config).map_err(|e| e.to_string())?;
    check_no_canaries(
        "FlagshipClientProvider Debug",
        &format!("{client_provider:?}"),
    )?;

    Ok(())
}

fn sweep_context_hooks_and_definitions() -> Result<(EvaluationContext, HookHints), String> {
    let eval_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_CONTEXT_EMAIL,
        "token" => CANARY_SECRET_TOKEN,
    );
    check_no_canaries("EvaluationContext Debug", &format!("{eval_ctx:?}"))?;

    let ctx_view: ContextView<'_> = eval_ctx.as_view();
    check_no_canaries("ContextView Debug", &format!("{ctx_view:?}"))?;

    let hook_data = HookData::new();
    hook_data.set("secret_key", CANARY_SECRET_TOKEN.to_owned());
    hook_data.set("secret_email", CANARY_CONTEXT_EMAIL.to_owned());
    check_no_canaries("HookData Debug", &format!("{hook_data:?}"))?;

    let default_val = Value::from(false);
    let client_meta = ClientMetadata::new(Some(Arc::from("canary-domain")));
    let provider_meta = ProviderMetadata::new("canary-provider");
    let hook_ctx = HookContext::new(
        "canary-flag",
        FlagType::Boolean,
        &default_val,
        &client_meta,
        &provider_meta,
        ctx_view,
        &hook_data,
    );
    check_no_canaries("HookContext Debug", &format!("{hook_ctx:?}"))?;

    let hints = HookHints::empty()
        .with("secret_hint", CANARY_HINT_VALUE)
        .with("secret_token", CANARY_SECRET_TOKEN);
    check_no_canaries("HookHints Debug", &format!("{hints:?}"))?;

    let wire_json = serde_json::json!({
        "metadata": { "version": "1111111111111111111111111111111111111111111111111111111111111111" },
        "flags": {
            "secret-flag": {
                "key": "secret-flag",
                "enabled": true,
                "default_variation": "secret",
                "variations": { "secret": CANARY_SECRET_TOKEN },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "email", "operator": "equals", "value": CANARY_CONTEXT_EMAIL },
                            { "attribute": "targetingKey", "operator": "equals", "value": CANARY_TARGETING_KEY }
                        ],
                        "serve_variation": "secret"
                    }
                ]
            }
        }
    });
    let wire: WireDefinitions = serde_json::from_value(wire_json).map_err(|e| e.to_string())?;
    check_no_canaries("WireDefinitions Debug", &format!("{wire:?}"))?;

    let snapshot: ValidatedSnapshot = wire.compile();
    check_no_canaries("ValidatedSnapshot Debug", &format!("{snapshot:?}"))?;

    Ok((eval_ctx, hints))
}

fn check_err_no_canaries<E: fmt::Debug + fmt::Display>(label: &str, err: &E) -> Result<(), String> {
    check_no_canaries(&format!("{label} Debug"), &format!("{err:?}"))?;
    check_no_canaries(&format!("{label} Display"), &format!("{err}"))
}

fn sweep_codec_errors(dirty_url: &str, dirty_json_body: &[u8]) -> Result<(), String> {
    let url_err = parse_base_url(dirty_url, false)
        .err()
        .ok_or_else(|| "dirty base URL must fail parse_base_url".to_owned())?;
    check_err_no_canaries("CodecError::InvalidUrl", &url_err)?;

    let eval_401 = Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .body(dirty_json_body.to_vec())
        .map_err(|e| e.to_string())?;
    let auth_err = parse_evaluate_response(&eval_401, 1_700_000_000)
        .err()
        .ok_or_else(|| "401 must fail parse_evaluate_response".to_owned())?;
    check_err_no_canaries("CodecError::Auth(evaluate)", &auth_err)?;

    let eval_500 = Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(dirty_json_body.to_vec())
        .map_err(|e| e.to_string())?;
    let status_err = parse_evaluate_response(&eval_500, 1_700_000_000)
        .err()
        .ok_or_else(|| "500 must fail parse_evaluate_response".to_owned())?;
    check_err_no_canaries("CodecError::HttpStatus(evaluate)", &status_err)?;

    let eval_bad_json = Response::builder()
        .status(StatusCode::OK)
        .body(format!("not-json Authorization: Bearer {CANARY_SECRET_TOKEN}").into_bytes())
        .map_err(|e| e.to_string())?;
    let parse_err = parse_evaluate_response(&eval_bad_json, 1_700_000_000)
        .err()
        .ok_or_else(|| "bad JSON must fail parse_evaluate_response".to_owned())?;
    check_err_no_canaries("CodecError::ParseError(evaluate)", &parse_err)?;

    let bulk_429 = Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .body(dirty_json_body.to_vec())
        .map_err(|e| e.to_string())?;
    let rate_err = parse_ofrep_bulk_response(&bulk_429, 1_700_000_000)
        .err()
        .ok_or_else(|| "429 must fail parse_ofrep_bulk_response".to_owned())?;
    check_err_no_canaries("CodecError::RateLimited(ofrep_bulk)", &rate_err)?;

    let single_500 = Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(dirty_json_body.to_vec())
        .map_err(|e| e.to_string())?;
    let single_err = parse_ofrep_single_response(&single_500, 1_700_000_000)
        .err()
        .ok_or_else(|| "500 must fail parse_ofrep_single_response".to_owned())?;
    check_err_no_canaries("CodecError::HttpStatus(ofrep_single)", &single_err)?;

    let defs_403 = Response::builder()
        .status(StatusCode::FORBIDDEN)
        .body(dirty_json_body.to_vec())
        .map_err(|e| e.to_string())?;
    let defs_err = parse_definitions_response(&defs_403, 1_700_000_000)
        .err()
        .ok_or_else(|| "403 must fail parse_definitions_response".to_owned())?;
    check_err_no_canaries("CodecError::Auth(definitions)", &defs_err)
}

fn sweep_sse_and_context_errors() -> Result<(), String> {
    // SseParseError & SseFeedError (LineTooLong + InvalidUtf8 containing canaries)
    let mut parser = SseParser::with_limits(16, 64);
    let sse_line_err = parser
        .feed(format!("data: {CANARY_SECRET_TOKEN}?ticket={CANARY_SSE_TICKET}\n\n").as_bytes())
        .err()
        .ok_or_else(|| "oversized SSE line must fail".to_owned())?;
    check_err_no_canaries("SseFeedError(LineTooLong)", &sse_line_err)?;
    check_err_no_canaries("SseParseError(LineTooLong)", &sse_line_err.error)?;

    let mut utf8_parser = SseParser::new();
    let mut bad_utf8 = format!("data: {CANARY_SECRET_TOKEN}").into_bytes();
    bad_utf8.extend_from_slice(&[0xff, 0xfe, b'\n', b'\n']);
    let sse_utf8_err = utf8_parser
        .feed(&bad_utf8)
        .err()
        .ok_or_else(|| "invalid UTF-8 SSE line must fail".to_owned())?;
    check_err_no_canaries("SseFeedError(InvalidUtf8)", &sse_utf8_err)?;
    check_err_no_canaries("SseParseError(InvalidUtf8)", &sse_utf8_err.error)?;

    // ConfigEventDecodeError (missing type + non-object JSON + malformed JSON containing canaries)
    let missing_type_frame = SseFrame {
        event: None,
        data: format!(r#"{{"version":"{CANARY_SECRET_TOKEN}","ticket":"{CANARY_SSE_TICKET}"}}"#),
        id: None,
        retry: None,
    };
    let decode_type_err = parse_configuration_event(&missing_type_frame)
        .err()
        .ok_or_else(|| "SSE event missing type must fail".to_owned())?;
    check_err_no_canaries("ConfigEventDecodeError(missing_type)", &decode_type_err)?;

    let non_object_frame = SseFrame {
        event: Some("refetchEvaluation".to_owned()),
        data: format!(r#"["{CANARY_SECRET_TOKEN}","{CANARY_SSE_TICKET}"]"#),
        id: None,
        retry: None,
    };
    let decode_obj_err = parse_configuration_event(&non_object_frame)
        .err()
        .ok_or_else(|| "non-object SSE JSON must fail".to_owned())?;
    check_err_no_canaries("ConfigEventDecodeError(non_object)", &decode_obj_err)?;

    let bad_json_frame = SseFrame {
        event: Some("refetchEvaluation".to_owned()),
        data: format!("not-json Authorization: Bearer {CANARY_SECRET_TOKEN}"),
        id: None,
        retry: None,
    };
    let decode_json_err = parse_configuration_event(&bad_json_frame)
        .err()
        .ok_or_else(|| "malformed SSE JSON must fail".to_owned())?;
    check_err_no_canaries("ConfigEventDecodeError(json)", &decode_json_err)?;

    // ContextError (oversized payload + NaN carrying secret canaries)
    let oversized_secret = format!(
        "{CANARY_SECRET_TOKEN}{}",
        "a".repeat(MAX_CONTEXT_PAYLOAD_BYTES + 16)
    );
    let bad_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_CONTEXT_EMAIL,
        "oversized" => oversized_secret,
    );
    let ctx_err = normalize_context(&bad_ctx)
        .err()
        .ok_or_else(|| "oversized context payload must fail normalize_context".to_owned())?;
    check_err_no_canaries("ContextError(oversized)", &ctx_err)?;

    let nan_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_CONTEXT_EMAIL,
        "score" => f64::NAN,
    );
    let nan_err = normalize_context(&nan_ctx)
        .err()
        .ok_or_else(|| "NaN context float must fail normalize_context".to_owned())?;
    check_err_no_canaries("ContextError(NaN)", &nan_err)
}

fn sweep_upstream_proto_errors(dirty_url: &str, dirty_json_body: &[u8]) -> Result<(), String> {
    sweep_codec_errors(dirty_url, dirty_json_body)?;
    sweep_sse_and_context_errors()
}

fn sweep_sanitizers_and_errors() -> Result<(), String> {
    let dirty_url = format!(
        "https://user:{CANARY_SECRET_TOKEN}@api.cloudflare.com/configuration-events?ticket={CANARY_SSE_TICKET}&email={CANARY_CONTEXT_EMAIL}"
    );
    check_no_canaries("sanitize_url_str", &sanitize_url_str(&dirty_url))?;

    let dirty_err = format!(
        "Authorization: Bearer {CANARY_SECRET_TOKEN}; url=https://api.cloudflare.com/events?ticket={CANARY_SSE_TICKET}"
    );
    check_no_canaries(
        "sanitize_error_message",
        &sanitize_error_message(&dirty_err),
    )?;
    if let Some(sanitized_body) = sanitize_error_body(dirty_err.as_bytes()) {
        check_no_canaries("sanitize_error_body", &sanitized_body)?;
    }

    let bad_server_err = FlagshipServerConfig::builder("acct", "app")
        .base_url(&dirty_url)
        .build()
        .err()
        .ok_or_else(|| "dirty server URL must fail validation".to_owned())?;
    check_err_no_canaries("ServerConfigError", &bad_server_err)?;
    check_err_no_canaries(
        "FlagshipError::ServerConfig",
        &FlagshipError::from(bad_server_err),
    )?;

    let bad_client_err = FlagshipClientConfig::builder("acct", "app")
        .base_url(&dirty_url)
        .build()
        .err()
        .ok_or_else(|| "dirty client URL must fail validation".to_owned())?;
    check_err_no_canaries("ClientConfigError", &bad_client_err)?;
    check_err_no_canaries(
        "FlagshipError::ClientConfig",
        &FlagshipError::from(bad_client_err),
    )?;

    let bad_ticket_err = EventTicket::new(format!("bad {CANARY_SSE_TICKET}\n"))
        .err()
        .ok_or_else(|| "invalid ticket must fail validation".to_owned())?;
    check_err_no_canaries("ValidationError(ticket)", &bad_ticket_err)?;

    let bad_ticket_fmt_err = EventTicket::new(format!("bad {CANARY_SSE_TICKET}"))
        .err()
        .ok_or_else(|| "whitespace ticket must fail validation".to_owned())?;
    check_err_no_canaries("ValidationError(ticket_format)", &bad_ticket_fmt_err)?;

    let bad_version_err = ConfigVersion::new(format!("bad {CANARY_SECRET_TOKEN}"))
        .err()
        .ok_or_else(|| "invalid config version must fail validation".to_owned())?;
    check_err_no_canaries("ValidationError(config_version)", &bad_version_err)?;

    let dirty_json_body = serde_json::to_vec(&serde_json::json!({
        "errorCode": "GENERAL",
        "errorDetails": format!(
            "Authorization: Bearer {CANARY_SECRET_TOKEN}; url=https://user:{CANARY_SECRET_TOKEN}@api.cloudflare.com/events?ticket={CANARY_SSE_TICKET}"
        ),
        "token": CANARY_SECRET_TOKEN,
        "ticket": CANARY_SSE_TICKET,
    }))
    .unwrap_or_default();
    sweep_upstream_proto_errors(&dirty_url, &dirty_json_body)?;

    Ok(())
}

fn verify_tracing_positive_control(eval_ctx: &EvaluationContext) -> Result<(), String> {
    let (pos_subscriber, pos_captured) = TracingCapture::new();
    let pos_telemetry = TelemetryHook::new().with_emit_value(true);
    if !pos_telemetry.emits_value() {
        return Err("TelemetryHook::with_emit_value(true) must report emits_value()".to_owned());
    }

    tracing::subscriber::with_default(pos_subscriber, || {
        let api = OpenFeature::new();
        api.add_hook(Arc::new(pos_telemetry));

        let provider = InMemoryProvider::new([(
            "positive-control-flag",
            InMemoryFlag::static_value("ctrl", POSITIVE_CONTROL_VAL),
        )])
        .with_name("positive-control-provider");
        api.set_provider(provider);

        let client = api.client();
        let resolved = client.string_value("positive-control-flag", "fallback", eval_ctx);
        assert_eq!(resolved, POSITIVE_CONTROL_VAL);
    });

    let pos_events = pos_captured
        .events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if !pos_events
        .iter()
        .any(|e| e.contains("feature_flag.evaluation") && e.contains(POSITIVE_CONTROL_VAL))
    {
        return Err(format!(
            "positive control failed: TracingCapture must observe {POSITIVE_CONTROL_VAL}; got: {pos_events:#?}"
        ));
    }
    for (idx, event_line) in pos_events.iter().enumerate() {
        check_no_canaries(
            &format!("positive-control tracing event #{idx}"),
            event_line,
        )?;
    }
    Ok(())
}

#[test]
fn workspace_wide_redaction_canary_sweep() {
    sweep_proto_and_providers().expect("proto/provider redaction sweep");
    let (eval_ctx, hints) =
        sweep_context_hooks_and_definitions().expect("context/hooks/definitions redaction sweep");
    sweep_sanitizers_and_errors().expect("sanitizer/error redaction sweep");

    // 1. Negative control: LoggingHook (default include_evaluation_context = false)
    //    & TelemetryHook (default emit_value = false) captured via a real
    //    tracing::Subscriber recording BOTH events AND span attributes across
    //    success AND error paths!
    let (subscriber, captured) = TracingCapture::new();
    let logging_hook = LoggingHook::new();
    assert!(!logging_hook.includes_evaluation_context());
    let telemetry_hook = TelemetryHook::new();
    assert!(!telemetry_hook.emits_value());

    tracing::subscriber::with_default(subscriber, || {
        let test_span = tracing::info_span!(
            "canary_eval_span",
            phase = "default_redaction",
            recorded_field = tracing::field::Empty
        );
        let _entered = test_span.enter();
        test_span.record("recorded_field", "safe_value");

        let api = OpenFeature::new();
        api.add_hook(Arc::new(logging_hook));
        api.add_hook(Arc::new(telemetry_hook));

        let provider = InMemoryProvider::new([
            (
                "public-flag",
                InMemoryFlag::static_value("secret-var", CANARY_SECRET_TOKEN),
            ),
            ("bool-flag", InMemoryFlag::bool_flag(true)),
        ])
        .with_name("canary-in-memory");
        api.set_provider(provider);

        let client = api.client();
        let options = EvaluationOptions::new().with_hints(hints);

        let _ = client.bool_details_with_options("bool-flag", false, &eval_ctx, &options);
        let _ = client.string_details_with_options("public-flag", "fallback", &eval_ctx, &options);
        let _ = client.bool_details_with_options("missing-flag", false, &eval_ctx, &options);
        let _ = client.int_details_with_options("public-flag", 0, &eval_ctx, &options);
    });

    let events = captured
        .events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let spans = captured
        .spans
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        events
            .iter()
            .any(|e| e.contains("stage=before") || e.contains("stage=after")),
        "LoggingHook must emit structured tracing events; got: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.contains("feature_flag.evaluation") && e.contains("feature_flag.key=")),
        "TelemetryHook must emit feature_flag.evaluation events; got: {events:#?}"
    );
    assert!(
        spans.iter().any(|s| s.contains("NEW_SPAN#"))
            && spans.iter().any(|s| s.contains("RECORD_SPAN#")),
        "TracingCapture must record span creation and field updates; got: {spans:#?}"
    );

    for (idx, event_line) in events.iter().enumerate() {
        check_no_canaries(&format!("captured tracing event #{idx}"), event_line)
            .expect("tracing event must not contain canaries");
    }
    for (idx, span_line) in spans.iter().enumerate() {
        check_no_canaries(&format!("captured tracing span #{idx}"), span_line)
            .expect("tracing span must not contain canaries");
    }

    // 2. Positive control: TelemetryHook::with_emit_value(true) MUST emit
    //    POSITIVE_CONTROL_VAL_881122 while still redacting caller context canaries.
    verify_tracing_positive_control(&eval_ctx).expect("positive control tracing sweep");
}

// ============================================================================
// 3b. Async Loopback 401/500 & TransportError Redaction Canary Sweep
// ============================================================================

async fn tcp_read_some(stream: &TcpStream) {
    let mut buf = [0_u8; 4096];
    let mut acc = Vec::new();
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if let Some(slice) = buf.get(..n) {
                    acc.extend_from_slice(slice);
                }
                if acc.windows(4).any(|w| w == b"\r\n\r\n") || acc.len() > 16 * 1024 {
                    return;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

async fn tcp_write_all(stream: &TcpStream, mut data: &[u8]) {
    while !data.is_empty() {
        if stream.writable().await.is_err() {
            return;
        }
        match stream.try_write(data) {
            Ok(0) => return,
            Ok(n) => data = data.get(n..).unwrap_or_default(),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

struct CanaryErrorLoopback {
    base_url: String,
    status: Arc<AtomicU16>,
    request_count: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl CanaryErrorLoopback {
    async fn start(initial_status: u16) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("bind canary loopback: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let base_url = format!("http://{addr}");
        let status = Arc::new(AtomicU16::new(initial_status));
        let request_count = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = oneshot::channel::<()>();

        let status_clone = Arc::clone(&status);
        let request_count_clone = Arc::clone(&request_count);
        let _accept = tasks::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = &mut rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let code = status_clone.load(Ordering::Acquire);
                let req_count = Arc::clone(&request_count_clone);
                if tasks::spawn(async move {
                    tcp_read_some(&stream).await;
                    req_count.fetch_add(1, Ordering::AcqRel);
                    let body = serde_json::to_vec(&serde_json::json!({
                        "errorCode": "GENERAL",
                        "error": format!("Authorization: Bearer {CANARY_SECRET_TOKEN}"),
                        "errorDetails": format!(
                            "Authorization: Bearer {CANARY_SECRET_TOKEN}; url=https://user:{CANARY_SECRET_TOKEN}@api.cloudflare.com/events?ticket={CANARY_SSE_TICKET}"
                        ),
                        "token": CANARY_SECRET_TOKEN,
                        "ticket": CANARY_SSE_TICKET,
                    }))
                    .unwrap_or_default();
                    let reason = StatusCode::from_u16(code)
                        .ok()
                        .and_then(|s| s.canonical_reason())
                        .unwrap_or("Error");
                    let head = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    tcp_write_all(&stream, head.as_bytes()).await;
                    tcp_write_all(&stream, &body).await;
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn canary loopback: {e}"))?;

        Ok(Self {
            base_url,
            status,
            request_count,
            shutdown: Some(tx),
        })
    }

    fn set_status(&self, code: u16) {
        self.status.store(code, Ordering::Release);
    }

    fn request_count(&self) -> usize {
        self.request_count.load(Ordering::Acquire)
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Drop for CanaryErrorLoopback {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn sweep_transport_errors(loopback: &CanaryErrorLoopback) -> Result<(), String> {
    let loopback_base = loopback.base_url();
    let bad_factory: HeaderFactory = Arc::new(|| {
        Err(format!(
            "Authorization: Bearer {CANARY_SECRET_TOKEN} https://user:{CANARY_SECRET_TOKEN}@api.cloudflare.com/?ticket={CANARY_SSE_TICKET}"
        ))
    });
    let transport_cfg = HttpTransportConfig {
        allow_insecure_http: true,
        max_body_bytes: 32,
        ..HttpTransportConfig::default()
    };
    let factory_transport = HttpTransport::new(
        transport_cfg.clone(),
        Arc::new(SystemClock),
        Some(bad_factory),
    )
    .map_err(|e| e.to_string())?;
    let req = Request::get(format!("{loopback_base}/evaluate"))
        .body(Vec::new())
        .map_err(|e| e.to_string())?;
    let factory_err = factory_transport
        .execute_buffered(req)
        .await
        .err()
        .ok_or_else(|| "header factory must fail".to_owned())?;
    if !matches!(factory_err, TransportError::HeaderFactory(_)) {
        return Err(format!(
            "expected TransportError::HeaderFactory, got {factory_err:?}"
        ));
    }
    check_err_no_canaries("TransportError::HeaderFactory", &factory_err)?;

    let tight_transport = HttpTransport::new(transport_cfg, Arc::new(SystemClock), None)
        .map_err(|e| e.to_string())?;
    let oversized_req = Request::get(format!("{loopback_base}/evaluate"))
        .body(Vec::new())
        .map_err(|e| e.to_string())?;
    let req_before_oversized = loopback.request_count();
    let oversized_err = tight_transport
        .execute_buffered(oversized_req)
        .await
        .err()
        .ok_or_else(|| "response > 32 bytes must fail with ResponseTooLarge".to_owned())?;
    if loopback.request_count() <= req_before_oversized {
        return Err("oversized response test did not reach loopback server".to_owned());
    }
    if !matches!(
        oversized_err,
        TransportError::ResponseTooLarge {
            status: StatusCode::OK,
            limit: 32,
        }
    ) {
        return Err(format!(
            "expected TransportError::ResponseTooLarge(200, 32), got {oversized_err:?}"
        ));
    }
    check_err_no_canaries("TransportError::ResponseTooLarge", &oversized_err)?;

    let https_only_transport =
        HttpTransport::new(HttpTransportConfig::default(), Arc::new(SystemClock), None)
            .map_err(|e| e.to_string())?;
    let insecure_req = Request::get(format!(
        "http://api.cloudflare.com/events?ticket={CANARY_SSE_TICKET}"
    ))
    .body(Vec::new())
    .map_err(|e| e.to_string())?;
    let scheme_err = https_only_transport
        .execute_buffered(insecure_req)
        .await
        .err()
        .ok_or_else(|| "http:// must fail without allow_insecure_http".to_owned())?;
    if !matches!(scheme_err, TransportError::InvalidRequest(_)) {
        return Err(format!(
            "expected TransportError::InvalidRequest, got {scheme_err:?}"
        ));
    }
    check_err_no_canaries("TransportError::InvalidRequest", &scheme_err)
}

async fn verify_local_init_status_redaction(
    status_code: u16,
    expected_http_marker: &str,
    loopback: &CanaryErrorLoopback,
    no_retry: RetryPolicy,
) -> Result<(), String> {
    let expected_local_code = if status_code == 401 {
        EvaluationErrorCode::ProviderFatal
    } else {
        EvaluationErrorCode::General
    };
    let local_cfg = FlagshipServerConfig::builder("acct-canary", "app-canary")
        .api_token(CANARY_SECRET_TOKEN)
        .base_url(loopback.base_url())
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Local)
        .poll_interval(Duration::from_secs(30))
        .retry_policy(no_retry)
        .build()
        .map_err(|e| format!("build local canary config: {e}"))?;
    let req_before_local = loopback.request_count();
    let flagship_err: FlagshipError = timeout(
        Duration::from_secs(5),
        FlagshipClient::new_server(local_cfg),
    )
    .await
    .map_err(|_| format!("new_server({status_code}) timed out"))?
    .err()
    .ok_or_else(|| format!("new_server against {status_code} must fail"))?;
    assert!(
        loopback.request_count() > req_before_local,
        "FlagshipClient::new_server({status_code}) must hit loopback server"
    );
    assert!(
        matches!(&flagship_err, FlagshipError::Evaluation(_)),
        "expected FlagshipError::Evaluation for HTTP {status_code}, got {flagship_err:?}"
    );
    if let FlagshipError::Evaluation(eval_err) = &flagship_err {
        assert_eq!(eval_err.code, expected_local_code);
        assert!(
            eval_err
                .message
                .as_deref()
                .is_some_and(|m| m.contains(expected_http_marker)),
            "local init HTTP {status_code} message must carry `{expected_http_marker}`; got: {:?}",
            eval_err.message
        );
    }
    check_err_no_canaries(
        &format!("FlagshipError::Evaluation({status_code})"),
        &flagship_err,
    )
}

async fn verify_loopback_status_redaction(
    status_code: u16,
    loopback: &CanaryErrorLoopback,
    server_provider: &FlagshipServerProvider,
    flagship_client: &FlagshipClient,
    eval_ctx: &EvaluationContext,
    no_retry: RetryPolicy,
) -> Result<(), String> {
    loopback.set_status(status_code);
    let expected_http_marker = format!("HTTP {status_code}");

    let req_before_resolve = loopback.request_count();
    let provider_err = server_provider
        .resolve_bool("secret-flag", &eval_ctx.as_view())
        .await
        .err()
        .ok_or_else(|| format!("resolve_bool({status_code}) must return EvaluationError"))?;
    assert!(
        loopback.request_count() > req_before_resolve,
        "resolve_bool({status_code}) must hit loopback server"
    );
    assert_eq!(provider_err.code, EvaluationErrorCode::General);
    assert!(
        provider_err
            .message
            .as_deref()
            .is_some_and(|m| m.contains(&expected_http_marker)),
        "resolve_bool({status_code}) message must carry `{expected_http_marker}`; got: {:?}",
        provider_err.message
    );
    check_err_no_canaries(
        &format!("resolve_bool({status_code}) EvaluationError"),
        &provider_err,
    )?;

    let req_before_details = loopback.request_count();
    let details = flagship_client
        .bool_details_async("secret-flag", false, eval_ctx)
        .await;
    assert!(
        loopback.request_count() > req_before_details,
        "bool_details_async({status_code}) must hit loopback server"
    );
    assert!(details.is_error());
    assert_eq!(details.error_code, Some(EvaluationErrorCode::General));
    assert!(
        details
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains(&expected_http_marker)),
        "bool_details_async({status_code}) error_message must carry `{expected_http_marker}`; got: {:?}",
        details.error_message
    );
    check_no_canaries(
        &format!("bool_details_async({status_code}) Debug"),
        &format!("{details:?}"),
    )?;
    if let Some(msg) = &details.error_message {
        check_no_canaries(
            &format!("bool_details_async({status_code}) error_message"),
            msg,
        )?;
    }

    verify_local_init_status_redaction(status_code, &expected_http_marker, loopback, no_retry).await
}

#[tokio::test]
async fn upstream_transport_and_loopback_401_500_redaction_canary_sweep() {
    let loopback = CanaryErrorLoopback::start(200)
        .await
        .expect("start canary error loopback");

    sweep_transport_errors(&loopback)
        .await
        .expect("TransportError redaction sweep");

    // Loopback 401 and 500 echoing CANARY_SECRET_TOKEN through BOTH
    // FlagshipServerProvider::resolve_bool AND FlagshipClient::bool_details_async
    // AND FlagshipClient::new_server (Local /definitions).
    let no_retry = RetryPolicy {
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(5),
        max_retries: 0,
        jitter_factor: 0.0,
    };
    let remote_cfg = FlagshipServerConfig::builder("acct-canary", "app-canary")
        .api_token(CANARY_SECRET_TOKEN)
        .base_url(loopback.base_url())
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Remote)
        .cache_capacity(0)
        .retry_policy(no_retry)
        .build()
        .expect("build remote canary config");
    let server_provider =
        Arc::new(FlagshipServerProvider::new(remote_cfg).expect("remote server provider"));
    let flagship_client = FlagshipClient::from_server_provider(Arc::clone(&server_provider))
        .await
        .expect("init remote FlagshipClient");

    let eval_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_CONTEXT_EMAIL,
        "token" => CANARY_SECRET_TOKEN,
    );

    for status_code in [401_u16, 500_u16] {
        verify_loopback_status_redaction(
            status_code,
            &loopback,
            &server_provider,
            &flagship_client,
            &eval_ctx,
            no_retry,
        )
        .await
        .expect("loopback 401/500 redaction sweep");
    }

    timeout(Duration::from_secs(5), flagship_client.shutdown())
        .await
        .expect("flagship_client shutdown timed out");
}

// ============================================================================
// 4. Cross-Crate Spec Checklist & Local-Evaluation Cases SHA-256 Sanity Check
// ============================================================================

fn sha256_compress(state: &mut [u32; 8], chunk: &[u8]) {
    let mut schedule = [0_u32; 64];
    for (dst, word) in schedule.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*word);
    }
    for idx in 16..64 {
        let w15 = schedule.get(idx - 15).copied().unwrap_or(0);
        let w2 = schedule.get(idx - 2).copied().unwrap_or(0);
        let w16 = schedule.get(idx - 16).copied().unwrap_or(0);
        let w7 = schedule.get(idx - 7).copied().unwrap_or(0);
        let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
        let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
        }
    }

    let [
        mut r0,
        mut r1,
        mut r2,
        mut r3,
        mut r4,
        mut r5,
        mut r6,
        mut r7,
    ] = *state;
    for (k_val, w_val) in SHA256_K.into_iter().zip(schedule) {
        let s1 = r4.rotate_right(6) ^ r4.rotate_right(11) ^ r4.rotate_right(25);
        let ch = (r4 & r5) ^ ((!r4) & r6);
        let temp1 = r7
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k_val)
            .wrapping_add(w_val);
        let s0 = r0.rotate_right(2) ^ r0.rotate_right(13) ^ r0.rotate_right(22);
        let maj = (r0 & r1) ^ (r0 & r2) ^ (r1 & r2);
        let temp2 = s0.wrapping_add(maj);

        r7 = r6;
        r6 = r5;
        r5 = r4;
        r4 = r3.wrapping_add(temp1);
        r3 = r2;
        r2 = r1;
        r1 = r0;
        r0 = temp1.wrapping_add(temp2);
    }

    for (acc, delta) in state.iter_mut().zip([r0, r1, r2, r3, r4, r5, r6, r7]) {
        *acc = acc.wrapping_add(delta);
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest helper (zero external crates, zero unsafe).
fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        sha256_compress(&mut state, chunk);
    }

    let mut out = String::with_capacity(64);
    for word in state {
        let _ = write!(out, "{word:08x}");
    }
    out
}

#[test]
fn sha256_known_answer_vectors() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    // Standard FIPS 180-4 2-block (448-bit -> 1024-bit padded) known-answer vector.
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

const REQUIRED_CHECKLIST_MARKERS: &[&str] = &[
    "## 1. Flag Evaluation API",
    "## 2. Providers",
    "## 3. Evaluation Context",
    "## 4. Hooks",
    "## 5. Events",
    "## 6. Tracking (Deferred for v0.2)",
    "# Part II — Section 7 — Flagship Rust SDK Engineering & Hardening Criteria",
    "`OF-1.1.1` (SHOULD, §1.1.1)",
    "`OF-1.1.2.1` (MUST, §1.1.2.1)",
    "`OF-1.4.3` (MUST, §1.4.3, §1.4.5–§1.4.7)",
    "`OF-1.4.4.1` (SHOULD, §1.4.4.1)",
    "`OF-1.4.8` (MUST, §1.4.8)",
    "`OF-1.4.9` (SHOULD, §1.4.9)",
    "`OF-1.4.10` (MUST NOT, §1.4.10)",
    "`OF-1.4.13` (MAY, §1.4.13)",
    "`OF-1.6.1` (MUST, §1.6.1)",
    "`OF-1.6.2` (MUST, §1.6.2)",
    "`OF-1.7.1` (MUST, §1.7.1",
    "`OF-1.7.3` (MUST, §1.7.3",
    "`OF-1.8.1` (MUST, §1.8.1",
    "`OF-2.2.1` (MUST, §2.2.1",
    "`OF-2.2.3` (MUST, §2.2.3)",
    "`OF-2.2.4` (SHOULD, §2.2.4–§2.2.5, §2.2.8.1)",
    "`OF-2.2.6` (MUST NOT, §2.2.6)",
    "`OF-2.2.7` (MUST, §2.2.7)",
    "`OF-2.2.9` (SHOULD, §2.2.9)",
    "`OF-2.2.10` (MUST, §2.2.10)",
    "`OF-2.3.2` (MUST NOT, §2.3.2)",
    "`OF-2.3.3` (MAY, §2.3.3)",
    "`OF-2.4.1` (MAY, §2.4.1)",
    "`OF-2.4.2.1` (SHOULD, §2.4.2.1)",
    "`OF-2.5.1` (MAY, §2.5.1)",
    "`OF-2.5.2` (SHOULD, §2.5.2–§2.5.3)",
    "`OF-2.6.1` (MAY, §2.6.1)",
    "`OF-2.7.1` (MAY, §2.7.1, Deferred for v0.2)",
    "`OF-2.8.1` (MUST, §2.8.1",
    "`OF-3.2.2.1` (MUST, §3.2.2.1, §3.2.2.3–§3.2.2.4)",
    "`OF-3.2.2.2` (MUST NOT, §3.2.2.2)",
    "`OF-3.2.3` (MUST, §3.2.3)",
    "`OF-3.3.1.1` (SHOULD, §3.3.1.1)",
    "`OF-3.3.1.2.1` (MUST, §3.3.1.2.1–§3.3.1.2.3)",
    "`OF-3.3.2.1` (MUST NOT, §3.3.2.1)",
    "`OF-4.1.1` (MUST, §4.1.1, §4.1.3, §4.1.4.1, §4.1.5)",
    "`OF-4.1.2` (SHOULD, §4.1.2)",
    "`OF-4.3.2.1` (MUST, §4.3.2.1",
    "`OF-4.4.2` (MUST, §4.4.2)",
    "`OF-4.4.3` (MUST, §4.4.3–§4.4.5, §4.4.7)",
    "`OF-4.4.6` (MUST NOT, §4.4.6)",
    "`OF-4.5.1` (MAY, §4.5.1)",
    "`OF-4.5.2` (MUST, §4.5.2)",
    "`OF-4.5.3` (MUST NOT, §4.5.3)",
    "`OF-5.1.1` (MUST, §5.1.1)",
    "`OF-5.1.2` (MUST, §5.1.2)",
    "`OF-5.1.3` (MUST NOT, §5.1.3)",
    "`OF-5.1.4` (SHOULD, §5.1.4–§5.1.5)",
    "`OF-5.3.3` (MUST, §5.3.3)",
    "`OF-5.3.5` (MUST, §5.3.5)",
    "`OF-6.1.1.1` (MUST, §6.1.1.1, Deferred for v0.2)",
    "`OF-6.1.2.1` (MUST, §6.1.2.1, Deferred for v0.2)",
    "`OF-6.1.3` (MUST, §6.1.3, Deferred for v0.2)",
    "`OF-6.1.4` (MUST, §6.1.4, Deferred for v0.2)",
    "`OF-6.2.1` (MUST, §6.2.1, Deferred for v0.2)",
    "`OF-6.2.2` (MUST, §6.2.2, Deferred for v0.2)",
    "`SDK-7.1`",
    "`SDK-7.5`",
    "Other(Arc<str>)",
    "flag_type()",
    "resolve_object",
    "EvaluationError",
    "tests/eval_proptest.rs",
];

fn verify_checklist_markers_and_symbols(checklist: &str) {
    assert!(checklist.contains("OpenFeature Specification v0.9.0"));
    for required_marker in REQUIRED_CHECKLIST_MARKERS {
        assert!(
            checklist.contains(required_marker),
            "checklist missing expected marker: {required_marker}"
        );
    }

    // Guard against stale / nonexistent Rust symbol names and mislabeled normative rows.
    for forbidden in [
        "Other(String)",
        "flag_value_type",
        "resolve_struct",
        "ResolutionError",
        "FlagshipLocalProvider",
        "FlagshipOfrepProvider",
        "`OF-2.2.6` (MUST,",
        "`OF-4.5.1` (MUST,",
    ] {
        assert!(
            !checklist.contains(forbidden),
            "checklist must not contain forbidden symbol or mislabeled row `{forbidden}`"
        );
    }
    for line in checklist.lines() {
        assert!(
            !(line.contains("proptest") && line.contains("proto_and_cache.rs")),
            "checklist must not falsely claim `tests/proto_and_cache.rs` uses proptest: {line}"
        );
    }
}

fn verify_openfeature_checklist(checklist: &str) -> Result<(), String> {
    verify_checklist_markers_and_symbols(checklist);

    let mut total_of_items = 0_usize;
    let mut sections_1_to_5_must_total = 0_usize;
    let mut core_must_unverified = Vec::new();
    let mut tracking_deferred_count = 0_usize;

    for line in checklist.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("- [") || !trimmed.contains("`OF-") {
            continue;
        }
        total_of_items += 1;
        let status = trimmed
            .get(2..5)
            .ok_or_else(|| format!("invalid markdown checkbox: {trimmed}"))?;
        assert!(
            matches!(status, "[x]" | "[~]" | "[ ]"),
            "unexpected checkbox status `{status}` in checklist line: {trimmed}"
        );

        let is_deferred_tracking = trimmed.contains("`OF-2.7.1`") || trimmed.contains("`OF-6.");
        if is_deferred_tracking {
            // Tracking (§2.7.1, §6.1.*, §6.2.*) is Deferred for v0.2: must be `[ ]`,
            // explicitly labeled Deferred, and NEVER falsely marked `[x]` or `N/A`.
            assert_eq!(
                status, "[ ]",
                "deferred Tracking item must be `[ ]`, not `{status}`: {trimmed}"
            );
            assert!(
                trimmed.contains("Deferred"),
                "deferred Tracking item must be explicitly labeled Deferred: {trimmed}"
            );
            assert!(
                !trimmed.contains("N/A"),
                "deferred Tracking item must not be falsely claimed N/A: {trimmed}"
            );
            tracking_deferred_count += 1;
        } else if trimmed.contains("(MUST,") || trimmed.contains("(MUST NOT,") {
            sections_1_to_5_must_total += 1;
            if status != "[x]" {
                core_must_unverified.push(trimmed.to_owned());
            }
        }
    }

    assert!(
        total_of_items >= 50,
        "expected full OpenFeature v0.9.0 checklist (>= 50 OF-* items), found {total_of_items}"
    );
    assert!(
        sections_1_to_5_must_total >= 40,
        "expected Sections 1-5 MUST / MUST NOT requirements in checklist, found {sections_1_to_5_must_total}"
    );
    assert_eq!(
        tracking_deferred_count, 7,
        "expected exactly 7 deferred Tracking items (`OF-2.7.1`, `OF-6.1.*`, `OF-6.2.*`), found {tracking_deferred_count}"
    );
    assert!(
        core_must_unverified.is_empty(),
        "Sections 1-5 MUST requirements must be verified `[x]`: {core_must_unverified:#?}"
    );
    Ok(())
}

#[test]
fn spec_checklist_and_local_eval_cases_sha256_integrity() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));

    // 1. OpenFeature v0.9.0 checklist sanity, truthful sectioning & MUST-completion verification
    let checklist_path = workspace_root.join("spec/openfeature-v0.9.0-checklist.md");
    let checklist = std::fs::read_to_string(&checklist_path)
        .expect("read spec/openfeature-v0.9.0-checklist.md");
    verify_openfeature_checklist(&checklist).expect("verify OpenFeature v0.9.0 checklist");

    // 2. Local evaluation cases.sha256 matches actual SHA-256 of cases.json
    let sha_path = workspace_root.join("spec/local-evaluation/cases.sha256");
    let cases_path = workspace_root.join("src/eval/cases.json");

    let sha_line = std::fs::read_to_string(&sha_path).expect("read cases.sha256");
    let expected_hex = sha_line
        .split_whitespace()
        .next()
        .expect("cases.sha256 must contain hex digest")
        .to_ascii_lowercase();
    assert_eq!(
        expected_hex.len(),
        64,
        "SHA-256 digest must be 64 hex chars"
    );

    let cases_bytes = std::fs::read(&cases_path).expect("read cases.json");
    let actual_hex = sha256_hex(&cases_bytes);
    assert_eq!(
        actual_hex, expected_hex,
        "spec/local-evaluation/cases.json SHA-256 mismatch against cases.sha256"
    );

    let parsed_cases: serde_json::Value =
        serde_json::from_slice(&cases_bytes).expect("cases.json must be valid JSON");
    assert!(
        parsed_cases.is_object() || parsed_cases.is_array(),
        "cases.json must decode to JSON object or array"
    );
}

fn extract_backtick_tokens(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('`') else {
            break;
        };
        tokens.push(&after_start[..end]);
        rest = &after_start[end + 1..];
    }
    tokens
}

fn source_contains_test_fn(content: &str, fn_name: Option<&str>) -> bool {
    if let Some(name) = fn_name {
        let patterns = [
            format!("fn {name}("),
            format!("fn {name}<"),
            format!("fn {name} "),
            format!("fn {name}\n"),
        ];
        patterns.iter().any(|pat| content.contains(pat))
    } else {
        content.contains("#[test]")
            || content.contains("#[tokio::test")
            || content.contains("proptest!")
    }
}

fn verify_module_path_exists(crate_src_root: &Path, token: &str) -> Result<bool, String> {
    let Some((root, remainder)) = token.split_once("::") else {
        return Ok(false);
    };
    if !matches!(
        root,
        "openfeature" | "proto" | "providers" | "runtime" | "hooks" | "cache" | "client" | "eval"
    ) {
        return Ok(false);
    }

    let root_file = crate_src_root.join(format!("{root}.rs"));
    let root_dir = crate_src_root.join(root);
    let root_mod = root_dir.join("mod.rs");
    if !root_file.is_file() && !root_mod.is_file() {
        return Err(format!(
            "checklist references non-existent module root `{root}` in `{token}`"
        ));
    }

    // If the next path segment names one or more lowercase submodules (e.g.
    // `openfeature::api::...` or `proto::{codec, retry}`), verify each module file exists.
    if root_mod.is_file() {
        let next_segment = remainder.split("::").next().unwrap_or_default();
        if let Some(inner) = next_segment
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
        {
            for item in inner.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if item.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
                    let sub_file = root_dir.join(format!("{item}.rs"));
                    let sub_mod = root_dir.join(item).join("mod.rs");
                    if !sub_file.is_file() && !sub_mod.is_file() {
                        return Err(format!(
                            "checklist references non-existent submodule `{root}::{item}` in `{token}`"
                        ));
                    }
                }
            }
        } else if next_segment
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase())
        {
            let sub_file = root_dir.join(format!("{next_segment}.rs"));
            let sub_mod = root_dir.join(next_segment).join("mod.rs");
            if !sub_file.is_file() && !sub_mod.is_file() {
                return Err(format!(
                    "checklist references non-existent submodule `{root}::{next_segment}` in `{token}`"
                ));
            }
        }
    }

    Ok(true)
}

fn verify_test_file_reference(
    full_path: &Path,
    opt_fn_name: Option<&str>,
    token: &str,
    line: &str,
    file_cache: &mut std::collections::HashMap<std::path::PathBuf, String>,
) -> Result<(), String> {
    if !full_path.is_file() {
        return Err(format!(
            "checklist [x] row references missing test file `{token}` (resolved: {}): {line}",
            full_path.display()
        ));
    }
    if !file_cache.contains_key(full_path) {
        let loaded = std::fs::read_to_string(full_path)
            .map_err(|err| format!("failed to read referenced test file `{token}`: {err}"))?;
        file_cache.insert(full_path.to_path_buf(), loaded);
    }
    let content = file_cache
        .get(full_path)
        .map(String::as_str)
        .unwrap_or_default();
    if !source_contains_test_fn(content, opt_fn_name) {
        return Err(format!(
            "checklist [x] row references `{token}` which does not contain expected test(s): {line}"
        ));
    }
    Ok(())
}

#[test]
fn openfeature_checklist_references_real_tests() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = crate_root;
    let crate_src_root = crate_root.join("src");
    let checklist_path = workspace_root.join("spec/openfeature-v0.9.0-checklist.md");
    let checklist = std::fs::read_to_string(&checklist_path)
        .expect("read spec/openfeature-v0.9.0-checklist.md");

    let mut file_cache = std::collections::HashMap::new();
    let mut checked_rows = 0_usize;
    let mut deferred_rows = 0_usize;

    for line in checklist.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("- [") {
            continue;
        }
        let status = trimmed
            .get(2..5)
            .expect("markdown checkbox line must have status token");

        match status {
            "[ ]" => {
                assert!(
                    trimmed.contains("Deferred"),
                    "unchecked `[ ]` checklist item must be explicitly marked `Deferred`: {trimmed}"
                );
                assert!(
                    !trimmed.contains("N/A"),
                    "unchecked `[ ]` checklist item must not claim N/A: {trimmed}"
                );
                deferred_rows += 1;
            }
            "[x]" => {
                checked_rows += 1;
                let tokens = extract_backtick_tokens(trimmed);
                let mut verified_test_refs = 0_usize;
                let mut verified_source_refs = 0_usize;

                for token in tokens {
                    if token.starts_with("tests/") {
                        let (rel_path, opt_fn) = token
                            .split_once("::")
                            .map_or((token, None), |(p, f)| (p, Some(f)));
                        assert!(
                            Path::new(rel_path)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs")),
                            "test path reference `{token}` must point to a `.rs` file: {trimmed}"
                        );
                        verify_test_file_reference(
                            &crate_root.join(rel_path),
                            opt_fn,
                            token,
                            trimmed,
                            &mut file_cache,
                        )
                        .expect("verify crate test file reference");
                        verified_test_refs += 1;
                    } else if token.starts_with("crates/")
                        || token.starts_with("spec/")
                        || token.starts_with("benches/")
                        || token.starts_with("src/")
                    {
                        let (rel_path, opt_fn) = token
                            .split_once("::")
                            .map_or((token, None), |(p, f)| (p, Some(f)));
                        let full_path = workspace_root.join(rel_path);
                        assert!(
                            full_path.exists(),
                            "checklist [x] row references non-existent path `{token}` (resolved: {}): {trimmed}",
                            full_path.display()
                        );
                        if rel_path.contains("/tests/")
                            && Path::new(rel_path)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
                        {
                            verify_test_file_reference(
                                &full_path,
                                opt_fn,
                                token,
                                trimmed,
                                &mut file_cache,
                            )
                            .expect("verify workspace test file reference");
                            verified_test_refs += 1;
                        } else {
                            verified_source_refs += 1;
                        }
                    } else if verify_module_path_exists(&crate_src_root, token)
                        .expect("verify source module path")
                    {
                        verified_source_refs += 1;
                    }
                }

                assert!(
                    verified_test_refs >= 1,
                    "checklist [x] row must reference at least one existing test file (`tests/*.rs` or `crates/*/tests/*.rs`): {trimmed}"
                );
                assert!(
                    verified_source_refs + verified_test_refs >= 2 || trimmed.contains("`SDK-7.5`"),
                    "checklist [x] row must carry concrete source/test references: {trimmed}"
                );
            }
            other => {
                panic!(
                    "checklist item must be `[x]` (verified) or `[ ]` (Deferred), found `{other}`: {trimmed}"
                );
            }
        }
    }

    assert!(
        checked_rows >= 50,
        "expected >= 50 verified `[x]` checklist items, found {checked_rows}"
    );
    assert_eq!(
        deferred_rows, 7,
        "expected exactly 7 explicitly Deferred `[ ]` items, found {deferred_rows}"
    );
}
