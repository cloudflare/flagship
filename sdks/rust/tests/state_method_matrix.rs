//! Deterministic zero-TCP exhaustive Method × State verification matrix across:
//! - [`StaticClient`] + [`FlagshipClientProvider`] (14 states × 6 typed method families = 84 cells)
//! - [`DynamicClient`] + [`FlagshipServerProvider`] in [`ServerEvaluationMode::Local`]
//!   (13 states × 6 typed method families = 78 cells)
//! - [`DynamicClient`] + [`FlagshipServerProvider`] in [`ServerEvaluationMode::Remote`]
//!   (12 states × 6 typed method families = 72 cells, including sync-on-remote short-circuit)
//!
//! Total: 234 deterministic Method × State cells (well over the 130+ target), verifying for every
//! cell:
//! - exact `(value, reason, error_code, variant, flag_metadata)` across both `*_value` and
//!   `*_details` (and async counterparts),
//! - exact OpenFeature v0.9.0 hook stage firing sequence (`before`, `after`, `error`, `finally`),
//! - zero TCP sockets and zero real-time sleeps (driven exclusively by [`TokioVirtualClock`] and
//!   [`MockHttpBackend`]).

#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::eval::Value;
use cloudflare_flagship::openfeature::{
    DynamicClient, EvaluationContext, EvaluationDetails, EvaluationError, EvaluationErrorCode,
    EvaluationOptions, EvaluationReason, FlagMetadata, FlagMetadataValue, Hook, HookContext,
    HookHints, OpenFeature, ProviderStatus, StaticClient, StaticOpenFeature,
};
use cloudflare_flagship::providers::{
    FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig, FlagshipServerProvider,
    ReconcileSnapshotPolicy, ServerEvaluationMode, TransportError,
};
use cloudflare_flagship::runtime::clock::{Clock, TokioVirtualClock};
use cloudflare_flagship::runtime::tasks;
use cloudflare_flagship::test_support::{MockHttpBackend, MockSseResponse};
use cloudflare_flagship::{AuthFailurePolicy, RetryPolicy};
use http::{Request, Response, StatusCode, header};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

const MOCK_BASE_URL: &str = "https://matrix.mock.flagship.internal";

// ============================================================================
// Common Types, Recording Hook, & Helpers
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SampleObject {
    label: String,
    count: i64,
}

impl SampleObject {
    fn default_val() -> Self {
        Self {
            label: "default-obj".to_owned(),
            count: -1,
        }
    }

    fn live_val() -> Self {
        Self {
            label: "live-obj".to_owned(),
            count: 99,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MethodKind {
    Bool,
    String,
    Int,
    Float,
    Value,
    Object,
}

const ALL_METHODS: [MethodKind; 6] = [
    MethodKind::Bool,
    MethodKind::String,
    MethodKind::Int,
    MethodKind::Float,
    MethodKind::Value,
    MethodKind::Object,
];

impl MethodKind {
    const fn valid_key(self) -> &'static str {
        match self {
            Self::Bool => "flag_bool",
            Self::String => "flag_string",
            Self::Int => "flag_int",
            Self::Float => "flag_float",
            Self::Value => "flag_value",
            Self::Object => "flag_object",
        }
    }

    const fn disabled_key(self) -> &'static str {
        match self {
            Self::Bool => "dis_bool",
            Self::String => "dis_string",
            Self::Int => "dis_int",
            Self::Float => "dis_float",
            Self::Value => "dis_value",
            Self::Object => "dis_object",
        }
    }

    const fn mismatch_key(self) -> &'static str {
        match self {
            // For Bool/Int/Float/Object ask for a string flag; for String ask for a bool flag.
            // For Value (`resolve_object`), static/remote matrices query the synthetic
            // `type_mismatch_flag` fixture returning an explicit `TYPE_MISMATCH` error, whereas
            // the local server matrix overrides Value to `flag_string` (which fails local
            // structured/object resolution with `TYPE_MISMATCH`).
            Self::String => "flag_bool",
            Self::Bool | Self::Int | Self::Float | Self::Object => "flag_string",
            Self::Value => "type_mismatch_flag",
        }
    }

    const fn missing_key(self) -> &'static str {
        let _ = self;
        "missing_flag"
    }

    const fn malformed_key(self) -> &'static str {
        let _ = self;
        "malformed_flag"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookStage {
    Before,
    After,
    Error,
    Finally,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookFaultMode {
    None,
    FailBefore,
    FailAfter,
}

struct RecordingHook {
    stages: Arc<Mutex<Vec<HookStage>>>,
    fault: HookFaultMode,
}

impl RecordingHook {
    fn new(fault: HookFaultMode) -> (Arc<Self>, Arc<Mutex<Vec<HookStage>>>) {
        let stages = Arc::new(Mutex::new(Vec::new()));
        let hook = Arc::new(Self {
            stages: Arc::clone(&stages),
            fault,
        });
        (hook, stages)
    }
}

impl Hook for RecordingHook {
    fn before(
        &self,
        _ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        self.stages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HookStage::Before);
        if self.fault == HookFaultMode::FailBefore {
            return Err(EvaluationError::general("injected before hook error"));
        }
        Ok(None)
    }

    fn after(
        &self,
        _ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        self.stages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HookStage::After);
        if self.fault == HookFaultMode::FailAfter {
            return Err(EvaluationError::general("injected after hook error"));
        }
        Ok(())
    }

    fn error(&self, _ctx: &HookContext<'_>, _error: &EvaluationError, _hints: &HookHints) {
        self.stages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HookStage::Error);
    }

    fn finally(
        &self,
        _ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
        self.stages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HookStage::Finally);
    }
}

#[derive(Debug, Clone, PartialEq)]
struct CellExpectation {
    returns_live_value: bool,
    reason: EvaluationReason,
    error_code: Option<EvaluationErrorCode>,
    variant: Option<&'static str>,
    expect_valid_metadata: bool,
    expect_disabled_metadata: bool,
    hook_stages: &'static [HookStage],
    hook_fault: HookFaultMode,
}

