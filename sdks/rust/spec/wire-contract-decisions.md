# Cloudflare Flagship HTTP Wire-Contract Decisions

This specification records the public HTTP wire contract expected by the Rust SDK (`cloudflare_flagship::eval`, `cloudflare_flagship::proto`, and the Server/Client OpenFeature providers) across Flagship's evaluation, definitions, OFREP, and configuration-event endpoints.

Every row records:

1. **Public HTTP Contract** (endpoints, request/response shapes, status codes, headers, and framing).
2. **Rust SDK Policy** across `src/eval/`, `src/proto/`, and the high-level Server/Client OpenFeature providers.
3. **Verification Tests** in `sdks/rust/tests/` and inline unit tests.

---

## 1. Public HTTP Endpoints Overview

| Endpoint                                      | Request                                                                                                                                                                    | Success / Conditional Responses                                                                                                                                                                                                      | Error & Metadata Behavior                                                                                                                                                                                                                                                  |
| --------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /definitions`                            | Optional `If-None-Match` header; bearer / custom auth headers.                                                                                                             | `200 OK` JSON `{ "flags": { ... }, "metadata"?: { "version"?: "<64-hex>" }, "eventStreams"?: [...] }` with `ETag`; or `304 Not Modified`.                                                                                            | Envelope must be a JSON object with a JSON object `flags` map. Per-flag compilation is isolated so one malformed flag does not break valid siblings. Per-flag `metadata` is returned verbatim; the SDK filters to scalar OpenFeature metadata values.                      |
| `GET /evaluate`                               | Query params: `flagKey=<key>` plus flat scalar context attributes.                                                                                                         | `200 OK` JSON `{ "flagKey", "value", "variant", "reason", "metadata"? }`.                                                                                                                                                            | Query parameter values `"true"`/`"false"` and canonical finite safe JS numbers are coerced to booleans/numbers on the server; all other values remain strings.                                                                                                             |
| `POST /evaluate`                              | JSON body `{ "flagKey": "<key>", "context"?: { ... } }`.                                                                                                                   | `200 OK` JSON `{ "flagKey", "value", "variant", "reason", "metadata"? }`.                                                                                                                                                            | `400` / `404` / `5xx` error responses carry an OpenFeature `errorCode` (e.g., `INVALID_CONTEXT`, `FLAG_NOT_FOUND`, `PARSE_ERROR`). Disabled flags return `reason: "DISABLED"` alongside the default variation's `value` and `variant` for backwards compatibility.         |
| `POST /ofrep/v1/evaluate/flags/{key}`         | JSON body `{ "context"?: { ... } }`.                                                                                                                                       | `200 OK` JSON `{ "key", "reason", "value"?, "variant"?, "metadata"? }`.                                                                                                                                                              | Single-flag OFREP evaluation. Disabled flags omit `value` and `variant` (`reason: "DISABLED"`). Config/evaluation failures return an OFREP error response with `errorCode` (e.g., `PARSE_ERROR`, `FLAG_NOT_FOUND`).                                                        |
| `POST /ofrep/v1/evaluate/flags`               | JSON body `{ "context"?: { ... } }`; optional `If-None-Match` header and optional `?flagConfigEtag=<64-hex>` hint query parameter.                                         | `200 OK` JSON `{ "flags": [...], "metadata"?: { "version"?: "<64-hex>" }, "eventStreams"?: [...] }` with `ETag`; or `304 Not Modified` when `If-None-Match` matches (suppressed when `?flagConfigEtag=` or SSE discovery is active). | Bulk OFREP evaluation isolates per-flag failures as `{ "key", "errorCode", "errorDetails" }` entries alongside successful flags. Disabled flags omit `value` and `variant`. Non-scalar metadata entries may appear on the wire and are filtered client-side.               |
| `GET .../configuration-events?ticket=<token>` | `Accept: text/event-stream`, `Cache-Control: no-cache`, **only** the single `ticket` query param (`^[A-Za-z0-9_-]{43}$`), no `Upgrade: websocket`, no auth/cookie headers. | `200 OK` `text/event-stream` emitting `: connected\n\n`, periodic `: keepalive\n\n`, and `data: {"type":"refetchEvaluation","etag"?: "<64-hex>"}\n\n` frames.                                                                        | Rejects non-`GET` with `405`, `Upgrade: websocket` with `426`, malformed account/app path segments with `404`, missing/extra query params or invalid/expired tickets with `401`, rate limits with `429` + `Retry-After`, and transient upstream/limiter errors with `503`. |

> **Operator Inventory Note**: Flagship flag targeting rules define **13 operators**:
> `equals`, `not_equals`, `greater_than`, `less_than`, `greater_than_or_equals`, `less_than_or_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has`, `not_has`.

---

## 2. Wire-Contract Decision Table

| #       | Area                                                              | Public HTTP Contract                                                                                                                                                                                                                                                                                                                                                                                                                                                              | Rust SDK Policy                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | Verification Tests                                                                                                                                                                                                                                                                                                                |
| ------- | ----------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **W1**  | **Definitions envelope & per-flag isolation**                     | `GET /definitions` returns a JSON object containing a JSON object `flags` map (plus optional `metadata.version` and `eventStreams`). A malformed entry for one flag must not break evaluation of sibling flags.                                                                                                                                                                                                                                                                   | `WireDefinitions` / `ValidatedSnapshot` (`src/eval/definitions.rs`) rejects non-object envelopes, positional arrays, duplicate `flags`/`metadata` keys, and non-object `flags`. Each flag compiles independently; malformed flags become isolated `FlagEntry::Invalid(EvalError::ParseError)` entries while valid siblings remain evaluable. `parse_definitions_response` caps bodies at 32 MiB and 10,000 flags.                                                                                                                                                                                                                                                                                                                                                                                                                                                           | `eval::definitions::tests::malformed_sibling_flag_is_isolated_without_breaking_valid_flags`, `eval_differential_ts::recorded_evaluation_cases_match_across_snapshot_and_context_types`                                                                                                                                            |
| **W2**  | **Flag key consistency (`flag.key == mapKey`)**                   | Each entry under `flags[key]` in `GET /definitions` carries a `"key"` field matching its map key; single-flag evaluation may return `PARSE_ERROR` when a stored flag's `"key"` mismatches, whereas OFREP bulk keys each result by map key.                                                                                                                                                                                                                                        | `ValidatedSnapshot` (`src/eval/definitions.rs`) enforces `definition_key == lookup_key`, isolating mismatches as `EvalError::ParseError`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | `eval::evaluator::tests::malformed_flag_fields_return_parse_error`, `eval_differential_ts::malformed_flag_isolation_and_non_boolean_case_sensitive`                                                                                                                                                                               |
| **W3**  | **Rules, conditions, 13 operators & nesting depth `<= 5`**        | Rules in `GET /definitions` arrive pre-sorted in evaluation order. Valid rules use the 13 operators above, `logical_operator` (`AND` / `OR`), condition nesting depth `<= 5`, an explicit `value` property on leaf conditions, and finite rollout `percentage` in `0..=100` with optional string `attribute`.                                                                                                                                                                     | `ValidatedSnapshot` (`src/eval/definitions.rs`) validates all rules, all 13 operators, `AND`/`OR` clauses, `depth <= 5`, required `value` field, and finite rollout `0.0..=100.0` (with the explicit W4b/W5 policies below). Rules evaluate strictly in wire array order (any residual `priority` field is ignored).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `eval::evaluator::tests::logical_condition_depth_is_capped_at_five`, `eval::evaluator::tests::rules_are_evaluated_in_wire_array_order`, `eval_cases_parity::passes_every_evaluation_case_in_cases_json_with_btree_and_json_map_contexts`                                                                                          |
| **W4a** | **Leaf `case_sensitive` & string-only folding**                   | Leaf conditions default to case-sensitive (`case_sensitive` omitted or `true`); `case_sensitive: false` on a leaf condition applies locale-independent lowercase folding **only when both compared values are strings** (booleans/numbers compare case-sensitively via JS `String(x)`). Rule-level `case_sensitive` is ignored.                                                                                                                                                   | `ValidatedSnapshot` (`src/eval/definitions.rs`, `src/eval/evaluator.rs`) evaluates `case_sensitive != Some(Bool(false))`, ignores rule-level `case_sensitive`, and applies ECMAScript `toLowerCase()` only for string-to-string pairs across `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has`, and `not_has`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | `eval_case_sensitive::*`, `eval_differential_ts::recorded_targeting_vectors_cover_dotted_paths_coercions_and_case_sensitivity`                                                                                                                                                                                                    |
| **W4b** | **Non-boolean `case_sensitive` values**                           | Some strict HTTP validation paths reject non-boolean `case_sensitive` (`"false"`, `null`, `0`) with `PARSE_ERROR`, while lenient paths and the evaluator treat any value other than boolean `false` as case-sensitive.                                                                                                                                                                                                                                                            | `ValidatedSnapshot` (`src/eval/definitions.rs`) treats any non-boolean `case_sensitive` value as case-sensitive (`!= Some(Bool(false))`) rather than failing the flag.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | `eval_case_sensitive::non_boolean_and_rule_level_case_sensitive_values_are_ignored`, `eval_differential_ts::malformed_flag_isolation_and_non_boolean_case_sensitive`                                                                                                                                                              |
| **W5**  | **Flag `metadata` scalar filtering**                              | Strict single-flag responses reject non-object or non-primitive `metadata` values (`null`, nested object, array) with `PARSE_ERROR`, whereas `GET /definitions`, OFREP bulk, and other responses may forward raw non-scalar `metadata` values verbatim.                                                                                                                                                                                                                           | **Unified client-safe filtering across all SDK modes**: `ValidatedSnapshot` (`src/eval/definitions.rs`) accepts valid JSON flags with mixed or non-object `metadata` and **silently filters** non-primitive entries (`null`, object, array, non-finite `f64`) while preserving valid `string \| boolean \| finite number` entries. `proto::codec` (`parse_evaluate_response`, `parse_ofrep_bulk_response`, `parse_ofrep_single_response`) preserves the raw JSON object (or empty map if non-object), and both `FlagshipServerProvider` (`src/providers/server.rs`) and `FlagshipClientProvider` (`src/providers/client.rs`) filter to OpenFeature scalar `FlagMetadataValue` (`Bool \| Int \| Float(finite) \| String`).                                                                                                                                                   | `eval::evaluator::tests::unsupported_metadata_entries_and_non_object_metadata_are_filtered_silently`, `eval_differential_ts::scalar_metadata_filtering_preserves_valid_primitives`, `ts_parity_matrix::p2_1_local_mode_silently_filters_unsupported_metadata_matching_remote`, `wire_contract_ts::ofrep_bulk_responses_roundtrip` |
| **W6**  | **`DISABLED` flag wire representation & caller default**          | `GET`/`POST /evaluate` returns `{ "flagKey", "value", "variant", "reason": "DISABLED", "metadata"? }` for backwards compatibility. OFREP (`POST /ofrep/v1/evaluate/flags` and `.../{key}`) **omits `value` and `variant`** when `reason == "DISABLED"` (code-default contract).                                                                                                                                                                                                   | `eval::ValidatedSnapshot` returns the default variation value, `variant`, `reason: Disabled`, and `flag_metadata` for pure evaluator parity. `proto::codec::parse_evaluate_response` allows missing `value` when `reason == "DISABLED"`, and `parse_ofrep_*` represents omitted `value`/`variant` as `None`. High-level `FlagshipServerProvider` (Local & Remote) and `FlagshipClientProvider` (OFREP) intercept `DISABLED` **before type-checking**, return the caller's `default_value` with `variant: None` and preserved `flag_metadata`, and never cache `DISABLED` in Remote mode.                                                                                                                                                                                                                                                                                    | `ts_parity_matrix::disabled_flag_returns_caller_default_*`, `wire_contract_ts::ofrep_bulk_responses_roundtrip`, `wire_contract_ts::ofrep_single_and_error_responses_roundtrip`                                                                                                                                                    |
| **W7**  | **Evaluation context limits & `Timestamp` encoding**              | `POST /evaluate` and OFREP `context` must be a JSON object with `<= 100` top-level entries, top-level keys of `1..=256` UTF-16 code units, nesting depth `<= 10` (top-level values at depth 1), `<= 10,000` visited nodes, finite numbers, ISO-8601 UTC timestamps (`±8.64e15 ms`), and serialized UTF-8 byte size `<= 32,768` bytes (`JSON.stringify`). Nested empty/long keys, strings `> 16 KiB`, and arrays `> 1,000` items are valid if within node and 32 KiB byte budgets. | `proto::context` (`normalize_context`, `validate_context_view`) enforces the exact same limits byte-for-byte, including UTF-16 code-unit top-level key length, exact ES262 `JSON.stringify` UTF-8 byte counting (zero-allocation in `validate_context_view`), and ECMAScript `Date.prototype.toISOString()` formatting (`.sssZ`, ms truncation, extended `±YYYYYY` years, rejecting timestamps outside `±8.64e15 ms`).                                                                                                                                                                                                                                                                                                                                                                                                                                                      | `ts_parity_matrix::context_validation_matches_data_plane_schemas`, `wire_contract_ts::valid_evaluate_and_ofrep_request_fixtures`, `wire_contract_ts::invalid_context_and_flag_key_rejection_fixtures`                                                                                                                             |
| **W8**  | **Flag key validation (`flagKey`)**                               | Valid flag keys are non-empty, `<= 64` characters, matching `^[a-zA-Z0-9_-]+$` (the server trims `POST /evaluate` `body.flagKey` before validating).                                                                                                                                                                                                                                                                                                                              | `proto::codec::validate_flag_key` (`src/proto/codec.rs`) enforces non-empty, `<= 64` bytes, ASCII `[a-zA-Z0-9_-]+` **without** silently trimming surrounding whitespace, rejecting whitespace-padded keys early client-side to avoid key-aliasing bugs.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | `ts_parity_matrix::p2_5_remote_404_preserves_explicit_error_code_and_rejects_whitespace_flag_key`, `wire_contract_ts::invalid_context_and_flag_key_rejection_fixtures`                                                                                                                                                            |
| **W9**  | **`GET /evaluate` query coercion vs `POST` promotion**            | `GET /evaluate` reads `flagKey` from the query string and coerces remaining query params: `"true"`/`"false"` become booleans, and strings whose canonical finite JS number representation equals the raw string (with safe integers `±(2^53 - 1)`) become numbers; all other params remain strings.                                                                                                                                                                               | `NormalizedContext::requires_post()` (`src/proto/context.rs`) and `build_evaluate_get_request` promote to `POST /evaluate` whenever the context contains a `"flagKey"` attribute, any structured value (`null`/array/object), any string (including `targetingKey`) that `GET` query parsing would coerce, or any integer outside `-(2^53 - 1)..=(2^53 - 1)`. `FlagshipServerProvider` (`src/providers/server.rs`) also promotes to `POST /evaluate` when the encoded GET URL exceeds `MAX_EVALUATE_GET_URL_BYTES` (8 KiB).                                                                                                                                                                                                                                                                                                                                                 | `server_provider::remote_falls_back_to_post_when_encoded_get_url_exceeds_limit`, `wire_contract_ts::valid_evaluate_and_ofrep_request_fixtures`                                                                                                                                                                                    |
| **W10** | **OFREP bulk `ETag`, `304`, per-flag errors, and `eventStreams`** | `POST /ofrep/v1/evaluate/flags` returns `{ "flags", "metadata": { "version" }, "eventStreams"?: [{ "type": "sse", "url", "inactivityDelaySec" }] }` with `ETag`, isolating per-flag failures into `{ "key", "errorCode", "errorDetails" }`, or `304 Not Modified` when `If-None-Match` matches (suppressed when `?flagConfigEtag=` or SSE discovery is active).                                                                                                                   | `parse_ofrep_bulk_response` (`src/proto/codec.rs`) handles `200` and `304`, preserves `ETag`, parses `metadata.version` (canonical 64-hex or opaque URL-safe strings), isolates `OfrepFlagOutcome::Success` and `OfrepFlagOutcome::Error`, and extracts `EventStreamAdvertisement` with move-only `EventTicket`, stripping `?ticket=` from `stream_url` and clamping `inactivityDelaySec` to `10s..=86,400s`.                                                                                                                                                                                                                                                                                                                                                                                                                                                               | `proto_and_cache::codec_response_parsers_handle_200_304_429_and_event_streams`, `wire_contract_ts::ofrep_bulk_responses_roundtrip`, `wire_contract_ts::config_version_and_event_ticket_accept_canonical_and_opaque_tokens`                                                                                                        |
| **W11** | **SSE `configuration-events` handshake & framing**                | `GET .../configuration-events?ticket=<token>` requires `GET` (else `405`), no `Upgrade: websocket` (else `426`), valid account/app path segments (else `404`), **exactly one** query parameter `ticket` (else `401`), and returns `429` + `Retry-After` on rate limiting or `503` on transient failures. On `200`, the stream emits `: connected\n\n`, periodic `: keepalive\n\n`, and `data: {"type":"refetchEvaluation","etag"?: "<version>"}\n\n` frames.                      | `build_sse_connect_request` (`src/proto/codec.rs`) consumes move-only `EventTicket`, emits `GET` with **only** `?ticket=<token>` (dropping all other query params/fragments), sets `Accept: text/event-stream` and `Cache-Control: no-cache`, never sends `Upgrade: websocket`, strips credential headers (`Authorization`, `Cookie`, `X-Api-Key`, `X-Auth-Key`, `X-Auth-Email`, `Proxy-Authorization`, `cf-access-*`), preserves safe custom headers, and redacts `?ticket=` in `Debug`/`Display`. `SseParser` is a 1-byte-chunk-invariant WHATWG parser that treats `: connected` and `: keepalive` comments as `saw_activity: true`; `parse_configuration_event` decodes versioned `refetchEvaluation` to `ConfigStreamEvent::Changed { version: Some(v) }` and versionless or unparseable-`etag` `refetchEvaluation` to `ConfigStreamEvent::Changed { version: None }`. | `proto_and_cache::sse_parser_whatwg_finish_retry_keepalive_and_partial_errors`, `wire_contract_ts::sse_connect_request_and_handshake_fixtures`, `wire_contract_ts::sse_event_stream_framing_and_decoding_fixtures`                                                                                                                |

---

## 3. Concrete Wire JSON & Stream Examples

### 3.1 Non-Scalar Flag `metadata` Filtering

Given a flag response or definition containing mixed scalar and non-scalar metadata:

```json
{
  "key": "checkout_banner",
  "enabled": true,
  "default_variation": "v1",
  "variations": { "v1": "promo" },
  "metadata": {
    "owner": "checkout",
    "tier": 2,
    "canary": true,
    "bad_null": null,
    "bad_obj": { "nested": true },
    "bad_arr": [1, 2, 3]
  },
  "rules": []
}
```

- **Strict single-flag evaluation** may return an error response with `errorCode: "PARSE_ERROR"`.
- **OFREP bulk** (and lenient responses) may return the raw `metadata` object verbatim:
  ```json
  {
    "key": "checkout_banner",
    "reason": "STATIC",
    "metadata": {
      "owner": "checkout",
      "tier": 2,
      "canary": true,
      "bad_null": null,
      "bad_obj": { "nested": true },
      "bad_arr": [1, 2, 3]
    },
    "value": "promo",
    "variant": "v1"
  }
  ```
- **Rust SDK (`ValidatedSnapshot` on `/definitions`, and `FlagshipClientProvider`/`FlagshipServerProvider` on OFREP & `/evaluate`)** accepts the flag and silently strips non-primitive entries, exposing:
  ```json
  {
    "owner": "checkout",
    "tier": 2,
    "canary": true
  }
  ```

### 3.2 `DISABLED` Flag: `/evaluate` vs OFREP

For a disabled flag (`enabled: false`, `default_variation: "off"`, `variations: { "off": false }`, `metadata: { "owner": "core" }`):

- **`POST /evaluate` (and `cloudflare_flagship::eval::ValidatedSnapshot::evaluate`)**:
  ```json
  {
    "flagKey": "dark_mode",
    "value": false,
    "variant": "off",
    "reason": "DISABLED",
    "metadata": { "owner": "core" }
  }
  ```
- **`POST /ofrep/v1/evaluate/flags`**:
  ```json
  {
    "key": "dark_mode",
    "reason": "DISABLED",
    "metadata": { "owner": "core" }
  }
  ```
- **Rust OpenFeature Providers (`FlagshipServerProvider` & `FlagshipClientProvider`)**:
  Return the caller's `default_value` (even if its Rust type differs from `"off"`), `reason: EvaluationReason::Disabled`, `variant: None`, `error_code: None`, `flag_metadata: { "owner": "core" }`.

### 3.3 `GET /evaluate` Query Coercion & `POST` Promotion

- **GET-safe**: context `{"targetingKey": "user-42", "plan": "pro", "score": 15.5, "beta": true, " spaced_key ": "a+b&c=d"}` encodes to `GET .../evaluate?+spaced_key+=a%2Bb%26c%3Dd&beta=true&flagKey=my_flag&plan=pro&score=15.5&targetingKey=user-42` and round-trips losslessly through `GET /evaluate` query parsing.
- **POST-promoted** (`requires_post() == true`): context `{"targetingKey": "12345", "flagKey": "shadow", "rawBool": "true", "nested": {"tier": 1}}` is promoted to `POST .../evaluate` with body:
  ```json
  {
    "flagKey": "my_flag",
    "context": {
      "flagKey": "shadow",
      "nested": { "tier": 1 },
      "rawBool": "true",
      "targetingKey": "12345"
    }
  }
  ```

### 3.4 SSE `configuration-events` Wire Stream

Request emitted by `build_sse_connect_request`:

```http
GET /v1/0123456789abcdef0123456789abcdef/apps/11111111-2222-3333-4444-555555555555/configuration-events?ticket=<43-char-base64url> HTTP/1.1
Accept: text/event-stream
Cache-Control: no-cache
```

SSE wire stream (`200 OK`, `Content-Type: text/event-stream`):

```text
: connected

