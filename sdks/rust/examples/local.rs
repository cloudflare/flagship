//! Wait-free, in-process local flag evaluation with background `/definitions`
//! polling and a zero-allocation callback [`LoggingHook`].
//!
//! Requires `FLAGSHIP_ACCOUNT_ID`, `FLAGSHIP_APP_ID`, and `FLAGSHIP_READ_TOKEN`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::sync::Arc;
use std::time::Duration;

use cloudflare_flagship::{FlagshipClient, FlagshipServerConfig, LoggingHook, context};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let account_id = std::env::var("FLAGSHIP_ACCOUNT_ID")?;
    let app_id = std::env::var("FLAGSHIP_APP_ID")?;
    let read_token = std::env::var("FLAGSHIP_READ_TOKEN")?;

    let config = FlagshipServerConfig::builder(account_id, app_id)
        .auth_token(read_token)
        .with_local_evaluation(Duration::from_secs(30))
        .hook(Arc::new(LoggingHook::with_sink(|event| {
            eprintln!(
                "{:?}: flag={} reason={:?}",
                event.kind, event.flag_key, event.reason
            );
        })))
        .build()?;

    let client = FlagshipClient::new_server(config).await?;
    let ctx = context!(
        targeting_key: "user-123",
        "plan" => "premium",
    );

    let dark_mode = client.bool_value("dark-mode", false, &ctx);
    let details = client.bool_details("premium-features", false, &ctx);

    println!("dark-mode: {dark_mode}");
    println!(
        "premium-features: value={} reason={:?} variant={:?}",
        details.value, details.reason, details.variant
    );

    client.shutdown().await;
    Ok(())
}
