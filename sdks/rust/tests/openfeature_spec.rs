//! Comprehensive OpenFeature v0.9.0 specification compliance test suite.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use cloudflare_flagship::openfeature::events::EVENT_STREAM_CAPACITY;
use cloudflare_flagship::openfeature::{
    ContextValue, ContextView, EvaluationContext, EvaluationDetails, EvaluationError,
    EvaluationErrorCode, EvaluationOptions, EvaluationReason, EventDetails, FlagMetadata, FlagType,
    Hook, HookContext, HookData, HookHints, InMemoryFlag, InMemoryProvider, LoggingHook,
    NoOpProvider, OpenFeature, ProviderEvent, ProviderMetadata, ProviderStatus, Resolution,
    ResolutionDetails, StaticOpenFeature, Subscription, Timestamp, Value, context,
    with_transaction_context,
};
use cloudflare_flagship::runtime::clock::{self, Clock, SystemClock};
use cloudflare_flagship::runtime::tasks;
use serde::{Deserialize, Serialize};
use tokio::sync::{Barrier, Notify};

type TransitionLog = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

/// Helper hook recording lifecycle stages and exercising isolated `HookData` + `HookHints`.
struct RecordingHook {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    before_ctx: Option<EvaluationContext>,
    before_err: Option<EvaluationError>,
    after_err: Option<EvaluationError>,
    panic_in_error: bool,
    panic_in_finally: bool,
    seen_hints: Arc<Mutex<Vec<Option<Value>>>>,
    seen_data_in_finally: Arc<Mutex<Option<String>>>,
    other_hook_key_visible: Arc<AtomicBool>,
}

impl RecordingHook {
    fn new(name: &'static str, log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            name,
            log,
            before_ctx: None,
            before_err: None,
            after_err: None,
            panic_in_error: false,
            panic_in_finally: false,
            seen_hints: Arc::new(Mutex::new(Vec::new())),
            seen_data_in_finally: Arc::new(Mutex::new(None)),
            other_hook_key_visible: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_before_ctx(mut self, ctx: EvaluationContext) -> Self {
        self.before_ctx = Some(ctx);
        self
    }

    fn with_before_err(mut self, err: EvaluationError) -> Self {
        self.before_err = Some(err);
        self
    }

    fn with_after_err(mut self, err: EvaluationError) -> Self {
        self.after_err = Some(err);
        self
    }

    fn with_panic_in_error(mut self) -> Self {
        self.panic_in_error = true;
        self
    }

    fn with_panic_in_finally(mut self) -> Self {
        self.panic_in_finally = true;
        self
    }
}

impl Hook for RecordingHook {
    fn before(
        &self,
        ctx: &HookContext<'_>,
        hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("before:{}", self.name));
        self.seen_hints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hints.get("trace_id").cloned());

        // Check hook data isolation: another hook's key must never be visible here.
        if ctx.hook_data().contains_key("secret_from_other_hook") {
            self.other_hook_key_visible.store(true, Ordering::SeqCst);
        }
        ctx.hook_data()
            .set("owner", format!("data-for-{}", self.name));
        if self.name == "api" {
            ctx.hook_data().set("secret_from_other_hook", 123_u32);
        }

        if let Some(err) = &self.before_err {
            return Err(err.clone());
        }
        Ok(self.before_ctx.clone())
    }

    fn after(
        &self,
        ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("after:{}", self.name));
        assert_eq!(
            ctx.hook_data().get_cloned::<String>("owner").as_deref(),
            Some(format!("data-for-{}", self.name).as_str())
        );
        if let Some(err) = &self.after_err {
            return Err(err.clone());
        }
        Ok(())
    }

    fn error(&self, _ctx: &HookContext<'_>, _error: &EvaluationError, _hints: &HookHints) {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("error:{}", self.name));
        assert!(!self.panic_in_error, "simulated error hook panic");
    }

    fn finally(
        &self,
        ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("finally:{}", self.name));
        *self
            .seen_data_in_finally
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            ctx.hook_data().get_cloned::<String>("owner");
        assert!(!self.panic_in_finally, "simulated finally hook panic");
    }
}

/// Hook verifying that a second `before` hook sees keys returned by the first `before` hook.
struct Hook2Verify {
    saw_hook1_key: Arc<AtomicBool>,
}

impl Hook for Hook2Verify {
    fn before(
        &self,
        ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        let ok = ctx
            .evaluation_context()
            .get("from_h1")
            .and_then(ContextValue::as_str)
            == Some("kept")
            && ctx.evaluation_context().targeting_key() == Some("hook1-tk");
        self.saw_hook1_key.store(ok, Ordering::SeqCst);
        Ok(Some(context!(
            targeting_key: "hook2-tk",
            "shared_hook" => "h2-wins",
            "override_hook2" => "from_hook2",
        )))
    }
}

// SPEC 1.1.1, 1.1.3, 1.1.4, 1.2.1, 1.3.1.1, 1.3.2
#[tokio::test]
async fn noop_and_in_memory_typed_evaluations_sync_and_async() {
    let api = OpenFeature::new();
    let noop_client = api.client();

    assert_eq!(noop_client.provider_metadata().name(), "No-op Provider");
    assert_eq!(noop_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(noop_client.metadata().domain(), None);

    let ctx = context!(targeting_key: "u-1");
    let noop_bool = noop_client.bool_details("any", true, &ctx);
    assert!(noop_bool.value);
    assert_eq!(noop_bool.reason, EvaluationReason::Default);
    assert_eq!(noop_bool.variant, None);
    assert!(!noop_bool.is_error());
    assert!(noop_bool.into_result().unwrap());

    let metadata = FlagMetadata::empty()
        .with("bool_key", true)
        .with("int_key", 7_i64)
        .with("float_key", 2.5_f64)
        .with("str_key", "meta");

    let provider = InMemoryProvider::new([
        (
            "flag-bool",
            InMemoryFlag::bool_flag(true).with_flag_metadata(metadata),
        ),
        ("flag-str", InMemoryFlag::static_value("s1", "hello")),
        ("flag-int", InMemoryFlag::static_value("i1", 99_i64)),
        ("flag-float", InMemoryFlag::static_value("f1", 3.25_f64)),
        (
            "flag-disabled",
            InMemoryFlag::bool_flag(true).with_disabled(true),
        ),
    ])
    .with_name("MemorySpec");

    api.set_provider_and_wait(provider).await.unwrap();
    assert_eq!(api.provider_metadata().name(), "MemorySpec");
    assert_eq!(noop_client.provider_metadata().name(), "MemorySpec");

    let bool_d = noop_client.bool_details("flag-bool", false, &ctx);
    assert!(bool_d.value);
    assert_eq!(bool_d.flag_key, "flag-bool");
    assert_eq!(bool_d.variant.as_deref(), Some("on"));
    assert_eq!(bool_d.reason, EvaluationReason::Static);
    assert_eq!(bool_d.flag_metadata.get_bool("bool_key"), Some(true));
    assert_eq!(bool_d.flag_metadata.get_i64("int_key"), Some(7));
    assert_eq!(bool_d.flag_metadata.get_f64("float_key"), Some(2.5));
    assert_eq!(bool_d.flag_metadata.get_str("str_key"), Some("meta"));

    assert_eq!(noop_client.string_value("flag-str", "def", &ctx), "hello");
    assert_eq!(noop_client.int_value("flag-int", 0, &ctx), 99);
    assert!((noop_client.float_value("flag-float", 0.0, &ctx) - 3.25).abs() < f64::EPSILON);

    // Async path uses the same pipeline
    assert!(noop_client.bool_value_async("flag-bool", false, &ctx).await);
    assert_eq!(
        noop_client
            .string_value_async("flag-str", "def", &ctx)
            .await,
        "hello"
    );
    assert_eq!(noop_client.int_value_async("flag-int", 0, &ctx).await, 99);
    assert!(
        (noop_client.float_value_async("flag-float", 0.0, &ctx).await - 3.25).abs() < f64::EPSILON
    );

    // Disabled flag returns default with Disabled reason and no error
    let disabled = noop_client.bool_details("flag-disabled", false, &ctx);
    assert!(!disabled.value);
    assert_eq!(disabled.reason, EvaluationReason::Disabled);
    assert!(!disabled.is_error());

    // Global singleton works
    assert_ne!(OpenFeature::global().provider_metadata().name(), "");
}

// SPEC 1.3.4, 1.4.2, 1.4.10, 1.7.1, 1.7.4, 1.7.5
#[tokio::test]
async fn default_fallback_on_all_error_classes_and_status_short_circuits() {
    let api = OpenFeature::new();
    let provider = Arc::new(InMemoryProvider::new([
        ("str-flag", InMemoryFlag::static_value("v", "not-a-bool")),
        (
            "err-flag",
            InMemoryFlag::bool_flag(true).with_context_evaluator(|ctx| {
                if ctx.targeting_key().is_none() {
                    return Err(EvaluationError::targeting_key_missing(
                        "targeting_key required",
                    ));
                }
                Ok(Some("on".to_owned()))
            }),
        ),
    ]));
    api.set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();
    let client = api.client();
    let empty_ctx = context!();

    // Missing flag -> FlagNotFound
    let missing = client.bool_details("missing", true, &empty_ctx);
    assert!(missing.value);
    assert_eq!(missing.reason, EvaluationReason::Error);
    assert_eq!(missing.error_code, Some(EvaluationErrorCode::FlagNotFound));
    assert!(missing.is_error());
    assert_eq!(
        missing.into_result().unwrap_err().code,
        EvaluationErrorCode::FlagNotFound
    );

    // Type mismatch -> TypeMismatch
    let mismatch = client.bool_details("str-flag", true, &empty_ctx);
    assert!(mismatch.value);
    assert_eq!(mismatch.reason, EvaluationReason::Error);
    assert_eq!(mismatch.error_code, Some(EvaluationErrorCode::TypeMismatch));

    // Evaluator error -> TargetingKeyMissing
    let tk_err = client.bool_details("err-flag", false, &empty_ctx);
    assert!(!tk_err.value);
    assert_eq!(
        tk_err.error_code,
        Some(EvaluationErrorCode::TargetingKeyMissing)
    );

    // Stale status does NOT short-circuit
    provider.set_status(ProviderStatus::Stale, Some("cache stale".to_owned()), None);
    assert_eq!(client.provider_status(), ProviderStatus::Stale);
    assert_eq!(
        client.string_value("str-flag", "fallback", &empty_ctx),
        "not-a-bool"
    );

    // NotReady short-circuits BEFORE `before` hooks, runs `error` + `finally` hooks
    let not_ready_api = OpenFeature::new();
    not_ready_api.set_provider(
        InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))])
            .with_initial_status(ProviderStatus::NotReady),
    );
    let log = Arc::new(Mutex::new(Vec::new()));
    not_ready_api.add_hook(Arc::new(RecordingHook::new("api", Arc::clone(&log))));
    let nr_client = not_ready_api.client();
    assert_eq!(nr_client.provider_status(), ProviderStatus::NotReady);
    let nr_res = nr_client.bool_details("flag", false, &empty_ctx);
    assert!(!nr_res.value);
    assert_eq!(nr_res.reason, EvaluationReason::Error);
    assert_eq!(
        nr_res.error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );
    assert_eq!(*log.lock().unwrap(), vec!["error:api", "finally:api"]);

    // Fatal short-circuits BEFORE `before` hooks, runs `error` + `finally` hooks
    let fatal_api = OpenFeature::new();
    let fatal_init = fatal_api
        .set_provider_and_wait(
            InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))]).with_on_initialize(
                |_| async { Err(EvaluationError::provider_fatal("bad credentials")) },
            ),
        )
        .await;
    assert_eq!(
        fatal_init.unwrap_err().code,
        EvaluationErrorCode::ProviderFatal
    );
    assert_eq!(fatal_api.provider_status(), ProviderStatus::Fatal);
    let fatal_log = Arc::new(Mutex::new(Vec::new()));
    fatal_api.add_hook(Arc::new(RecordingHook::new("api", Arc::clone(&fatal_log))));
    let fatal_res = fatal_api.client().bool_details("flag", false, &empty_ctx);
    assert!(!fatal_res.value);
    assert_eq!(
        fatal_res.error_code,
        Some(EvaluationErrorCode::ProviderFatal)
    );
    assert_eq!(*fatal_log.lock().unwrap(), vec!["error:api", "finally:api"]);
}

// SPEC 3.2.1, 3.2.2, 3.2.3, 3.3.1, 4.3.3, 4.3.4
#[tokio::test]
async fn context_precedence_and_multi_before_hook_merging() {
    let api = OpenFeature::new();
    api.set_context(context!(
        targeting_key: "global-tk",
        "only_global" => "g",
        "override_tx" => "from_global",
        "override_client" => "from_global",
        "override_inv" => "from_global",
        "override_hook1" => "from_global",
        "override_hook2" => "from_global",
    ));

    let observed_in_provider: Arc<Mutex<Option<EvaluationContext>>> = Arc::new(Mutex::new(None));
    let observed_clone = Arc::clone(&observed_in_provider);

    let provider = InMemoryProvider::new([(
        "targeted",
        InMemoryFlag::new([("yes", true), ("no", false)], "no").with_variant_evaluator(
            move |ctx| {
                *observed_clone.lock().unwrap() = Some(ctx.to_owned_context());
                if ctx.targeting_key() == Some("hook2-tk")
                    && ctx.get("from_h1").and_then(ContextValue::as_str) == Some("kept")
                    && ctx.get("shared_hook").and_then(ContextValue::as_str) == Some("h2-wins")
                {
                    Some("yes".to_owned())
                } else {
                    Some("no".to_owned())
                }
            },
        ),
    )]);
    api.set_provider_and_wait(provider).await.unwrap();

    let hook_log = Arc::new(Mutex::new(Vec::new()));
    api.add_hook(Arc::new(
        RecordingHook::new("h1", Arc::clone(&hook_log)).with_before_ctx(context!(
            targeting_key: "hook1-tk",
            "from_h1" => "kept",
            "shared_hook" => "h1-initial",
            "override_hook1" => "from_hook1",
        )),
    ));
    let saw_h1 = Arc::new(AtomicBool::new(false));
    api.add_hook(Arc::new(Hook2Verify {
        saw_hook1_key: Arc::clone(&saw_h1),
    }));

    let client = api.client();
    client.set_context(context!(
        targeting_key: "client-tk",
        "override_client" => "from_client",
        "override_inv" => "from_client",
    ));

    let tx_ctx = context!(
        targeting_key: "tx-tk",
        "override_tx" => "from_tx",
        "override_client" => "from_tx",
    );
    let inv_ctx = context!(
        targeting_key: "inv-tk",
        "override_inv" => "from_inv",
        "ts" => Timestamp::from(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
    );

    let details = with_transaction_context(tx_ctx, async {
        client.bool_details("targeted", false, &inv_ctx)
    })
    .await;

    assert!(details.value);
    assert_eq!(details.reason, EvaluationReason::TargetingMatch);
    assert!(saw_h1.load(Ordering::SeqCst));

    let final_ctx = observed_in_provider.lock().unwrap().clone().unwrap();
    let str_attr = |k: &str| final_ctx.get(k).and_then(ContextValue::as_str);
    assert_eq!(final_ctx.targeting_key(), Some("hook2-tk"));
    assert_eq!(str_attr("only_global"), Some("g"));
    assert_eq!(str_attr("override_tx"), Some("from_tx"));
    assert_eq!(str_attr("override_client"), Some("from_client"));
    assert_eq!(str_attr("override_inv"), Some("from_inv"));
    assert_eq!(str_attr("override_hook1"), Some("from_hook1"));
    assert_eq!(str_attr("override_hook2"), Some("from_hook2"));
    assert_eq!(str_attr("from_h1"), Some("kept"));
    assert_eq!(str_attr("shared_hook"), Some("h2-wins"));
    assert_eq!(
        final_ctx.get("ts").and_then(ContextValue::as_datetime),
        Some(Timestamp::from_unix_seconds(1_700_000_000))
    );

    let g = context!(targeting_key: "g", "k" => 1);
    let c = context!("k" => 2);
    let v = ContextView::from_layers(Some(&g), None, Some(&c), None, None);
    assert_eq!(v.targeting_key(), Some("g"));
    assert_eq!(v.get("k").and_then(ContextValue::as_i64), Some(2));
}

// SPEC 4.3.1, 4.3.8, 4.4.1, 4.6
#[tokio::test]
async fn hook_ordering_per_hook_data_isolation_and_hints() {
    let api = OpenFeature::new();
    let log = Arc::new(Mutex::new(Vec::new()));

    let api_hook = Arc::new(RecordingHook::new("api", Arc::clone(&log)));
    let client_hook = Arc::new(RecordingHook::new("client", Arc::clone(&log)));
    let inv_hook = Arc::new(RecordingHook::new("inv", Arc::clone(&log)));
    let prov_hook = Arc::new(RecordingHook::new("provider", Arc::clone(&log)));

    let provider = InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))])
        .with_hook(Arc::clone(&prov_hook) as Arc<dyn Hook>);
    api.set_provider_and_wait(provider).await.unwrap();
    api.add_hook(Arc::clone(&api_hook) as Arc<dyn Hook>);
    api.add_hook(Arc::new(LoggingHook::new()));

    let client = api.client();
    client.add_hook(Arc::clone(&client_hook) as Arc<dyn Hook>);

    let opts = EvaluationOptions::new()
        .with_hook(Arc::clone(&inv_hook) as Arc<dyn Hook>)
        .with_hint("trace_id", "abc-123");

    let details = client.bool_details_with_options("flag", false, &context!(), &opts);
    assert!(details.value);

    // Forward for before, reverse for after & finally
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "before:api",
            "before:client",
            "before:inv",
            "before:provider",
            "after:provider",
            "after:inv",
            "after:client",
            "after:api",
            "finally:provider",
            "finally:inv",
            "finally:client",
            "finally:api",
        ]
    );

    assert_eq!(
        *inv_hook.seen_hints.lock().unwrap(),
        vec![Some(Value::string("abc-123"))]
    );
    assert!(!client_hook.other_hook_key_visible.load(Ordering::SeqCst));
    assert!(!inv_hook.other_hook_key_visible.load(Ordering::SeqCst));
    assert_eq!(
        api_hook.seen_data_in_finally.lock().unwrap().as_deref(),
        Some("data-for-api")
    );
    assert_eq!(
        prov_hook.seen_data_in_finally.lock().unwrap().as_deref(),
        Some("data-for-provider")
    );
}