const HOOKS_SUCCESS: &[HookStage] = &[HookStage::Before, HookStage::After, HookStage::Finally];
const HOOKS_ERROR: &[HookStage] = &[HookStage::Before, HookStage::Error, HookStage::Finally];
const HOOKS_SHORT_CIRCUIT: &[HookStage] = &[HookStage::Error, HookStage::Finally];
const HOOKS_AFTER_ERROR: &[HookStage] = &[
    HookStage::Before,
    HookStage::After,
    HookStage::Error,
    HookStage::Finally,
];

fn expected_valid_metadata() -> FlagMetadata {
    let mut map = BTreeMap::new();
    map.insert(
        "contextId".to_owned(),
        FlagMetadataValue::String("ctx-live".to_owned()),
    );
    map.insert("priority".to_owned(), FlagMetadataValue::Int(7));
    FlagMetadata::from_map(map)
}

fn expected_disabled_metadata() -> FlagMetadata {
    let mut map = BTreeMap::new();
    map.insert(
        "contextId".to_owned(),
        FlagMetadataValue::String("ctx-disabled".to_owned()),
    );
    FlagMetadata::from_map(map)
}

fn expected_metadata_for(exp: &CellExpectation) -> FlagMetadata {
    if exp.expect_valid_metadata {
        expected_valid_metadata()
    } else if exp.expect_disabled_metadata {
        expected_disabled_metadata()
    } else {
        FlagMetadata::empty()
    }
}

async fn settle_tasks() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

fn json_response(status: StatusCode, body: &serde_json::Value) -> Response<Vec<u8>> {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let mut resp = Response::new(bytes);
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    resp
}

fn raw_response(status: StatusCode, body: &'static str) -> Response<Vec<u8>> {
    let mut resp = Response::new(body.as_bytes().to_vec());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    resp
}

fn invalid_oversized_context() -> EvaluationContext {
    let huge = "x".repeat(40 * 1024);
    EvaluationContext::new()
        .with_targeting_key("oversized")
        .with("blob", huge)
}

fn expected_live_value() -> Value {
    let mut map = BTreeMap::new();
    map.insert("label".to_owned(), Value::from("live-obj"));
    map.insert("count".to_owned(), Value::int(99));
    Value::object(map)
}

// ============================================================================
// Scriptable Mock HTTP Backend
// ============================================================================

enum ScriptedAction {
    Immediate(Result<Response<Vec<u8>>, TransportError>),
    Hold(oneshot::Receiver<Result<Response<Vec<u8>>, TransportError>>),
}

type MockFallbackFn =
    Box<dyn Fn(&Request<Vec<u8>>) -> Result<Response<Vec<u8>>, TransportError> + Send>;

#[derive(Clone)]
struct MatrixMockBackend {
    queue: Arc<Mutex<Vec<ScriptedAction>>>,
    fallback: Arc<Mutex<Option<MockFallbackFn>>>,
    requests_seen: Arc<AtomicUsize>,
}

impl std::fmt::Debug for MatrixMockBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatrixMockBackend")
            .field("requests_seen", &self.requests_seen.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl MatrixMockBackend {
    fn new() -> Self {
        Self {
            queue: Arc::new(Mutex::new(Vec::new())),
            fallback: Arc::new(Mutex::new(None)),
            requests_seen: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn push_immediate(&self, resp: Result<Response<Vec<u8>>, TransportError>) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ScriptedAction::Immediate(resp));
    }

    fn push_hold(&self) -> oneshot::Sender<Result<Response<Vec<u8>>, TransportError>> {
        let (tx, rx) = oneshot::channel();
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ScriptedAction::Hold(rx));
        tx
    }

    fn set_fallback(
        &self,
        f: impl Fn(&Request<Vec<u8>>) -> Result<Response<Vec<u8>>, TransportError> + Send + 'static,
    ) {
        *self.fallback.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(f));
    }
}

