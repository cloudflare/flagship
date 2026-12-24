//! Centralized runtime abstractions for clocks and tracked background tasks.
//!
//! Direct calls to `tokio::spawn`, `std::time::Instant::now`,
//! `tokio::time::Instant::now`, and `std::thread::sleep` are forbidden by
//! `clippy.toml` across the workspace so that all time and task lifecycles flow
//! through this module.

pub mod clock;
pub mod tasks;

#[cfg(test)]
pub use clock::TokioVirtualClock;
pub use clock::{Clock, ManualClock, SystemClock};
pub use tasks::{RuntimeError, TaskTracker};
