using System.Collections;
using System.Globalization;
using System.Net;
using System.Text;
using System.Text.Json;

namespace Cloudflare.Flagship;

/// <summary>A reusable, concurrent HTTP evaluation client. Injected HttpClients remain caller-owned.</summary>
public sealed class FlagshipClient : IDisposable
{
    private const int MaxContextDepth = 100;

    private readonly FlagshipOptions _options;
    private readonly HttpClient _httpClient;
    private readonly bool _ownsHttpClient;
    private bool _disposed;

    public Uri Endpoint { get; }

    /// <summary>The flag definitions URL used by local evaluation, or null when it cannot be derived from Endpoint.</summary>
    public Uri? DefinitionsEndpoint { get; }

    public FlagshipClient(FlagshipOptions options, HttpClient? httpClient = null)
    {
        ArgumentNullException.ThrowIfNull(options);
        if (options.Retries < 0 || options.Retries > 10)
            throw new ArgumentOutOfRangeException(nameof(options), "Retries must be between 0 and 10.");
        if (options.Timeout <= TimeSpan.Zero || options.Timeout.TotalMilliseconds > uint.MaxValue - 1)
            throw new ArgumentOutOfRangeException(nameof(options), "Timeout must be positive and supported by CancellationTokenSource.");
        if (options.RetryDelay < TimeSpan.Zero || options.RetryDelay > TimeSpan.FromSeconds(30))
            throw new ArgumentOutOfRangeException(nameof(options), "RetryDelay must be between zero and 30 seconds.");
        if ((options.Endpoint is null) == string.IsNullOrWhiteSpace(options.AppId))
            throw new ArgumentException("Provide either AppId or Endpoint, not both.", nameof(options));
        if (options.Endpoint is null && string.IsNullOrWhiteSpace(options.AccountId))
            throw new ArgumentException("AccountId is required with AppId.", nameof(options));

        if (options.Endpoint is not null)
        {
            Endpoint = ValidateUri(options.Endpoint);
            var path = Endpoint.AbsolutePath.TrimEnd('/');
            if (path.EndsWith("/evaluate", StringComparison.Ordinal))
                DefinitionsEndpoint = new UriBuilder(Endpoint) { Path = path[..^"/evaluate".Length] + "/definitions", Query = "", Fragment = "" }.Uri;
        }
        else
        {
            var baseUrl = ValidateUri(options.BaseUrl);
            if (!string.IsNullOrEmpty(baseUrl.Query) || !string.IsNullOrEmpty(baseUrl.Fragment))
                throw new ArgumentException("BaseUrl cannot contain a query or fragment.", nameof(options));
            var app = $"{baseUrl.AbsoluteUri.TrimEnd('/')}/client/v4/accounts/{Uri.EscapeDataString(options.AccountId!)}/flagship/apps/{Uri.EscapeDataString(options.AppId!)}";
            Endpoint = new Uri($"{app}/evaluate");
            DefinitionsEndpoint = new Uri($"{app}/definitions");
        }

        if (options.LocalEvaluation)
        {
            if (string.IsNullOrWhiteSpace(options.AccountId))
                throw new ArgumentException("AccountId is required with LocalEvaluation; it seeds percentage rollouts.", nameof(options));
            if (DefinitionsEndpoint is null)
                throw new ArgumentException("With LocalEvaluation, the Endpoint path must end in /evaluate so the definitions URL can be derived.", nameof(options));
            if (options.RefreshInterval <= TimeSpan.Zero || options.RefreshInterval.TotalMilliseconds > uint.MaxValue - 1)
                throw new ArgumentOutOfRangeException(nameof(options), "RefreshInterval must be positive.");
        }

        _options = options with { Headers = options.Headers is null ? null : new Dictionary<string, string>(options.Headers, StringComparer.OrdinalIgnoreCase) };
        _ownsHttpClient = httpClient is null;
        _httpClient = httpClient ?? new HttpClient { Timeout = System.Threading.Timeout.InfiniteTimeSpan };
    }

    /// <summary>
    /// Evaluate a flag remotely. Scalar context is sent as query parameters; nested dictionaries, lists
    /// or null attributes switch the request to a JSON POST body.
    /// </summary>
    public Task<EvaluationResponse> EvaluateAsync(string flagKey,
        IReadOnlyDictionary<string, object?>? context = null, CancellationToken cancellationToken = default)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        ArgumentException.ThrowIfNullOrWhiteSpace(flagKey);
        cancellationToken.ThrowIfCancellationRequested();
        var (values, requiresPost) = NormalizeContext(context);