// SPEC 4.3.5, 4.3.6, 4.3.7, 4.4.2
#[tokio::test]
async fn hook_before_and_after_errors_fallback_and_panic_isolation() {
    // `after` hook error aborts remaining `after` hooks, runs `error` in reverse,
    // falls back to default_value, and still runs all `finally` hooks even on panic.
    let err_api = OpenFeature::new();
    let err_log = Arc::new(Mutex::new(Vec::new()));
    err_api
        .set_provider_and_wait(
            InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))]).with_hook(Arc::new(
                RecordingHook::new("provider", Arc::clone(&err_log))
                    .with_panic_in_error()
                    .with_panic_in_finally(),
            )),
        )
        .await
        .unwrap();
    err_api.add_hook(Arc::new(RecordingHook::new("api", Arc::clone(&err_log))));
    let err_client = err_api.client();
    let failing_after = EvaluationOptions::new().with_hook(Arc::new(
        RecordingHook::new("inv", Arc::clone(&err_log))
            .with_after_err(EvaluationError::general("after failed")),
    ));

    let after_err_details =
        err_client.bool_details_with_options("flag", false, &context!(), &failing_after);
    assert!(
        !after_err_details.value,
        "must fall back to default on after hook error"
    );
    assert_eq!(after_err_details.reason, EvaluationReason::Error);
    assert_eq!(
        after_err_details.error_code,
        Some(EvaluationErrorCode::General)
    );
    assert_eq!(
        *err_log.lock().unwrap(),
        vec![
            "before:api",
            "before:inv",
            "before:provider",
            "after:provider",
            "after:inv",
            "error:provider",
            "error:inv",
            "error:api",
            "finally:provider",
            "finally:inv",
            "finally:api",
        ]
    );

    // `before` hook error skips remaining `before`, provider, and `after`, runs `error` + `finally`
    let bef_log = Arc::new(Mutex::new(Vec::new()));
    let bef_api = OpenFeature::new();
    bef_api
        .set_provider_and_wait(
            InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))]).with_hook(Arc::new(
                RecordingHook::new("provider", Arc::clone(&bef_log)),
            )),
        )
        .await
        .unwrap();
    bef_api.add_hook(Arc::new(
        RecordingHook::new("api", Arc::clone(&bef_log))
            .with_before_err(EvaluationError::invalid_context("bad ctx")),
    ));
    let bef_res = bef_api.client().bool_details("flag", false, &context!());
    assert!(!bef_res.value);
    assert_eq!(
        bef_res.error_code,
        Some(EvaluationErrorCode::InvalidContext)
    );
    assert_eq!(
        *bef_log.lock().unwrap(),
        vec![
            "before:api",
            "error:provider",
            "error:api",
            "finally:provider",
            "finally:api",
        ]
    );
}

