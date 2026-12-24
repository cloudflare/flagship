# AGENTS.md

## Project Overview

Cloudflare Flagship SDKs — OpenFeature-compatible SDKs for Cloudflare's Flagship feature flag platform.

This is a **pnpm monorepo** with SDKs organized by implementation language under `sdks/<language>/`. The TypeScript SDK is the recommended SDK, especially for Cloudflare Workers because it supports the native Flagship Workers binding. The Python, Go, and Rust SDKs support HTTP evaluation and local evaluation, but not the Workers binding.

## Repository Structure

```
sdks/
  typescript/        # @cloudflare/flagship — OpenFeature provider SDK
    src/
      index.ts       # Core exports (FlagshipClient, types, errors)
      server.ts      # Re-exports core + FlagshipServerProvider + hooks
      web.ts         # Re-exports core + FlagshipClientProvider
      client.ts      # HTTP client with retry, timeout, AbortController
      context.ts     # OpenFeature EvaluationContext → query param transformer
      server-provider.ts  # Async per-request provider (server)
      client-provider.ts  # Sync cache-based provider (browser)
      hooks/         # LoggingHook, TelemetryHook
      types.ts       # Shared types and error codes
    tests/           # Vitest unit and integration tests
    examples/        # Node.js, browser, and Cloudflare Workers examples

  python/            # cloudflare-flagship — OpenFeature provider SDK (HTTP and local evaluation)
    src/flagship/    # Client, provider, context serialization, hooks
    tests/           # pytest unit and integration tests
    examples/        # Sync and async OpenFeature examples
    pyproject.toml   # Python package metadata and uv build config
    uv.lock          # Python dependency lockfile

  go/                # github.com/cloudflare/flagship/sdks/go — OpenFeature provider SDK (HTTP and local evaluation)
    *.go             # Client, provider, context serialization, hooks
    *_test.go        # Go unit and integration tests
    examples/        # OpenFeature usage examples
    go.mod           # Go module metadata

  rust/              # cloudflare-flagship (crates.io) — OpenFeature v0.9.0 SDK + pure eval core
    src/             # Pure eval core (eval.rs + eval/) and client-gated OpenFeature runtime, providers, proto, cache, hooks
    spec/            # OpenFeature v0.9.0 checklist, wire-contract notes, and TLA+ specs (spec/tla/)
    tests/           # Unit/integration, parity, Loom, proptest, cancellation, and TLA+ conformance tests
    examples/        # Pure eval, local, remote server, and client SSE examples
    Cargo.toml       # Crate metadata, features (default = ["client", "rustls"]), and MSRV
    Cargo.lock       # Rust dependency lockfile
    deny.toml        # cargo-deny policy (advisories, licenses, bans, sources)

.changeset/          # Changeset config and pending changesets
.github/             # CI workflows (pull-request, release, publish-pypi, bonk, semgrep), issue templates
```

## Setup

```bash
pnpm install        # install all workspace dependencies
```

Requires Node 22.18+ on the 22.x line or Node 24+, and pnpm 12+.

## Commands

Run from the repo root:

| Command              | What it does                                       |
| -------------------- | -------------------------------------------------- |
| `pnpm run build`     | Build all packages                                 |
| `pnpm run test`      | Run all tests                                      |
| `pnpm run check`     | Full CI check: sherif + oxfmt + oxlint + typecheck |
| `pnpm run lint`      | Run oxlint                                         |
| `pnpm run format`    | Format all files with oxfmt                        |
| `pnpm run typecheck` | TypeScript type checking across packages           |

Root pnpm commands cover the repo-level TypeScript/JavaScript workspace. Python, Go, and Rust checks are run separately from their SDK directories.

Package-level (run from `sdks/typescript/`):

| Command          | What it does                  |
| ---------------- | ----------------------------- |
| `pnpm run build` | Build with tsdown (ESM + CJS) |
| `pnpm run test`  | Run vitest                    |
| `pnpm run dev`   | Watch mode                    |

Python SDK (run from `sdks/python/`):

