//! Remote flag evaluation through the built-in OpenFeature v0.9.0 runtime and
//! [`FlagshipClient`], with optional LRU+TTL caching and redacted hooks.
//!
//! Requires `FLAGSHIP_ACCOUNT_ID`, `FLAGSHIP_APP_ID`, and `FLAGSHIP_AUTH_TOKEN`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::sync::Arc;
use std::time::Duration;

use cloudflare_flagship::{
    FlagshipServerConfig, FlagshipServerProvider, LoggingHook, OpenFeature, TelemetryHook, context,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct ThemeConfig {
    accent: String,
    compact: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let account_id = std::env::var("FLAGSHIP_ACCOUNT_ID")?;
    let app_id = std::env::var("FLAGSHIP_APP_ID")?;
    let auth_token = std::env::var("FLAGSHIP_AUTH_TOKEN")?;

    let logging = Arc::new(LoggingHook::with_sink(|event| {
        eprintln!(
            "{:?}: flag={} is_error={}",
            event.kind, event.flag_key, event.is_error
        );
    }));
    let telemetry = Arc::new(TelemetryHook::with_sink(|event| {
        let _ = (event.flag_key, event.reason, event.variant);
    }));

    let config = FlagshipServerConfig::builder(account_id, app_id)
        .auth_token(auth_token)
        .cache_ttl(Duration::from_secs(30))
        .cache_capacity(1_000)
        .hook(logging)
        .hook(telemetry)
        .build()?;

    let api = OpenFeature::new();
    let provider = Arc::new(FlagshipServerProvider::new(config)?);
    api.set_provider_and_wait(provider).await?;

    let client = api.named_client("server-example");
    let ctx = context!(
        targeting_key: "user-123",
        "plan" => "premium",
        "country" => "US",
        "age" => 25_i64,
    );

    let dark_mode = client.bool_value_async("dark-mode", false, &ctx).await;
    let welcome = client
        .string_value_async("welcome-message", "Welcome!", &ctx)
        .await;
    let max_uploads = client.int_value_async("max-uploads", 10, &ctx).await;
    let sample_rate = client.float_value_async("sample-rate", 0.5, &ctx).await;
    let theme = client
        .object_details_async::<ThemeConfig>("theme-config", ThemeConfig::default(), &ctx)
        .await;
    let details = client
        .bool_details_async("premium-features", false, &ctx)
        .await;

    println!("dark-mode: {dark_mode}");
    println!("welcome-message: {welcome:?}");
    println!("max-uploads: {max_uploads}");
    println!("sample-rate: {sample_rate}");
    println!("theme-config: {:?}", theme.value);
    println!(
        "premium-features: value={} reason={:?} variant={:?}",
        details.value, details.reason, details.variant
    );

    api.shutdown().await;
    Ok(())
}
