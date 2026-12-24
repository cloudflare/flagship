//! OpenFeature v0.9.0 runtime implementation for Cloudflare Flagship.
//!
//! Provides the complete OpenFeature v0.9.0 dynamic-context ([`OpenFeature`],
//! [`DynamicClient`]) and static-context ([`StaticOpenFeature`], [`StaticClient`])
//! APIs with wait-free [`arc_swap::ArcSwap`] reads, zero-allocation layered
//! [`ContextView`], lazy per-hook [`HookData`], single-queue draining
//! [`EventDispatcher`], and direct [`Value::deserialize_into`] struct deserialization.

pub mod api;
pub mod client;
pub mod context;
pub mod details;
pub mod error;
pub mod events;
pub mod hooks;
pub mod metadata;
pub mod provider;
mod registry;
pub mod timestamp;

pub use crate::context;
pub use crate::eval::Value;
pub use api::{OpenFeature, StaticOpenFeature};
pub use client::{DynamicClient, StaticClient};
pub use context::{
    ContextValue, ContextView, EvaluationContext, current_transaction_context,
    with_transaction_context,
};
pub use details::{EvaluationDetails, EvaluationReason, ResolutionDetails};
pub use error::{EvaluationError, EvaluationErrorCode};
pub use events::{
    EventDetails, EventDispatcher, EventHandler, EventStream, ProviderEvent, ProviderStatus,
    Subscription,
};
pub use hooks::{
    EvaluationOptions, FlagType, Hook, HookContext, HookData, HookHints, LoggingEvent,
    LoggingEventKind, LoggingHook,
};
pub use metadata::{ClientMetadata, FlagMetadata, FlagMetadataValue, ProviderMetadata};
pub use provider::{
    BoxFuture, ContextChangedCallback, ContextEvaluator, InMemoryFlag, InMemoryProvider,
    InitCallback, NoOpProvider, ProviderKind, Resolution, ShutdownCallback,
};
pub use timestamp::{Timestamp, TimestampError};
