using System.Text.Json;
using OpenFeature;
using OpenFeature.Constant;
using OpenFeature.Model;

namespace Cloudflare.Flagship.OpenFeature;

/// <summary>
/// OpenFeature server provider. Evaluates with one HTTP request per evaluation, or in-process from
/// periodically refreshed flag definitions when <see cref="FlagshipOptions.LocalEvaluation"/> is set.
/// </summary>
public sealed class FlagshipServerProvider : FeatureProvider, IDisposable
{
    private readonly FlagshipClient _client;
    private readonly FlagshipOptions _options;
    private readonly object _lifecycle = new();
    private CancellationTokenSource? _refresh;
    private Task _refreshLoop = Task.CompletedTask;
    private volatile FlagDefinitions? _definitions;

    public FlagshipServerProvider(FlagshipOptions options, HttpClient? httpClient = null)
    {
        _client = new FlagshipClient(options, httpClient);
        _options = options;
    }

    /// <summary>In local evaluation mode, downloads definitions (failing initialization on error) and starts refreshing them.</summary>
    public override async Task InitializeAsync(EvaluationContext context, CancellationToken cancellationToken = default)
    {
        if (!_options.LocalEvaluation) return;
        var definitions = await _client.FetchDefinitionsAsync(cancellationToken: cancellationToken).ConfigureAwait(false);
        lock (_lifecycle)
        {
            StopRefresh();
            _definitions = definitions;
            _refresh = new CancellationTokenSource();
            _refreshLoop = RefreshLoopAsync(_refresh.Token);
        }
    }