impl MockHttpBackend for MatrixMockBackend {
    fn send_buffered(
        &self,
        request: Request<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Vec<u8>>, TransportError>> + Send + 'static>>
    {
        self.requests_seen.fetch_add(1, Ordering::SeqCst);
        let action = {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        };

        match action {
            Some(ScriptedAction::Immediate(res)) => Box::pin(async move { res }),
            Some(ScriptedAction::Hold(rx)) => Box::pin(async move {
                rx.await
                    .unwrap_or_else(|_| Err(TransportError::Network("mock hold dropped".into())))
            }),
            None => {
                let res = {
                    let fb = self.fallback.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(f) = fb.as_ref() {
                        f(&request)
                    } else {
                        Err(TransportError::Network(
                            "unexpected request with empty mock queue".into(),
                        ))
                    }
                };
                Box::pin(async move { res })
            }
        }
    }

    fn open_sse(
        &self,
        _request: Request<()>,
    ) -> Pin<Box<dyn Future<Output = Result<MockSseResponse, TransportError>> + Send + 'static>>
    {
        Box::pin(async {
            Err(TransportError::Network(
                "SSE not used in matrix backend".into(),
            ))
        })
    }
}

// ============================================================================
// Fixture Payloads
// ============================================================================

fn ofrep_bulk_payload(version: &str) -> serde_json::Value {
    let valid_meta = serde_json::json!({ "contextId": "ctx-live", "priority": 7 });
    let dis_meta = serde_json::json!({ "contextId": "ctx-disabled" });
    serde_json::json!({
        "flags": [
            {
                "key": "flag_bool",
                "value": true,
                "reason": "TARGETING_MATCH",
                "variant": "v-bool",
                "metadata": valid_meta
            },
            {
                "key": "flag_string",
                "value": "live-str",
                "reason": "TARGETING_MATCH",
                "variant": "v-string",
                "metadata": valid_meta
            },
            {
                "key": "flag_int",
                "value": 42,
                "reason": "TARGETING_MATCH",
                "variant": "v-int",
                "metadata": valid_meta
            },
            {
                "key": "flag_float",
                "value": 3.5,
                "reason": "TARGETING_MATCH",
                "variant": "v-float",
                "metadata": valid_meta
            },
            {
                "key": "flag_value",
                "value": { "label": "live-obj", "count": 99 },
                "reason": "TARGETING_MATCH",
                "variant": "v-value",
                "metadata": valid_meta
            },
            {
                "key": "flag_object",
                "value": { "label": "live-obj", "count": 99 },
                "reason": "TARGETING_MATCH",
                "variant": "v-object",
                "metadata": valid_meta
            },
            {
                "key": "dis_bool",
                "value": true,
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "dis_string",
                "value": "ignored-str",
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "dis_int",
                "value": 777,
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "dis_float",
                "value": 9.5,
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "dis_value",
                "value": { "ignored": true },
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "dis_object",
                "value": { "label": "ignored", "count": 123 },
                "reason": "DISABLED",
                "variant": "ignored-var",
                "metadata": dis_meta
            },
            {
                "key": "type_mismatch_flag",
                "reason": "ERROR",
                "errorCode": "TYPE_MISMATCH",
                "errorDetails": "synthetic type mismatch"
            },
            {
                "key": "malformed_flag",
                "reason": "ERROR",
                "errorCode": "PARSE_ERROR",
                "errorDetails": "synthetic parse error"
            }
        ],
        "metadata": {
            "version": version
        }
    })
}

fn server_definitions_payload(version: &str) -> serde_json::Value {
    let valid_meta = serde_json::json!({ "contextId": "ctx-live", "priority": 7 });
    let dis_meta = serde_json::json!({ "contextId": "ctx-disabled" });
    serde_json::json!({
        "flags": {
            "flag_bool": {
                "key": "flag_bool",
                "enabled": true,
                "default_variation": "v-bool",
                "variations": { "v-bool": true },
                "rules": [],
                "metadata": valid_meta
            },
            "flag_string": {
                "key": "flag_string",
                "enabled": true,
                "default_variation": "v-string",
                "variations": { "v-string": "live-str" },
                "rules": [],
                "metadata": valid_meta
            },
            "flag_int": {
                "key": "flag_int",
                "enabled": true,
                "default_variation": "v-int",
                "variations": { "v-int": 42 },
                "rules": [],
                "metadata": valid_meta
            },
            "flag_float": {
                "key": "flag_float",
                "enabled": true,
                "default_variation": "v-float",
                "variations": { "v-float": 3.5 },
                "rules": [],
                "metadata": valid_meta
            },
            "flag_value": {
                "key": "flag_value",
                "enabled": true,
                "default_variation": "v-value",
                "variations": { "v-value": { "label": "live-obj", "count": 99 } },
                "rules": [],
                "metadata": valid_meta
            },
            "flag_object": {
                "key": "flag_object",
                "enabled": true,
                "default_variation": "v-object",
                "variations": { "v-object": { "label": "live-obj", "count": 99 } },
                "rules": [],
                "metadata": valid_meta
            },
            "dis_bool": {
                "key": "dis_bool",
                "enabled": false,
                "default_variation": "v-bool",
                "variations": { "v-bool": true },
                "rules": [],
                "metadata": dis_meta
            },
            "dis_string": {
                "key": "dis_string",
                "enabled": false,
                "default_variation": "v-string",
                "variations": { "v-string": "ignored" },
                "rules": [],
                "metadata": dis_meta
            },
            "dis_int": {
                "key": "dis_int",
                "enabled": false,
                "default_variation": "v-int",
                "variations": { "v-int": 777 },
                "rules": [],
                "metadata": dis_meta
            },
            "dis_float": {
                "key": "dis_float",
                "enabled": false,
                "default_variation": "v-float",
                "variations": { "v-float": 9.5 },
                "rules": [],
                "metadata": dis_meta
            },
            "dis_value": {
                "key": "dis_value",
                "enabled": false,
                "default_variation": "v-value",
                "variations": { "v-value": { "ignored": true } },
                "rules": [],
                "metadata": dis_meta
            },
            "dis_object": {
                "key": "dis_object",
                "enabled": false,
                "default_variation": "v-object",
                "variations": { "v-object": { "label": "ignored", "count": 1 } },
                "rules": [],
                "metadata": dis_meta
            },
            "malformed_flag": {
                "key": "malformed_flag",
                "enabled": true,
                "default_variation": "nonexistent-variation",
                "variations": {},
                "rules": []
            }
        },
        "metadata": {
            "version": version
        }
    })
}

fn remote_evaluate_response_for(flag_key: &str) -> Response<Vec<u8>> {
    let valid_meta = serde_json::json!({ "contextId": "ctx-live", "priority": 7 });
    let dis_meta = serde_json::json!({ "contextId": "ctx-disabled" });
    match flag_key {
        "flag_bool" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_bool",
                "value": true,
                "variant": "v-bool",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "flag_string" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_string",
                "value": "live-str",
                "variant": "v-string",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "flag_int" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_int",
                "value": 42,
                "variant": "v-int",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "flag_float" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_float",
                "value": 3.5,
                "variant": "v-float",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "flag_value" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_value",
                "value": { "label": "live-obj", "count": 99 },
                "variant": "v-value",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "flag_object" => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "flagKey": "flag_object",
                "value": { "label": "live-obj", "count": 99 },
                "variant": "v-object",
                "reason": "TARGETING_MATCH",
                "metadata": valid_meta
            }),
        ),
        "dis_bool" | "dis_string" | "dis_int" | "dis_float" | "dis_value" | "dis_object" => {
            json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "flagKey": flag_key,
                    "reason": "DISABLED",
                    "metadata": dis_meta
                }),
            )
        }
        "missing_flag" => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({
                "errorCode": "FLAG_NOT_FOUND",
                "errorMessage": "flag not found"
            }),
        ),
        "type_mismatch_flag" => json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "errorCode": "TYPE_MISMATCH",
                "errorMessage": "synthetic remote type mismatch"
            }),
        ),
        "malformed_flag" => raw_response(StatusCode::OK, "{not valid json"),
        _ => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({
                "errorCode": "FLAG_NOT_FOUND",
                "errorMessage": "unknown flag"
            }),
        ),
    }
}