// SPEC 5.1.1, 5.1.2, 5.2.3, 5.3.5
#[tokio::test]
async fn events_atomic_status_sticky_replay_reentrancy_self_drop_and_panic_isolation() {
    let api = OpenFeature::new();

    // Status is updated BEFORE handlers run (SPEC 5.3.5)
    let api_for_cb = api.clone();
    let seen_status_during_ready = Arc::new(Mutex::new(None));
    let seen_clone = Arc::clone(&seen_status_during_ready);
    let _ready_sub = api.on(ProviderEvent::Ready, move |_| {
        *seen_clone.lock().unwrap() = Some(api_for_cb.provider_status());
    });
    assert_eq!(
        *seen_status_during_ready.lock().unwrap(),
        Some(ProviderStatus::Ready)
    );

    // Install InMemoryProvider and test sticky replay for Ready, Stale, Error, Fatal
    let provider = Arc::new(
        InMemoryProvider::new([("a", InMemoryFlag::bool_flag(true))]).with_name("EventProv"),
    );
    api.set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();

    // Late Ready handler immediately replays (SPEC 5.2.3)
    let late_ready = Arc::new(AtomicUsize::new(0));
    let lr = Arc::clone(&late_ready);
    let _sub1 = api.on(ProviderEvent::Ready, move |d| {
        if d.provider_name.as_ref() == "EventProv" {
            lr.fetch_add(1, Ordering::SeqCst);
        }
    });
    assert_eq!(late_ready.load(Ordering::SeqCst), 1);

    // Transition to Stale -> late Stale handler replays
    provider.set_status(ProviderStatus::Stale, Some("old data".to_owned()), None);
    let late_stale = Arc::new(AtomicUsize::new(0));
    let ls = Arc::clone(&late_stale);
    let _sub_stale = api.on(ProviderEvent::Stale, move |_| {
        ls.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(late_stale.load(Ordering::SeqCst), 1);

    // Transition to Fatal -> late Error handler replays with ProviderFatal
    provider.set_status(
        ProviderStatus::Fatal,
        Some("fatal crash".to_owned()),
        Some(EvaluationErrorCode::ProviderFatal),
    );
    let late_fatal_code = Arc::new(Mutex::new(None));
    let lfc = Arc::clone(&late_fatal_code);
    let _sub_fatal = api.on(ProviderEvent::Error, move |d| {
        *lfc.lock().unwrap() = d.error_code;
    });
    assert_eq!(
        *late_fatal_code.lock().unwrap(),
        Some(EvaluationErrorCode::ProviderFatal)
    );

    // Back to Ready
    provider.set_status(ProviderStatus::Ready, None, None);

    // Panic isolation: handler 1 panics, handler 2 MUST still run
    let after_panic_ran = Arc::new(AtomicUsize::new(0));
    let after_panic_counter = Arc::clone(&after_panic_ran);
    let _panic_sub = api.on(ProviderEvent::ConfigurationChanged, |_| {
        panic!("boom in handler 1");
    });
    let _ok_sub = api.on(ProviderEvent::ConfigurationChanged, move |details| {
        if details.flags_changed.contains(&"b".to_owned()) {
            after_panic_counter.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Re-entrant handler registration inside a callback without deadlock!
    let api_reentrant = api.clone();
    let nested_sub_holder: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
    let nested_holder_clone = Arc::clone(&nested_sub_holder);
    let nested_replayed = Arc::new(AtomicUsize::new(0));
    let nested_replayed_clone = Arc::clone(&nested_replayed);
    let _reentrant_sub = api.on(ProviderEvent::ConfigurationChanged, move |_| {
        let nr = Arc::clone(&nested_replayed_clone);
        let sub = api_reentrant.on(ProviderEvent::Ready, move |_| {
            nr.fetch_add(1, Ordering::SeqCst);
        });
        *nested_holder_clone.lock().unwrap() = Some(sub);
    });

    // Dropping a Subscription inside its own callback without deadlock!
    let self_sub: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
    let self_sub_clone = Arc::clone(&self_sub);
    let self_drop_count = Arc::new(AtomicUsize::new(0));
    let sdc = Arc::clone(&self_drop_count);
    let sub = api.on(ProviderEvent::ConfigurationChanged, move |_| {
        sdc.fetch_add(1, Ordering::SeqCst);
        let _ = self_sub_clone.lock().unwrap().take();
    });
    *self_sub.lock().unwrap() = Some(sub);

    let mut stream = api.event_stream(ProviderEvent::ConfigurationChanged);

    provider.put_flags([
        ("a", InMemoryFlag::bool_flag(true)),
        ("b", InMemoryFlag::bool_flag(false)),
    ]);
    provider.put_flags([
        ("a", InMemoryFlag::bool_flag(false)),
        ("b", InMemoryFlag::bool_flag(false)),
    ]);

    assert_eq!(after_panic_ran.load(Ordering::SeqCst), 1);
    assert_eq!(self_drop_count.load(Ordering::SeqCst), 1);
    assert!(nested_replayed.load(Ordering::SeqCst) >= 1);

    let ev1 = stream.next().await.unwrap();
    assert_eq!(ev1.flags_changed, vec!["b".to_owned()]);
    let ev2 = stream.next().await.unwrap();
    assert_eq!(ev2.flags_changed, vec!["a".to_owned()]);
}

// Provider replacement: stale init discarded, old provider shut down only when unused, domain fallback
#[tokio::test]
async fn provider_replacement_stale_init_discarded_and_shared_shutdown_semantics() {
    let api = OpenFeature::new();

    let init_started = Arc::new(Notify::new());
    let release_stale_init = Arc::new(Notify::new());
    let stale_init_finished = Arc::new(Notify::new());
    let init_started_c = Arc::clone(&init_started);
    let release_c = Arc::clone(&release_stale_init);
    let finished_c = Arc::clone(&stale_init_finished);
    let stale_shutdowns = Arc::new(AtomicUsize::new(0));
    let stale_sd = Arc::clone(&stale_shutdowns);

    let slow_provider = Arc::new(
        InMemoryProvider::new([("flag", InMemoryFlag::static_value("v", "slow"))])
            .with_name("SlowProvider")
            .with_on_initialize(move |_| {
                let started = Arc::clone(&init_started_c);
                let release = Arc::clone(&release_c);
                let finished = Arc::clone(&finished_c);
                async move {
                    started.notify_one();
                    release.notified().await;
                    finished.notify_one();
                    Err(EvaluationError::provider_fatal("stale failure"))
                }
            })
            .with_on_shutdown(move || {
                let sd = Arc::clone(&stale_sd);
                async move {
                    sd.fetch_add(1, Ordering::SeqCst);
                }
            }),
    );

    let error_events: Arc<Mutex<Vec<EventDetails>>> = Arc::new(Mutex::new(Vec::new()));
    let ee = Arc::clone(&error_events);
    let _err_sub = api.on(ProviderEvent::Error, move |d| {
        ee.lock().unwrap().push(d.clone());
    });

    api.set_provider(Arc::clone(&slow_provider));
    init_started.notified().await;
    assert_eq!(api.provider_status(), ProviderStatus::NotReady);

    // Replace mid-init with fast_provider
    let fast_shutdowns = Arc::new(AtomicUsize::new(0));
    let fast_sd = Arc::clone(&fast_shutdowns);
    let fast_provider = Arc::new(
        InMemoryProvider::new([("flag", InMemoryFlag::static_value("v", "fast"))])
            .with_name("FastProvider")
            .with_on_shutdown(move || {
                let sd = Arc::clone(&fast_sd);
                async move {
                    sd.fetch_add(1, Ordering::SeqCst);
                }
            }),
    );

    api.set_provider_and_wait(Arc::clone(&fast_provider))
        .await
        .unwrap();
    assert_eq!(api.provider_status(), ProviderStatus::Ready);
    assert_eq!(api.provider_metadata().name(), "FastProvider");
    assert_eq!(stale_shutdowns.load(Ordering::SeqCst), 1);

    // Let slow_provider's stale init finish with Fatal error -> MUST be discarded!
    release_stale_init.notify_one();
    stale_init_finished.notified().await;
    tokio::task::yield_now().await;

    assert_eq!(api.provider_status(), ProviderStatus::Ready);
    assert!(
        error_events.lock().unwrap().is_empty(),
        "stale provider init error must not emit events"
    );

    // Bind fast_provider ALSO to domain "billing", plus test fallback for unbound domain "search"
    api.set_domain_provider_and_wait("billing", Arc::clone(&fast_provider))
        .await
        .unwrap();
    let search_client = api.named_client("search");
    assert_eq!(search_client.metadata().domain(), Some("search"));
    assert_eq!(search_client.provider_metadata().name(), "FastProvider");
    assert_eq!(
        search_client.string_value("flag", "def", &context!()),
        "fast"
    );

    // Replacing domain "billing" must NOT shut down fast_provider because it's still bound to default!
    let billing_v2 =
        InMemoryProvider::new([("flag", InMemoryFlag::static_value("v", "billing-v2"))])
            .with_name("BillingV2");
    api.set_domain_provider_and_wait("billing", billing_v2)
        .await
        .unwrap();
    assert_eq!(fast_shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(
        api.named_client("billing")
            .string_value("flag", "def", &context!()),
        "billing-v2"
    );

    // Replacing default provider MUST shut down fast_provider exactly once!
    api.set_provider_and_wait(NoOpProvider::new())
        .await
        .unwrap();
    assert_eq!(fast_shutdowns.load(Ordering::SeqCst), 1);

    api.shutdown().await;
    assert_eq!(
        api.domain_provider_metadata("billing").name(),
        "No-op Provider"
    );
}

// Static-context 3-state reconciliation: Idle -> Running -> Running+Dirty coalesces intermediate contexts
#[tokio::test]
async fn static_context_three_state_reconciliation_coalesces_intermediate_contexts() {
    let static_api = StaticOpenFeature::new();

    let first_entered = Arc::new(Barrier::new(2));
    let release_first = Arc::new(Notify::new());
    let active_concurrent = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));

    let first_entered_c = Arc::clone(&first_entered);
    let release_first_c = Arc::clone(&release_first);
    let active_c = Arc::clone(&active_concurrent);
    let max_c = Arc::clone(&max_concurrent);
    let transitions_c = Arc::clone(&transitions);

    let provider = InMemoryProvider::new([(
        "welcome",
        InMemoryFlag::new([("c3", "hello-c3"), ("other", "hello-other")], "other")
            .with_variant_evaluator(|ctx| {
                if ctx.targeting_key() == Some("c3") {
                    Some("c3".to_owned())
                } else {
                    Some("other".to_owned())
                }
            }),
    )])
    .with_on_context_changed(move |old_ctx, new_ctx| {
        let entered = Arc::clone(&first_entered_c);
        let release = Arc::clone(&release_first_c);
        let active = Arc::clone(&active_c);
        let max = Arc::clone(&max_c);
        let log = Arc::clone(&transitions_c);
        async move {
            let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
            max.fetch_max(now_active, Ordering::SeqCst);

            let old_tk = old_ctx.targeting_key().map(str::to_owned);
            let new_tk = new_ctx.targeting_key().map(str::to_owned);
            log.lock().unwrap().push((old_tk, new_tk.clone()));

            if new_tk.as_deref() == Some("c1") {
                entered.wait().await;
                release.notified().await;
            }

            active.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    });

    static_api.set_provider_and_wait(provider).await.unwrap();

    let reconciling_count = Arc::new(AtomicUsize::new(0));
    let context_changed_count = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&reconciling_count);
    let cc = Arc::clone(&context_changed_count);
    let _r_sub = static_api.on(ProviderEvent::Reconciling, move |_| {
        rc.fetch_add(1, Ordering::SeqCst);
    });
    let _c_sub = static_api.on(ProviderEvent::ContextChanged, move |_| {
        cc.fetch_add(1, Ordering::SeqCst);
    });

    // Launch c1 -> enters Running and blocks on release_first
    let api1 = static_api.clone();
    let h1 =
        tasks::spawn(async move { api1.set_context(context!(targeting_key: "c1")).await }).unwrap();

    first_entered.wait().await;
    assert_eq!(static_api.provider_status(), ProviderStatus::Reconciling);

    // Deterministically queue c2 (Running -> RunningDirty), then c3 (overwrites c2 in RunningDirty)
    let mut fut2 = std::pin::pin!(static_api.set_context(context!(targeting_key: "c2")));
    tokio::select! {
        biased;
        res = &mut fut2 => panic!("c2 unexpectedly finished before c1 released: {res:?}"),
        () = tokio::task::yield_now() => {}
    }

    let mut fut3 = std::pin::pin!(static_api.set_context(context!(targeting_key: "c3")));
    tokio::select! {
        biased;
        res = &mut fut3 => panic!("c3 unexpectedly finished before c1 released: {res:?}"),
        () = tokio::task::yield_now() => {}
    }

    // Release c1; driver reconciles c3 (skipping c2) and emits ONE ContextChanged!
    release_first.notify_one();
    let (r1, r2, r3) = tokio::join!(h1, fut2, fut3);
    r1.unwrap().unwrap();
    r2.unwrap();
    r3.unwrap();

    assert_eq!(
        max_concurrent.load(Ordering::SeqCst),
        1,
        "on_context_changed must never run concurrently"
    );
    assert_eq!(
        *transitions.lock().unwrap(),
        vec![
            (None, Some("c1".to_owned())),
            (Some("c1".to_owned()), Some("c3".to_owned())),
        ],
        "intermediate context c2 must be skipped"
    );
    assert_eq!(reconciling_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        context_changed_count.load(Ordering::SeqCst),
        1,
        "must emit single ContextChanged at settlement"
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);

    let static_client = static_api.client();
    assert_eq!(static_client.string_value("welcome", "def"), "hello-c3");
}

// Direct Serde struct deserialization from Value (Value::Null, arrays, nested objects)
#[tokio::test]
async fn direct_serde_object_deserialization_without_json_roundtrip() {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CheckoutConfig {
        max_retries: u16,
        enabled: bool,
        banner: Option<String>,
        allowed_regions: Vec<String>,
        nested: NestedLimits,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct NestedLimits {
        rate_per_sec: f64,
    }

    let mut nested = BTreeMap::new();
    nested.insert("rate_per_sec".to_owned(), Value::float(12.5));

    let mut root = BTreeMap::new();
    root.insert("maxRetries".to_owned(), Value::int(4));
    root.insert("enabled".to_owned(), Value::bool(true));
    root.insert("banner".to_owned(), Value::Null);
    root.insert(
        "allowedRegions".to_owned(),
        Value::array(vec![Value::string("us"), Value::string("eu")]),
    );
    root.insert("nested".to_owned(), Value::Object(nested));

    let api = OpenFeature::new();

    let default_cfg = CheckoutConfig {
        max_retries: 1,
        enabled: false,
        banner: Some("fallback".to_owned()),
        allowed_regions: vec![],
        nested: NestedLimits { rate_per_sec: 1.0 },
    };
    let noop_details = api
        .client()
        .object_details("cfg", default_cfg.clone(), &context!());
    assert_eq!(noop_details.value, default_cfg);
    assert_eq!(noop_details.reason, EvaluationReason::Default);
    assert!(!noop_details.is_error());

    let provider = InMemoryProvider::new([
        ("cfg", InMemoryFlag::static_value("v1", Value::Object(root))),
        ("null-flag", InMemoryFlag::static_value("nil", Value::Null)),
        (
            "list-flag",
            InMemoryFlag::static_value(
                "arr",
                Value::array(vec![Value::int(10), Value::int(20), Value::int(30)]),
            ),
        ),
        ("bad-flag", InMemoryFlag::bool_flag(true)),
    ]);
    api.set_provider_and_wait(provider).await.unwrap();
    let client = api.client();

    let cfg = client.object_value("cfg", default_cfg.clone(), &context!());
    assert_eq!(
        cfg,
        CheckoutConfig {
            max_retries: 4,
            enabled: true,
            banner: None,
            allowed_regions: vec!["us".to_owned(), "eu".to_owned()],
            nested: NestedLimits { rate_per_sec: 12.5 },
        }
    );

    let opt_res: EvaluationDetails<Option<CheckoutConfig>> =
        client.object_details("null-flag", Some(default_cfg.clone()), &context!());
    assert_eq!(opt_res.value, None);
    assert!(!opt_res.is_error());

    let arr_res: Vec<i32> = client.object_value("list-flag", vec![], &context!());
    assert_eq!(arr_res, vec![10, 20, 30]);

    let async_cfg = client
        .object_value_async("cfg", default_cfg.clone(), &context!())
        .await;
    assert_eq!(async_cfg.max_retries, 4);

    let bad = client.object_details("bad-flag", default_cfg.clone(), &context!());
    assert_eq!(bad.value, default_cfg);
    assert_eq!(bad.reason, EvaluationReason::Error);
    assert_eq!(bad.error_code, Some(EvaluationErrorCode::TypeMismatch));

    let now_ts = Timestamp::from(SystemClock.system_time());
    assert_eq!(
        Timestamp::parse_rfc3339(&now_ts.to_rfc3339()).unwrap(),
        now_ts
    );
    assert_eq!(FlagType::Object.to_string(), "object");
}

// MUST-FIX 1: Dropping/cancelling `set_context` mid-reconciliation never hangs;
// panicking `on_context_changed` recovers cleanly without wedging state.
#[tokio::test]
async fn must_fix_1_dropped_and_panicking_static_set_context_never_hangs() {
    let static_api = StaticOpenFeature::new();

    let entered_first = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let entered_c = Arc::clone(&entered_first);
    let release_c = Arc::clone(&release_first);
    let should_panic = Arc::new(AtomicBool::new(false));
    let panic_flag = Arc::clone(&should_panic);

    let provider = InMemoryProvider::new([(
        "mode",
        InMemoryFlag::new([("after", "recovered"), ("def", "default")], "def")
            .with_variant_evaluator(|ctx| {
                if ctx.targeting_key() == Some("after-panic") {
                    Some("after")
                } else {
                    Some("def")
                }
            }),
    )])
    .with_on_context_changed(move |_old, new_ctx| {
        let entered = Arc::clone(&entered_c);
        let release = Arc::clone(&release_c);
        let do_panic = Arc::clone(&panic_flag);
        async move {
            if new_ctx.targeting_key() == Some("dropped-caller") {
                entered.notify_one();
                release.notified().await;
            } else if do_panic.load(Ordering::SeqCst) {
                panic!("simulated on_context_changed panic");
            }
            Ok(())
        }
    });

    static_api.set_provider_and_wait(provider).await.unwrap();

    // Start set_context, wait until background driver enters on_context_changed, then DROP caller future!
    {
        let mut fut =
            std::pin::pin!(static_api.set_context(context!(targeting_key: "dropped-caller")));
        tokio::select! {
            biased;
            res = &mut fut => panic!("should still be blocked: {res:?}"),
            () = entered_first.notified() => {}
        }
        // `fut` is dropped here while reconciliation is mid-flight.
    }

    // Release blocked reconciliation; background driver must finish cleanly!
    release_first.notify_one();

    // Subsequent set_context must NOT hang and must complete cleanly.
    static_api
        .set_context(context!(targeting_key: "second"))
        .await
        .unwrap();
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
    assert_eq!(static_api.context().targeting_key(), Some("second"));

    // Now trigger a panic inside on_context_changed -> must return Err(General), set Error status,
    // and NOT wedge ReconcileState!
    should_panic.store(true, Ordering::SeqCst);
    let panic_err = static_api
        .set_context(context!(targeting_key: "boom"))
        .await
        .unwrap_err();
    assert_eq!(panic_err.code, EvaluationErrorCode::General);
    assert_eq!(static_api.provider_status(), ProviderStatus::Error);

    // Subsequent non-panicking set_context recovers cleanly back to Ready!
    should_panic.store(false, Ordering::SeqCst);
    static_api
        .set_context(context!(targeting_key: "after-panic"))
        .await
        .unwrap();
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
    assert_eq!(
        static_api.client().string_value("mode", "fallback"),
        "recovered"
    );
}

// MUST-FIX 2: Per-provider reconciliation status isolation and NoOp/Fatal/NotReady skipping.
#[tokio::test]
async fn must_fix_2_reconciliation_per_provider_status_skips_noop_fatal_and_not_ready() {
    let static_api = StaticOpenFeature::new();

    // Default provider remains NoOpProvider.
    let noop_reconciling = Arc::new(AtomicUsize::new(0));
    let noop_rec_c = Arc::clone(&noop_reconciling);
    let _noop_sub = static_api
        .client()
        .on(ProviderEvent::Reconciling, move |_| {
            noop_rec_c.fetch_add(1, Ordering::SeqCst);
        });

    let fatal_calls = Arc::new(AtomicUsize::new(0));
    let fatal_calls_c = Arc::clone(&fatal_calls);
    let not_ready_calls = Arc::new(AtomicUsize::new(0));
    let nr_calls_c = Arc::clone(&not_ready_calls);

    let fatal_provider = InMemoryProvider::default()
        .with_name("FatalProv")
        .with_initial_status(ProviderStatus::Fatal)
        .with_on_context_changed(move |_, _| {
            let c = Arc::clone(&fatal_calls_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });

    let not_ready_provider = InMemoryProvider::default()
        .with_name("NotReadyProv")
        .with_initial_status(ProviderStatus::NotReady)
        .with_on_context_changed(move |_, _| {
            let c = Arc::clone(&nr_calls_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });

    let healthy_provider = InMemoryProvider::default()
        .with_name("HealthyProv")
        .with_on_context_changed(|_, _| async { Ok(()) });

    let failing_provider = InMemoryProvider::default()
        .with_name("FailingProv")
        .with_on_context_changed(|_, _| async {
            Err(EvaluationError::general("failing domain error"))
        });

    static_api
        .set_domain_provider_and_wait("fatal", fatal_provider)
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait("not_ready", not_ready_provider)
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait("healthy", healthy_provider)
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait("failing", failing_provider)
        .await
        .unwrap();

    let healthy_client = static_api.named_client("healthy");
    let failing_client = static_api.named_client("failing");
    let fatal_client = static_api.named_client("fatal");
    let nr_client = static_api.named_client("not_ready");

    let healthy_ctx_changed = Arc::new(AtomicUsize::new(0));
    let hcc = Arc::clone(&healthy_ctx_changed);
    let _h_sub = healthy_client.on(ProviderEvent::ContextChanged, move |_| {
        hcc.fetch_add(1, Ordering::SeqCst);
    });

    let res = static_api
        .set_context(context!(targeting_key: "ctx-per-provider"))
        .await;
    assert_eq!(res.unwrap_err().code, EvaluationErrorCode::General);

    // NoOp never emitted Reconciling and remains Ready
    assert_eq!(noop_reconciling.load(Ordering::SeqCst), 0);
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);

    // Fatal and NotReady were completely untouched
    assert_eq!(fatal_calls.load(Ordering::SeqCst), 0);
    assert_eq!(not_ready_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fatal_client.provider_status(), ProviderStatus::Fatal);
    assert_eq!(nr_client.provider_status(), ProviderStatus::NotReady);

    // Healthy domain is Ready (not tainted by failing domain!), Failing domain is Error
    assert_eq!(healthy_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(healthy_ctx_changed.load(Ordering::SeqCst), 1);
    assert_eq!(failing_client.provider_status(), ProviderStatus::Error);
}

// MUST-FIX 2b: A provider bound mid-reconciliation gets caught up with the new context
// before settlement completes.
#[tokio::test]
async fn must_fix_2_mid_reconciliation_binding_is_caught_up_before_settlement() {
    let static_api = StaticOpenFeature::new();

    let primary_entered = Arc::new(Notify::new());
    let release_primary = Arc::new(Notify::new());
    let entered_c = Arc::clone(&primary_entered);
    let release_c = Arc::clone(&release_primary);

    let primary = InMemoryProvider::default()
        .with_name("PrimaryProv")
        .with_on_context_changed(move |_, _| {
            let entered = Arc::clone(&entered_c);
            let release = Arc::clone(&release_c);
            async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            }
        });
    static_api
        .set_domain_provider_and_wait("primary", primary)
        .await
        .unwrap();

    let api_task = static_api.clone();
    let reconcile_handle = tasks::spawn(async move {
        api_task
            .set_context(context!(targeting_key: "ctx-catchup"))
            .await
    })
    .unwrap();

    primary_entered.notified().await;

    let late_seen = Arc::new(Mutex::new(Vec::new()));
    let late_seen_c = Arc::clone(&late_seen);
    let late_provider = InMemoryProvider::default()
        .with_name("LateProv")
        .with_on_context_changed(move |_, new_ctx| {
            let log = Arc::clone(&late_seen_c);
            async move {
                log.lock()
                    .unwrap()
                    .push(new_ctx.targeting_key().map(str::to_owned));
                Ok(())
            }
        });
    static_api
        .set_domain_provider_and_wait("late", late_provider)
        .await
        .unwrap();

    release_primary.notify_one();
    reconcile_handle.await.unwrap().unwrap();

    assert_eq!(
        *late_seen.lock().unwrap(),
        vec![Some("ctx-catchup".to_owned())]
    );
    assert_eq!(
        static_api.named_client("late").provider_status(),
        ProviderStatus::Ready
    );
}

// MUST-FIX 3: Dropping `set_provider_and_wait` mid-init still completes init & old shutdown;
// panicking `initialize` transitions provider out of NotReady to Error.
#[tokio::test]
async fn must_fix_3_dropped_init_wait_completes_and_panicking_init_becomes_error() {
    let api = OpenFeature::new();

    let old_shutdown_done = Arc::new(Notify::new());
    let old_sd_count = Arc::new(AtomicUsize::new(0));
    let old_sd_done_c = Arc::clone(&old_shutdown_done);
    let old_sd_count_c = Arc::clone(&old_sd_count);

    let old_provider = InMemoryProvider::default()
        .with_name("OldProv")
        .with_on_shutdown(move || {
            let done = Arc::clone(&old_sd_done_c);
            let cnt = Arc::clone(&old_sd_count_c);
            async move {
                cnt.fetch_add(1, Ordering::SeqCst);
                done.notify_one();
            }
        });
    api.set_provider_and_wait(old_provider).await.unwrap();

    let init_started = Arc::new(Notify::new());
    let release_init = Arc::new(Notify::new());
    let init_started_c = Arc::clone(&init_started);
    let release_init_c = Arc::clone(&release_init);

    let new_provider = InMemoryProvider::new([("k", InMemoryFlag::bool_flag(true))])
        .with_name("NewAsyncProv")
        .with_on_initialize(move |_| {
            let started = Arc::clone(&init_started_c);
            let release = Arc::clone(&release_init_c);
            async move {
                started.notify_one();
                release.notified().await;
                Ok(())
            }
        });

    let mut ready_stream = api.event_stream(ProviderEvent::Ready);
    // Drain sticky Ready from OldProv
    let _ = ready_stream.next().await;

    // Start set_provider_and_wait, wait until init starts, then DROP the future!
    {
        let mut wait_fut = std::pin::pin!(api.set_provider_and_wait(new_provider));
        tokio::select! {
            biased;
            res = &mut wait_fut => panic!("init should still be waiting: {res:?}"),
            () = init_started.notified() => {}
        }
    }

    assert_eq!(api.provider_status(), ProviderStatus::NotReady);
    release_init.notify_one();

    // Even though caller dropped set_provider_and_wait, background init finishes Ready
    // and old provider shutdown runs!
    let ev = ready_stream.next().await.unwrap();
    assert_eq!(ev.provider_name.as_ref(), "NewAsyncProv");
    assert_eq!(api.provider_status(), ProviderStatus::Ready);

    if old_sd_count.load(Ordering::SeqCst) == 0 {
        old_shutdown_done.notified().await;
    }
    assert_eq!(old_sd_count.load(Ordering::SeqCst), 1);

    // Panicking initialize transitions out of NotReady to Error (not stuck NotReady!)
    let mut err_stream = api.event_stream(ProviderEvent::Error);
    let panic_provider = InMemoryProvider::default()
        .with_name("PanicInitProv")
        .with_on_initialize(|_| async {
            panic!("simulated initialize panic");
        });
    let init_err = api.set_provider_and_wait(panic_provider).await.unwrap_err();
    assert_eq!(init_err.code, EvaluationErrorCode::General);
    assert_eq!(api.provider_status(), ProviderStatus::Error);
    let err_ev = err_stream.next().await.unwrap();
    assert_eq!(err_ev.provider_name.as_ref(), "PanicInitProv");
    assert_eq!(err_ev.error_code, Some(EvaluationErrorCode::General));
}

// MUST-FIX 4: Calling `set_provider` outside a Tokio runtime (sync test!) never panics,
// transitions to Error, and emits an Error event.
#[test]
fn must_fix_4_set_provider_outside_tokio_runtime_transitions_to_error_without_panicking() {
    let api = OpenFeature::new();

    // First bind a provider with async shutdown so replacing it also exercises no-runtime shutdown log path.
    api.set_provider(
        InMemoryProvider::default()
            .with_name("SyncOldProv")
            .with_on_shutdown(|| async {}),
    );
    assert_eq!(api.provider_status(), ProviderStatus::Ready);

    let errors: Arc<Mutex<Vec<EventDetails>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_c = Arc::clone(&errors);
    let _sub = api.on(ProviderEvent::Error, move |details| {
        errors_c.lock().unwrap().push(details.clone());
    });

    // Replace with async-init provider OUTSIDE any Tokio runtime.
    api.set_provider(
        InMemoryProvider::default()
            .with_name("NoRuntimeAsyncProv")
            .with_on_initialize(|_| async { Ok(()) }),
    );

    assert_eq!(api.provider_status(), ProviderStatus::Error);
    let recorded = errors.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].provider_name.as_ref(), "NoRuntimeAsyncProv");
    assert_eq!(
        recorded[0].error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );
    assert!(
        recorded[0]
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Tokio runtime"))
    );
}

// MUST-FIX 5 (OF-2.4.2): Binding the same Arc<InMemoryProvider> (with async initialize!)
// to two domains calls `initialize` EXACTLY ONCE and propagates true status (in-flight
// NotReady -> Ready and already-Fatal) to both domains.
#[tokio::test]
async fn must_fix_5_shared_provider_initializes_once_and_propagates_status() {
    // Part A: In-flight NotReady -> Ready shared across two domains
    let api = OpenFeature::new();
    let init_calls = Arc::new(AtomicUsize::new(0));
    let init_started = Arc::new(Notify::new());
    let release_init = Arc::new(Notify::new());
    let calls_c = Arc::clone(&init_calls);
    let started_c = Arc::clone(&init_started);
    let release_c = Arc::clone(&release_init);

    let shared = Arc::new(
        InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))])
            .with_name("SharedAsyncProv")
            .with_on_initialize(move |_| {
                let calls = Arc::clone(&calls_c);
                let started = Arc::clone(&started_c);
                let release = Arc::clone(&release_c);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    Ok(())
                }
            }),
    );

    let api_a = api.clone();
    let shared_a = Arc::clone(&shared);
    let h_a = tasks::spawn(async move { api_a.set_domain_provider_and_wait("a", shared_a).await })
        .unwrap();

    init_started.notified().await;
    assert_eq!(api.domain_provider_status("a"), ProviderStatus::NotReady);

    // Bind the exact same provider instance to domain "b" while init is STILL running!
    let api_b = api.clone();
    let shared_b = Arc::clone(&shared);
    let h_b = tasks::spawn(async move { api_b.set_domain_provider_and_wait("b", shared_b).await })
        .unwrap();

    // Yield until domain "b" is bound (must also observe NotReady while init is in flight).
    while api.domain_provider_metadata("b").name() != "SharedAsyncProv" {
        tokio::task::yield_now().await;
    }
    assert_eq!(api.domain_provider_status("b"), ProviderStatus::NotReady);

    release_init.notify_one();
    h_a.await.unwrap().unwrap();
    h_b.await.unwrap().unwrap();

    assert_eq!(
        init_calls.load(Ordering::SeqCst),
        1,
        "shared provider instance must be initialized exactly once"
    );
    assert_eq!(api.domain_provider_status("a"), ProviderStatus::Ready);
    assert_eq!(api.domain_provider_status("b"), ProviderStatus::Ready);

    // Part B: Already-Fatal shared provider must NOT re-initialize and must propagate Fatal
    let fatal_init_calls = Arc::new(AtomicUsize::new(0));
    let fic = Arc::clone(&fatal_init_calls);
    let fatal_shared = Arc::new(
        InMemoryProvider::default()
            .with_name("SharedFatalProv")
            .with_on_initialize(move |_| {
                let c = Arc::clone(&fic);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err(EvaluationError::provider_fatal("bad api key"))
                }
            }),
    );

    let err = api
        .set_domain_provider_and_wait("fatal_a", Arc::clone(&fatal_shared))
        .await
        .unwrap_err();
    assert_eq!(err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(api.domain_provider_status("fatal_a"), ProviderStatus::Fatal);

    // Bind same Fatal provider to "fatal_b" -> must NOT call initialize again & must be Fatal!
    api.set_domain_provider_and_wait("fatal_b", Arc::clone(&fatal_shared))
        .await
        .unwrap();
    assert_eq!(fatal_init_calls.load(Ordering::SeqCst), 1);
    assert_eq!(api.domain_provider_status("fatal_b"), ProviderStatus::Fatal);
}