| Command                        | What it does               |
| ------------------------------ | -------------------------- |
| `uv sync --group dev`          | Install Python dev deps    |
| `uv run ruff format --check .` | Check Python formatting    |
| `uv run ruff check .`          | Run Python linting         |
| `uv run --group dev ty check`  | Run Python type checking   |
| `uv run --group dev pytest`    | Run Python tests           |
| `uv build`                     | Build Python wheel + sdist |

Go SDK (run from `sdks/go/`):

| Command         | What it does      |
| --------------- | ----------------- |
| `gofmt -w .`    | Format Go files   |
| `go test ./...` | Run Go tests      |
| `go vet ./...`  | Run Go vet checks |

Rust SDK (run from `sdks/rust/`):

| Command                                                             | What it does                 |
| ------------------------------------------------------------------- | ---------------------------- |
| `cargo fmt --check`                                                 | Check Rust formatting        |
| `cargo clippy --locked --all-targets --all-features -- -D warnings` | Run Clippy                   |
| `cargo test --locked --all-features`                                | Run Rust tests               |
| `cargo publish --dry-run --locked`                                  | Package and verify the crate |

## SDK Architecture

### TypeScript

The TypeScript SDK has **three sub-path exports** to isolate dependencies:

- `@cloudflare/flagship` — core client, types, errors. Zero OpenFeature dependency.
- `@cloudflare/flagship/server` — `FlagshipServerProvider` + hooks. Requires `@openfeature/server-sdk`.
- `@cloudflare/flagship/web` — `FlagshipClientProvider`. Requires `@openfeature/web-sdk`.

Each sub-path is a separate bundle (built with tsdown) so importing one never pulls in the other's OpenFeature dependency.

#### Server providers

`FlagshipServerProvider` supports two modes of operation:

- **HTTP mode** — evaluates flags via HTTP requests to the Flagship API. Requires `appId`/`endpoint`, `accountId`, and optionally `authToken`. Used for Node.js, generic server environments, or Workers without a binding.
- **Binding mode** — evaluates flags via a Cloudflare Workers wrangler binding (`env.FLAGS`). No HTTP overhead, no auth tokens. This is the recommended approach for Cloudflare Workers.

The constructor accepts a discriminated union: provide **either** HTTP config (`appId`, `accountId`, etc.) **or** a `binding` field — never both. Providing both throws immediately.

### Python

The Python SDK is published as `cloudflare-flagship` and supports HTTP evaluation and local evaluation.

- `FlagshipClient` handles endpoint construction, auth headers, retries, timeouts, and response parsing.
- `FlagshipServerProvider` implements the OpenFeature Python provider interface.
- With `local_evaluation=True`, the provider downloads flag definitions, evaluates flags in-process, and refreshes definitions in the background.
- Sync and async evaluation APIs are supported.
- Native Cloudflare Workers binding mode is not available in Python.

### Go

The Go SDK is published through Go modules at `github.com/cloudflare/flagship/sdks/go` and supports HTTP evaluation and local evaluation.

- `FlagshipClient` handles endpoint construction, auth headers, retries, timeouts, and response parsing.
- `ServerProvider` implements the OpenFeature Go provider interface, including context-aware initialization, provider events, and typed resolution details.
- With `LocalEvaluation` enabled, the provider downloads flag definitions during initialization, evaluates flags in-process, and refreshes definitions in the background.
- Built-in `LoggingHook` and `TelemetryHook` mirror the other SDK hook conveniences.
- Native Cloudflare Workers binding mode is not available in Go.

### Rust

The Rust SDK is published to crates.io as `cloudflare-flagship` (`#![forbid(unsafe_code)]`) and includes a pure, runtime-free local evaluation core (`eval`) plus a built-in OpenFeature v0.9.0 runtime (`client` feature, enabled by default) with remote HTTP evaluation, wait-free local `/definitions` evaluation, and client-side OFREP bulk evaluation with real-time SSE streams.