fn extract_remote_flag_key(req: &Request<Vec<u8>>) -> String {
    if let Some(q) = req.uri().query() {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "flagKey"
            {
                return v.to_owned();
            }
        }
    }
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(req.body())
        && let Some(k) = json.get("flagKey").and_then(serde_json::Value::as_str)
    {
        return k.to_owned();
    }
    String::new()
}

// ============================================================================
// Cell Execution & Assertion Helpers
// ============================================================================

fn assert_details_match<T: PartialEq + std::fmt::Debug>(
    label: &str,
    details: &EvaluationDetails<T>,
    expected_value: &T,
    exp: &CellExpectation,
) {
    assert_eq!(&details.value, expected_value, "[{label}] unexpected value");
    assert_eq!(details.reason, exp.reason, "[{label}] unexpected reason");
    assert_eq!(
        details.error_code, exp.error_code,
        "[{label}] unexpected error_code"
    );
    assert_eq!(
        details.variant.as_deref(),
        exp.variant,
        "[{label}] unexpected variant"
    );
    assert_eq!(
        details.flag_metadata,
        expected_metadata_for(exp),
        "[{label}] unexpected flag_metadata"
    );
    if exp.error_code.is_some() {
        assert!(
            details.error_message.is_some(),
            "[{label}] expected non-empty error_message on error"
        );
    } else {
        assert!(
            details.error_message.is_none(),
            "[{label}] unexpected error_message on success"
        );
    }
}

async fn run_static_cell(
    label: &str,
    client: &StaticClient,
    method: MethodKind,
    flag_key: &str,
    exp: &CellExpectation,
) {
    let (hook, stages) = RecordingHook::new(exp.hook_fault);
    let opts = EvaluationOptions::new().with_hook(hook);

    match method {
        MethodKind::Bool => {
            let def = false;
            let want = if exp.returns_live_value { true } else { def };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.bool_value(flag_key, def),
                    want,
                    "[{label}] sync bool_value"
                );
                assert_eq!(
                    client.bool_value_async(flag_key, def).await,
                    want,
                    "[{label}] async bool_value"
                );
            }
            let d = client.bool_details_with_options(flag_key, def, &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .bool_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
        MethodKind::String => {
            let def = "default-str";
            let want = if exp.returns_live_value {
                "live-str".to_owned()
            } else {
                def.to_owned()
            };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.string_value(flag_key, def),
                    want,
                    "[{label}] sync string_value"
                );
                assert_eq!(
                    client.string_value_async(flag_key, def).await,
                    want,
                    "[{label}] async string_value"
                );
            }
            let d = client.string_details_with_options(flag_key, def, &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .string_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
        MethodKind::Int => {
            let def = -7_i64;
            let want = if exp.returns_live_value { 42_i64 } else { def };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.int_value(flag_key, def),
                    want,
                    "[{label}] sync int_value"
                );
                assert_eq!(
                    client.int_value_async(flag_key, def).await,
                    want,
                    "[{label}] async int_value"
                );
            }
            let d = client.int_details_with_options(flag_key, def, &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .int_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
        MethodKind::Float => {
            let def = -1.25_f64;
            let want = if exp.returns_live_value { 3.5_f64 } else { def };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.float_value(flag_key, def).to_bits(),
                    want.to_bits(),
                    "[{label}] sync float_value"
                );
                assert_eq!(
                    client.float_value_async(flag_key, def).await.to_bits(),
                    want.to_bits(),
                    "[{label}] async float_value"
                );
            }
            let d = client.float_details_with_options(flag_key, def, &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .float_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
        MethodKind::Value => {
            let def = Value::from("default-val");
            let want = if exp.returns_live_value {
                expected_live_value()
            } else {
                def.clone()
            };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.value(flag_key, def.clone()),
                    want,
                    "[{label}] sync value"
                );
                assert_eq!(
                    client.value_async(flag_key, def.clone()).await,
                    want,
                    "[{label}] async value"
                );
            }
            let d = client.value_details_with_options(flag_key, def.clone(), &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .value_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
        MethodKind::Object => {
            let def = SampleObject::default_val();
            let want = if exp.returns_live_value {
                SampleObject::live_val()
            } else {
                def.clone()
            };
            if exp.hook_fault == HookFaultMode::None {
                assert_eq!(
                    client.object_value(flag_key, def.clone()),
                    want,
                    "[{label}] sync object_value"
                );
                assert_eq!(
                    client.object_value_async(flag_key, def.clone()).await,
                    want,
                    "[{label}] async object_value"
                );
            }
            let d = client.object_details_with_options(flag_key, def.clone(), &opts);
            assert_details_match(label, &d, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] sync hook stages"
            );

            stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let d_async = client
                .object_details_with_options_async(flag_key, def, &opts)
                .await;
            assert_details_match(label, &d_async, &want, exp);
            assert_eq!(
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_slice(),
                exp.hook_stages,
                "[{label}] async hook stages"
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalMode {
    SyncOnly,
    AsyncOnly,
    SyncAndAsync,
}

async fn run_dynamic_cell(
    label: &str,
    client: &DynamicClient,
    ctx: &EvaluationContext,
    method: MethodKind,
    flag_key: &str,
    exp: &CellExpectation,
    mode: EvalMode,
) {
    let eval_blocking = matches!(mode, EvalMode::SyncOnly | EvalMode::SyncAndAsync);
    let eval_future = matches!(mode, EvalMode::AsyncOnly | EvalMode::SyncAndAsync);
    let (hook, stages) = RecordingHook::new(exp.hook_fault);
    let opts = EvaluationOptions::new().with_hook(hook);

    match method {
        MethodKind::Bool => {
            let def = false;
            let want = if exp.returns_live_value { true } else { def };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.bool_value(flag_key, def, ctx),
                        want,
                        "[{label}] sync bool_value"
                    );
                }
                let d = client.bool_details_with_options(flag_key, def, ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.bool_value_async(flag_key, def, ctx).await,
                        want,
                        "[{label}] async bool_value"
                    );
                }
                let d = client
                    .bool_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
        MethodKind::String => {
            let def = "default-str";
            let want = if exp.returns_live_value {
                "live-str".to_owned()
            } else {
                def.to_owned()
            };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.string_value(flag_key, def, ctx),
                        want,
                        "[{label}] sync string_value"
                    );
                }
                let d = client.string_details_with_options(flag_key, def, ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.string_value_async(flag_key, def, ctx).await,
                        want,
                        "[{label}] async string_value"
                    );
                }
                let d = client
                    .string_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
        MethodKind::Int => {
            let def = -7_i64;
            let want = if exp.returns_live_value { 42_i64 } else { def };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.int_value(flag_key, def, ctx),
                        want,
                        "[{label}] sync int_value"
                    );
                }
                let d = client.int_details_with_options(flag_key, def, ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.int_value_async(flag_key, def, ctx).await,
                        want,
                        "[{label}] async int_value"
                    );
                }
                let d = client
                    .int_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
        MethodKind::Float => {
            let def = -1.25_f64;
            let want = if exp.returns_live_value { 3.5_f64 } else { def };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.float_value(flag_key, def, ctx).to_bits(),
                        want.to_bits(),
                        "[{label}] sync float_value"
                    );
                }
                let d = client.float_details_with_options(flag_key, def, ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.float_value_async(flag_key, def, ctx).await.to_bits(),
                        want.to_bits(),
                        "[{label}] async float_value"
                    );
                }
                let d = client
                    .float_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
        MethodKind::Value => {
            let def = Value::from("default-val");
            let want = if exp.returns_live_value {
                expected_live_value()
            } else {
                def.clone()
            };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.value(flag_key, def.clone(), ctx),
                        want,
                        "[{label}] sync value"
                    );
                }
                let d = client.value_details_with_options(flag_key, def.clone(), ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.value_async(flag_key, def.clone(), ctx).await,
                        want,
                        "[{label}] async value"
                    );
                }
                let d = client
                    .value_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
        MethodKind::Object => {
            let def = SampleObject::default_val();
            let want = if exp.returns_live_value {
                SampleObject::live_val()
            } else {
                def.clone()
            };
            if eval_blocking {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.object_value(flag_key, def.clone(), ctx),
                        want,
                        "[{label}] sync object_value"
                    );
                }
                let d = client.object_details_with_options(flag_key, def.clone(), ctx, &opts);
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] sync hook stages"
                );
                stages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            if eval_future {
                if exp.hook_fault == HookFaultMode::None {
                    assert_eq!(
                        client.object_value_async(flag_key, def.clone(), ctx).await,
                        want,
                        "[{label}] async object_value"
                    );
                }
                let d = client
                    .object_details_with_options_async(flag_key, def, ctx, &opts)
                    .await;
                assert_details_match(label, &d, &want, exp);
                assert_eq!(
                    stages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_slice(),
                    exp.hook_stages,
                    "[{label}] async hook stages"
                );
            }
        }
    }
}