// Redaction canary: Debug on EvaluationContext, ContextView, and HookContext MUST NEVER
// leak raw targeting keys or attribute values.
#[test]
fn redaction_canary_debug_never_leaks_context_or_hook_context_secrets() {
    const SECRET_TK: &str = "CANARY_TARGETING_KEY_9f8a";
    const SECRET_KEY: &str = "CANARY_ATTR_KEY_3c1d";
    const SECRET_VAL: &str = "CANARY_SECRET_VALUE_7b2e";
    const SECRET_DEFAULT: &str = "CANARY_DEFAULT_VALUE_5e4d";
    const SECRET_HINT_KEY: &str = "CANARY_HINT_KEY_8a1b";
    const SECRET_HINT_VAL: &str = "CANARY_HINT_VALUE_2f9c";

    let ctx = context!(
        targeting_key: SECRET_TK,
        SECRET_KEY => SECRET_VAL,
        "tier" => "enterprise",
    );
    let view = ctx.as_view();
    let default_val = Value::string(SECRET_DEFAULT);
    let client_meta = cloudflare_flagship::openfeature::ClientMetadata::new(None);
    let prov_meta = ProviderMetadata::new("TestProv");
    let hook_data = HookData::new();
    let hook_ctx = HookContext::new(
        "secret-flag",
        FlagType::String,
        &default_val,
        &client_meta,
        &prov_meta,
        view,
        &hook_data,
    );
    let hints = HookHints::empty().with(SECRET_HINT_KEY, SECRET_HINT_VAL);

    for rendered in [
        format!("{ctx:?}"),
        format!("{view:?}"),
        format!("{hook_ctx:?}"),
    ] {
        assert!(
            !rendered.contains(SECRET_TK),
            "Debug output leaked targeting key: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_KEY),
            "Debug output leaked attribute key: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_VAL),
            "Debug output leaked attribute value: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_DEFAULT),
            "Debug output leaked HookContext default_value: {rendered}"
        );
        assert!(
            rendered.contains("has_targeting_key: true"),
            "Debug output should include has_targeting_key: {rendered}"
        );
        assert!(
            rendered.contains("field_count: 2"),
            "Debug output should include field_count: {rendered}"
        );
    }

    let rendered_hints = format!("{hints:?}");
    assert!(
        !rendered_hints.contains(SECRET_HINT_KEY),
        "HookHints Debug leaked hint key: {rendered_hints}"
    );
    assert!(
        !rendered_hints.contains(SECRET_HINT_VAL),
        "HookHints Debug leaked hint value: {rendered_hints}"
    );
    assert!(
        rendered_hints.contains("len: 1"),
        "HookHints Debug should report entry count: {rendered_hints}"
    );
}

// Compile-time Send assertion on all async evaluation and lifecycle futures.
#[test]
fn compile_time_send_assertions_on_async_futures() {
    fn assert_send<F: Future + Send>(_: &F) {}

    let api = OpenFeature::new();
    let client = api.client();
    let ctx = context!(targeting_key: "u-1");
    let opts = EvaluationOptions::new();

    assert_send(&client.bool_value_async("f", false, &ctx));
    assert_send(&client.bool_value_with_options_async("f", false, &ctx, &opts));
    assert_send(&client.bool_details_async("f", false, &ctx));
    assert_send(&client.bool_details_with_options_async("f", false, &ctx, &opts));
    assert_send(&client.string_value_async("f", "d", &ctx));
    assert_send(&client.string_value_with_options_async("f", "d", &ctx, &opts));
    assert_send(&client.string_details_async("f", "d", &ctx));
    assert_send(&client.string_details_with_options_async("f", "d", &ctx, &opts));
    assert_send(&client.int_value_async("f", 0, &ctx));
    assert_send(&client.int_value_with_options_async("f", 0, &ctx, &opts));
    assert_send(&client.int_details_async("f", 0, &ctx));
    assert_send(&client.int_details_with_options_async("f", 0, &ctx, &opts));
    assert_send(&client.float_value_async("f", 0.0, &ctx));
    assert_send(&client.float_value_with_options_async("f", 0.0, &ctx, &opts));
    assert_send(&client.float_details_async("f", 0.0, &ctx));
    assert_send(&client.float_details_with_options_async("f", 0.0, &ctx, &opts));
    assert_send(&client.value_async("f", Value::Null, &ctx));
    assert_send(&client.value_with_options_async("f", Value::Null, &ctx, &opts));
    assert_send(&client.value_details_async("f", Value::Null, &ctx));
    assert_send(&client.value_details_with_options_async("f", Value::Null, &ctx, &opts));
    assert_send(&client.object_value_async::<Vec<i32>>("f", vec![], &ctx));
    assert_send(&client.object_value_with_options_async::<Vec<i32>>("f", vec![], &ctx, &opts));
    assert_send(&client.object_details_async::<Vec<i32>>("f", vec![], &ctx));
    assert_send(&client.object_details_with_options_async::<Vec<i32>>("f", vec![], &ctx, &opts));
    assert_send(&api.set_provider_and_wait(NoOpProvider::new()));
    assert_send(&api.set_domain_provider_and_wait("d", NoOpProvider::new()));
    assert_send(&api.shutdown());

    let static_api = StaticOpenFeature::new();
    let static_client = static_api.client();
    assert_send(&static_api.set_context(context!(targeting_key: "s")));
    assert_send(&static_api.set_domain_context("billing", context!(targeting_key: "b")));
    assert_send(&static_api.remove_domain_context("billing"));
    assert_send(&static_api.shutdown());
    assert_send(&static_client.bool_value_async("f", false));
    assert_send(&static_client.bool_value_with_options_async("f", false, &opts));
    assert_send(&static_client.bool_details_with_options_async("f", false, &opts));
    assert_send(&static_client.string_value_with_options_async("f", "d", &opts));
    assert_send(&static_client.string_details_with_options_async("f", "d", &opts));
    assert_send(&static_client.int_value_with_options_async("f", 0, &opts));
    assert_send(&static_client.int_details_with_options_async("f", 0, &opts));
    assert_send(&static_client.float_value_with_options_async("f", 0.0, &opts));
    assert_send(&static_client.float_details_with_options_async("f", 0.0, &opts));
    assert_send(&static_client.value_with_options_async("f", Value::Null, &opts));
    assert_send(&static_client.value_details_with_options_async("f", Value::Null, &opts));
    assert_send(&static_client.object_value_with_options_async::<Vec<i32>>("f", vec![], &opts));
    assert_send(&static_client.object_details_with_options_async::<Vec<i32>>("f", vec![], &opts));

    let mut stream = api.event_stream(ProviderEvent::Ready);
    assert_send(&stream.next());
}

// Bounded EventStream backpressure, Resolution::Pending sync rejection, duplicate Ready suppression,
// and clean shutdown cancellation of stuck background tasks.
#[tokio::test]
async fn should_fix_bounded_stream_pending_resolution_no_dup_ready_and_clean_shutdown() {
    // 1. Bounded EventStream drops excess events and tracks lagged_count()
    let api = OpenFeature::new();
    let provider = Arc::new(InMemoryProvider::new([(
        "k",
        InMemoryFlag::bool_flag(false),
    )]));
    api.set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();

    let mut stream = api.event_stream(ProviderEvent::ConfigurationChanged);
    let overflow = 10_usize;
    for i in 0..(EVENT_STREAM_CAPACITY + overflow) {
        provider.put_flags([(
            "k",
            InMemoryFlag::static_value("v", i64::try_from(i).unwrap()),
        )]);
    }
    assert_eq!(stream.lagged_count(), u64::try_from(overflow).unwrap());

    let mut received = 0_usize;
    while stream.try_next().is_some() {
        received += 1;
    }
    assert_eq!(received, EVENT_STREAM_CAPACITY);

    // 2. Resolution::Pending rejects sync into_ready() cleanly and resolves asynchronously
    let sync_attempt: Resolution<bool> =
        Resolution::Pending(Box::pin(async { Ok(ResolutionDetails::new(true)) }));
    let err = sync_attempt.into_ready().unwrap_err();
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert!(
        err.message
            .as_deref()
            .is_some_and(|m| m.contains("async provider cannot be resolved synchronously"))
    );

    let async_resolution: Resolution<bool> =
        Resolution::Pending(Box::pin(async { Ok(ResolutionDetails::new(true)) }));
    assert!(async_resolution.resolve().await.unwrap().value);

    // 3. Provider emitting Ready during initialize must NOT cause duplicate Ready events
    let dup_api = OpenFeature::new();
    let ready_count = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&ready_count);
    let _sub = dup_api.on(ProviderEvent::Ready, move |d| {
        if d.provider_name.as_ref() == "SelfReadyProv" {
            rc.fetch_add(1, Ordering::SeqCst);
        }
    });

    let holder: Arc<Mutex<Option<Arc<InMemoryProvider>>>> = Arc::new(Mutex::new(None));
    let holder_c = Arc::clone(&holder);
    let self_ready = Arc::new(
        InMemoryProvider::default()
            .with_name("SelfReadyProv")
            .with_on_initialize(move |_| {
                let h = Arc::clone(&holder_c);
                async move {
                    if let Some(p) = h.lock().unwrap().as_ref() {
                        p.set_status(ProviderStatus::Ready, None, None);
                    }
                    Ok(())
                }
            }),
    );
    *holder.lock().unwrap() = Some(Arc::clone(&self_ready));
    dup_api
        .set_provider_and_wait(Arc::clone(&self_ready))
        .await
        .unwrap();
    assert_eq!(
        ready_count.load(Ordering::SeqCst),
        1,
        "provider emitting Ready during initialize must not emit duplicate Ready"
    );

    // 4. OpenFeature::shutdown() cancels stuck in-flight init & reconciliation cleanly without hanging
    let stuck_api = StaticOpenFeature::new();
    let init_started = Arc::new(Notify::new());
    let init_started_c = Arc::clone(&init_started);
    let stuck_init = InMemoryProvider::default()
        .with_name("StuckInit")
        .with_on_initialize(move |_| {
            let s = Arc::clone(&init_started_c);
            async move {
                s.notify_one();
                std::future::pending::<Result<(), EvaluationError>>().await
            }
        });
    stuck_api.set_provider(stuck_init);
    init_started.notified().await;
    stuck_api.shutdown().await;
    assert_eq!(stuck_api.provider_metadata().name(), "No-op Provider");
}

// Re-review Must-Fix 1a: `set_provider(async)` -> `set_context(user_ctx).await` -> release init ->
// catch-up `on_context_changed({}, user_ctx)` runs automatically and provider finishes `Ready`.
#[tokio::test]
async fn initializing_provider_catches_up_on_settled_context_change_after_init() {
    let static_api = StaticOpenFeature::new();

    let init_started = Arc::new(Notify::new());
    let release_init = Arc::new(Notify::new());
    let init_started_c = Arc::clone(&init_started);
    let release_init_c = Arc::clone(&release_init);

    let transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let transitions_c = Arc::clone(&transitions);

    let event_order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_r = Arc::clone(&event_order);
    let ev_rec = Arc::clone(&event_order);
    let ev_cc = Arc::clone(&event_order);

    let _sub_ready = static_api.on(ProviderEvent::Ready, move |d| {
        if d.provider_name.as_ref() == "AsyncCatchUpProv" {
            ev_r.lock().unwrap().push("Ready");
        }
    });
    let _sub_rec = static_api.on(ProviderEvent::Reconciling, move |d| {
        if d.provider_name.as_ref() == "AsyncCatchUpProv" {
            ev_rec.lock().unwrap().push("Reconciling");
        }
    });
    let _sub_cc = static_api.on(ProviderEvent::ContextChanged, move |d| {
        if d.provider_name.as_ref() == "AsyncCatchUpProv" {
            ev_cc.lock().unwrap().push("ContextChanged");
        }
    });
    let mut ctx_changed_stream = static_api.event_stream(ProviderEvent::ContextChanged);

    let provider = InMemoryProvider::new([(
        "greeting",
        InMemoryFlag::new([("user", "hi-user"), ("anon", "hi-anon")], "anon")
            .with_variant_evaluator(|ctx| {
                if ctx.targeting_key() == Some("user-42") {
                    Some("user")
                } else {
                    Some("anon")
                }
            }),
    )])
    .with_name("AsyncCatchUpProv")
    .with_on_initialize(move |init_ctx| {
        let started = Arc::clone(&init_started_c);
        let release = Arc::clone(&release_init_c);
        async move {
            assert_eq!(init_ctx.targeting_key(), None);
            started.notify_one();
            release.notified().await;
            Ok(())
        }
    })
    .with_on_context_changed(move |old_ctx, new_ctx| {
        let log = Arc::clone(&transitions_c);
        async move {
            log.lock().unwrap().push((
                old_ctx.targeting_key().map(str::to_owned),
                new_ctx.targeting_key().map(str::to_owned),
            ));
            Ok(())
        }
    });

    static_api.set_provider(provider);
    init_started.notified().await;
    assert_eq!(static_api.provider_status(), ProviderStatus::NotReady);

    // Context settles while provider is still `NotReady`.
    static_api
        .set_context(context!(targeting_key: "user-42"))
        .await
        .unwrap();
    assert_eq!(static_api.provider_status(), ProviderStatus::NotReady);
    assert!(transitions.lock().unwrap().is_empty());

    // Release initialization -> provider emits Ready, then catches up via Reconciling ->
    // `on_context_changed({}, user-42)` -> Ready + ContextChanged!
    release_init.notify_one();

    let cc_event = ctx_changed_stream.next().await.unwrap();
    assert_eq!(cc_event.provider_name.as_ref(), "AsyncCatchUpProv");
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
    assert_eq!(
        *transitions.lock().unwrap(),
        vec![(None, Some("user-42".to_owned()))]
    );
    assert_eq!(
        *event_order.lock().unwrap(),
        vec!["Ready", "Reconciling", "ContextChanged"]
    );
    assert_eq!(
        static_api.client().string_value("greeting", "fallback"),
        "hi-user"
    );
}

