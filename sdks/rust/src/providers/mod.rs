//! Flagship server and client OpenFeature provider implementations.
//!
//! - [`server`]: [`FlagshipServerProvider`] supporting both remote `/evaluate`
//!   (with optional LRU+TTL caching) and local `/definitions` evaluation
//!   (wait-free `ArcSwap` snapshots + single-writer background polling).
//! - [`client`]: [`FlagshipClientProvider`] supporting OFREP bulk evaluation
//!   (`POST /ofrep/v1/evaluate/flags`), real-time SSE configuration streams,
//!   `pause`/`resume`, and static context reconciliation.
//!
//! Shared HTTP transport policies ([`HeaderFactory`], [`TimeoutPolicy`],
//! [`DEFAULT_REQUEST_TIMEOUT`], [`DEFAULT_CONNECT_TIMEOUT`]) are re-exported
//! directly from this module.

pub mod client;
pub mod server;

#[allow(dead_code, unused_imports)]
pub(crate) mod transport;

pub use client::{
    CLIENT_PROVIDER_NAME, ClientConfigError, ClientEventSubscription,
    DEFAULT_SSE_INACTIVITY_TIMEOUT, FlagshipClientConfig, FlagshipClientConfigBuilder,
    FlagshipClientProvider, OfrepBulkSnapshot, ReconcileSnapshotPolicy,
};
pub use server::{
    DEFAULT_CACHE_CAPACITY, DEFAULT_POLL_INTERVAL, FlagshipServerConfig,
    FlagshipServerConfigBuilder, FlagshipServerProvider, SERVER_PROVIDER_NAME, ServerConfigError,
    ServerEvaluationMode, ServerEventSubscription,
};
pub use transport::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, HeaderFactory, TimeoutPolicy,
};

#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use transport::{HttpTransport, HttpTransportConfig, SseResponseStream, TransportError};