    private async Task RefreshLoopAsync(CancellationToken cancellationToken)
    {
        using var timer = new PeriodicTimer(_options.RefreshInterval);
        try
        {
            while (await timer.WaitForNextTickAsync(cancellationToken).ConfigureAwait(false))
            {
                try
                {
                    var updated = await _client.FetchDefinitionsAsync(_definitions?.ETag, cancellationToken).ConfigureAwait(false);
                    if (updated is not null && !cancellationToken.IsCancellationRequested) _definitions = updated;
                }
                catch (Exception ex) when (ex is FlagshipException or ObjectDisposedException)
                {
                    // Keep serving the last good snapshot; the next tick retries.
                }
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
    }

    private void StopRefresh()
    {
        _refresh?.Cancel();
        _refresh?.Dispose();
        _refresh = null;
        _definitions = null;
    }

    public override Metadata GetMetadata() => new("flagship");

    public override Task<ResolutionDetails<bool>> ResolveBooleanValueAsync(
        string flagKey,
        bool defaultValue,
        EvaluationContext? context = null,
        CancellationToken cancellationToken = default) =>
        ResolveAsync(flagKey, defaultValue, context, value => value.GetBoolean(), cancellationToken);

    public override Task<ResolutionDetails<string>> ResolveStringValueAsync(
        string flagKey,
        string defaultValue,
        EvaluationContext? context = null,
        CancellationToken cancellationToken = default) =>
        ResolveAsync(
            flagKey,
            defaultValue,
            context,
            value => value.ValueKind == JsonValueKind.String
                ? value.GetString()!
                : throw new InvalidOperationException(),
            cancellationToken);

    public override Task<ResolutionDetails<int>> ResolveIntegerValueAsync(
        string flagKey,
        int defaultValue,
        EvaluationContext? context = null,
        CancellationToken cancellationToken = default) =>
        ResolveAsync(flagKey, defaultValue, context, ToInteger, cancellationToken);

    public override Task<ResolutionDetails<double>> ResolveDoubleValueAsync(
        string flagKey,
        double defaultValue,
        EvaluationContext? context = null,
        CancellationToken cancellationToken = default) =>
        ResolveAsync(flagKey, defaultValue, context, ToDouble, cancellationToken);

    public override Task<ResolutionDetails<Value>> ResolveStructureValueAsync(
        string flagKey,
        Value defaultValue,
        EvaluationContext? context = null,
        CancellationToken cancellationToken = default) =>
        ResolveAsync(
            flagKey,
            defaultValue,
            context,
            value => value.ValueKind is JsonValueKind.Object or JsonValueKind.Array
                ? ToValue(value)
                : throw new InvalidOperationException(),
            cancellationToken);

    private async Task<ResolutionDetails<T>> ResolveAsync<T>(
        string flagKey,
        T defaultValue,
        EvaluationContext? context,
        Func<JsonElement, T> convert,
        CancellationToken cancellationToken)
    {
        try
        {
            var attributes = context?.AsDictionary()
                .ToDictionary(pair => pair.Key, pair => ToContextValue(pair.Value));

            var response = _options.LocalEvaluation
                ? EvaluateLocally(flagKey, attributes)
                : await _client.EvaluateAsync(flagKey, attributes, cancellationToken).ConfigureAwait(false);

            var metadata = response.Metadata is null
                ? null
                : new ImmutableMetadata(response.Metadata.ToDictionary(pair => pair.Key, pair => pair.Value));

            if (response.Reason == Reason.Disabled)
            {
                return new ResolutionDetails<T>(flagKey, defaultValue, reason: Reason.Disabled, flagMetadata: metadata);
            }

            T value;

            try
            {
                value = convert(response.Value);
            }
            catch (Exception ex) when (ex is InvalidOperationException or FormatException or OverflowException)
            {
                return new ResolutionDetails<T>(
                    flagKey,
                    defaultValue,
                    ErrorType.TypeMismatch,
                    Reason.Error,
                    errorMessage: "Flag value does not match the requested type.",
                    flagMetadata: metadata);
            }

            return new ResolutionDetails<T>(flagKey, value, reason: response.Reason, variant: response.Variant, flagMetadata: metadata);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch (FlagshipException ex)
        {
            var error = ex.ServerErrorCode switch
            {
                "PROVIDER_NOT_READY" => ErrorType.ProviderNotReady,
                "PROVIDER_FATAL" => ErrorType.ProviderFatal,
                "FLAG_NOT_FOUND" => ErrorType.FlagNotFound,
                "PARSE_ERROR" => ErrorType.ParseError,
                "TYPE_MISMATCH" => ErrorType.TypeMismatch,
                "TARGETING_KEY_MISSING" => ErrorType.TargetingKeyMissing,
                "INVALID_CONTEXT" => ErrorType.InvalidContext,
                not null => ErrorType.General,
                null => ex.Code switch
                {
                    FlagshipErrorCode.FlagNotFound => ErrorType.FlagNotFound,
                    FlagshipErrorCode.InvalidContext => ErrorType.InvalidContext,
                    FlagshipErrorCode.ParseError => ErrorType.ParseError,
                    FlagshipErrorCode.ProviderNotReady => ErrorType.ProviderNotReady,
                    _ => ErrorType.General
                }
            };

            return new ResolutionDetails<T>(flagKey, defaultValue, error, Reason.Error, errorMessage: ex.Message);
        }
        catch (ObjectDisposedException)
        {
            return new ResolutionDetails<T>(
                flagKey,
                defaultValue,
                ErrorType.ProviderNotReady,
                Reason.Error,
                errorMessage: "Flagship provider has been shut down.");
        }
    }

    private EvaluationResponse EvaluateLocally(string flagKey, IReadOnlyDictionary<string, object?>? attributes)
    {
        var definitions = _definitions ?? throw new FlagshipException(
            FlagshipErrorCode.ProviderNotReady, "Flagship local evaluation is not ready: definitions have not been loaded.");

        return FlagshipClient.EvaluateLocally(flagKey, definitions, attributes, _options.AccountId!);
    }

    private static object? ToContextValue(Value value) => value switch
    {
        { IsStructure: true } => value.AsStructure!.AsDictionary().ToDictionary(pair => pair.Key, pair => ToContextValue(pair.Value)),
        { IsList: true } => value.AsList!.Select(ToContextValue).ToList(),
        _ => value.AsObject
    };

    private static int ToInteger(JsonElement value)
    {
        // Accept JSON numbers such as 2.0, but never round fractional values.
        var number = value.GetDecimal();

        if (number != decimal.Truncate(number))
        {
            throw new FormatException();
        }

        return checked((int)number);
    }

    private static double ToDouble(JsonElement value)
    {
        var number = value.GetDouble();

        return double.IsFinite(number) ? number : throw new FormatException();
    }

    private static Value ToValue(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.Object => new Value(new Structure(
            value.EnumerateObject().ToDictionary(p => p.Name, p => ToValue(p.Value)))),
        JsonValueKind.Array => new Value(value.EnumerateArray().Select(ToValue).ToList()),
        JsonValueKind.String => new Value(value.GetString()!),
        JsonValueKind.Number => new Value(ToDouble(value)),
        JsonValueKind.True => new Value(true),
        JsonValueKind.False => new Value(false),
        JsonValueKind.Null => new Value(),
        _ => throw new FormatException()
    };

    public override async Task ShutdownAsync(CancellationToken cancellationToken = default)
    {
        Task loop;

        lock (_lifecycle)
        {
            StopRefresh();
            loop = _refreshLoop;
        }

        await loop.ConfigureAwait(false);
        Dispose();
        _definitions = null; // A refresh that finished during shutdown must not revive the snapshot.
    }

    public void Dispose()
    {
        lock (_lifecycle)
        {
            StopRefresh();
        }

        _client.Dispose();
    }
}