// Re-review Must-Fix 1b: Provider bound mid-reconciliation whose async `initialize` completes
// AFTER settlement automatically runs catch-up `on_context_changed(old, new)`.
#[tokio::test]
async fn mid_reconciliation_async_provider_finishing_after_settlement_catches_up() {
    let static_api = StaticOpenFeature::new();

    // Establish an initial committed context so we verify exact `(old, new)` propagation.
    let primary_entered = Arc::new(Notify::new());
    let release_primary = Arc::new(Notify::new());
    let primary_entered_c = Arc::clone(&primary_entered);
    let release_primary_c = Arc::clone(&release_primary);
    let block_on_ctx = Arc::new(AtomicBool::new(false));
    let block_on_ctx_c = Arc::clone(&block_on_ctx);

    let primary = InMemoryProvider::default()
        .with_name("PrimaryDomainProv")
        .with_on_context_changed(move |_, _| {
            let entered = Arc::clone(&primary_entered_c);
            let release = Arc::clone(&release_primary_c);
            let should_block = Arc::clone(&block_on_ctx_c);
            async move {
                if should_block.load(Ordering::SeqCst) {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(())
            }
        });
    static_api
        .set_domain_provider_and_wait("primary", primary)
        .await
        .unwrap();

    static_api
        .set_context(context!(targeting_key: "ctx-initial"))
        .await
        .unwrap();

    // Start a second reconciliation (`ctx-initial` -> `ctx-next`) that pauses in `primary`.
    block_on_ctx.store(true, Ordering::SeqCst);
    let api_task = static_api.clone();
    let reconcile_handle = tasks::spawn(async move {
        api_task
            .set_context(context!(targeting_key: "ctx-next"))
            .await
    })
    .unwrap();
    primary_entered.notified().await;

    // Bind an async-initializing provider mid-reconciliation.
    let late_init_started = Arc::new(Notify::new());
    let release_late_init = Arc::new(Notify::new());
    let late_started_c = Arc::clone(&late_init_started);
    let late_release_c = Arc::clone(&release_late_init);
    let late_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let late_transitions_c = Arc::clone(&late_transitions);

    let late_provider = InMemoryProvider::default()
        .with_name("LateAsyncProv")
        .with_on_initialize(move |init_ctx| {
            let started = Arc::clone(&late_started_c);
            let release = Arc::clone(&late_release_c);
            async move {
                assert_eq!(init_ctx.targeting_key(), Some("ctx-initial"));
                started.notify_one();
                release.notified().await;
                Ok(())
            }
        })
        .with_on_context_changed(move |old_ctx, new_ctx| {
            let log = Arc::clone(&late_transitions_c);
            async move {
                log.lock().unwrap().push((
                    old_ctx.targeting_key().map(str::to_owned),
                    new_ctx.targeting_key().map(str::to_owned),
                ));
                Ok(())
            }
        });

    static_api.set_domain_provider("late", late_provider);
    late_init_started.notified().await;
    assert_eq!(
        static_api.named_client("late").provider_status(),
        ProviderStatus::NotReady
    );

    let mut late_cc_stream = static_api
        .named_client("late")
        .event_stream(ProviderEvent::ContextChanged);

    // Let `set_context("ctx-next")` settle BEFORE `LateAsyncProv` finishes initializing.
    release_primary.notify_one();
    reconcile_handle.await.unwrap().unwrap();
    assert_eq!(static_api.context().targeting_key(), Some("ctx-next"));
    assert_eq!(
        static_api.named_client("late").provider_status(),
        ProviderStatus::NotReady
    );
    assert!(late_transitions.lock().unwrap().is_empty());

    // Now finish `LateAsyncProv::initialize` -> catch-up `on_context_changed("ctx-initial", "ctx-next")` runs!
    release_late_init.notify_one();
    let ev = late_cc_stream.next().await.unwrap();
    assert_eq!(ev.provider_name.as_ref(), "LateAsyncProv");
    assert_eq!(
        static_api.named_client("late").provider_status(),
        ProviderStatus::Ready
    );
    assert_eq!(
        *late_transitions.lock().unwrap(),
        vec![(Some("ctx-initial".to_owned()), Some("ctx-next".to_owned()))]
    );
}

// Re-review Should-Fix 3: An init-failed `Error` provider is NOT called with `on_context_changed`
// and does NOT skip to `Ready` on subsequent `set_context` calls.
#[tokio::test]
async fn init_failed_error_provider_is_never_reconciled_or_promoted_to_ready() {
    let static_api = StaticOpenFeature::new();

    let reconcile_calls = Arc::new(AtomicUsize::new(0));
    let reconcile_calls_c = Arc::clone(&reconcile_calls);

    let init_failed_provider = InMemoryProvider::default()
        .with_name("InitFailedErrorProv")
        .with_on_initialize(|_| async { Err(EvaluationError::general("init boom")) })
        .with_on_context_changed(move |_, _| {
            let calls = Arc::clone(&reconcile_calls_c);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });

    let err = static_api
        .set_provider_and_wait(init_failed_provider)
        .await
        .unwrap_err();
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(static_api.provider_status(), ProviderStatus::Error);

    // Subsequent `set_context` must NOT call `on_context_changed` or promote the provider to Ready.
    static_api
        .set_context(context!(targeting_key: "u-after-init-fail"))
        .await
        .unwrap();
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 0);
    assert_eq!(static_api.provider_status(), ProviderStatus::Error);
}

// Re-review Should-Fix 2: Hung `on_context_changed` times out cleanly via `reconcile_timeout`
// without wedging other domains or subsequent `set_context` calls (and hung `shutdown` times out).
#[tokio::test(start_paused = true)]
async fn hung_reconciliation_and_shutdown_time_out_cleanly_without_wedging() {
    let static_api = StaticOpenFeature::new()
        .with_reconcile_timeout(Duration::from_secs(2))
        .with_shutdown_timeout(Duration::from_secs(1));
    assert_eq!(static_api.reconcile_timeout(), Duration::from_secs(2));
    assert_eq!(static_api.shutdown_timeout(), Duration::from_secs(1));

    let hang_enabled = Arc::new(AtomicBool::new(true));
    let hang_enabled_c = Arc::clone(&hang_enabled);
    let hung_provider = InMemoryProvider::default()
        .with_name("HungReconcileProv")
        .with_on_context_changed(move |_, _| {
            let should_hang = Arc::clone(&hang_enabled_c);
            async move {
                if should_hang.load(Ordering::SeqCst) {
                    std::future::pending::<Result<(), EvaluationError>>().await
                } else {
                    Ok(())
                }
            }
        })
        .with_on_shutdown(|| async {
            std::future::pending::<()>().await;
        });

    let healthy_calls = Arc::new(AtomicUsize::new(0));
    let healthy_calls_c = Arc::clone(&healthy_calls);
    let healthy_provider = InMemoryProvider::default()
        .with_name("HealthySiblingProv")
        .with_on_context_changed(move |_, _| {
            let calls = Arc::clone(&healthy_calls_c);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });

    static_api
        .set_domain_provider_and_wait("hung", hung_provider)
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait("healthy", healthy_provider)
        .await
        .unwrap();

    // First `set_context`: `hung` times out after 2s, `healthy` still succeeds and stays Ready.
    let err = static_api
        .set_context(context!(targeting_key: "t1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(
        err.message.as_deref(),
        Some("provider reconciliation timed out")
    );
    assert_eq!(
        static_api.named_client("hung").provider_status(),
        ProviderStatus::Error
    );
    assert_eq!(
        static_api.named_client("healthy").provider_status(),
        ProviderStatus::Ready
    );
    assert_eq!(healthy_calls.load(Ordering::SeqCst), 1);

    // Subsequent `set_context` is NOT wedged and recovers `hung` once it stops hanging.
    hang_enabled.store(false, Ordering::SeqCst);
    static_api
        .set_context(context!(targeting_key: "t2"))
        .await
        .unwrap();
    assert_eq!(
        static_api.named_client("hung").provider_status(),
        ProviderStatus::Ready
    );
    assert_eq!(
        static_api.named_client("healthy").provider_status(),
        ProviderStatus::Ready
    );
    assert_eq!(healthy_calls.load(Ordering::SeqCst), 2);

    // Hung provider shutdown also times out cleanly at 1s instead of hanging forever.
    static_api.shutdown().await;
    assert_eq!(static_api.provider_metadata().name(), "No-op Provider");
}

// Astra M2 MF2: Shutdown is cancellation-safe, panic-isolated, and concurrent across providers.
#[tokio::test(start_paused = true)]
async fn shutdown_cancellation_safety_and_panic_isolation() {
    // Part A: Panicking provider A and hung provider C never skip or delay provider B.
    let api = OpenFeature::new().with_shutdown_timeout(Duration::from_secs(2));
    let b_shutdown_done = Arc::new(AtomicBool::new(false));
    let b_done_c = Arc::clone(&b_shutdown_done);

    let panicking = InMemoryProvider::default()
        .with_name("PanicShutdownProv")
        .with_on_shutdown(|| async {
            panic!("simulated provider shutdown panic");
        });
    let healthy = InMemoryProvider::default()
        .with_name("HealthyShutdownProv")
        .with_on_shutdown(move || {
            let done = Arc::clone(&b_done_c);
            async move {
                done.store(true, Ordering::SeqCst);
            }
        });
    let hung = InMemoryProvider::default()
        .with_name("HungShutdownProv")
        .with_on_shutdown(|| async {
            std::future::pending::<()>().await;
        });

    api.set_provider_and_wait(panicking).await.unwrap();
    api.set_domain_provider_and_wait("healthy", healthy)
        .await
        .unwrap();
    api.set_domain_provider_and_wait("hung", hung)
        .await
        .unwrap();

    api.shutdown().await;
    assert!(
        b_shutdown_done.load(Ordering::SeqCst),
        "healthy sibling provider shutdown must run even when another provider panics or hangs"
    );

    // Part B: Dropping `shutdown()` mid-await still completes cleanup of ALL remaining providers.
    let api2 = OpenFeature::new().with_shutdown_timeout(Duration::from_secs(5));
    let a_entered = Arc::new(Notify::new());
    let a_release = Arc::new(Notify::new());
    let a_done = Arc::new(Notify::new());
    let b_done = Arc::new(Notify::new());
    let a_finished = Arc::new(AtomicBool::new(false));
    let b_finished = Arc::new(AtomicBool::new(false));

    let a_entered_c = Arc::clone(&a_entered);
    let a_release_c = Arc::clone(&a_release);
    let a_done_c = Arc::clone(&a_done);
    let a_fin_c = Arc::clone(&a_finished);
    let prov_a = InMemoryProvider::default()
        .with_name("DropMidShutdownA")
        .with_on_shutdown(move || {
            let entered = Arc::clone(&a_entered_c);
            let release = Arc::clone(&a_release_c);
            let done = Arc::clone(&a_done_c);
            let fin = Arc::clone(&a_fin_c);
            async move {
                entered.notify_one();
                release.notified().await;
                fin.store(true, Ordering::SeqCst);
                done.notify_one();
            }
        });

    let b_done_c2 = Arc::clone(&b_done);
    let b_fin_c = Arc::clone(&b_finished);
    let prov_b = InMemoryProvider::default()
        .with_name("DropMidShutdownB")
        .with_on_shutdown(move || {
            let done = Arc::clone(&b_done_c2);
            let fin = Arc::clone(&b_fin_c);
            async move {
                fin.store(true, Ordering::SeqCst);
                done.notify_one();
            }
        });

    api2.set_provider_and_wait(prov_a).await.unwrap();
    api2.set_domain_provider_and_wait("b", prov_b)
        .await
        .unwrap();

    {
        let mut shutdown_fut = std::pin::pin!(api2.shutdown());
        tokio::select! {
            biased;
            () = &mut shutdown_fut => panic!("shutdown finished before provider A was released"),
            () = a_entered.notified() => {
                // Drop `shutdown_fut` right here while provider A is mid-shutdown!
            }
        }
    }

    a_release.notify_one();
    a_done.notified().await;
    if !b_finished.load(Ordering::SeqCst) {
        b_done.notified().await;
    }
    assert!(a_finished.load(Ordering::SeqCst));
    assert!(b_finished.load(Ordering::SeqCst));
}

// Astra M2 MF3: Shutdown resets ALL API state per OpenFeature §1.6.2 (contexts, hooks, handlers, providers).
#[tokio::test]
async fn shutdown_resets_all_api_state_contexts_hooks_handlers_and_providers() {
    let static_api = StaticOpenFeature::new();
    static_api
        .set_provider_and_wait(InMemoryProvider::new([(
            "flag",
            InMemoryFlag::bool_flag(true),
        )]))
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait(
            "billing",
            InMemoryProvider::default().with_name("BillingProv"),
        )
        .await
        .unwrap();
    static_api
        .set_context(context!(targeting_key: "global-u"))
        .await
        .unwrap();
    static_api
        .set_domain_context("billing", context!(targeting_key: "billing-u"))
        .await
        .unwrap();

    let hook_log = Arc::new(Mutex::new(Vec::new()));
    static_api.add_hook(Arc::new(RecordingHook::new("api", Arc::clone(&hook_log))));

    let events_seen = Arc::new(AtomicUsize::new(0));
    let events_seen_c = Arc::clone(&events_seen);
    let _sub = static_api.on(ProviderEvent::Ready, move |_| {
        events_seen_c.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(events_seen.load(Ordering::SeqCst), 1);

    // Trigger evaluation before shutdown to verify hook is active.
    assert!(static_api.client().bool_value("flag", false));
    assert!(!hook_log.lock().unwrap().is_empty());
    hook_log.lock().unwrap().clear();

    // Shutdown resets ALL API state.
    static_api.shutdown().await;

    assert!(static_api.context().is_empty());
    assert_eq!(static_api.domain_context("billing"), None);
    assert_eq!(static_api.provider_metadata().name(), "No-op Provider");
    assert_eq!(
        static_api.domain_provider_metadata("billing").name(),
        "No-op Provider"
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);

    // Global hooks were cleared -> evaluation must not invoke the old hook.
    assert!(!static_api.client().bool_value("flag", false));
    assert!(hook_log.lock().unwrap().is_empty());

    // Event handlers were cleared -> binding a new provider must not fire the old handler.
    static_api
        .set_provider_and_wait(InMemoryProvider::default().with_name("PostShutdownProv"))
        .await
        .unwrap();
    assert_eq!(events_seen.load(Ordering::SeqCst), 1);
}

// Astra M2 MF4: Dropping Subscription A whose handler owns Subscription B on the same dispatcher never deadlocks.
#[tokio::test]
async fn unsubscribe_handler_owning_sibling_subscription_never_deadlocks() {
    let api = OpenFeature::new();
    let provider = Arc::new(InMemoryProvider::new([(
        "k",
        InMemoryFlag::bool_flag(false),
    )]));
    api.set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();

    let a_count = Arc::new(AtomicUsize::new(0));
    let b_count = Arc::new(AtomicUsize::new(0));
    let a_c = Arc::clone(&a_count);
    let b_c = Arc::clone(&b_count);

    let sub_b = api.on(ProviderEvent::ConfigurationChanged, move |_| {
        b_c.fetch_add(1, Ordering::SeqCst);
    });
    let sub_a = api.on(ProviderEvent::ConfigurationChanged, move |_| {
        let _keep_alive = &sub_b;
        a_c.fetch_add(1, Ordering::SeqCst);
    });

    provider.put_flags([("k", InMemoryFlag::bool_flag(true))]);
    assert_eq!(a_count.load(Ordering::SeqCst), 1);
    assert_eq!(b_count.load(Ordering::SeqCst), 1);

    // Dropping sub_a drops handler A, which drops sub_b on the same dispatcher: MUST NOT deadlock!
    drop(sub_a);

    provider.put_flags([("k", InMemoryFlag::bool_flag(false))]);
    assert_eq!(a_count.load(Ordering::SeqCst), 1);
    assert_eq!(b_count.load(Ordering::SeqCst), 1);

    // Also verify `shutdown()` dropping a handler that owns a sibling `Subscription` never deadlocks.
    let sub_d = api.on(ProviderEvent::ConfigurationChanged, |_| {});
    let _sub_c = api.on(ProviderEvent::ConfigurationChanged, move |_| {
        let _keep = &sub_d;
    });
    api.shutdown().await;
}

// Astra M2 MF5: Pre-poll guard construction ensures dropping a current-thread Tokio runtime
// before spawned init / reconcile futures are ever polled cleans up state without wedging.
#[test]
fn pre_poll_guard_cleans_up_when_current_thread_runtime_dropped_before_poll() {
    let api = OpenFeature::new();
    let static_api = StaticOpenFeature::new();
    static_api.set_provider(
        InMemoryProvider::default()
            .with_name("UnpolledReconcileProv")
            .with_on_context_changed(|_, _| async { Ok(()) }),
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);

    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let enter = rt.enter();

        // Spawn async init task onto `rt`, never polling `rt`.
        api.set_provider(
            InMemoryProvider::default()
                .with_name("UnpolledInitProv")
                .with_on_initialize(|_| async { Ok(()) }),
        );
        assert_eq!(api.provider_status(), ProviderStatus::NotReady);

        // Poll `static_api.set_context(...)` once with a noop waker so the reconcile
        // driver task is spawned onto `rt`, without `rt` ever polling the spawned driver.
        {
            let mut fut = std::pin::pin!(static_api.set_context(context!(targeting_key: "u1")));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        drop(enter);
        drop(rt);
    }

    // Both guards MUST have run `Drop` when `rt` dropped the unpolled tasks.
    assert_eq!(
        api.provider_status(),
        ProviderStatus::Error,
        "unpolled init task dropped with runtime must not stay stuck in NotReady"
    );
    assert_ne!(
        static_api.provider_status(),
        ProviderStatus::Reconciling,
        "unpolled reconcile driver dropped with runtime must not stay stuck in Reconciling"
    );

    // Verify `static_api` is NOT wedged: a subsequent `set_context` on a fresh runtime succeeds!
    let rt2 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt2.block_on(async {
        static_api
            .set_context(context!(targeting_key: "u2"))
            .await
            .unwrap();
        assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
        assert_eq!(static_api.context().targeting_key(), Some("u2"));
    });
}

// Astra M2 MF6: Replacing a shared `Arc<InMemoryProvider>` in API #1 detaches ONLY API #1's sink
// and never breaks API #2's event delivery.
#[tokio::test]
async fn shared_provider_across_independent_apis_detaches_only_replaced_sink() {
    let shared = Arc::new(InMemoryProvider::new([(
        "k",
        InMemoryFlag::bool_flag(false),
    )]));

    let api1 = OpenFeature::new();
    let api2 = OpenFeature::new();
    api1.set_provider_and_wait(Arc::clone(&shared))
        .await
        .unwrap();
    api2.set_provider_and_wait(Arc::clone(&shared))
        .await
        .unwrap();

    let api1_events = Arc::new(AtomicUsize::new(0));
    let api2_events = Arc::new(AtomicUsize::new(0));
    let a1 = Arc::clone(&api1_events);
    let a2 = Arc::clone(&api2_events);
    let _s1 = api1.on(ProviderEvent::ConfigurationChanged, move |_| {
        a1.fetch_add(1, Ordering::SeqCst);
    });
    let _s2 = api2.on(ProviderEvent::ConfigurationChanged, move |_| {
        a2.fetch_add(1, Ordering::SeqCst);
    });

    // Replace provider in api1 -> detaches api1's unique SinkId only.
    api1.set_provider_and_wait(NoOpProvider::new())
        .await
        .unwrap();

    // Emit configuration change on shared provider -> api2 MUST still receive it!
    shared.put_flags([("k", InMemoryFlag::bool_flag(true))]);
    assert_eq!(api1_events.load(Ordering::SeqCst), 0);
    assert_eq!(api2_events.load(Ordering::SeqCst), 1);
}

// Astra M2 MF7: StaticClient ignores transaction context on BOTH fast and detailed paths,
// and ignores context overrides returned by `before` hooks.
#[tokio::test]
async fn static_client_ignores_transaction_context_and_before_hook_context_overrides() {
    let static_api = StaticOpenFeature::new();
    static_api
        .set_provider_and_wait(InMemoryProvider::new([(
            "tier-flag",
            InMemoryFlag::bool_flag(false).with_variant_evaluator(|ctx| {
                if ctx.targeting_key() == Some("static-user") {
                    Some("on")
                } else {
                    Some("off")
                }
            }),
        )]))
        .await
        .unwrap();
    static_api
        .set_context(context!(targeting_key: "static-user"))
        .await
        .unwrap();

    let client = static_api.client();

    // Inside a transaction context overriding targeting_key -> BOTH fast path and detailed paths ignore it!
    with_transaction_context(context!(targeting_key: "tx-override"), async {
        assert!(client.bool_value("tier-flag", false));
        let details = client.bool_details("tier-flag", false);
        assert!(details.value);
        assert_eq!(details.variant.as_deref(), Some("on"));
        let async_details = client.bool_details_async("tier-flag", false).await;
        assert!(async_details.value);
    })
    .await;

    // A `before` hook returning `Some(override_ctx)` MUST NOT alter static evaluation context!
    let log = Arc::new(Mutex::new(Vec::new()));
    let override_hook = Arc::new(
        RecordingHook::new("override", Arc::clone(&log))
            .with_before_ctx(context!(targeting_key: "hook-override")),
    );
    let opts = EvaluationOptions::new().with_hook(override_hook);

    assert!(client.bool_value_with_options("tier-flag", false, &opts));
    let details = client.bool_details_with_options("tier-flag", false, &opts);
    assert!(details.value);
    assert_eq!(details.variant.as_deref(), Some("on"));
    let async_details = client
        .bool_details_with_options_async("tier-flag", false, &opts)
        .await;
    assert!(async_details.value);
}

// Astra M2 MF8: Panics in user-supplied provider evaluators are caught per §1.4.10.
#[tokio::test]
async fn panicking_in_memory_evaluator_returns_default_and_runs_error_and_finally_hooks() {
    let api = OpenFeature::new();
    api.set_provider_and_wait(InMemoryProvider::new([
        (
            "panic-bool",
            InMemoryFlag::bool_flag(true).with_variant_evaluator(|_| -> Option<&'static str> {
                panic!("user evaluator panicked")
            }),
        ),
        (
            "panic-int",
            InMemoryFlag::static_value("v", 99_i64).with_variant_evaluator(
                |_| -> Option<&'static str> { panic!("int evaluator panicked") },
            ),
        ),
        (
            "panic-float",
            InMemoryFlag::static_value("v", 3.5_f64).with_variant_evaluator(
                |_| -> Option<&'static str> { panic!("float evaluator panicked") },
            ),
        ),
    ]))
    .await
    .unwrap();

    let client = api.client();
    let ctx = context!(targeting_key: "u-panic");

    // Fast paths return default without panicking.
    assert!(!client.bool_value("panic-bool", false, &ctx));
    assert_eq!(client.int_value("panic-int", 7, &ctx), 7);
    assert!((client.float_value("panic-float", 1.25, &ctx) - 1.25).abs() < f64::EPSILON);

    // Detailed + hooked path returns General error and executes before -> error -> finally (no after).
    let log = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new("inv", Arc::clone(&log)));
    let opts = EvaluationOptions::new().with_hook(hook);

    let details = client.bool_details_with_options("panic-bool", false, &ctx, &opts);
    assert!(!details.value);
    assert_eq!(details.reason, EvaluationReason::Error);
    assert_eq!(details.error_code, Some(EvaluationErrorCode::General));
    assert_eq!(
        *log.lock().unwrap(),
        vec!["before:inv", "error:inv", "finally:inv"]
    );
}

fn make_domain_context_test_provider(name: &'static str, log: TransitionLog) -> InMemoryProvider {
    let flag = InMemoryFlag::new(
        [
            ("g1", "from-g1"),
            ("g2", "from-g2"),
            ("b1", "from-b1"),
            ("other", "other"),
        ],
        "other",
    )
    .with_variant_evaluator(|ctx| match ctx.targeting_key() {
        Some("g1") => Some("g1"),
        Some("g2") => Some("g2"),
        Some("b1") => Some("b1"),
        _ => Some("other"),
    });
    InMemoryProvider::new([("who", flag)])
        .with_name(name)
        .with_on_context_changed(move |old_c, new_c| {
            let log = Arc::clone(&log);
            async move {
                log.lock().unwrap_or_else(PoisonError::into_inner).push((
                    old_c.targeting_key().map(str::to_owned),
                    new_c.targeting_key().map(str::to_owned),
                ));
                Ok(())
            }
        })
}

// Astra M2 MF9a: Domain-specific static context (set/get/remove) isolates reconciliation & evaluation.
#[tokio::test]
async fn static_api_domain_context_set_and_remove() {
    let static_api = StaticOpenFeature::new();

    let default_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let billing_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let other_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));

    static_api
        .set_provider_and_wait(make_domain_context_test_provider(
            "DefaultStaticProv",
            Arc::clone(&default_transitions),
        ))
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait(
            "billing",
            make_domain_context_test_provider(
                "BillingStaticProv",
                Arc::clone(&billing_transitions),
            ),
        )
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait(
            "other",
            make_domain_context_test_provider("OtherStaticProv", Arc::clone(&other_transitions)),
        )
        .await
        .unwrap();

    // 1. Global context applies to all domains initially.
    static_api
        .set_context(context!(targeting_key: "g1"))
        .await
        .unwrap();
    assert_eq!(static_api.domain_context("billing"), None);
    assert_eq!(static_api.client().string_value("who", "def"), "from-g1");
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-g1"
    );

    // 2. `set_domain_context("billing", b1)` reconciles ONLY billing!
    static_api
        .set_domain_context("billing", context!(targeting_key: "b1"))
        .await
        .unwrap();
    assert_eq!(
        static_api
            .domain_context("billing")
            .and_then(|c| c.targeting_key().map(str::to_owned)),
        Some("b1".to_owned())
    );
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-b1"
    );
    assert_eq!(static_api.client().string_value("who", "def"), "from-g1");
    assert_eq!(default_transitions.lock().unwrap().len(), 1);
    assert_eq!(other_transitions.lock().unwrap().len(), 1);
    assert_eq!(
        *billing_transitions.lock().unwrap(),
        vec![
            (None, Some("g1".to_owned())),
            (Some("g1".to_owned()), Some("b1".to_owned())),
        ]
    );

    // 3. Updating global context to g2 updates default & other, leaving billing on b1!
    static_api
        .set_context(context!(targeting_key: "g2"))
        .await
        .unwrap();
    assert_eq!(static_api.client().string_value("who", "def"), "from-g2");
    assert_eq!(
        static_api.named_client("other").string_value("who", "def"),
        "from-g2"
    );
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-b1"
    );
    assert_eq!(billing_transitions.lock().unwrap().len(), 2);

    // 4. `remove_domain_context("billing")` falls back to g2 and reconciles ONLY billing!
    static_api.remove_domain_context("billing").await.unwrap();
    assert_eq!(static_api.domain_context("billing"), None);
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-g2"
    );
    assert_eq!(
        *billing_transitions.lock().unwrap(),
        vec![
            (None, Some("g1".to_owned())),
            (Some("g1".to_owned()), Some("b1".to_owned())),
            (Some("b1".to_owned()), Some("g2".to_owned())),
        ]
    );
    assert_eq!(default_transitions.lock().unwrap().len(), 2);
    assert_eq!(other_transitions.lock().unwrap().len(), 2);
}

