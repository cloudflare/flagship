//! Synchronous, runtime-free local flag evaluation using only
//! `cloudflare_flagship::eval` (`default-features = false`, zero async or HTTP
//! dependencies).

#![allow(clippy::print_stdout)]

use std::collections::BTreeMap;

use cloudflare_flagship::eval::{ValidatedSnapshot, Value, WireDefinitions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_definitions = r#"{
      "flags": {
        "new-checkout": {
          "key": "new-checkout",
          "enabled": true,
          "default_variation": "off",
          "variations": { "on": true, "off": false },
          "rules": [
            {
              "conditions": [
                { "attribute": "plan", "operator": "equals", "value": "enterprise" }
              ],
              "serve_variation": "on"
            }
          ]
        }
      }
    }"#;

    let wire: WireDefinitions = serde_json::from_str(raw_definitions)?;
    let snapshot = ValidatedSnapshot::from_wire(wire);

    let mut ctx = BTreeMap::new();
    ctx.insert("targetingKey".to_owned(), Value::from("user-123"));
    ctx.insert("plan".to_owned(), Value::from("enterprise"));

    let outcome = snapshot.evaluate_bool("new-checkout", &ctx, "account-id")?;
    println!(
        "new-checkout: value={} variant={:?} reason={:?}",
        outcome.value, outcome.variant, outcome.reason
    );

    Ok(())
}
