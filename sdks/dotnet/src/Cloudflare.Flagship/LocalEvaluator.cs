using System.Globalization;
using System.Numerics;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace Cloudflare.Flagship;

/// <summary>
/// In-process port of the Flagship data-plane evaluateFlag. Results must match the server bit for bit,
/// so values follow JavaScript String() and Number() semantics. Checked against spec/local-evaluation/cases.json.
/// </summary>
internal static partial class LocalEvaluator
{
    private const int MaxPathDepth = 5;
    private const double HashQuotientRange = 42949673; // Math.ceil(2 ** 32 / 100)

    [GeneratedRegex(@"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$", RegexOptions.CultureInvariant)]
    private static partial Regex Iso8601 { get; }

    [GeneratedRegex(@"^\d{4}-\d{2}-\d{2}([T ]\d{2}:\d{2}(:\d{2}(\.\d{1,7})?)?(Z|[+-]\d{2}:?\d{2})?)?$", RegexOptions.CultureInvariant)]
    private static partial Regex IsoLike { get; }

    [GeneratedRegex(@"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$", RegexOptions.CultureInvariant)]
    private static partial Regex JsDecimal { get; }

    private static readonly char[] JsWhitespace = ['\t', '\v', '\f', ' ', '\u00a0', '\ufeff', '\n', '\r', '\u2028', '\u2029'];

    /// <summary>Evaluates one flag definition. Throws ParseError when a referenced variation is missing.</summary>
    public static EvaluationResponse Evaluate(string flagKey, JsonElement flag, JsonElement context, string accountId)
    {
        var key = flag.TryGetProperty("key", out var keyElement) ? JsString(keyElement) : "";
        var variations = flag.TryGetProperty("variations", out var v) && v.ValueKind == JsonValueKind.Object ? v : default;
        var defaultVariation = flag.TryGetProperty("default_variation", out var d) ? JsString(d) : "";

        EvaluationResponse Serve(string variant, string reason)
        {
            if (variations.ValueKind != JsonValueKind.Object || !variations.TryGetProperty(variant, out var value))
                throw new FlagshipException(FlagshipErrorCode.ParseError, $"Flag '{key}' variation '{variant}' is not defined.");
            flag.TryGetProperty("metadata", out var metadata);
            return new EvaluationResponse(flagKey, value.Clone(), reason, variant, FlagshipClient.ReadMetadata(metadata));
        }

        if (!(flag.TryGetProperty("enabled", out var enabled) && enabled.ValueKind == JsonValueKind.True))
            return Serve(defaultVariation, "DISABLED");
        if (!flag.TryGetProperty("rules", out var rules) || rules.ValueKind != JsonValueKind.Array || rules.GetArrayLength() == 0)
            return Serve(defaultVariation, "STATIC");

        uint? seed = null;
        foreach (var rule in rules.EnumerateArray())
        {
            if (rule.ValueKind != JsonValueKind.Object) continue;
            var matches = true;
            if (rule.TryGetProperty("conditions", out var conditions) && conditions.ValueKind == JsonValueKind.Array)
                foreach (var condition in conditions.EnumerateArray())
                    if (!EvaluateCondition(condition, context)) { matches = false; break; }

            var hasRollout = rule.TryGetProperty("rollout", out var rollout) && rollout.ValueKind == JsonValueKind.Object;
            var isSplit = hasRollout && Percentage(rollout, 100) < 100;
            if (matches && hasRollout)
            {
                var attributeName = rollout.TryGetProperty("attribute", out var a) && a.ValueKind == JsonValueKind.String && a.GetString() != ""
                    ? a.GetString()! : "targetingKey";
                var found = TryGetContextValue(context, attributeName, out var attribute);
                if (found && attribute.ValueKind != JsonValueKind.Null && !IsScalar(attribute))
                    matches = false;
                else if (isSplit)
                {
                    seed ??= MurmurHash3($"{accountId}:{key}", 0) % 100;
                    double bucket;
                    if (found && IsScalar(attribute))
                    {
                        var hash = MurmurHash3(JsString(attribute), seed.Value);
                        bucket = hash % 100 + Math.Floor(hash / 100.0) / HashQuotientRange;
                    }
                    else
                        bucket = Random.Shared.NextDouble() * 100; // Missing or null attribute: random bucket, as on the server.
                    if (bucket >= Percentage(rollout, 0)) matches = false;
                }
            }

            if (matches)
                return Serve(rule.TryGetProperty("serve_variation", out var serve) ? JsString(serve) : "", isSplit ? "SPLIT" : "TARGETING_MATCH");
        }

        return Serve(defaultVariation, "DEFAULT");
    }

    private static double Percentage(JsonElement rollout, double fallback) =>
        rollout.TryGetProperty("percentage", out var p) ? JsNumber(p) : fallback;