- `cloudflare_flagship::eval` (`flagship_eval`) is the unconditional core (`default-features = false`, strictly `serde`, `serde_json`, and `ryu-js` only — zero Tokio/Reqwest/TLS dependencies).
- `FlagshipClient` and `FlagshipStaticClient` provide high-level server and static-context facades backed by `OpenFeature` and `StaticOpenFeature` behind `feature = "client"` (`default = ["client", "rustls"]`; `native-tls` and `rustls-no-provider` also imply `client`).
- `FlagshipServerProvider` supports remote `/evaluate` (with optional LRU+TTL caching) and wait-free local `/definitions` evaluation (`cloudflare_flagship::eval` + `arc-swap`).
- `FlagshipClientProvider` supports OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`), real-time SSE configuration notifications, `pause`/`resume`, and identity-safe context reconciliation.
- Disabled flags always return the caller's code default with `EvaluationReason::Disabled` and `variant: None`.
- Native Cloudflare Workers binding mode is not available in Rust.

#### Rust Formal Verification (TLA+ / `everystate`) & `cargo-deny`

- Formal TLA+ state-machine specs live in `sdks/rust/spec/tla/` (`FlagshipClientLifecycle.tla` and `FlagshipComposite.tla`) alongside strict trace-conformance tests in `sdks/rust/tests/tla_conformance.rs`.
- TLA+ model checking is **intentionally not a mandatory PR CI gate**, so routine changes that do not touch lifecycle/concurrency semantics are not blocked on TLA+ spec updates.
- **When to update and run TLA+:** Whenever you modify client/provider lifecycle states, static context reconciliation (`set_context` / `ReconcileSnapshotPolicy`), `pause`/`resume`, `Retry-After` persistence, stale-epoch guards, SSE reconnection, or `AuthFailurePolicy` / `Fatal` transitions, update the relevant `.tla` spec as needed and verify locally from `sdks/rust/` with `everystate` (`cargo install --locked everystate`):
  ```bash
  everystate -workers auto -config spec/tla/FlagshipClientLifecycle.cfg spec/tla/FlagshipClientLifecycle.tla
  everystate -workers auto -config spec/tla/FlagshipComposite.cfg spec/tla/FlagshipComposite.tla
  FLAGSHIP_REQUIRE_EVERYSTATE=1 cargo test --lib internal_tests::tla_conformance --all-features --locked
  ```
- **Dependency auditing (`cargo-deny`):** `sdks/rust/deny.toml` defines the Rust dependency policy (RustSec advisories, allowed SPDX licenses, duplicate/wildcard crate bans, and crates.io-only sources) and is enforced in PR CI (`rust-deny`). Run `cargo deny --all-features --locked check` from `sdks/rust/` when adding or upgrading Rust dependencies.

## Code Standards

### TypeScript

- Strict mode, target ES2021, module ES2022, moduleResolution: Bundler
- `noUnusedLocals`, `noUnusedParameters`, `noImplicitReturns` enabled

### Linting — Oxlint

Config in `oxlint.config.ts`, based on `@cloudflare/oxlint-config`. Key project rules:

- `eqeqeq: "error"` — always use `===`
- `no-explicit-any: "warn"` (off in tests)
- `no-unused-vars: "error"` with `_` prefix ignore pattern

### Formatting — Oxfmt

Config in `.oxfmtrc.json`: tabs, single quotes, semicolons, 140 print width.

Python files under `sdks/python/**` are excluded from oxfmt and formatted with Ruff.

Go files under `sdks/go/**` are formatted with `gofmt`.

Rust files under `sdks/rust/**` are formatted with `cargo fmt` and linted with Clippy (`pedantic`, warnings denied in CI).

### Python

- Package metadata and build backend live in `sdks/python/pyproject.toml`.
- Python source is typed (`py.typed`) and checked with ty.
- Python requires `>=3.10`.

## Testing

TypeScript tests use **vitest** in Node environment. Test files live in `sdks/typescript/tests/` mirroring the source structure.

```bash
pnpm run test                    # all tests
pnpm --filter @cloudflare/flagship run test   # SDK tests only
```

Python tests use **pytest**:

```bash
cd sdks/python
uv run --group dev pytest
```

Go tests use the standard Go toolchain:

```bash
cd sdks/go
go test ./...
```

Rust tests run with Cargo. Unit tests live beside the code, integration tests live in `sdks/rust/tests/`, and local evaluation tests run the shared `spec/local-evaluation/cases.json` cases from a copy in `sdks/rust/src/eval/`:

```bash
cd sdks/rust
cargo test --locked --all-features
```

## Contributing

### Changesets

Changes to published packages need a changeset:

```bash
pnpm changeset      # interactive prompt — pick packages, semver bump, description
```

Pick the SDK package you changed. During release, SDK changesets are rewritten to the canonical public package (`@cloudflare/flagship`) so the release PR has one changelog section and one tag. Private SDK versions are then synchronized to the same version.

The release pipeline runs `.github/changeset-version.ts`, which:

1. Validates every pending changeset — fails fast on unknown packages, non-SDK-only changesets, or SDK entries with a `none` bump.
2. Rewrites SDK changesets to `@cloudflare/flagship` using the highest SDK bump in each changeset.
3. Runs `pnpm changeset version`, producing one PR titled `chore(release): version SDK packages` with the TypeScript SDK changelog update.
4. Syncs the canonical version into private SDK `package.json` files and native manifests beside each SDK:
   - `pyproject.toml` — updates `[project].version` (PEP 621, used by uv/hatch/flit/pdm and Poetry 2.0+) and/or `[tool.poetry].version` (legacy Poetry 1.x), whichever fields are present. Fails if neither exists.
   - `Cargo.toml` — updates `[package].version` only. Dependency `version` fields are left untouched.
   - `go.mod` — no file sync. Go modules are versioned exclusively via git tags.
5. Refreshes native lockfiles: `uv lock` for Python and `cargo update --workspace` for Rust, which compiles nothing.
6. Replaces each private SDK's `CHANGELOG.md` with a version-only stub, so the release PR has no duplicate per-language sections.
7. Re-runs `pnpm install` to refresh the lockfile.

After merge the same workflow compares each SDK directory against the parent of the release commit, starting at that SDK's previous publication tag. This keeps failed native publishes eligible for the next release. Detection reports nothing unless the pushed commit merged the release PR — recognised by the `chore(release): version SDK packages` subject on the commit or, for merge commits, its second parent. Ordinary pushes to `main` also have an empty changeset queue, so without that gate they would publish an unbumped version and stamp an SDK tag on a non-release commit, poisoning the baseline for later changes. Within a release, detection skips those same release commits and ignores documentation, examples, licenses, tests, and generated `CHANGELOG.md` files, so only source, package/build configuration, or native lockfile (`uv.lock`, `go.sum`, `Cargo.lock`) changes trigger publication. Lockfile refreshes inside release commits are skipped with the rest of those commits, so only deliberate dependency updates count. It then:

- Publishes `@cloudflare/flagship` to npm only when `sdks/typescript/` changed.
- Publishes to PyPI and creates `sdks/python/v*` only when publish-relevant files in `sdks/python/` changed, using trusted publishing (OIDC, no PyPI token).
- Creates `sdks/go/v*` only when publish-relevant files in `sdks/go/` changed.
- Publishes `cloudflare-flagship` to crates.io and creates `sdks/rust/v*` only when publish-relevant files in `sdks/rust/` changed, using trusted publishing (OIDC, no crates.io token) in the `crates-io` environment. A version already on crates.io is not republished, so a re-run only tags it.
- Creates the canonical `@cloudflare/flagship@*` tag for every release, even when npm is skipped, so versions and future change detection retain one shared baseline.

Every releasable SDK must have a `package.json` so Changesets can discover and version it, even if the actual package is published to PyPI, crates.io, Go modules, or another registry. Non-npm SDK packages should use `private: true` and keep their native manifest beside it:

| Language | Native manifest  | Version sync                                                              |
| -------- | ---------------- | ------------------------------------------------------------------------- |
| Python   | `pyproject.toml` | `[project].version` and/or `[tool.poetry].version`, whichever are present |
| Rust     | `Cargo.toml`     | `[package].version` only — dependency versions are not touched            |
| Go       | `go.mod`         | No file sync — version is the git tag only                                |

crates.io can only configure trusted publishing for a crate that already exists. Before the first Rust release, `publish-rust` fails with instructions instead of publishing. To bootstrap:

1. Check out the release commit and run `cargo publish --locked` from `sdks/rust/` with a scoped crates.io token.
2. Run `cargo owner --add github:cloudflare:rust-crate-owners cloudflare-flagship`.
3. On crates.io, add a trusted publisher for repository `cloudflare/flagship`, workflow `release.yml`, and environment `crates-io`.
4. Re-run the failed `publish-rust` job. It skips the existing version and pushes `sdks/rust/v*`.

PR CI runs `pnpm run changeset:validate` (the `Changesets` job) so malformed, non-SDK, or `none`-bumped SDK changesets fail before merge.

Changesets should remain the only release intent file. Do not add release-please, semantic-release, or language-specific release manifests unless the release workflow is explicitly changed to derive them from Changesets.

### Pull Request Process

`pull-request.yml` runs on every PR with all checks in parallel:

- **Repo-wide:** changeset validation.
- **TypeScript:** format, lint, typecheck, test, build, publish preview (`pkg-pr-new`).
- **Python:** format, lint, typecheck, test, build.
- **Go:** format, vet, test.
- **Rust:** format, Clippy, tests across TLS feature sets, docs, and a publish dry run on stable, plus check and test on the 1.88 MSRV.

A `CI Success` aggregator job depends on all of the above and is the single required status check for branch protection on `main`.

Publishing is split across two workflows; `pull-request.yml` is the source of truth for correctness and is never re-run during release:

- `release.yml` runs on pushes to `main`. Changesets opens or updates a release PR that bumps versions; merging that PR triggers the same workflow, which publishes or tags only SDKs whose directories changed.
- `publish-pypi.yml` is a reusable workflow (`workflow_call`) invoked by `release.yml` only for a canonical release that includes Python SDK changes.

## Engineering Guidelines (Public SDKs)

- **Treat this repository as strictly public.** Published sources (`src/**`), tests, docs, and commit messages must describe contracts strictly in terms of public HTTP/API behaviour. Never reference internal service paths, backend architecture/storage internals, or internal server symbols. If internal details ever land in an earlier PR commit, squash them out before merge.
- **Keep CI tests self-contained.** Tests must run and assert unconditionally in public CI with zero skipped suites. Never depend on sibling checkouts or external local repos; commit deterministic fixtures under `spec/` instead.
- **Be conservative in what you send, and liberal in what you accept.** Emit canonical, spec-compliant requests and payloads, while tolerating evolution on the receiving side: ignore unknown fields, validate safety invariants (bounds, character/URL safety) rather than brittle server-internal formats for values the SDK does not own, and prefer graceful degradation with observable, redacted warnings over silent drops or tearing down long-lived connections.
- **Guard the public API surface and dependency footprint (Rust).**
  - Never expose internal modules behind a published Cargo feature (any Cargo feature is part of the public semver surface). Keep white-box test harnesses strictly `#[cfg(test)]`.
  - Keep `default-features = false` minimal and runtime-free, and verify the exact dependency tree in CI.
  - Prefer well-maintained reference crates over hand-rolling subtle cross-language specifications (such as ECMAScript serialization or hashing edge cases).

## Boundaries

**Always:**

- Run `pnpm run check` before considering work done
- For Python SDK changes, also run `uv run ruff format --check .`, `uv run ruff check .`, `uv run --group dev ty check`, and `uv run --group dev pytest` from `sdks/python/`
- For Go SDK changes, also run `gofmt`, `go vet ./...`, and `go test ./...` from `sdks/go/`
- For Rust SDK changes, also run `cargo fmt --check`, `cargo clippy --locked --all-targets --all-features -- -D warnings`, and `cargo test --locked --all-features` from `sdks/rust/`
- Keep OpenFeature peer dependencies optional
- Use `import type` for type-only imports

**Ask first:**

- Adding new dependencies to published packages
- Changing the SDK's public API surface

**Never:**

- Hardcode secrets or API keys
- Use `any` without justification
- Modify `node_modules/` or `dist/` directories
- Force push to main
