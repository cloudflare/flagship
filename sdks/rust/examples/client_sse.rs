//! Client-side static-context evaluation with OFREP bulk fetches, real-time SSE
//! configuration notifications, and `pause` / `resume` lifecycle management.
//!
//! Requires `FLAGSHIP_ACCOUNT_ID`, `FLAGSHIP_APP_ID`, and `FLAGSHIP_AUTH_TOKEN`.

#![allow(clippy::print_stdout)]

use std::time::Duration;

use cloudflare_flagship::{
    EvaluationContext, FlagshipClientConfig, FlagshipStaticClient, ProviderEvent,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let account_id = std::env::var("FLAGSHIP_ACCOUNT_ID")?;
    let app_id = std::env::var("FLAGSHIP_APP_ID")?;
    let auth_token = std::env::var("FLAGSHIP_AUTH_TOKEN")?;

    let config = FlagshipClientConfig::builder(account_id, app_id)
        .auth_token(auth_token)
        .enable_sse(true)
        .refresh_interval(Some(Duration::from_secs(30)))
        .build()?;

    let initial_ctx = EvaluationContext::new()
        .with_targeting_key("user-123")
        .with("plan", "free");

    let client = FlagshipStaticClient::new(config, initial_ctx).await?;
    let sub = client.on(ProviderEvent::ConfigurationChanged, |event| {
        println!("flags changed via SSE: {:?}", event.flags_changed);
    });

    let dark_mode = client.bool_value("dark-mode", false);
    println!("dark-mode (free): {dark_mode}");

    // Reconcile when the active user's plan changes.
    client
        .set_context(
            EvaluationContext::new()
                .with_targeting_key("user-123")
                .with("plan", "enterprise"),
        )
        .await?;
    println!(
        "dark-mode (enterprise): {}",
        client.bool_value("dark-mode", false)
    );

    client.pause();
    client.resume();
    sub.unsubscribe();
    client.shutdown().await;
    Ok(())
}
