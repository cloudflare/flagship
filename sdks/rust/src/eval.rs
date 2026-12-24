//! Pure, runtime-free local flag evaluation engine for Cloudflare Flagship.
//!
//! This module implements the exact Cloudflare Flagship evaluation algorithm
//! (targeting rules, nested dotted attribute paths, ECMAScript `Number::toString`
//! coercions, `SemVer` comparisons, and `MurmurHash3` percentage rollouts) with
//! zero async runtime or HTTP dependencies.
//!
//! Most applications should enable the default `client` feature and use the
//! high-level `FlagshipClient` or `FlagshipStaticClient`, which build on this
//! engine to add OpenFeature v0.9.0, background polling, OFREP, and real-time
//! SSE. Use [`crate::eval`] directly (with `default-features = false`, pulling
//! in only `serde`, `serde_json`, and `ryu-js`) when you want to evaluate
//! Flagship `/definitions` payloads in a synchronous, WebAssembly, FFI, or
//! custom-transport environment.
//!
//! On WebAssembly targets without an OS entropy source (such as
//! `wasm32-unknown-unknown`), callers evaluating random percentage rollouts
//! without a rollout attribute should provide a custom [`BucketRandom`]
//! (for example, backed by `crypto.getRandomValues` or a host RNG) via
//! [`ValidatedSnapshot::evaluate_with_random`] or
//! [`FlagRef::evaluate_with_random`] instead of [`ProductionBucketRandom`].
//!
//! # Architecture
//!
//! - [`WireDefinitions`] parses raw Flagship `/definitions` JSON envelopes while
//!   isolating malformed individual flags and preserving `metadata.version`.
//! - [`ValidatedSnapshot`] compiles valid flags into an immutable, `Arc`-friendly
//!   snapshot with pre-split dotted attribute paths, pre-normalized case-insensitive
//!   matchers, and indexed variations.
//! - [`FlagRef`] holds a borrowed handle to a single compiled flag for repeated
//!   evaluations without repeating hash-map lookups.
//! - [`ContextLookup`] allows zero-copy, zero-allocation evaluation directly over
//!   borrowed [`BTreeMap<String, Value>`](std::collections::BTreeMap),
//!   [`HashMap<String, Value>`](std::collections::HashMap), or custom user structs,
//!   and also supports [`serde_json::Map`].
//!
//! # Quickstart
//!
//! ```
//! use std::collections::BTreeMap;
//! use cloudflare_flagship::eval::{
//!     EvaluationReason, ValidatedSnapshot, Value, WireDefinitions,
//! };
//!
//! let raw_json = r#"{
//!   "flags": {
//!     "new-checkout": {
//!       "key": "new-checkout",
//!       "enabled": true,
//!       "default_variation": "off",
//!       "variations": { "on": true, "off": false },
//!       "rules": [
//!         {
//!           "conditions": [
//!             { "attribute": "plan", "operator": "equals", "value": "enterprise" }
//!           ],
//!           "serve_variation": "on"
//!         }
//!       ]
//!     }
//!   }
//! }"#;
//!
//! let wire: WireDefinitions = serde_json::from_str(raw_json)?;
//! let snapshot = ValidatedSnapshot::from_wire(wire);
//!
//! let mut ctx = BTreeMap::new();
//! ctx.insert("targetingKey".to_owned(), Value::from("user-123"));
//! ctx.insert("plan".to_owned(), Value::from("enterprise"));
//!
//! let outcome = snapshot.evaluate_bool("new-checkout", &ctx, "account-id")?;
//! assert!(outcome.value);
//! assert_eq!(outcome.variant.as_deref(), Some("on"));
//! assert_eq!(outcome.reason, EvaluationReason::TargetingMatch);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Zero-Allocation Typed Contexts
//!
//! Implement [`ContextLookup`] directly on your own request struct (overriding
//! [`ContextLookup::get_ref`] for borrowed primitive/string attributes) to avoid
//! building an intermediate map on every request:
//!
//! ```
//! use std::borrow::Cow;
//! use cloudflare_flagship::eval::{ContextLookup, Value, ValueRef};
//!
//! struct RequestContext<'a> {
//!     user_id: &'a str,
//!     plan: &'a str,
//!     seat_count: i64,
//! }
//!
//! impl ContextLookup for RequestContext<'_> {
//!     fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
//!         match key {
//!             "targetingKey" => Some(Cow::Owned(Value::from(self.user_id))),
//!             "plan" => Some(Cow::Owned(Value::from(self.plan))),
//!             "seats" => Some(Cow::Owned(Value::from(self.seat_count))),
//!             _ => None,
//!         }
//!     }
//!
//!     fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
//!         match key {
//!             "targetingKey" => Some(ValueRef::Str(self.user_id)),
//!             "plan" => Some(ValueRef::Str(self.plan)),
//!             "seats" => Some(ValueRef::Int(self.seat_count)),
//!             _ => None,
//!         }
//!     }
//!
//!     fn targeting_key(&self) -> Option<&str> {
//!         Some(self.user_id)
//!     }
//! }
//! ```

mod coercion;
mod context;
mod definitions;
mod evaluator;
mod murmur;
mod types;
mod value;

pub use context::{ContextLookup, InlineStr, ValueRef};
pub use definitions::{FlagRef, ValidatedSnapshot, WireDefinitions};
pub use evaluator::{evaluate_bool, evaluate_float, evaluate_int, evaluate_string, evaluate_value};
pub use murmur::{murmurhash3, rollout_bucket, rollout_seed};
pub use types::{BucketRandom, EvalError, EvalOutcome, EvaluationReason, ProductionBucketRandom};
pub use value::{Value, ValueDeserializeError, ValueDeserializer};

/// Formats an `f64` identically to ECMAScript `Number::toString(x, 10)` (ES262 6.1.6.1.20),
/// including exact IEEE-754 decimal midpoint round-ties-to-even tie-breaking.
#[must_use]
pub fn format_js_number(value: f64) -> String {
    coercion::js_string_f64(value)
}

/// Returns the exact UTF-8 byte length of [`format_js_number`] without allocating.
#[must_use]
pub fn format_js_number_len(value: f64) -> usize {
    coercion::js_string_f64_len(value)
}