fn live_variant_for(method: MethodKind) -> &'static str {
    match method {
        MethodKind::Bool => "v-bool",
        MethodKind::String => "v-string",
        MethodKind::Int => "v-int",
        MethodKind::Float => "v-float",
        MethodKind::Value => "v-value",
        MethodKind::Object => "v-object",
    }
}

// ============================================================================
// Section A: StaticClient + FlagshipClientProvider (14 states × 6 = 84 cells)
// ============================================================================

fn build_client_provider(
    clock: Arc<dyn Clock>,
    backend: &MatrixMockBackend,
    reconcile_policy: ReconcileSnapshotPolicy,
    auth_policy: AuthFailurePolicy,
) -> Result<Arc<FlagshipClientProvider>, String> {
    let config = FlagshipClientConfig::builder("acct_matrix", "app_matrix")
        .base_url(MOCK_BASE_URL)
        .api_token("matrix-token")
        .clock(clock)
        .mock_transport(Arc::new(backend.clone()))
        .jitter_seed(42)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_secs(30)))
        .retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(5),
            max_delay: Duration::from_secs(30),
            max_retries: 2,
            jitter_factor: 0.0,
        })
        .auth_failure_policy(auth_policy)
        .reconcile_snapshot_policy(reconcile_policy)
        .build()
        .map_err(|err| format!("client config build failed: {err}"))?;
    FlagshipClientProvider::new(config)
        .map(Arc::new)
        .map_err(|err| format!("client provider init failed: {err}"))
}

