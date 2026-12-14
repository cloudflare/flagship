# Cloudflare Flagship .NET SDK

HTTP and local evaluation for Cloudflare Flagship, written in **C# 14** and targeting **.NET 10 and .NET 11**.
The optional provider implements the [OpenFeature .NET SDK](https://github.com/open-feature/dotnet-sdk) server interface.

| Package                           | Purpose                                           | Dependencies                |
| --------------------------------- | ------------------------------------------------- | --------------------------- |
| `Cloudflare.Flagship`             | Async HTTP client, configuration and typed errors | .NET runtime only           |
| `Cloudflare.Flagship.OpenFeature` | OpenFeature server provider                       | Core client and OpenFeature |

The provider evaluates over HTTP or, with `LocalEvaluation`, in-process. Native Workers bindings are exclusive to TypeScript.

## Build and install

The release workflow publishes these packages to nuget.org when the maintainer configures `NUGET_API_KEY`.
Until the first publication, build local packages from this directory:

```sh
dotnet pack Flagship.sln -c Release -o artifacts
# From your application directory, using the absolute path to artifacts:
dotnet nuget add source /path/to/sdks/dotnet/artifacts --name flagship-local
dotnet add package Cloudflare.Flagship.OpenFeature
```

Restore OpenFeature's transitive dependencies from nuget.org (the default NuGet source).
Use `Cloudflare.Flagship` alone if you do not need OpenFeature.

## OpenFeature quick start

```csharp
using Cloudflare.Flagship;
using Cloudflare.Flagship.OpenFeature;
using OpenFeature;
using OpenFeature.Model;

await Api.Instance.SetProviderAsync(new FlagshipServerProvider(new FlagshipOptions
{
    AppId = "your-app-id",
    AccountId = "your-account-id",
    AuthToken = Environment.GetEnvironmentVariable("CLOUDFLARE_API_TOKEN")
}));

var context = EvaluationContext.Builder()
    .SetTargetingKey("user-123")
    .Set("plan", "premium")
    .Build();

var client = Api.Instance.GetClient();
var enabled = await client.GetBooleanValueAsync("dark-mode", false, context);
var details = await client.GetStringDetailsAsync("homepage-hero", "control", context);
Console.WriteLine($"{enabled}: {details.Value} ({details.Reason}, {details.Variant})");

// At application shutdown, after evaluations have finished:
await Api.Instance.ShutdownAsync();
```

Register the provider once during application startup. The SDK's normal OpenFeature hooks, logging,
metrics, evaluation contexts, and domain registration work with this provider. All five typed methods
are supported: boolean, string, integer (`Int32`), double and object (`Value`, including JSON arrays).
Fractional and out-of-range integers produce `TYPE_MISMATCH` instead of being rounded or truncated.
Disabled flags return the caller's default, with reason `DISABLED` and no variant.
Flag metadata configured in Flagship is exposed as OpenFeature `FlagMetadata` (string, boolean, integer and double entries).

A complete runnable example is in [`examples/ConsoleExample`](examples/ConsoleExample):

```sh
# Set FLAGSHIP_APP_ID, CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN first.
dotnet run --project examples/ConsoleExample --framework net10.0
```

## Local evaluation

Set `LocalEvaluation = true` to download the app's flag definitions when the provider initializes, evaluate flags
in-process with no per-evaluation request, and refresh definitions in the background every `RefreshInterval`
(30 seconds by default, using `If-None-Match`). `AccountId` is required, because it seeds percentage rollouts,
and the token needs read access to the app. With `Endpoint`, its path must end in `/evaluate`; the definitions
URL replaces that segment with `/definitions`.

```csharp
await Api.Instance.SetProviderAsync(new FlagshipServerProvider(new FlagshipOptions
{
    AppId = "your-app-id",
    AccountId = "your-account-id",
    AuthToken = Environment.GetEnvironmentVariable("CLOUDFLARE_API_TOKEN"),
    LocalEvaluation = true
}));
```

If the first download fails, initialization fails and the provider enters the OpenFeature error state.
Evaluations before initialization report `PROVIDER_NOT_READY`. A failed refresh keeps the last good
definitions. Results match the server, using the shared conformance vectors in `spec/local-evaluation`.
Users without a rollout attribute get a random bucket, as on the server.
Without OpenFeature, combine `FlagshipClient.FetchDefinitionsAsync` with the static `FlagshipClient.EvaluateLocally`.
A runnable example is in [`examples/LocalEvaluationExample`](examples/LocalEvaluationExample).

## Standalone HTTP client

```csharp
using var client = new FlagshipClient(new FlagshipOptions
{
    AppId = "your-app-id",
    AccountId = "your-account-id",
    AuthToken = Environment.GetEnvironmentVariable("CLOUDFLARE_API_TOKEN")
});

var result = await client.EvaluateAsync("dark-mode", new Dictionary<string, object?>
{
    ["targetingKey"] = "user-123",
    ["plan"] = "premium"
}, cancellationToken);
bool enabled = result.Value.GetBoolean();
```

The raw client returns the API's JSON value, reason, variant and flag metadata. Its `JsonElement` remains valid after
the HTTP response is disposed. Unlike the provider, the raw client does not apply caller defaults.

### Public API

| Member                                                     | Purpose                                                                           |
| ---------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `FlagshipClient.EvaluateAsync(flagKey, context, ct)`       | Remote evaluation; GET with query parameters, or JSON POST for structured context |
| `FlagshipClient.FetchDefinitionsAsync(etag, ct)`           | Downloads `FlagDefinitions`; returns `null` on `304 Not Modified`                 |
| `FlagshipClient.EvaluateLocally(flagKey, defs, ctx, acct)` | Static, in-process evaluation with the same results as the server                 |
| `FlagshipClient.Endpoint` / `DefinitionsEndpoint`          | Resolved evaluate URL, and the definitions URL (`null` when it cannot be derived) |
| `EvaluationResponse.Metadata`                              | Flag metadata (string, boolean, integer, double entries), or `null`               |
| `FlagDefinitions(Flags, ETag)`                             | Definitions keyed by flag key, with the ETag for conditional refreshes            |
| `FlagshipException.ServerErrorCode`                        | `errorCode` from an HTTP error body, such as `FLAG_NOT_FOUND`                     |
| `FlagshipErrorCode.ProviderNotReady`                       | Local evaluation used before definitions were loaded                              |
| `FlagshipOptions.LocalEvaluation` / `RefreshInterval`      | Provider local evaluation mode and its background refresh period                  |

## Configuration

Both constructors accept `FlagshipOptions` and an optional `HttpClient`.

| Option               | Default / behavior                                                             |
| -------------------- | ------------------------------------------------------------------------------ |
| `AppId`, `AccountId` | Required together unless `Endpoint` is supplied                                |
| `Endpoint`           | Full absolute HTTP(S) evaluation URL; mutually exclusive with `AppId`          |
| `BaseUrl`            | `https://api.cloudflare.com`; used only with `AppId`                           |
| `AuthToken`          | Optional bearer token                                                          |
| `Headers`            | Static headers; override the bearer token                                      |
| `HeadersFactory`     | Async callback per attempt; overrides static headers, supports rotating tokens |
| `Timeout`            | 5 seconds per attempt, including headers factory and response body             |
| `Retries`            | 1 additional attempt; permitted range 0–10; 0 disables retries                 |
| `RetryDelay`         | 1 second; permitted range 0–30 seconds                                         |
| `LocalEvaluation`    | `false`; provider evaluates in-process from downloaded definitions             |
| `RefreshInterval`    | 30 seconds; background definitions refresh period in local evaluation mode     |

Configuration is captured at construction. Static headers are copied. Use `HeadersFactory` to rotate credentials.
The default endpoint is `/client/v4/accounts/{accountId}/flagship/apps/{appId}/evaluate`; IDs are URL-escaped.
As in the other SDKs, context and `flagKey` replace any query already on the endpoint. The explicit flag key takes precedence.
Context accepts strings, finite numbers, booleans, dates (UTC ISO 8601), null, lists and dictionaries with
string keys (OpenFeature `Structure` and list values included), nested up to 100 levels. Scalar-only context is
sent as query parameters. A null, list or dictionary attribute sends the request as `POST` to the same endpoint
with a JSON body `{"flagKey": ..., "context": {...}}`. Other values produce `INVALID_CONTEXT` before any request.

Use a long-lived client/provider. An injected `HttpClient` remains caller-owned and its default headers
and timeout are never modified. Its own timeout can further limit a request. Disposing the client or
shutting down the provider disposes only internally created transports. Finish outstanding evaluations
before shutdown. Remote evaluation does not cache responses: each call reads current values from Flagship.

## Errors and cancellation

The raw client throws `FlagshipException` with `Code`, optional `StatusCode`, the `errorCode` from a JSON
HTTP error body as `ServerErrorCode`, and the original exception where available. HTTP response bodies, tokens and context values are not copied into error messages.

| Core code                                                     | OpenFeature error    |
| ------------------------------------------------------------- | -------------------- |
| `FlagNotFound` (404)                                          | `FLAG_NOT_FOUND`     |
| `InvalidContext`                                              | `INVALID_CONTEXT`    |
| `ParseError`                                                  | `PARSE_ERROR`        |
| `ProviderNotReady` (local definitions not loaded)             | `PROVIDER_NOT_READY` |
| `BadRequest` (400), `NetworkError`, `TimeoutError`, `General` | `GENERAL`            |

When an HTTP error body carries an OpenFeature `errorCode` (for example `TYPE_MISMATCH` or
`TARGETING_KEY_MISSING`), the provider reports that code instead; unknown codes map to `GENERAL`.
OpenFeature returns the caller's default and error details for these failures. Type mismatches return
`TYPE_MISMATCH`. Resolution after provider shutdown reports `PROVIDER_NOT_READY`.
HTTP 400, 404, malformed responses and invalid contexts are never retried. Network failures, timeouts
and other HTTP failures are retried up to `Retries`, following the existing SDK policy.
Caller cancellation interrupts requests and retry delays, propagates as `OperationCanceledException`
from the raw client/provider resolution methods, and is never retried. The OpenFeature client controls
how cancellation is exposed through its own public evaluation methods.

## Development and release

Install the .NET 11 SDK and .NET 10 runtime, then run from this directory:

```sh
dotnet restore Flagship.sln
dotnet format Flagship.sln --verify-no-changes
dotnet test Flagship.sln -c Release
dotnet pack Flagship.sln -c Release -o artifacts
```

`LangVersion` is fixed at `14.0`, the newest version supported on both targets, for every project, including tests and the examples.
Tests use xUnit v3 with the VSTest adapter, and receive the runner cancellation token.
CI runs tests on both target frameworks and builds both NuGet packages. HTTP tests use an injected
message handler; no account credentials are required and they do not contact the live Flagship API.

The private `package.json` participates in the repository's existing Changesets release flow.
`Directory.Build.props` reads its version directly, so both NuGet packages follow the canonical SDK
version without an additional release manifest. NuGet publication is integrated into the release workflow
and is skipped successfully while `NUGET_API_KEY` is absent. See [Publishing to nuget.org](PUBLISHING.md)
for maintainer setup, versioning, retries and troubleshooting.

## License

[Apache-2.0](../../LICENSE)