// Astra M2 MF9b: StaticClient supports `*_with_options` (sync & async) across ALL flag types.
#[tokio::test]
async fn static_client_all_typed_with_options_sync_and_async() {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct ObjCfg {
        plan: String,
    }

    let static_api = StaticOpenFeature::new();
    static_api
        .set_provider_and_wait(InMemoryProvider::new([
            ("b", InMemoryFlag::bool_flag(true)),
            ("i", InMemoryFlag::static_value("v", 42_i64)),
            ("f", InMemoryFlag::static_value("v", 2.5_f64)),
            ("s", InMemoryFlag::static_value("v", "hello")),
            (
                "o",
                InMemoryFlag::static_value(
                    "v",
                    Value::Object(BTreeMap::from([("plan".to_owned(), Value::string("pro"))])),
                ),
            ),
        ]))
        .await
        .unwrap();

    let client = static_api.client();
    let log = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new("static-inv", Arc::clone(&log)));
    let seen_hints = Arc::clone(&hook.seen_hints);
    let opts = EvaluationOptions::new()
        .with_hook(hook)
        .with_hint("trace_id", "static-trace");

    let expected_obj = ObjCfg {
        plan: "pro".to_owned(),
    };
    let default_obj = || ObjCfg {
        plan: "free".to_owned(),
    };
    let expected_val = Value::Object(BTreeMap::from([("plan".to_owned(), Value::string("pro"))]));

    assert!(client.bool_value_with_options("b", false, &opts));
    assert_eq!(client.int_value_with_options("i", 0, &opts), 42);
    assert!((client.float_value_with_options("f", 0.0, &opts) - 2.5).abs() < f64::EPSILON);
    assert_eq!(client.string_value_with_options("s", "d", &opts), "hello");
    assert_eq!(
        client.object_value_with_options("o", default_obj(), &opts),
        expected_obj
    );
    assert_eq!(
        client.value_with_options("o", Value::Null, &opts),
        expected_val
    );

    assert!(
        client
            .bool_value_with_options_async("b", false, &opts)
            .await
    );
    assert_eq!(client.int_value_with_options_async("i", 0, &opts).await, 42);
    assert!(
        (client.float_value_with_options_async("f", 0.0, &opts).await - 2.5).abs() < f64::EPSILON
    );
    assert_eq!(
        client
            .string_value_with_options_async("s", "d", &opts)
            .await,
        "hello"
    );
    assert_eq!(
        client
            .object_value_with_options_async("o", default_obj(), &opts)
            .await,
        expected_obj
    );
    assert_eq!(
        client
            .value_with_options_async("o", Value::Null, &opts)
            .await,
        expected_val
    );

    assert_eq!(seen_hints.lock().unwrap().len(), 12);
    assert!(
        seen_hints
            .lock()
            .unwrap()
            .iter()
            .all(|h| *h == Some(Value::string("static-trace")))
    );
}

// Opus SF1: Provider initialized with C0 while C1 -> C2 queued receives `(C0, C2)`.
#[tokio::test]
async fn opus_sf1_late_init_provider_during_coalescing_receives_true_old_context() {
    let api_sf1 = StaticOpenFeature::new();
    api_sf1
        .set_context(context!(targeting_key: "c0"))
        .await
        .unwrap();

    let p1_entered_c1 = Arc::new(Notify::new());
    let release_p1_c1 = Arc::new(Notify::new());
    let p1_e = Arc::clone(&p1_entered_c1);
    let p1_r = Arc::clone(&release_p1_c1);
    let primary = InMemoryProvider::default()
        .with_name("PrimarySF1")
        .with_on_context_changed(move |_, new_ctx| {
            let e = Arc::clone(&p1_e);
            let r = Arc::clone(&p1_r);
            async move {
                if new_ctx.targeting_key() == Some("c1") {
                    e.notify_one();
                    r.notified().await;
                }
                Ok(())
            }
        });
    api_sf1.set_provider_and_wait(primary).await.unwrap();

    let late_init_started = Arc::new(Notify::new());
    let release_late_init = Arc::new(Notify::new());
    let late_s = Arc::clone(&late_init_started);
    let late_r = Arc::clone(&release_late_init);
    let late_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let late_t = Arc::clone(&late_transitions);

    let late = InMemoryProvider::default()
        .with_name("LateInitSF1")
        .with_on_initialize(move |init_ctx| {
            let s = Arc::clone(&late_s);
            let r = Arc::clone(&late_r);
            async move {
                assert_eq!(init_ctx.targeting_key(), Some("c0"));
                s.notify_one();
                r.notified().await;
                Ok(())
            }
        })
        .with_on_context_changed(move |old_ctx, new_ctx| {
            let log = Arc::clone(&late_t);
            async move {
                log.lock().unwrap().push((
                    old_ctx.targeting_key().map(str::to_owned),
                    new_ctx.targeting_key().map(str::to_owned),
                ));
                Ok(())
            }
        });

    let api_late = api_sf1.clone();
    let late_bind_handle =
        tasks::spawn(async move { api_late.set_domain_provider_and_wait("late", late).await })
            .unwrap();
    late_init_started.notified().await;

    let api_c1 = api_sf1.clone();
    let h_c1 = tasks::spawn(async move { api_c1.set_context(context!(targeting_key: "c1")).await })
        .unwrap();
    p1_entered_c1.notified().await;

    let mut fut_c2 = std::pin::pin!(api_sf1.set_context(context!(targeting_key: "c2")));
    tokio::select! {
        biased;
        res = &mut fut_c2 => panic!("c2 finished early: {res:?}"),
        () = tokio::task::yield_now() => {}
    }

    release_late_init.notify_one();
    late_bind_handle.await.unwrap().unwrap();

    release_p1_c1.notify_one();
    let (r1, r2) = tokio::join!(h_c1, fut_c2);
    r1.unwrap().unwrap();
    r2.unwrap();

    assert_eq!(
        *late_transitions.lock().unwrap(),
        vec![(Some("c0".to_owned()), Some("c2".to_owned()))],
        "late provider initialized with c0 must receive (c0, c2), never (c1, c2)"
    );
}

// Opus SF2: Partial failure on C1 (A succeeds, B fails) followed by C2 passes
// `(C1, C2)` to A and `(C0, C2)` to B.
#[tokio::test]
async fn opus_sf2_partial_reconcile_failure_tracks_per_binding_applied_context() {
    let api_sf2 = StaticOpenFeature::new();
    api_sf2
        .set_context(context!(targeting_key: "c0"))
        .await
        .unwrap();

    let a_log: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let b_log: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let a_l = Arc::clone(&a_log);
    let b_l = Arc::clone(&b_log);

    let prov_a = InMemoryProvider::default()
        .with_name("ProvA_SF2")
        .with_on_context_changed(move |old_c, new_c| {
            let log = Arc::clone(&a_l);
            async move {
                log.lock().unwrap().push((
                    old_c.targeting_key().map(str::to_owned),
                    new_c.targeting_key().map(str::to_owned),
                ));
                Ok(())
            }
        });
    let prov_b = InMemoryProvider::default()
        .with_name("ProvB_SF2")
        .with_on_context_changed(move |old_c, new_c| {
            let log = Arc::clone(&b_l);
            async move {
                let new_tk = new_c.targeting_key().map(str::to_owned);
                log.lock()
                    .unwrap()
                    .push((old_c.targeting_key().map(str::to_owned), new_tk.clone()));
                if new_tk.as_deref() == Some("c1") {
                    Err(EvaluationError::general("B failed on c1"))
                } else {
                    Ok(())
                }
            }
        });

    api_sf2
        .set_domain_provider_and_wait("a", prov_a)
        .await
        .unwrap();
    api_sf2
        .set_domain_provider_and_wait("b", prov_b)
        .await
        .unwrap();

    assert!(
        api_sf2
            .set_context(context!(targeting_key: "c1"))
            .await
            .is_err()
    );
    api_sf2
        .set_context(context!(targeting_key: "c2"))
        .await
        .unwrap();

    assert_eq!(
        *a_log.lock().unwrap(),
        vec![
            (Some("c0".to_owned()), Some("c1".to_owned())),
            (Some("c1".to_owned()), Some("c2".to_owned())),
        ]
    );
    assert_eq!(
        *b_log.lock().unwrap(),
        vec![
            (Some("c0".to_owned()), Some("c1".to_owned())),
            (Some("c0".to_owned()), Some("c2".to_owned())),
        ]
    );
}