#[test]
fn static_client_method_state_matrix_84_cells() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let mut cells = 0_usize;

        // ------------------------------------------------------------------
        // States 1–11 (single provider transitioned NotReady -> Ready ->
        // Stale -> ReconcilingCleared -> Fatal)
        // ------------------------------------------------------------------
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = MatrixMockBackend::new();
        let hold_init = backend.push_hold();
        let provider = build_client_provider(
            Arc::clone(&clock),
            &backend,
            ReconcileSnapshotPolicy::ClearOnIdentityChange {
                identity_keys: Vec::new(),
            },
            AuthFailurePolicy::ImmediateFatal,
        )
        .unwrap();

        let api = StaticOpenFeature::new();
        let _ = api
            .set_context(EvaluationContext::new().with_targeting_key("alice"))
            .await;
        api.set_provider(Arc::clone(&provider));
        settle_tasks().await;
        let client = api.client();

        // State 1: NotReady (short-circuits before `before` hooks)
        assert_eq!(client.provider_status(), ProviderStatus::NotReady);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SHORT_CIRCUIT,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/NotReady/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // Complete initial fetch -> Ready
        let _ = hold_init.send(Ok(json_response(StatusCode::OK, &ofrep_bulk_payload("v1"))));
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Ready);

        // State 2: ReadyValid
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::TargetingMatch,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReadyValid/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 3: ReadyDisabled
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Disabled,
                error_code: None,
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: true,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReadyDisabled/{method:?}"),
                &client,
                method,
                method.disabled_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 4: ReadyMissing
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::FlagNotFound),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReadyMissing/{method:?}"),
                &client,
                method,
                method.missing_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 5: ReadyTypeMismatch
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::TypeMismatch),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReadyTypeMismatch/{method:?}"),
                &client,
                method,
                method.mismatch_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 6: ReadyParseError
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ParseError),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReadyParseError/{method:?}"),
                &client,
                method,
                method.malformed_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 7: BeforeHookError (in Ready)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::FailBefore,
            };
            run_static_cell(
                &format!("static/BeforeHookError/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 8: AfterHookError (in Ready)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_AFTER_ERROR,
                hook_fault: HookFaultMode::FailAfter,
            };
            run_static_cell(
                &format!("static/AfterHookError/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 9: Stale (poll returns 503 after Ready -> Stale with retained snapshot)
        backend.set_fallback(|_| {
            Ok(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "upstream down" }),
            ))
        });
        tokio::time::advance(Duration::from_secs(30)).await;
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Stale);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::TargetingMatch,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/Stale/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 10: ReconcilingCleared (ClearOnIdentityChange identity change while bulk held)
        let hold_bob = backend.push_hold();
        let api_clone = api.clone();
        let ctx_task = tasks::spawn(async move {
            let _ = api_clone
                .set_context(EvaluationContext::new().with_targeting_key("bob"))
                .await;
        })
        .unwrap();
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Reconciling);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReconcilingCleared/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // State 11: Fatal (complete held bulk with 401 -> ImmediateFatal -> Fatal, short-circuit)
        let _ = hold_bob.send(Ok(json_response(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({ "error": "unauthorized" }),
        )));
        settle_tasks().await;
        let _ = ctx_task.await;
        assert_eq!(client.provider_status(), ProviderStatus::Fatal);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderFatal),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SHORT_CIRCUIT,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/Fatal/{method:?}"),
                &client,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }

        // Shut down the Fatal provider and API cleanly before setting up a fresh Ready provider
        // for States 12 (ReconcilingKept) and 13 (ShutDown).
        provider.shutdown().await;
        settle_tasks().await;
        api.shutdown().await;

        let backend_sd = MatrixMockBackend::new();
        backend_sd.push_immediate(Ok(json_response(StatusCode::OK, &ofrep_bulk_payload("v1"))));
        let provider_sd = build_client_provider(
            Arc::clone(&clock),
            &backend_sd,
            ReconcileSnapshotPolicy::AlwaysKeep,
            AuthFailurePolicy::ImmediateFatal,
        )
        .unwrap();
        let api_sd = StaticOpenFeature::new();
        api_sd
            .set_provider_and_wait(Arc::clone(&provider_sd))
            .await
            .unwrap();
        let client_sd = api_sd.client();
        assert_eq!(client_sd.provider_status(), ProviderStatus::Ready);

        // State 12: ReconcilingKept (AlwaysKeep retains snapshot while reconciling)
        let hold_reconcile = backend_sd.push_hold();
        let api_sd_clone = api_sd.clone();
        let recon_task = tasks::spawn(async move {
            let _ = api_sd_clone
                .set_context(EvaluationContext::new().with_targeting_key("carol"))
                .await;
        })
        .unwrap();
        settle_tasks().await;
        assert_eq!(client_sd.provider_status(), ProviderStatus::Reconciling);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::TargetingMatch,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ReconcilingKept/{method:?}"),
                &client_sd,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }
        let _ = hold_reconcile.send(Ok(json_response(StatusCode::OK, &ofrep_bulk_payload("v2"))));
        let _ = recon_task.await;
        assert_eq!(client_sd.provider_status(), ProviderStatus::Ready);

        // State 13: ShutDown (direct `provider.shutdown()` transitions the provider itself to
        // NotReady without emitting a registry event, so the registry binding stays Ready,
        // `before` hooks run, and the shut-down provider rejects evaluations with
        // ProviderNotReady -> HOOKS_ERROR).
        provider_sd.shutdown().await;
        settle_tasks().await;
        assert_eq!(provider_sd.status(), ProviderStatus::NotReady);
        assert_eq!(client_sd.provider_status(), ProviderStatus::Ready);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ShutDown/{method:?}"),
                &client_sd,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }
        api_sd.shutdown().await;

        // State 14: ErrorNoSnapshot (initial bulk fetch fails with 503 -> Error, no snapshot)
        let backend_err = MatrixMockBackend::new();
        backend_err.set_fallback(|_| {
            Ok(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "init unavailable" }),
            ))
        });
        let provider_err = build_client_provider(
            Arc::clone(&clock),
            &backend_err,
            ReconcileSnapshotPolicy::AlwaysKeep,
            AuthFailurePolicy::NeverFatal,
        )
        .unwrap();
        let api_err = StaticOpenFeature::new();
        let _ = api_err
            .set_provider_and_wait(Arc::clone(&provider_err))
            .await;
        let client_err = api_err.client();
        assert_eq!(client_err.provider_status(), ProviderStatus::Error);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_static_cell(
                &format!("static/ErrorNoSnapshot/{method:?}"),
                &client_err,
                method,
                method.valid_key(),
                &exp,
            )
            .await;
            cells += 1;
        }
        api_err.shutdown().await;

        assert_eq!(
            cells, 84,
            "expected 14 states × 6 methods = 84 static cells"
        );
    });
}

