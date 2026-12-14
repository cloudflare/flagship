using System.Text.Json;

namespace Cloudflare.Flagship;

/// <summary>
/// An API evaluation. Value remains valid independently of the response lifetime. Metadata holds the
/// flag's string, boolean and numeric metadata, or null when the flag has none.
/// </summary>
public sealed record EvaluationResponse(string FlagKey, JsonElement Value, string Reason, string? Variant,
    IReadOnlyDictionary<string, object>? Metadata = null);

/// <summary>Flag definitions for local evaluation, keyed by flag key, with the response ETag for conditional refreshes.</summary>
public sealed record FlagDefinitions(JsonElement Flags, string? ETag);