// Item 11: HookData re-entrant Drop and Clone never deadlock on the HookData mutex.
#[test]
fn hook_data_reentrant_drop_and_clone_never_deadlocks() {
    struct ReentrantDrop {
        data: Arc<HookData>,
    }
    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            self.data.set("dropped_marker", true);
        }
    }

    #[derive(Clone)]
    struct ReentrantClone {
        data: Arc<HookData>,
    }
    impl ReentrantClone {
        fn into_reentrant(self) -> ReentrantCloneInner {
            ReentrantCloneInner { data: self.data }
        }
    }
    struct ReentrantCloneInner {
        data: Arc<HookData>,
    }
    impl Clone for ReentrantCloneInner {
        fn clone(&self) -> Self {
            self.data.set("cloned_marker", 99_u32);
            Self {
                data: Arc::clone(&self.data),
            }
        }
    }

    let data = Arc::new(HookData::new());
    data.set(
        "k",
        ReentrantDrop {
            data: Arc::clone(&data),
        },
    );
    // Overwriting "k" drops `ReentrantDrop` outside the map lock, setting "dropped_marker".
    data.set("k", 1_u32);
    assert_eq!(data.get_cloned::<bool>("dropped_marker"), Some(true));

    data.set(
        "c",
        ReentrantClone {
            data: Arc::clone(&data),
        }
        .into_reentrant(),
    );
    let _cloned = data.get_cloned::<ReentrantCloneInner>("c").unwrap();
    assert_eq!(data.get_cloned::<u32>("cloned_marker"), Some(99));
}

// Item 12: Provider emitting Error during initialize suppresses duplicate Error event,
// and an init-failed provider later emitting Ready via its emitter becomes reconcilable.
#[tokio::test]
async fn provider_emitting_error_during_init_suppresses_dup_and_emitter_ready_enables_reconcile() {
    let static_api = StaticOpenFeature::new();
    let error_count = Arc::new(AtomicUsize::new(0));
    let ec = Arc::clone(&error_count);
    let _sub = static_api.on(ProviderEvent::Error, move |d| {
        if d.provider_name.as_ref() == "SelfErrThenRecoverProv" {
            ec.fetch_add(1, Ordering::SeqCst);
        }
    });

    let reconcile_calls = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&reconcile_calls);

    let holder: Arc<Mutex<Option<Arc<InMemoryProvider>>>> = Arc::new(Mutex::new(None));
    let holder_c = Arc::clone(&holder);
    let provider = Arc::new(
        InMemoryProvider::default()
            .with_name("SelfErrThenRecoverProv")
            .with_on_initialize(move |_| {
                let h = Arc::clone(&holder_c);
                async move {
                    if let Some(p) = h.lock().unwrap().as_ref() {
                        p.set_status(
                            ProviderStatus::Error,
                            Some("self emitted error".to_owned()),
                            Some(EvaluationErrorCode::General),
                        );
                    }
                    Err(EvaluationError::general("init failed"))
                }
            })
            .with_on_context_changed(move |_, _| {
                let calls = Arc::clone(&rc);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }),
    );
    *holder.lock().unwrap() = Some(Arc::clone(&provider));

    assert!(
        static_api
            .set_provider_and_wait(Arc::clone(&provider))
            .await
            .is_err()
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::Error);
    assert_eq!(
        error_count.load(Ordering::SeqCst),
        1,
        "provider emitting Error during initialize must not produce duplicate Error event"
    );

    // Sticky replay for a late subscriber MUST preserve the original error_code and message!
    let sticky_seen = Arc::new(Mutex::new(None));
    let ss = Arc::clone(&sticky_seen);
    let _late_sub = static_api.on(ProviderEvent::Error, move |d| {
        *ss.lock().unwrap() = Some((d.error_code, d.message.clone()));
    });
    assert_eq!(
        *sticky_seen.lock().unwrap(),
        Some((
            Some(EvaluationErrorCode::General),
            Some("self emitted error".to_owned()),
        )),
        "duplicate Error suppression must preserve sticky replay error_code and message"
    );

    // While init-failed, set_context must NOT reconcile it.
    static_api
        .set_context(context!(targeting_key: "u1"))
        .await
        .unwrap();
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 0);

    // Once provider recovers and emits Ready via its emitter, catch-up reconciles u1
    // immediately and subsequent set_context(u2) also reconciles it.
    provider.set_status(ProviderStatus::Ready, None, None);

    static_api
        .set_context(context!(targeting_key: "u2"))
        .await
        .unwrap();
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 2);
}

// Astra M2 MF1: shutdown() drops old snapshot & global hooks strictly outside all registry locks.
#[tokio::test]
async fn astra_mf1_shutdown_drops_global_hooks_outside_locks() {
    struct ReentrantDropHook {
        api: OpenFeature,
        dropped: Arc<AtomicBool>,
    }

    impl Hook for ReentrantDropHook {}

    impl Drop for ReentrantDropHook {
        fn drop(&mut self) {
            self.api
                .set_context(context!(targeting_key: "reentrant-from-drop"));
            self.api.add_hook(Arc::new(LoggingHook::new()));
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    let api = OpenFeature::new();
    let dropped = Arc::new(AtomicBool::new(false));
    api.add_hook(Arc::new(ReentrantDropHook {
        api: api.clone(),
        dropped: Arc::clone(&dropped),
    }));

    clock::timeout(Duration::from_secs(2), api.shutdown())
        .await
        .expect("shutdown must not deadlock when global hook Drop calls back into the API");

    assert!(
        dropped.load(Ordering::SeqCst),
        "global hook Drop must have executed during shutdown"
    );
    assert_eq!(
        api.context().targeting_key(),
        Some("reentrant-from-drop"),
        "re-entrant set_context from hook Drop must succeed after shutdown released locks"
    );
}

// Astra M2 MF2: Coalesced set_domain_context("billing", B) -> remove_domain_context("billing")
// preserves B -> G fallback reconciliation.
#[tokio::test]
async fn astra_mf2_coalesced_set_then_remove_domain_context_reconciles_back_to_global() {
    let static_api = StaticOpenFeature::new();

    let entered_b = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    let entered_c = Arc::clone(&entered_b);
    let release_c = Arc::clone(&release_b);
    let billing_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let bt = Arc::clone(&billing_transitions);

    let billing_provider = InMemoryProvider::new([(
        "who",
        InMemoryFlag::new(
            [("g", "from-G"), ("b", "from-B"), ("other", "other")],
            "other",
        )
        .with_variant_evaluator(|ctx| match ctx.targeting_key() {
            Some("G") => Some("g"),
            Some("B") => Some("b"),
            _ => Some("other"),
        }),
    )])
    .with_name("BillingMF2")
    .with_on_context_changed(move |old_ctx, new_ctx| {
        let log = Arc::clone(&bt);
        let entered = Arc::clone(&entered_c);
        let release = Arc::clone(&release_c);
        async move {
            let old_tk = old_ctx.targeting_key().map(str::to_owned);
            let new_tk = new_ctx.targeting_key().map(str::to_owned);
            log.lock().unwrap().push((old_tk, new_tk.clone()));
            if new_tk.as_deref() == Some("B") {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        }
    });

    static_api
        .set_domain_provider_and_wait("billing", billing_provider)
        .await
        .unwrap();

    // Commit global context G first.
    static_api
        .set_context(context!(targeting_key: "G"))
        .await
        .unwrap();
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-G"
    );

    // Start set_domain_context("billing", B) and block inside reconciliation.
    let api_set = static_api.clone();
    let set_handle = tasks::spawn(async move {
        api_set
            .set_domain_context("billing", context!(targeting_key: "B"))
            .await
    })
    .unwrap();
    entered_b.notified().await;

    // Queue remove_domain_context("billing") while set_domain_context("billing", B) is in flight.
    let mut remove_fut = std::pin::pin!(static_api.remove_domain_context("billing"));
    tokio::select! {
        biased;
        res = &mut remove_fut => panic!("remove_domain_context completed before B finished: {res:?}"),
        () = tokio::task::yield_now() => {}
    }

    // Release B and await both callers.
    release_b.notify_one();
    let (set_res, remove_res) = tokio::join!(set_handle, remove_fut);
    set_res.unwrap().unwrap();
    remove_res.unwrap();

    assert_eq!(static_api.domain_context("billing"), None);
    assert_eq!(
        static_api
            .named_client("billing")
            .string_value("who", "def"),
        "from-G"
    );
    assert_eq!(
        *billing_transitions.lock().unwrap(),
        vec![
            (None, Some("G".to_owned())),
            (Some("G".to_owned()), Some("B".to_owned())),
            (Some("B".to_owned()), Some("G".to_owned())),
        ],
        "billing provider must observe G -> B -> G transitions when remove coalesces behind set"
    );
}

// Astra M2 MF3: Non-Tokio fallback shutdown() isolates panics per provider so sibling
// providers still shut down cleanly even outside any Tokio runtime.
#[test]
fn astra_mf3_non_tokio_fallback_shutdown_isolates_panics() {
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(fut);
        for _ in 0..64 {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
        }
        panic!("fallback shutdown future did not complete in minimal executor");
    }

    let api = OpenFeature::new();
    let p2_shutdown_called = Arc::new(AtomicBool::new(false));
    let p2_flag = Arc::clone(&p2_shutdown_called);

    let panicking_p1 = InMemoryProvider::default()
        .with_name("PanickingFallbackP1")
        .with_on_shutdown(|| async {
            panic!("simulated non-tokio fallback shutdown panic");
        });
    let healthy_p2 = InMemoryProvider::default()
        .with_name("HealthyFallbackP2")
        .with_on_shutdown(move || {
            let flag = Arc::clone(&p2_flag);
            async move {
                flag.store(true, Ordering::SeqCst);
            }
        });

    api.set_provider(panicking_p1);
    api.set_domain_provider("sibling", healthy_p2);

    block_on_ready(api.shutdown());

    assert!(
        p2_shutdown_called.load(Ordering::SeqCst),
        "provider 2 shutdown must still run when provider 1 panics outside a Tokio runtime"
    );
}

// Astra M2 SF: HookData::get_cloned holds ZERO locks during T::clone, so re-entrant
// contains_key(same_key) and take(same_key) inside Clone never deadlock.
#[test]
fn astra_sf_hook_data_reentrant_clone_same_key_never_deadlocks() {
    struct SameKeyReentrantClone {
        data: Arc<HookData>,
        saw_contains_before_take: Arc<AtomicBool>,
        saw_contains_after_take: Arc<AtomicBool>,
        take_returned_none: Arc<AtomicBool>,
    }

    impl Clone for SameKeyReentrantClone {
        fn clone(&self) -> Self {
            self.saw_contains_before_take
                .store(self.data.contains_key("same_key"), Ordering::SeqCst);
            let taken = self.data.take::<Self>("same_key");
            self.take_returned_none
                .store(taken.is_none(), Ordering::SeqCst);
            self.saw_contains_after_take
                .store(self.data.contains_key("same_key"), Ordering::SeqCst);
            Self {
                data: Arc::clone(&self.data),
                saw_contains_before_take: Arc::clone(&self.saw_contains_before_take),
                saw_contains_after_take: Arc::clone(&self.saw_contains_after_take),
                take_returned_none: Arc::clone(&self.take_returned_none),
            }
        }
    }

    let data = Arc::new(HookData::new());
    let saw_before = Arc::new(AtomicBool::new(false));
    let saw_after = Arc::new(AtomicBool::new(true));
    let take_none = Arc::new(AtomicBool::new(false));

    data.set(
        "same_key",
        SameKeyReentrantClone {
            data: Arc::clone(&data),
            saw_contains_before_take: Arc::clone(&saw_before),
            saw_contains_after_take: Arc::clone(&saw_after),
            take_returned_none: Arc::clone(&take_none),
        },
    );

    let cloned = data.get_cloned::<SameKeyReentrantClone>("same_key");
    assert!(cloned.is_some());
    assert!(saw_before.load(Ordering::SeqCst));
    assert!(!saw_after.load(Ordering::SeqCst));
    assert!(take_none.load(Ordering::SeqCst));

    // Normal non-reentrant take still returns Some(T) and leaves mismatched types intact.
    data.set("normal", 42_u64);
    assert_eq!(data.take::<String>("normal"), None);
    assert!(data.contains_key("normal"));
    assert_eq!(data.take::<u64>("normal"), Some(42));
    assert!(!data.contains_key("normal"));
}

struct CaptureDefaultsHook {
    before_defaults: Arc<Mutex<Vec<Value>>>,
    after_values: Arc<Mutex<Vec<Value>>>,
    finally_values: Arc<Mutex<Vec<Value>>>,
    finally_defaults: Arc<Mutex<Vec<Value>>>,
}

impl Hook for CaptureDefaultsHook {
    fn before(
        &self,
        ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        self.before_defaults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ctx.default_value().clone());
        Ok(None)
    }

    fn after(
        &self,
        _ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        self.after_values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(details.value.clone());
        Ok(())
    }

    fn finally(
        &self,
        ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
        self.finally_defaults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ctx.default_value().clone());
        self.finally_values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(details.value.clone());
    }
}

// Astra M2 SF: object_* hooks receive the caller's real structured default Value per §4.
#[tokio::test]
async fn astra_sf_object_hooks_receive_real_structured_default() {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct FeatureCfg {
        tier: String,
        limit: i64,
    }

    let default_cfg = FeatureCfg {
        tier: "starter".to_owned(),
        limit: 10,
    };
    let expected_default_val = Value::Object(BTreeMap::from([
        ("limit".to_owned(), Value::int(10)),
        ("tier".to_owned(), Value::string("starter")),
    ]));
    let resolved_val = Value::Object(BTreeMap::from([
        ("limit".to_owned(), Value::int(100)),
        ("tier".to_owned(), Value::string("pro")),
    ]));

    let before_defaults = Arc::new(Mutex::new(Vec::new()));
    let after_values = Arc::new(Mutex::new(Vec::new()));
    let finally_values = Arc::new(Mutex::new(Vec::new()));
    let finally_defaults = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(CaptureDefaultsHook {
        before_defaults: Arc::clone(&before_defaults),
        after_values: Arc::clone(&after_values),
        finally_values: Arc::clone(&finally_values),
        finally_defaults: Arc::clone(&finally_defaults),
    });
    let opts = EvaluationOptions::new().with_hook(hook);

    // 1. NoOpProvider (UseDefault fallback): before/after/finally ALL see real structured default!
    let noop_api = OpenFeature::new();
    let noop_val = noop_api.client().object_value_with_options(
        "missing",
        default_cfg.clone(),
        &context!(),
        &opts,
    );
    assert_eq!(noop_val, default_cfg);

    // 2. DynamicClient resolved + missing (error fallback) + async
    let api = OpenFeature::new();
    api.set_provider_and_wait(InMemoryProvider::new([(
        "cfg",
        InMemoryFlag::static_value("v1", resolved_val.clone()),
    )]))
    .await
    .unwrap();
    let client = api.client();

    let resolved = client.object_value_with_options("cfg", default_cfg.clone(), &context!(), &opts);
    assert_eq!(resolved.tier, "pro");
    let err_fallback = client
        .object_value_with_options_async("nonexistent", default_cfg.clone(), &context!(), &opts)
        .await;
    assert_eq!(err_fallback, default_cfg);

    // 3. StaticClient sync + async
    let static_api = StaticOpenFeature::new();
    static_api
        .set_provider_and_wait(InMemoryProvider::new([(
            "cfg",
            InMemoryFlag::static_value("v1", resolved_val.clone()),
        )]))
        .await
        .unwrap();
    let static_client = static_api.client();
    let static_resolved =
        static_client.object_value_with_options("cfg", default_cfg.clone(), &opts);
    assert_eq!(static_resolved.limit, 100);

    assert_eq!(
        *before_defaults.lock().unwrap(),
        vec![
            expected_default_val.clone(),
            expected_default_val.clone(),
            expected_default_val.clone(),
            expected_default_val.clone(),
        ],
        "before hooks must receive caller's real structured default Value"
    );
    assert_eq!(
        *after_values.lock().unwrap(),
        vec![
            expected_default_val.clone(),
            resolved_val.clone(),
            resolved_val.clone(),
        ],
        "after hooks must see structured default on UseDefault and resolved Value on success"
    );
    assert_eq!(
        *finally_defaults.lock().unwrap(),
        vec![
            expected_default_val.clone(),
            expected_default_val.clone(),
            expected_default_val.clone(),
            expected_default_val.clone(),
        ]
    );
    assert_eq!(
        *finally_values.lock().unwrap(),
        vec![
            expected_default_val.clone(),
            resolved_val.clone(),
            expected_default_val,
            resolved_val,
        ],
        "finally hooks must see structured default on fallback/error and resolved Value on success"
    );
}