// ============================================================================
// Section B: DynamicClient + FlagshipServerProvider (Local Mode) (13 × 6 = 78)
// ============================================================================

fn build_server_local_provider(
    clock: Arc<dyn Clock>,
    backend: &MatrixMockBackend,
    auth_policy: AuthFailurePolicy,
) -> Result<Arc<FlagshipServerProvider>, String> {
    let config = FlagshipServerConfig::builder("acct_matrix", "app_matrix")
        .base_url(MOCK_BASE_URL)
        .api_token("matrix-token")
        .mode(ServerEvaluationMode::Local)
        .clock(clock)
        .mock_transport(Arc::new(backend.clone()))
        .jitter_seed(42)
        .poll_interval(Duration::from_secs(30))
        .stale_after_failures(1)
        .retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(5),
            max_delay: Duration::from_secs(30),
            max_retries: 0,
            jitter_factor: 0.0,
        })
        .auth_failure_policy(auth_policy)
        .build()
        .map_err(|err| format!("server config build failed: {err}"))?;
    FlagshipServerProvider::new(config)
        .map(Arc::new)
        .map_err(|err| format!("server provider init failed: {err}"))
}

#[test]
fn dynamic_server_local_method_state_matrix_78_cells() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let mut cells = 0_usize;
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = MatrixMockBackend::new();
        let hold_init = backend.push_hold();
        let provider = build_server_local_provider(
            Arc::clone(&clock),
            &backend,
            AuthFailurePolicy::ImmediateFatal,
        )
        .unwrap();

        let api = OpenFeature::new();
        api.set_provider(Arc::clone(&provider));
        settle_tasks().await;
        let client = api.client();
        let ctx = EvaluationContext::new().with_targeting_key("user-1");

        // State 1: NotReady
        assert_eq!(client.provider_status(), ProviderStatus::NotReady);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SHORT_CIRCUIT,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/NotReady/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // Complete initial definitions fetch -> Ready
        let _ = hold_init.send(Ok(json_response(
            StatusCode::OK,
            &server_definitions_payload("def-v1"),
        )));
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Ready);

        // State 2: ReadyValid
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::Static,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyValid/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 3: ReadyDisabled
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Disabled,
                error_code: None,
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: true,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyDisabled/{method:?}"),
                &client,
                &ctx,
                method,
                method.disabled_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 4: ReadyMissing
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::FlagNotFound),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyMissing/{method:?}"),
                &client,
                &ctx,
                method,
                method.missing_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 5: ReadyTypeMismatch
        for method in ALL_METHODS {
            let mismatch_key = if method == MethodKind::Value {
                "flag_string"
            } else {
                method.mismatch_key()
            };
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::TypeMismatch),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyTypeMismatch/{method:?}"),
                &client,
                &ctx,
                method,
                mismatch_key,
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 6: ReadyParseError (malformed_flag isolated in definitions snapshot)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ParseError),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyParseError/{method:?}"),
                &client,
                &ctx,
                method,
                method.malformed_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 7: ReadyInvalidContext (>32 KiB context)
        let bad_ctx = invalid_oversized_context();
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::InvalidContext),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ReadyInvalidContext/{method:?}"),
                &client,
                &bad_ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 8: BeforeHookError
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::FailBefore,
            };
            run_dynamic_cell(
                &format!("local/BeforeHookError/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 9: AfterHookError
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_AFTER_ERROR,
                hook_fault: HookFaultMode::FailAfter,
            };
            run_dynamic_cell(
                &format!("local/AfterHookError/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 10: Stale (poll returns 503 with stale_after_failures=1 -> Stale, serves snapshot)
        backend.push_immediate(Ok(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({ "error": "poll failed" }),
        )));
        tokio::time::advance(Duration::from_secs(30)).await;
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Stale);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::Static,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/Stale/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }

        // State 11: Fatal (next poll returns 401 -> ImmediateFatal -> Fatal short-circuit)
        backend.set_fallback(|_| {
            Ok(json_response(
                StatusCode::UNAUTHORIZED,
                &serde_json::json!({ "error": "revoked" }),
            ))
        });
        tokio::time::advance(Duration::from_secs(30)).await;
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Fatal);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderFatal),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SHORT_CIRCUIT,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/Fatal/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }
        api.shutdown().await;

        // State 12: ErrorNoSnapshot (initial load fails with 503)
        let backend_err = MatrixMockBackend::new();
        backend_err.set_fallback(|_| {
            Ok(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "init down" }),
            ))
        });
        let provider_err = build_server_local_provider(
            Arc::clone(&clock),
            &backend_err,
            AuthFailurePolicy::NeverFatal,
        )
        .unwrap();
        let api_err = OpenFeature::new();
        let _ = api_err
            .set_provider_and_wait(Arc::clone(&provider_err))
            .await;
        let client_err = api_err.client();
        assert_eq!(client_err.provider_status(), ProviderStatus::Error);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ErrorNoSnapshot/{method:?}"),
                &client_err,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }
        api_err.shutdown().await;

        // State 13: ShutDown (direct `provider.shutdown()` leaves registry binding Ready while
        // the provider itself transitions to NotReady and rejects calls -> HOOKS_ERROR).
        let backend_sd = MatrixMockBackend::new();
        backend_sd.push_immediate(Ok(json_response(
            StatusCode::OK,
            &server_definitions_payload("def-v1"),
        )));
        let provider_sd = build_server_local_provider(
            Arc::clone(&clock),
            &backend_sd,
            AuthFailurePolicy::ImmediateFatal,
        )
        .unwrap();
        let api_sd = OpenFeature::new();
        api_sd
            .set_provider_and_wait(Arc::clone(&provider_sd))
            .await
            .unwrap();
        let client_sd = api_sd.client();
        provider_sd.shutdown().await;
        settle_tasks().await;
        assert_eq!(provider_sd.status(), ProviderStatus::NotReady);
        assert_eq!(client_sd.provider_status(), ProviderStatus::Ready);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("local/ShutDown/{method:?}"),
                &client_sd,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncAndAsync,
            )
            .await;
            cells += 1;
        }
        api_sd.shutdown().await;

        assert_eq!(cells, 78, "expected 13 states × 6 methods = 78 local cells");
    });
}