    private static bool EvaluateCondition(JsonElement condition, JsonElement context)
    {
        if (condition.ValueKind != JsonValueKind.Object) return false;
        if (condition.TryGetProperty("logical_operator", out var logical))
        {
            if (!condition.TryGetProperty("clauses", out var clauses) || clauses.ValueKind != JsonValueKind.Array) return false;
            return logical.ValueKind == JsonValueKind.String && logical.GetString() switch
            {
                "AND" => clauses.EnumerateArray().All(clause => EvaluateCondition(clause, context)),
                "OR" => clauses.EnumerateArray().Any(clause => EvaluateCondition(clause, context)),
                _ => false
            };
        }

        if (!condition.TryGetProperty("attribute", out var attribute) || attribute.ValueKind != JsonValueKind.String ||
            !condition.TryGetProperty("operator", out var op) || op.ValueKind != JsonValueKind.String)
            return false;
        condition.TryGetProperty("value", out var target);
        if (!TryGetContextValue(context, attribute.GetString()!, out var actual)) return false;

        var isNull = actual.ValueKind == JsonValueKind.Null;
        switch (op.GetString())
        {
            case "equals" or "not_equals" or "contains" or "starts_with" or "ends_with":
                if (isNull) return op.GetString() == "not_equals";
                if (!IsScalar(actual) || !IsPrimitive(target)) return false;
                var a = JsString(actual);
                var e = JsString(target);
                return op.GetString() switch
                {
                    "equals" => a == e,
                    "not_equals" => a != e,
                    "contains" => a.Contains(e, StringComparison.Ordinal),
                    "starts_with" => a.StartsWith(e, StringComparison.Ordinal),
                    _ => a.EndsWith(e, StringComparison.Ordinal)
                };
            case "greater_than" or "less_than" or "greater_than_or_equals" or "less_than_or_equals":
                var comparison = Compare(actual, target);
                return comparison is not null && op.GetString() switch
                {
                    "greater_than" => comparison > 0,
                    "less_than" => comparison < 0,
                    "greater_than_or_equals" => comparison >= 0,
                    _ => comparison <= 0
                };
            case "in" or "not_in":
                if (target.ValueKind != JsonValueKind.Array) return false;
                if (isNull) return op.GetString() == "not_in";
                if (!IsScalar(actual)) return false;
                var expected = JsString(actual);
                var contained = target.EnumerateArray().Any(item => item.ValueKind != JsonValueKind.Null && JsString(item) == expected);
                return contained == (op.GetString() == "in");
            case "has" or "not_has":
                if (actual.ValueKind != JsonValueKind.Array || !IsPrimitive(target)) return false;
                var wanted = JsString(target);
                var has = actual.EnumerateArray().Any(item => IsScalar(item) && JsString(item) == wanted);
                return has == (op.GetString() == "has");
            default:
                return false;
        }
    }

    private static int? Compare(JsonElement actual, JsonElement target)
    {
        if (!IsScalar(actual) || !IsScalar(target)) return null;
        double a, e;
        if (target.ValueKind == JsonValueKind.String && Iso8601.IsMatch(target.GetString()!) && actual.ValueKind == JsonValueKind.String)
        {
            a = ParseIsoMilliseconds(actual.GetString()!);
            if (double.IsNaN(a))
            {
                a = JsNumber(actual);
                e = JsNumber(target);
            }
            else
                e = ParseIsoMilliseconds(target.GetString()!);
        }
        else
        {
            a = JsNumber(actual);
            e = JsNumber(target);
        }
        if (double.IsNaN(a) || double.IsNaN(e)) return null;
        return a == e ? 0 : a < e ? -1 : 1;
    }

    /// <summary>Epoch milliseconds like Date.parse: fractional seconds beyond milliseconds are truncated.</summary>
    internal static double ParseIsoMilliseconds(string value)
    {
        // shortcut: only ISO 8601 dates and date-times are recognised, a subset of what Date.parse accepts.
        if (!IsoLike.IsMatch(value) ||
            !DateTimeOffset.TryParse(value, CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal, out var date))
            return double.NaN;
        return Math.Floor((date.UtcTicks - DateTimeOffset.UnixEpoch.Ticks) / (double)TimeSpan.TicksPerMillisecond);
    }

    private static bool TryGetContextValue(JsonElement context, string attribute, out JsonElement value)
    {
        value = default;
        if (context.ValueKind != JsonValueKind.Object) return false;
        if (context.TryGetProperty(attribute, out value)) return true;
        if (!attribute.Contains('.')) return false;
        var path = attribute.Split('.');
        if (path.Length > MaxPathDepth) return false;
        value = context;
        foreach (var segment in path)
            if (value.ValueKind != JsonValueKind.Object || !value.TryGetProperty(segment, out value))
                return false;
        return true;
    }

    private static bool IsScalar(JsonElement value) =>
        value.ValueKind is JsonValueKind.String or JsonValueKind.Number or JsonValueKind.True or JsonValueKind.False;

    private static bool IsPrimitive(JsonElement value) =>
        value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined || IsScalar(value);

    /// <summary>JavaScript String(value) for a JSON value.</summary>
    internal static string JsString(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.String => value.GetString()!,
        JsonValueKind.Number => JsString(value.GetDouble()),
        JsonValueKind.True => "true",
        JsonValueKind.False => "false",
        JsonValueKind.Null => "null",
        JsonValueKind.Array => string.Join(',', value.EnumerateArray().Select(item => item.ValueKind is JsonValueKind.Null ? "" : JsString(item))),
        JsonValueKind.Object => "[object Object]",
        _ => "undefined"
    };