// Opus SF1: Apply reconcile results even if provider emitted another status mid-reconcile.
#[tokio::test]
async fn opus_sf1_reconcile_applies_result_when_provider_changes_status_mid_reconcile() {
    let static_api = StaticOpenFeature::new();
    let transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let tl = Arc::clone(&transitions);
    let context_changed_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&context_changed_count);

    let _sub = static_api.on(ProviderEvent::ContextChanged, move |_| {
        cc.fetch_add(1, Ordering::SeqCst);
    });

    let holder: Arc<Mutex<Option<Arc<InMemoryProvider>>>> = Arc::new(Mutex::new(None));
    let holder_c = Arc::clone(&holder);
    let provider = Arc::new(
        InMemoryProvider::default()
            .with_name("MidReconcileStatusChange")
            .with_on_context_changed(move |old_ctx, new_ctx| {
                let log = Arc::clone(&tl);
                let h = Arc::clone(&holder_c);
                async move {
                    let new_tk = new_ctx.targeting_key().map(str::to_owned);
                    log.lock()
                        .unwrap()
                        .push((old_ctx.targeting_key().map(str::to_owned), new_tk.clone()));
                    if new_tk.as_deref() == Some("c1")
                        && let Some(p) = h.lock().unwrap().as_ref()
                    {
                        // Change status mid-reconcile from Reconciling -> Stale.
                        p.set_status(
                            ProviderStatus::Stale,
                            Some("mid-reconcile stale".to_owned()),
                            None,
                        );
                    }
                    Ok(())
                }
            }),
    );
    *holder.lock().unwrap() = Some(Arc::clone(&provider));

    static_api
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();

    static_api
        .set_context(context!(targeting_key: "c1"))
        .await
        .unwrap();
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
    assert_eq!(
        context_changed_count.load(Ordering::SeqCst),
        1,
        "ContextChanged must still be emitted even if provider changed status mid-reconcile"
    );

    static_api
        .set_context(context!(targeting_key: "c2"))
        .await
        .unwrap();
    assert_eq!(
        *transitions.lock().unwrap(),
        vec![
            (None, Some("c1".to_owned())),
            (Some("c1".to_owned()), Some("c2".to_owned())),
        ],
        "applied_context must have updated to c1 despite mid-reconcile status change"
    );
}

// Opus SF2: An init-failed provider that later emits Ready immediately runs catch-up
// on_context_changed without waiting for another set_context.
#[tokio::test]
async fn opus_sf2_late_ready_triggers_immediate_catchup() {
    let api_a = StaticOpenFeature::new();
    let catchup_done = Arc::new(Notify::new());
    let cd = Arc::clone(&catchup_done);
    let a_transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let at = Arc::clone(&a_transitions);

    let prov_a = Arc::new(
        InMemoryProvider::default()
            .with_name("InitFailThenLateReady")
            .with_on_initialize(|_| async { Err(EvaluationError::general("transient boot error")) })
            .with_on_context_changed(move |old_ctx, new_ctx| {
                let log = Arc::clone(&at);
                let done = Arc::clone(&cd);
                async move {
                    log.lock().unwrap().push((
                        old_ctx.targeting_key().map(str::to_owned),
                        new_ctx.targeting_key().map(str::to_owned),
                    ));
                    done.notify_one();
                    Ok(())
                }
            }),
    );

    assert!(
        api_a
            .set_provider_and_wait(Arc::clone(&prov_a))
            .await
            .is_err()
    );
    api_a
        .set_context(context!(targeting_key: "missed-u1"))
        .await
        .unwrap();
    assert!(a_transitions.lock().unwrap().is_empty());

    // Emit Ready via provider emitter — catch-up must run immediately with NO further set_context!
    prov_a.set_status(ProviderStatus::Ready, None, None);
    clock::timeout(Duration::from_secs(2), catchup_done.notified())
        .await
        .expect("late Ready must immediately spawn catch-up reconciliation");

    assert_eq!(
        *a_transitions.lock().unwrap(),
        vec![(None, Some("missed-u1".to_owned()))]
    );
}

// Opus SF2 Nit: A provider emitting Ready mid-initialize does NOT prematurely flip
// initialized=true or allow concurrent on_context_changed before initialize() returns.
#[tokio::test]
async fn opus_sf2_mid_init_ready_prevents_concurrent_reconcile() {
    let api_b = StaticOpenFeature::new();
    let init_emitted_ready = Arc::new(Notify::new());
    let release_init = Arc::new(Notify::new());
    let init_finished = Arc::new(AtomicBool::new(false));
    let reconcile_ran_during_init = Arc::new(AtomicBool::new(false));
    let catchup_b_done = Arc::new(Notify::new());

    let ier = Arc::clone(&init_emitted_ready);
    let ri = Arc::clone(&release_init);
    let if_flag = Arc::clone(&init_finished);
    let if_check = Arc::clone(&init_finished);
    let rdi = Arc::clone(&reconcile_ran_during_init);
    let cbd = Arc::clone(&catchup_b_done);

    let holder: Arc<Mutex<Option<Arc<InMemoryProvider>>>> = Arc::new(Mutex::new(None));
    let holder_c = Arc::clone(&holder);

    let prov_b = Arc::new(
        InMemoryProvider::default()
            .with_name("MidInitReadyProv")
            .with_on_initialize(move |_| {
                let h = Arc::clone(&holder_c);
                let emitted = Arc::clone(&ier);
                let release = Arc::clone(&ri);
                let finished = Arc::clone(&if_flag);
                async move {
                    if let Some(p) = h.lock().unwrap().as_ref() {
                        p.set_status(ProviderStatus::Ready, None, None);
                    }
                    emitted.notify_one();
                    release.notified().await;
                    finished.store(true, Ordering::SeqCst);
                    Ok(())
                }
            })
            .with_on_context_changed(move |_, _| {
                let check = Arc::clone(&if_check);
                let ran_early = Arc::clone(&rdi);
                let done = Arc::clone(&cbd);
                async move {
                    if !check.load(Ordering::SeqCst) {
                        ran_early.store(true, Ordering::SeqCst);
                    }
                    done.notify_one();
                    Ok(())
                }
            }),
    );
    *holder.lock().unwrap() = Some(Arc::clone(&prov_b));

    let api_b_init = api_b.clone();
    let prov_b_c = Arc::clone(&prov_b);
    let init_handle =
        tasks::spawn(async move { api_b_init.set_provider_and_wait(prov_b_c).await }).unwrap();
    init_emitted_ready.notified().await;

    // set_context while initialize() is still in flight (even after mid-init Ready!).
    api_b
        .set_context(context!(targeting_key: "during-init"))
        .await
        .unwrap();
    assert!(
        !reconcile_ran_during_init.load(Ordering::SeqCst),
        "mid-init Ready must NOT allow on_context_changed before initialize() returns"
    );

    release_init.notify_one();
    init_handle.await.unwrap().unwrap();
    clock::timeout(Duration::from_secs(2), catchup_b_done.notified())
        .await
        .expect("post-init catch-up must run once initialize() returns");
    assert!(!reconcile_ran_during_init.load(Ordering::SeqCst));
}

// Opus SF3: DynamicClient async *_with_options parity across all flag types.
#[tokio::test]
async fn opus_sf3_dynamic_client_all_typed_with_options_async_parity() {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct DynObj {
        tier: String,
    }

    let api = OpenFeature::new();
    api.set_provider_and_wait(InMemoryProvider::new([
        ("b", InMemoryFlag::bool_flag(true)),
        ("i", InMemoryFlag::static_value("v", 77_i64)),
        ("f", InMemoryFlag::static_value("v", 3.5_f64)),
        ("s", InMemoryFlag::static_value("v", "dyn-hello")),
        (
            "o",
            InMemoryFlag::static_value(
                "v",
                Value::Object(BTreeMap::from([("tier".to_owned(), Value::string("gold"))])),
            ),
        ),
    ]))
    .await
    .unwrap();

    let client = api.client();
    let ctx = context!(targeting_key: "dyn-user");
    let log = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new("dyn-async-inv", Arc::clone(&log)));
    let seen_hints = Arc::clone(&hook.seen_hints);
    let opts = EvaluationOptions::new()
        .with_hook(hook)
        .with_hint("trace_id", "dyn-trace");

    assert!(
        client
            .bool_value_with_options_async("b", false, &ctx, &opts)
            .await
    );
    assert_eq!(
        client
            .string_value_with_options_async("s", "def", &ctx, &opts)
            .await,
        "dyn-hello"
    );
    assert_eq!(
        client
            .int_value_with_options_async("i", 0, &ctx, &opts)
            .await,
        77
    );
    assert!(
        (client
            .float_value_with_options_async("f", 0.0, &ctx, &opts)
            .await
            - 3.5)
            .abs()
            < f64::EPSILON
    );
    let expected_val = Value::Object(BTreeMap::from([("tier".to_owned(), Value::string("gold"))]));
    assert_eq!(
        client
            .value_with_options_async("o", Value::Null, &ctx, &opts)
            .await,
        expected_val
    );
    let val_details = client
        .value_details_with_options_async("o", Value::Null, &ctx, &opts)
        .await;
    assert_eq!(val_details.value, expected_val);
    assert_eq!(val_details.variant.as_deref(), Some("v"));
    assert_eq!(
        client
            .object_value_with_options_async(
                "o",
                DynObj {
                    tier: "free".to_owned(),
                },
                &ctx,
                &opts,
            )
            .await,
        DynObj {
            tier: "gold".to_owned(),
        }
    );

    assert_eq!(seen_hints.lock().unwrap().len(), 7);
    assert!(
        seen_hints
            .lock()
            .unwrap()
            .iter()
            .all(|h| *h == Some(Value::string("dyn-trace")))
    );
}

// Astra MF1 + Opus SF: Never overwrite Fatal with Ready when on_context_changed returns Ok(()).
#[tokio::test]
async fn astra_mf1_mid_reconcile_fatal_stays_fatal_without_context_changed_or_ready() {
    let static_api = StaticOpenFeature::new();
    let reconcile_calls = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&reconcile_calls);

    let holder: Arc<Mutex<Option<Arc<InMemoryProvider>>>> = Arc::new(Mutex::new(None));
    let holder_c = Arc::clone(&holder);

    let provider = Arc::new(
        InMemoryProvider::default()
            .with_name("MidReconcileFatal")
            .with_on_context_changed(move |_, _| {
                let calls = Arc::clone(&rc);
                let h = Arc::clone(&holder_c);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if let Some(p) = h.lock().unwrap().as_ref() {
                        p.set_status(
                            ProviderStatus::Fatal,
                            Some("fatal mid-reconcile".to_owned()),
                            Some(EvaluationErrorCode::ProviderFatal),
                        );
                    }
                    Ok(())
                }
            }),
    );
    *holder.lock().unwrap() = Some(Arc::clone(&provider));

    static_api
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();

    let context_changed_count = Arc::new(AtomicUsize::new(0));
    let ready_count = Arc::new(AtomicUsize::new(0));
    let error_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&context_changed_count);
    let rdy = Arc::clone(&ready_count);
    let err = Arc::clone(&error_count);

    let _sub_cc = static_api.on(ProviderEvent::ContextChanged, move |_| {
        cc.fetch_add(1, Ordering::SeqCst);
    });
    let _sub_ready = static_api.on(ProviderEvent::Ready, move |_| {
        rdy.fetch_add(1, Ordering::SeqCst);
    });
    let _sub_err = static_api.on(ProviderEvent::Error, move |_| {
        err.fetch_add(1, Ordering::SeqCst);
    });

    // Reset ready_count after sticky Ready replay on handler registration.
    ready_count.store(0, Ordering::SeqCst);

    static_api
        .set_context(context!(targeting_key: "u1"))
        .await
        .unwrap();

    assert_eq!(
        static_api.provider_status(),
        ProviderStatus::Fatal,
        "Fatal status emitted mid-reconcile must never be overwritten with Ready"
    );
    assert_eq!(
        context_changed_count.load(Ordering::SeqCst),
        0,
        "must NOT emit ContextChanged for a Fatal provider"
    );
    assert_eq!(
        ready_count.load(Ordering::SeqCst),
        0,
        "must NOT emit Ready for a Fatal provider"
    );
    assert_eq!(error_count.load(Ordering::SeqCst), 1);

    // Subsequent context updates must skip the terminal Fatal provider.
    static_api
        .set_context(context!(targeting_key: "u2"))
        .await
        .unwrap();
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(static_api.provider_status(), ProviderStatus::Fatal);
    assert_eq!(context_changed_count.load(Ordering::SeqCst), 0);
    assert_eq!(ready_count.load(Ordering::SeqCst), 0);
}

// Astra MF2: Scope reconciliation results to affected binding domain(s), not all bindings
// sharing the same provider_id.
#[tokio::test]
async fn astra_mf2_shared_provider_domain_reconcile_is_scoped_to_affected_domain() {
    let static_api = StaticOpenFeature::new();
    let transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::new(make_domain_context_test_provider(
        "SharedBillingCheckout",
        Arc::clone(&transitions),
    ));

    static_api
        .set_domain_provider_and_wait("billing", Arc::clone(&shared))
        .await
        .unwrap();
    static_api
        .set_domain_provider_and_wait("checkout", Arc::clone(&shared))
        .await
        .unwrap();

    let billing_client = static_api.named_client("billing");
    let checkout_client = static_api.named_client("checkout");

    let billing_reconciling = Arc::new(AtomicUsize::new(0));
    let billing_ctx_changed = Arc::new(AtomicUsize::new(0));
    let checkout_reconciling = Arc::new(AtomicUsize::new(0));
    let checkout_ctx_changed = Arc::new(AtomicUsize::new(0));

    let br = Arc::clone(&billing_reconciling);
    let bc = Arc::clone(&billing_ctx_changed);
    let cr = Arc::clone(&checkout_reconciling);
    let cc = Arc::clone(&checkout_ctx_changed);

    let _sub_br = billing_client.on(ProviderEvent::Reconciling, move |_| {
        br.fetch_add(1, Ordering::SeqCst);
    });
    let _sub_bc = billing_client.on(ProviderEvent::ContextChanged, move |_| {
        bc.fetch_add(1, Ordering::SeqCst);
    });
    let _sub_cr = checkout_client.on(ProviderEvent::Reconciling, move |_| {
        cr.fetch_add(1, Ordering::SeqCst);
    });
    let _sub_cc = checkout_client.on(ProviderEvent::ContextChanged, move |_| {
        cc.fetch_add(1, Ordering::SeqCst);
    });

    // Update ONLY "billing" domain context.
    static_api
        .set_domain_context("billing", context!(targeting_key: "B"))
        .await
        .unwrap();

    assert_eq!(
        *transitions.lock().unwrap(),
        vec![(None, Some("B".to_owned()))]
    );
    assert_eq!(billing_reconciling.load(Ordering::SeqCst), 1);
    assert_eq!(billing_ctx_changed.load(Ordering::SeqCst), 1);
    assert_eq!(
        checkout_reconciling.load(Ordering::SeqCst),
        0,
        "unaffected domain sharing the same provider must NOT emit Reconciling"
    );
    assert_eq!(
        checkout_ctx_changed.load(Ordering::SeqCst),
        0,
        "unaffected domain sharing the same provider must NOT emit ContextChanged"
    );
    assert_eq!(billing_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(checkout_client.provider_status(), ProviderStatus::Ready);

    // Updating "checkout" next must observe its untouched initial applied_context (None), NOT "B"!
    static_api
        .set_domain_context("checkout", context!(targeting_key: "C"))
        .await
        .unwrap();

    assert_eq!(
        *transitions.lock().unwrap(),
        vec![(None, Some("B".to_owned())), (None, Some("C".to_owned())),],
        "checkout's applied_context must NOT have been overwritten by billing's reconciliation"
    );
    assert_eq!(billing_ctx_changed.load(Ordering::SeqCst), 1);
    assert_eq!(checkout_reconciling.load(Ordering::SeqCst), 1);
    assert_eq!(checkout_ctx_changed.load(Ordering::SeqCst), 1);
}

// Astra SF: An already-initialized provider that temporarily transitions to NotReady
// tracks missed context updates and runs catch-up automatically once it emits Ready.
#[tokio::test]
async fn astra_sf_initialized_provider_temporary_not_ready_catches_up_on_ready() {
    let static_api = StaticOpenFeature::new();
    let transitions: TransitionLog = Arc::new(Mutex::new(Vec::new()));
    let tl = Arc::clone(&transitions);

    let provider = Arc::new(
        InMemoryProvider::default()
            .with_name("TempNotReadyProvider")
            .with_on_context_changed(move |old_ctx, new_ctx| {
                let log = Arc::clone(&tl);
                async move {
                    log.lock().unwrap().push((
                        old_ctx.targeting_key().map(str::to_owned),
                        new_ctx.targeting_key().map(str::to_owned),
                    ));
                    Ok(())
                }
            }),
    );

    static_api
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .unwrap();
    static_api
        .set_context(context!(targeting_key: "C0"))
        .await
        .unwrap();
    assert_eq!(
        *transitions.lock().unwrap(),
        vec![(None, Some("C0".to_owned()))]
    );

    // Already-initialized provider temporarily transitions to NotReady.
    provider.set_status(
        ProviderStatus::NotReady,
        Some("reconnecting".to_owned()),
        None,
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::NotReady);

    // Context change settles while provider is NotReady (cannot reconcile yet).
    static_api
        .set_context(context!(targeting_key: "C1"))
        .await
        .unwrap();
    assert_eq!(
        *transitions.lock().unwrap(),
        vec![(None, Some("C0".to_owned()))],
        "NotReady provider must be skipped during set_context"
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::NotReady);

    let catchup_settled = Arc::new(Notify::new());
    let cs = Arc::clone(&catchup_settled);
    let _sub_cc = static_api.on(ProviderEvent::ContextChanged, move |_| {
        cs.notify_one();
    });

    // Provider emits Ready -> catch-up on_context_changed(C0, C1) must run automatically!
    provider.set_status(ProviderStatus::Ready, None, None);
    clock::timeout(Duration::from_secs(2), catchup_settled.notified())
        .await
        .expect("emitting Ready after temporary NotReady must trigger automatic catch-up");

    assert_eq!(
        *transitions.lock().unwrap(),
        vec![
            (None, Some("C0".to_owned())),
            (Some("C0".to_owned()), Some("C1".to_owned())),
        ]
    );
    assert_eq!(static_api.provider_status(), ProviderStatus::Ready);
}