        Func<HttpRequestMessage> build;
        if (requiresPost)
        {
            var body = JsonSerializer.SerializeToUtf8Bytes(new Dictionary<string, object?> { ["flagKey"] = flagKey, ["context"] = values });
            build = () => new HttpRequestMessage(HttpMethod.Post, Endpoint)
            {
                Content = new ByteArrayContent(body) { Headers = { ContentType = new("application/json") { CharSet = "utf-8" } } }
            };
        }
        else
        {
            var query = new List<string>();
            foreach (var (key, value) in values)
            {
                if (key == "flagKey") continue;
                query.Add($"{Uri.EscapeDataString(key)}={Uri.EscapeDataString(SerializeQueryValue(value!))}");
            }
            query.Add($"flagKey={Uri.EscapeDataString(flagKey)}");
            // As in the other SDKs, evaluation parameters replace any endpoint query.
            var uri = new UriBuilder(Endpoint) { Query = string.Join("&", query), Fragment = "" }.Uri;
            build = () => new HttpRequestMessage(HttpMethod.Get, uri);
        }

        return SendWithRetryAsync(build, (response, root) => ParseEvaluation(root, flagKey), cancellationToken);
    }

    /// <summary>
    /// Download the app's flag definitions for local evaluation. Sends If-None-Match when an ETag is given
    /// and returns null when the server answers 304 Not Modified.
    /// </summary>
    public Task<FlagDefinitions?> FetchDefinitionsAsync(string? etag = null, CancellationToken cancellationToken = default)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        var uri = DefinitionsEndpoint ?? throw new InvalidOperationException("The definitions endpoint cannot be derived from Endpoint.");
        return SendWithRetryAsync<FlagDefinitions?>(() =>
        {
            var request = new HttpRequestMessage(HttpMethod.Get, uri);
            if (!string.IsNullOrEmpty(etag)) request.Headers.TryAddWithoutValidation("If-None-Match", etag);
            return request;
        }, (response, root) =>
        {
            if (root is null) return null;
            if (root.Value.ValueKind != JsonValueKind.Object || !root.Value.TryGetProperty("flags", out var flags) || flags.ValueKind != JsonValueKind.Object)
                throw new FlagshipException(FlagshipErrorCode.ParseError, "Invalid Flagship definitions response.");
            return new FlagDefinitions(flags.Clone(), response.Headers.ETag?.ToString());
        }, cancellationToken, allowNotModified: true);
    }

    /// <summary>
    /// Evaluate a flag in-process against definitions from <see cref="FetchDefinitionsAsync"/>, with the same
    /// results as the server. accountId must be the definitions' account: it seeds percentage rollouts.
    /// Throws FlagNotFound for unknown flags, ParseError for malformed definitions and InvalidContext for
    /// unsupported context values.
    /// </summary>
    public static EvaluationResponse EvaluateLocally(string flagKey, FlagDefinitions definitions,
        IReadOnlyDictionary<string, object?>? context, string accountId)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(flagKey);
        ArgumentNullException.ThrowIfNull(definitions);
        ArgumentException.ThrowIfNullOrWhiteSpace(accountId);
        if (definitions.Flags.ValueKind != JsonValueKind.Object ||
            !definitions.Flags.TryGetProperty(flagKey, out var flag) || flag.ValueKind != JsonValueKind.Object)
            throw new FlagshipException(FlagshipErrorCode.FlagNotFound, $"Flag '{flagKey}' was not found in local definitions.");

        var values = JsonSerializer.SerializeToElement(NormalizeContext(context).Values);
        try
        {
            return LocalEvaluator.Evaluate(flagKey, flag, values, accountId);
        }
        catch (Exception ex) when (ex is InvalidOperationException or FormatException or OverflowException)
        {
            // The evaluator is pure, so anything else it throws means the flag definition is malformed.
            throw new FlagshipException(FlagshipErrorCode.ParseError, $"Flag '{flagKey}' definition is malformed.", innerException: ex);
        }
    }

    private async Task<T> SendWithRetryAsync<T>(Func<HttpRequestMessage> build, Func<HttpResponseMessage, JsonElement?, T> parse,
        CancellationToken cancellationToken, bool allowNotModified = false)
    {
        for (var attempt = 0; ; attempt++)
        {
            cancellationToken.ThrowIfCancellationRequested();
            try
            {
                return await SendAsync(build, parse, allowNotModified, cancellationToken).ConfigureAwait(false);
            }
            catch (FlagshipException ex) when (attempt < _options.Retries &&
                ex.Code is FlagshipErrorCode.NetworkError or FlagshipErrorCode.TimeoutError or FlagshipErrorCode.General)
            {
                await Task.Delay(_options.RetryDelay, cancellationToken).ConfigureAwait(false);
            }
        }
    }

    private async Task<T> SendAsync<T>(Func<HttpRequestMessage> build, Func<HttpResponseMessage, JsonElement?, T> parse,
        bool allowNotModified, CancellationToken cancellationToken)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(_options.Timeout);
        try
        {
            using var request = build();
            var headers = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            if (!string.IsNullOrEmpty(_options.AuthToken)) headers["Authorization"] = $"Bearer {_options.AuthToken}";
            if (_options.Headers is not null)
                foreach (var header in _options.Headers) headers[header.Key] = header.Value;
            if (_options.HeadersFactory is not null)
            {
                IReadOnlyDictionary<string, string> dynamicHeaders;
                try
                {
                    dynamicHeaders = await _options.HeadersFactory(timeout.Token).WaitAsync(timeout.Token).ConfigureAwait(false);
                }
                catch (Exception ex) when (ex is not OperationCanceledException)
                {
                    throw new FlagshipException(FlagshipErrorCode.General, "Headers factory failed.", innerException: ex);
                }
                foreach (var header in dynamicHeaders) headers[header.Key] = header.Value;
            }
            foreach (var header in headers) request.Headers.Add(header.Key, header.Value);
            using var response = await _httpClient.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, timeout.Token).ConfigureAwait(false);
            if (allowNotModified && response.StatusCode == HttpStatusCode.NotModified)
                return parse(response, null);
            if (!response.IsSuccessStatusCode)
            {
                var code = response.StatusCode switch
                {
                    HttpStatusCode.NotFound => FlagshipErrorCode.FlagNotFound,
                    HttpStatusCode.BadRequest => FlagshipErrorCode.BadRequest,
                    _ => FlagshipErrorCode.General
                };
                // The body's text is never copied into the message: error pages may echo request secrets.
                throw new FlagshipException(code, $"Flagship returned HTTP {(int)response.StatusCode}.", response.StatusCode,
                    serverErrorCode: await ReadServerErrorCodeAsync(response, timeout.Token).ConfigureAwait(false));
            }
            await using var stream = await response.Content.ReadAsStreamAsync(timeout.Token).ConfigureAwait(false);
            using var document = await JsonDocument.ParseAsync(stream, cancellationToken: timeout.Token).ConfigureAwait(false);
            return parse(response, document.RootElement);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested) { throw; }
        catch (OperationCanceledException ex)
        {
            throw new FlagshipException(FlagshipErrorCode.TimeoutError, "Flagship request timed out.", innerException: ex);
        }
        catch (HttpRequestException ex)
        {
            throw new FlagshipException(FlagshipErrorCode.NetworkError, "Flagship network request failed.", innerException: ex);
        }
        catch (IOException ex)
        {
            throw new FlagshipException(FlagshipErrorCode.NetworkError, "Flagship response could not be read.", innerException: ex);
        }
        catch (JsonException ex)
        {
            throw new FlagshipException(FlagshipErrorCode.ParseError, "Invalid JSON in Flagship response.", innerException: ex);
        }
    }

    private static async Task<string?> ReadServerErrorCodeAsync(HttpResponseMessage response, CancellationToken cancellationToken)
    {
        try
        {
            await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken).ConfigureAwait(false);
            using var document = await JsonDocument.ParseAsync(stream, cancellationToken: cancellationToken).ConfigureAwait(false);
            return document.RootElement.ValueKind == JsonValueKind.Object &&
                document.RootElement.TryGetProperty("errorCode", out var code) && code.ValueKind == JsonValueKind.String
                ? code.GetString()
                : null;
        }
        catch (Exception ex) when (ex is JsonException or IOException or HttpRequestException)
        {
            return null;
        }
    }

    private static EvaluationResponse ParseEvaluation(JsonElement? body, string flagKey)
    {
        var root = body!.Value;
        if (root.ValueKind != JsonValueKind.Object ||
            !root.TryGetProperty("flagKey", out var key) || key.ValueKind != JsonValueKind.String || key.GetString() != flagKey ||
            !root.TryGetProperty("value", out var value))
            throw new FlagshipException(FlagshipErrorCode.ParseError, "Invalid Flagship evaluation response.");
        var reason = ReadOptionalString(root, "reason") ?? "DEFAULT";
        var variant = ReadOptionalString(root, "variant");
        root.TryGetProperty("metadata", out var metadata);
        return new EvaluationResponse(flagKey, value.Clone(), reason, variant, ReadMetadata(metadata));
    }

    /// <summary>Keeps string, boolean and finite numeric entries; malformed metadata is dropped instead of failing the evaluation.</summary>
    internal static IReadOnlyDictionary<string, object>? ReadMetadata(JsonElement metadata)
    {
        if (metadata.ValueKind != JsonValueKind.Object) return null;
        var result = new Dictionary<string, object>();
        foreach (var entry in metadata.EnumerateObject())
        {
            object? value = entry.Value.ValueKind switch
            {
                JsonValueKind.String => entry.Value.GetString(),
                JsonValueKind.True => true,
                JsonValueKind.False => false,
                JsonValueKind.Number when entry.Value.TryGetInt32(out var integer) => integer,
                JsonValueKind.Number when double.IsFinite(entry.Value.GetDouble()) => entry.Value.GetDouble(),
                _ => null
            };
            if (value is not null) result[entry.Name] = value;
        }
        return result;
    }

    private static string? ReadOptionalString(JsonElement root, string name)
    {
        if (!root.TryGetProperty(name, out var value)) return null;
        if (value.ValueKind != JsonValueKind.String)
            throw new FlagshipException(FlagshipErrorCode.ParseError, $"Invalid response {name}.");
        return value.GetString();
    }

    private static Uri ValidateUri(Uri uri)
    {
        if (!uri.IsAbsoluteUri || (uri.Scheme != Uri.UriSchemeHttp && uri.Scheme != Uri.UriSchemeHttps) || !string.IsNullOrEmpty(uri.UserInfo))
            throw new ArgumentException("Endpoint and BaseUrl must be absolute HTTP(S) URLs without user information.");
        return uri;
    }

    /// <summary>
    /// Converts context into JSON-compatible values. Dates become UTC ISO 8601 strings. A request needs a JSON
    /// body when any attribute is null, a dictionary with string keys or a list.
    /// </summary>
    internal static (Dictionary<string, object?> Values, bool RequiresPost) NormalizeContext(IReadOnlyDictionary<string, object?>? context)
    {
        var values = new Dictionary<string, object?>();
        var requiresPost = false;
        if (context is null) return (values, false);
        foreach (var (key, value) in context)
        {
            values[key] = NormalizeValue(value, key, 0, out var structured);
            requiresPost |= structured;
        }
        return (values, requiresPost);
    }

    private static object? NormalizeValue(object? value, string path, int depth, out bool structured)
    {
        structured = false;
        if (depth > MaxContextDepth)
            throw new FlagshipException(FlagshipErrorCode.InvalidContext, $"Context attribute '{path}' exceeds the maximum nesting depth.");
        switch (value)
        {
            case null:
                structured = true;
                return null;
            case string or bool or byte or sbyte or short or ushort or int or uint or long or ulong or decimal:
                return value;
            case float number when float.IsFinite(number):
                return number;
            case double number when double.IsFinite(number):
                return number;
            case DateTime date:
                return date.ToUniversalTime().ToString("O", CultureInfo.InvariantCulture);
            case DateTimeOffset date:
                return date.ToUniversalTime().ToString("O", CultureInfo.InvariantCulture);
            case IDictionary dictionary:
                var map = new Dictionary<string, object?>();
                foreach (DictionaryEntry entry in dictionary)
                {
                    if (entry.Key is not string key) throw InvalidContext(path);
                    map[key] = NormalizeValue(entry.Value, $"{path}.{key}", depth + 1, out _);
                }
                structured = true;
                return map;
            case IEnumerable<KeyValuePair<string, object?>> pairs:
                var pairMap = new Dictionary<string, object?>();
                foreach (var (key, item) in pairs)
                    pairMap[key] = NormalizeValue(item, $"{path}.{key}", depth + 1, out _);
                structured = true;
                return pairMap;
            case IEnumerable list:
                var items = new List<object?>();
                foreach (var item in list)
                    items.Add(NormalizeValue(item, $"{path}[{items.Count}]", depth + 1, out _));
                structured = true;
                return items;
            default:
                throw InvalidContext(path);
        }
    }

    private static FlagshipException InvalidContext(string path) => new(FlagshipErrorCode.InvalidContext,
        $"Context attribute '{path}' must be a finite number, string, boolean, date, null, list or dictionary with string keys.");

    private static string SerializeQueryValue(object value) => value switch
    {
        string text => text,
        bool boolean => boolean ? "true" : "false",
        float number => number.ToString("R", CultureInfo.InvariantCulture),
        double number => number.ToString("R", CultureInfo.InvariantCulture),
        _ => ((IFormattable)value).ToString(null, CultureInfo.InvariantCulture)
    };

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        if (_ownsHttpClient) _httpClient.Dispose();
    }
}