// ============================================================================
// Section C: DynamicClient + FlagshipServerProvider (Remote Mode) (12 × 6 = 72)
// ============================================================================

fn build_server_remote_provider(
    clock: Arc<dyn Clock>,
    backend: &MatrixMockBackend,
) -> Result<Arc<FlagshipServerProvider>, String> {
    let config = FlagshipServerConfig::builder("acct_matrix", "app_matrix")
        .base_url(MOCK_BASE_URL)
        .api_token("matrix-token")
        .mode(ServerEvaluationMode::Remote)
        .clock(clock)
        .mock_transport(Arc::new(backend.clone()))
        .jitter_seed(42)
        .cache_ttl(Duration::ZERO)
        .retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(5),
            max_retries: 0,
            jitter_factor: 0.0,
        })
        .build()
        .map_err(|err| format!("server config build failed: {err}"))?;
    FlagshipServerProvider::new(config)
        .map(Arc::new)
        .map_err(|err| format!("server provider init failed: {err}"))
}

#[test]
fn dynamic_server_remote_method_state_matrix_72_cells() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let mut cells = 0_usize;
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = MatrixMockBackend::new();
        backend.set_fallback(|req| {
            let key = extract_remote_flag_key(req);
            Ok(remote_evaluate_response_for(&key))
        });

        let provider = build_server_remote_provider(Arc::clone(&clock), &backend).unwrap();
        let api = OpenFeature::new();
        api.set_provider_and_wait(Arc::clone(&provider))
            .await
            .unwrap();
        let client = api.client();
        let ctx = EvaluationContext::new().with_targeting_key("remote-user");

        assert_eq!(client.provider_status(), ProviderStatus::Ready);

        // State 1: ReadyValid (async)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: true,
                reason: EvaluationReason::TargetingMatch,
                error_code: None,
                variant: Some(live_variant_for(method)),
                expect_valid_metadata: true,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyValid/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 2: ReadyDisabled (async)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Disabled,
                error_code: None,
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: true,
                hook_stages: HOOKS_SUCCESS,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyDisabled/{method:?}"),
                &client,
                &ctx,
                method,
                method.disabled_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 3: ReadyMissing (HTTP 404 FLAG_NOT_FOUND)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::FlagNotFound),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyMissing/{method:?}"),
                &client,
                &ctx,
                method,
                method.missing_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 4: ReadyTypeMismatch
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::TypeMismatch),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyTypeMismatch/{method:?}"),
                &client,
                &ctx,
                method,
                method.mismatch_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 5: ReadyParseError (malformed JSON body)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ParseError),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyParseError/{method:?}"),
                &client,
                &ctx,
                method,
                method.malformed_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 6: ReadyInvalidContext (>32 KiB rejected client-side before HTTP)
        let bad_ctx = invalid_oversized_context();
        let reqs_before = backend.requests_seen.load(Ordering::SeqCst);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::InvalidContext),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ReadyInvalidContext/{method:?}"),
                &client,
                &bad_ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }
        assert_eq!(
            backend.requests_seen.load(Ordering::SeqCst),
            reqs_before,
            "invalid context must be rejected locally without sending HTTP requests"
        );

        // State 7: BeforeHookError
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::FailBefore,
            };
            run_dynamic_cell(
                &format!("remote/BeforeHookError/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 8: AfterHookError
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_AFTER_ERROR,
                hook_fault: HookFaultMode::FailAfter,
            };
            run_dynamic_cell(
                &format!("remote/AfterHookError/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 9: SyncMethodsOnRemote (sync methods cannot perform remote I/O -> General)
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/SyncOnRemote/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::SyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 10: Upstream503
        backend.set_fallback(|_| {
            Ok(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "backend unavailable" }),
            ))
        });
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/Upstream503/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 11: Auth401 (remote auth failure maps to General per OpenFeature §1.7.5 guard)
        backend.set_fallback(|_| {
            Ok(json_response(
                StatusCode::UNAUTHORIZED,
                &serde_json::json!({ "error": "unauthorized" }),
            ))
        });
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::General),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/Auth401/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }

        // State 12: ShutDown (direct `provider.shutdown()` leaves registry binding Ready while
        // the provider itself transitions to NotReady and rejects calls -> HOOKS_ERROR).
        provider.shutdown().await;
        settle_tasks().await;
        assert_eq!(provider.status(), ProviderStatus::NotReady);
        assert_eq!(client.provider_status(), ProviderStatus::Ready);
        for method in ALL_METHODS {
            let exp = CellExpectation {
                returns_live_value: false,
                reason: EvaluationReason::Error,
                error_code: Some(EvaluationErrorCode::ProviderNotReady),
                variant: None,
                expect_valid_metadata: false,
                expect_disabled_metadata: false,
                hook_stages: HOOKS_ERROR,
                hook_fault: HookFaultMode::None,
            };
            run_dynamic_cell(
                &format!("remote/ShutDown/{method:?}"),
                &client,
                &ctx,
                method,
                method.valid_key(),
                &exp,
                EvalMode::AsyncOnly,
            )
            .await;
            cells += 1;
        }
        api.shutdown().await;

        assert_eq!(
            cells, 72,
            "expected 12 states × 6 methods = 72 remote cells"
        );
    });
}