    /// <summary>JavaScript Number.prototype.toString() for a double.</summary>
    internal static string JsString(double number)
    {
        if (double.IsNaN(number)) return "NaN";
        if (number == 0) return "0";
        if (double.IsInfinity(number)) return number > 0 ? "Infinity" : "-Infinity";

        // "R" yields the shortest round-trip digits, as JavaScript does; only the layout differs.
        var shortest = Math.Abs(number).ToString("R", CultureInfo.InvariantCulture);
        var exponentIndex = shortest.IndexOf('E');
        var mantissa = exponentIndex < 0 ? shortest : shortest[..exponentIndex];
        var exponent = exponentIndex < 0 ? 0 : int.Parse(shortest[(exponentIndex + 1)..], CultureInfo.InvariantCulture);
        var dot = mantissa.IndexOf('.');
        var integerPart = dot < 0 ? mantissa : mantissa[..dot];
        var digits = (integerPart + (dot < 0 ? "" : mantissa[(dot + 1)..])).TrimStart('0');
        var leadingZeros = (integerPart + (dot < 0 ? "" : mantissa[(dot + 1)..])).Length - digits.Length;
        var pointExponent = exponent + integerPart.Length - leadingZeros; // value = 0.digits * 10^pointExponent
        digits = digits.TrimEnd('0');

        var sign = number < 0 ? "-" : "";
        var k = digits.Length;
        var n = pointExponent;
        if (k <= n && n <= 21) return sign + digits + new string('0', n - k);
        if (0 < n && n <= 21) return sign + digits[..n] + "." + digits[n..];
        if (-6 < n && n <= 0) return sign + "0." + new string('0', -n) + digits;
        var e = n - 1;
        var exp = e >= 0 ? $"+{e}" : e.ToString(CultureInfo.InvariantCulture);
        return sign + (k == 1 ? digits : digits[0] + "." + digits[1..]) + "e" + exp;
    }

    /// <summary>JavaScript Number(value) for a JSON scalar, except that empty or blank strings are NaN.</summary>
    internal static double JsNumber(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.Number => value.GetDouble(),
        JsonValueKind.True => 1,
        JsonValueKind.False => 0,
        JsonValueKind.String => JsNumber(value.GetString()!),
        _ => double.NaN
    };

    internal static double JsNumber(string value)
    {
        var trimmed = value.Trim(JsWhitespace);
        switch (trimmed)
        {
            case "":
                return double.NaN;
            case "Infinity" or "+Infinity":
                return double.PositiveInfinity;
            case "-Infinity":
                return double.NegativeInfinity;
        }
        if (trimmed.Length > 2 && trimmed[0] == '0' && "xXoObB".Contains(trimmed[1]))
        {
            var radix = char.ToLowerInvariant(trimmed[1]) switch { 'x' => 16, 'o' => 8, _ => 2 };
            var result = BigInteger.Zero;
            foreach (var c in trimmed[2..])
            {
                var digit = char.IsAsciiDigit(c) ? c - '0' : char.IsAsciiLetter(c) ? char.ToLowerInvariant(c) - 'a' + 10 : 99;
                if (digit >= radix) return double.NaN;
                result = result * radix + digit;
            }
            return (double)result;
        }
        return JsDecimal.IsMatch(trimmed) ? double.Parse(trimmed, NumberStyles.Float, CultureInfo.InvariantCulture) : double.NaN;
    }

    /// <summary>MurmurHash3 x86_32 over UTF-8 bytes; lone surrogates encode as U+FFFD like TextEncoder.</summary>
    internal static uint MurmurHash3(string text, uint seed)
    {
        var data = new UTF8Encoding(false, false).GetBytes(text);
        var h = seed;
        var i = 0;
        for (; i + 4 <= data.Length; i += 4)
        {
            var k = (uint)(data[i] | data[i + 1] << 8 | data[i + 2] << 16 | data[i + 3] << 24);
            k *= 0xCC9E2D51;
            k = BitOperations.RotateLeft(k, 15);
            k *= 0x1B873593;
            h ^= k;
            h = BitOperations.RotateLeft(h, 13);
            h = h * 5 + 0xE6546B64;
        }
        uint tail = 0;
        var remaining = data.Length - i;
        if (remaining >= 3) tail ^= (uint)data[i + 2] << 16;
        if (remaining >= 2) tail ^= (uint)data[i + 1] << 8;
        if (remaining >= 1)
        {
            tail ^= data[i];
            tail *= 0xCC9E2D51;
            tail = BitOperations.RotateLeft(tail, 15);
            tail *= 0x1B873593;
            h ^= tail;
        }
        h ^= (uint)data.Length;
        h ^= h >> 16;
        h *= 0x85EBCA6B;
        h ^= h >> 13;
        h *= 0xC2B2AE35;
        h ^= h >> 16;
        return h;
    }
}