: keepalive

data: {"type":"refetchEvaluation","etag":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}

data: {"type":"refetchEvaluation"}

```

Decoded by Rust `SseParser` + `parse_configuration_event`:

1. `: connected\n\n` → `saw_activity: true`, 0 frames
2. `: keepalive\n\n` → `saw_activity: true`, 0 frames
3. `data: {"type":"refetchEvaluation","etag":"aaa..."}` → `ConfigStreamEvent::Changed { version: Some(ConfigVersion("aaa...")) }`
4. `data: {"type":"refetchEvaluation"}` → `ConfigStreamEvent::Changed { version: None }`

---

## 4. Fixture-Backed Verification

Recorded wire and evaluation parity fixtures are committed directly under `sdks/rust/spec/fixtures/`:

- `sdks/rust/spec/fixtures/eval_parity.json` — recorded evaluation outcomes covering all 13 targeting operators, logical `AND`/`OR` trees, nested dotted paths, ECMAScript numeric/date coercions, `MurmurHash3` rollouts, `DISABLED` OFREP omission, scalar metadata filtering, malformed per-flag isolation, leaf-level `case_sensitive: false`, sub-100-year ISO date rejection, and IEEE-754 float stringification. Exercised by `tests/eval_differential_ts.rs` (including `--no-default-features`).
- `sdks/rust/spec/fixtures/wire_contract.json` — recorded HTTP request, OFREP single/bulk response, error status, and SSE handshake/stream fixtures. Exercised by `tests/wire_contract_ts.rs` (`internal_tests::wire_contract_ts`).

Run both suites standalone from `sdks/rust/` with zero external dependencies or skipped tests:

```bash
cargo test --locked --no-default-features --test eval_differential_ts && \
cargo test --locked --all-features --test eval_differential_ts && \
cargo test --locked --all-features --lib internal_tests::wire_contract_ts
```
