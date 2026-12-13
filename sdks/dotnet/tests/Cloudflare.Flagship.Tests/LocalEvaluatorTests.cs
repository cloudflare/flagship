using System.Text.Json;
using Xunit;

namespace Cloudflare.Flagship.Tests;

public sealed class LocalEvaluatorTests
{
    private static readonly JsonElement Suite =
        JsonDocument.Parse(File.ReadAllText(Path.Combine(AppContext.BaseDirectory, "cases.json"))).RootElement;

    public static TheoryData<string> Cases() => Names("cases");

    public static TheoryData<string> MurmurCases() => Names("murmur");

    private static TheoryData<string> Names(string section)
    {
        var data = new TheoryData<string>();

        foreach (var item in Suite.GetProperty(section).EnumerateArray())
        {
            data.Add(item.GetProperty("name").GetString()!);
        }

        return data;
    }

    private static JsonElement Find(string section, string name) =>
        Suite.GetProperty(section).EnumerateArray().Single(item => item.GetProperty("name").GetString() == name);

    [Theory]
    [MemberData(nameof(Cases))]
    public void MatchesSharedVector(string name)
    {
        var item = Find("cases", name);
        var flagKey = item.GetProperty("flagKey").GetString()!;
        var flag = item.GetProperty("definitions").GetProperty("flags").GetProperty(flagKey);
        var context = item.GetProperty("context");
        var accountId = item.GetProperty("accountId").GetString()!;
        var expected = item.GetProperty("expected");

        if (expected.TryGetProperty("error", out _))
        {
            var error = Assert.Throws<FlagshipException>(() => LocalEvaluator.Evaluate(flagKey, flag, context, accountId));
            Assert.Equal(FlagshipErrorCode.ParseError, error.Code);

            return;
        }

        var result = LocalEvaluator.Evaluate(flagKey, flag, context, accountId);

        if (expected.TryGetProperty("reasonOneOf", out var reasons))
        {
            Assert.Contains(result.Reason, reasons.EnumerateArray().Select(reason => reason.GetString()));

            return;
        }

        Assert.Equal(expected.GetProperty("reason").GetString(), result.Reason);
        Assert.Equal(expected.GetProperty("variant").GetString(), result.Variant);
        Assert.Equal(JsonSerializer.Serialize(expected.GetProperty("value")), JsonSerializer.Serialize(result.Value));
    }

    [Theory]
    [MemberData(nameof(MurmurCases))]
    public void MatchesMurmurVector(string name)
    {
        var item = Find("murmur", name);

        Assert.Equal(
            item.GetProperty("expected").GetUInt32(),
            LocalEvaluator.MurmurHash3(item.GetProperty("input").GetString()!, item.GetProperty("seed").GetUInt32()));
    }

    [Fact]
    public void HashesLoneSurrogatesAsReplacementCharacter() =>
        Assert.Equal(LocalEvaluator.MurmurHash3("�", 0), LocalEvaluator.MurmurHash3("\ud800", 0));

    [Theory]
    [InlineData(0.0, "0")]
    [InlineData(1.0, "1")]
    [InlineData(-1.5, "-1.5")]
    [InlineData(0.25, "0.25")]
    [InlineData(1e21, "1e+21")]
    [InlineData(1.5e-7, "1.5e-7")]
    [InlineData(1e-6, "0.000001")]
    [InlineData(1e20, "100000000000000000000")]
    [InlineData(123456789.125, "123456789.125")]
    [InlineData(double.PositiveInfinity, "Infinity")]
    [InlineData(double.NegativeInfinity, "-Infinity")]
    [InlineData(double.NaN, "NaN")]
    public void FormatsNumbersLikeJavaScript(double value, string expected) =>
        Assert.Equal(expected, LocalEvaluator.JsString(value));

    [Theory]
    [InlineData("", double.NaN)]
    [InlineData(" \t\n", double.NaN)]
    [InlineData("  42  ", 42.0)]
    [InlineData("0x10", 16.0)]
    [InlineData("0o10", 8.0)]
    [InlineData("0b10", 2.0)]
    [InlineData("-0x10", double.NaN)]
    [InlineData(".5", 0.5)]
    [InlineData("5.", 5.0)]
    [InlineData("1e3", 1000.0)]
    [InlineData("Infinity", double.PositiveInfinity)]
    [InlineData("-Infinity", double.NegativeInfinity)]
    [InlineData("infinity", double.NaN)]
    [InlineData("NaN", double.NaN)]
    [InlineData("1_000", double.NaN)]
    [InlineData("1,5", double.NaN)]
    public void ParsesNumbersLikeJavaScript(string value, double expected) =>
        Assert.Equal(expected, LocalEvaluator.JsNumber(value));

    [Fact]
    public void IsoDatesTruncateToMillisecondsLikeDateParse()
    {
        Assert.Equal(
            LocalEvaluator.ParseIsoMilliseconds("2023-01-01T00:00:00.123Z"),
            LocalEvaluator.ParseIsoMilliseconds("2023-01-01T00:00:00.1236789Z"));
        Assert.Equal(1672531200120.0, LocalEvaluator.ParseIsoMilliseconds("2023-01-01T00:00:00.12Z"));
        Assert.True(double.IsNaN(LocalEvaluator.ParseIsoMilliseconds("01/02/2023")));
    }
}
