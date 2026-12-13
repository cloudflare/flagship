// Isolated APIs keep integration tests independent; this experimental API is test-only.
#pragma warning disable OFISO001

using System.Net;
using Cloudflare.Flagship.OpenFeature;
using OpenFeature.Constant;
using OpenFeature.Isolated;
using OpenFeature.Model;
using Xunit;

namespace Cloudflare.Flagship.Tests;

public sealed class ProviderTests
{
    [Fact]
    public async Task OfficialOpenFeatureClientResolvesAllTypesAndContext()
    {
        using var handler = new TestHandler((request, _) =>
        {
            Assert.Contains("targetingKey=user-123", request.RequestUri!.Query);
            Assert.Contains("plan=pro", request.RequestUri.Query);

            var key = request.RequestUri.Query.Split("flagKey=")[1];
            var value = key switch
            {
                "boolean" => "true",
                "string" => "\"hello\"",
                "integer" => "42.0",
                "double" => "0.25",
                _ => "{\"items\":[1,true,null,{\"nested\":\"ok\"}]}"
            };

            return Task.FromResult(TestHandler.Json(
                $"{{\"flagKey\":\"{key}\",\"value\":{value},\"reason\":\"SPLIT\",\"variant\":\"treatment\"}}"));
        });

        using var http = new HttpClient(handler);
        var api = OpenFeatureFactory.CreateIsolated();

        await api.SetProviderAsync(
            new FlagshipServerProvider(ClientTests.Options, http),
            TestContext.Current.CancellationToken);

        try
        {
            var client = api.GetClient();
            var context = EvaluationContext.Builder()
                .SetTargetingKey("user-123")
                .Set("plan", "pro")
                .Build();

            var boolean = await client.GetBooleanDetailsAsync(
                "boolean",
                false,
                context,
                cancellationToken: TestContext.Current.CancellationToken);

            Assert.True(boolean.Value);
            Assert.Equal(Reason.Split, boolean.Reason);
            Assert.Equal("treatment", boolean.Variant);
            Assert.Equal(ErrorType.None, boolean.ErrorType);

            var text = await client.GetStringValueAsync(
                "string",
                "fallback",
                context,
                cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal("hello", text);

            var integer = await client.GetIntegerValueAsync(
                "integer",
                0,
                context,
                cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal(42, integer);

            var number = await client.GetDoubleValueAsync(
                "double",
                0,
                context,
                cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal(0.25, number);

            var structure = await client.GetObjectValueAsync(
                "object",
                new Value(),
                context,
                cancellationToken: TestContext.Current.CancellationToken);

            var items = structure.AsStructure!.GetValue("items").AsList!;

            Assert.Equal(1, items[0].AsInteger);
            Assert.True(items[1].AsBoolean);
            Assert.True(items[2].IsNull);
            Assert.Equal("ok", items[3].AsStructure!.GetValue("nested").AsString);
        }
        finally
        {
            await api.ShutdownAsync();
        }

        Assert.False(handler.Disposed);
    }

    [Theory]
    [InlineData("true")]
    [InlineData("\"12\"")]
    [InlineData("1.5")]
    [InlineData("2147483648")]
    [InlineData("null")]
    [InlineData("{}")]
    public async Task IntegerMismatchReturnsDefaultWithoutRounding(string value)
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json($"{{\"flagKey\":\"flag\",\"value\":{value}}}")));
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(ClientTests.Options, http);

        var result = await provider.ResolveIntegerValueAsync(
            "flag",
            7,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.Equal(7, result.Value);
        Assert.Equal(ErrorType.TypeMismatch, result.ErrorType);
        Assert.Equal(Reason.Error, result.Reason);
    }

    [Fact]
    public async Task DisabledFlagUsesCallerDefaultWithoutTypeCheckOrVariant()
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json(
                "{\"flagKey\":\"flag\",\"value\":null,\"reason\":\"DISABLED\",\"variant\":\"off\"}")));
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(ClientTests.Options, http);

        var result = await provider.ResolveBooleanValueAsync(
            "flag",
            true,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.True(result.Value);
        Assert.Equal(Reason.Disabled, result.Reason);
        Assert.Equal(ErrorType.None, result.ErrorType);
        Assert.Null(result.Variant);
    }

    [Theory]
    [InlineData(404, "{}", ErrorType.FlagNotFound)]
    [InlineData(400, "{}", ErrorType.General)]
    [InlineData(500, "{}", ErrorType.General)]
    [InlineData(200, "{}", ErrorType.ParseError)]
    public async Task OfficialClientReturnsDefaultWithMappedError(int status, string json, ErrorType error)
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json(json, (HttpStatusCode)status)));
        using var http = new HttpClient(handler);
        var api = OpenFeatureFactory.CreateIsolated();

        await api.SetProviderAsync(
            new FlagshipServerProvider(ClientTests.Options, http),
            TestContext.Current.CancellationToken);

        try
        {
            var result = await api.GetClient().GetStringDetailsAsync(
                "flag",
                "fallback",
                cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal("fallback", result.Value);
            Assert.Equal(error, result.ErrorType);
            Assert.Equal(Reason.Error, result.Reason);
        }
        finally
        {
            await api.ShutdownAsync();
        }
    }

    [Fact]
    public async Task InvalidContextAndShutdownAreReportedWithoutNetworkRequests()
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json(ClientTests.Success)));
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(ClientTests.Options, http);

        var context = EvaluationContext.Builder()
            .Set("nested", new Value(new Structure(new Dictionary<string, Value> { ["score"] = new Value(double.NaN) })))
            .Build();

        var result = await provider.ResolveBooleanValueAsync(
            "flag",
            false,
            context,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.Equal(ErrorType.InvalidContext, result.ErrorType);

        await provider.ShutdownAsync(TestContext.Current.CancellationToken);

        var afterShutdown = await provider.ResolveBooleanValueAsync(
            "flag",
            false,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.Equal(ErrorType.ProviderNotReady, afterShutdown.ErrorType);
        Assert.Equal(0, handler.Calls);
    }

    [Fact]
    public async Task StructuredContextIsPostedAndMetadataBecomesFlagMetadata()
    {
        using var handler = new TestHandler(async (request, token) =>
        {
            Assert.Equal(HttpMethod.Post, request.Method);
            using var body = System.Text.Json.JsonDocument.Parse(await request.Content!.ReadAsStringAsync(token));
            var user = body.RootElement.GetProperty("context").GetProperty("user");

            Assert.Equal("pro", user.GetProperty("plan").GetString());
            Assert.Equal("a", user.GetProperty("tags")[0].GetString());

            return TestHandler.Json(
                "{\"flagKey\":\"flag\",\"value\":true,\"reason\":\"STATIC\",\"metadata\":{\"team\":\"web\",\"tier\":2}}");
        });
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(ClientTests.Options, http);

        var context = EvaluationContext.Builder()
            .Set("user", new Value(new Structure(new Dictionary<string, Value>
            {
                ["plan"] = new Value("pro"),
                ["tags"] = new Value(new List<Value> { new("a") })
            })))
            .Build();

        var result = await provider.ResolveBooleanValueAsync(
            "flag",
            false,
            context,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.True(result.Value);
        Assert.Equal(Reason.Static, result.Reason);
        Assert.Equal("web", result.FlagMetadata!.GetString("team"));
        Assert.Equal(2, result.FlagMetadata.GetInt("tier"));
    }

    [Theory]
    [InlineData("TYPE_MISMATCH", ErrorType.TypeMismatch)]
    [InlineData("TARGETING_KEY_MISSING", ErrorType.TargetingKeyMissing)]
    [InlineData("PROVIDER_NOT_READY", ErrorType.ProviderNotReady)]
    [InlineData("SOMETHING_NEW", ErrorType.General)]
    public async Task MapsServerErrorCodes(string code, ErrorType expected)
    {
        using var handler = new TestHandler((_, _) => Task.FromResult(
            TestHandler.Json($"{{\"errorCode\":\"{code}\"}}", HttpStatusCode.NotFound)));
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(ClientTests.Options, http);

        var result = await provider.ResolveBooleanValueAsync(
            "flag",
            false,
            cancellationToken: TestContext.Current.CancellationToken);

        Assert.Equal(expected, result.ErrorType);
    }

    private const string Definitions =
        "{\"flags\":{\"rollout\":{\"key\":\"rollout\",\"enabled\":true,\"default_variation\":\"off\",\"variations\":{\"off\":\"control\",\"on\":\"treatment\"},\"metadata\":{\"team\":\"growth\"},\"rules\":[{\"conditions\":[{\"attribute\":\"user.plan\",\"operator\":\"equals\",\"value\":\"pro\"}],\"serve_variation\":\"on\"}]},\"disabled\":{\"key\":\"disabled\",\"enabled\":false,\"default_variation\":\"off\",\"variations\":{\"off\":false}},\"broken\":{\"key\":\"broken\",\"enabled\":true,\"default_variation\":\"missing\",\"variations\":{},\"rules\":[]}}}";

    private static FlagshipOptions LocalOptions => ClientTests.Options with
    {
        AccountId = "account",
        LocalEvaluation = true,
        RefreshInterval = TimeSpan.FromMilliseconds(20)
    };

    [Fact]
    public async Task LocalEvaluationResolvesFromDownloadedDefinitions()
    {
        var conditionalRequests = 0;

        using var handler = new TestHandler((request, _) =>
        {
            Assert.Equal("https://example.com/definitions", request.RequestUri!.AbsoluteUri);

            if (request.Headers.IfNoneMatch.Count > 0)
            {
                Interlocked.Increment(ref conditionalRequests);

                return Task.FromResult(new HttpResponseMessage(HttpStatusCode.NotModified));
            }

            var response = TestHandler.Json(Definitions);
            response.Headers.ETag = new System.Net.Http.Headers.EntityTagHeaderValue("\"v1\"");

            return Task.FromResult(response);
        });

        using var http = new HttpClient(handler);
        var api = OpenFeatureFactory.CreateIsolated();

        await api.SetProviderAsync(new FlagshipServerProvider(LocalOptions, http), TestContext.Current.CancellationToken);

        try
        {
            var client = api.GetClient();
            var context = EvaluationContext.Builder()
                .SetTargetingKey("u1")
                .Set("user", new Value(new Structure(new Dictionary<string, Value> { ["plan"] = new Value("pro") })))
                .Build();

            var match = await client.GetStringDetailsAsync("rollout", "fallback", context, cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal("treatment", match.Value);
            Assert.Equal(Reason.TargetingMatch, match.Reason);
            Assert.Equal("on", match.Variant);
            Assert.Equal("growth", match.FlagMetadata!.GetString("team"));

            var miss = await client.GetStringDetailsAsync("rollout", "fallback", cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal("control", miss.Value);
            Assert.Equal(Reason.Default, miss.Reason);

            var disabled = await client.GetBooleanDetailsAsync("disabled", true, cancellationToken: TestContext.Current.CancellationToken);

            Assert.True(disabled.Value);
            Assert.Equal(Reason.Disabled, disabled.Reason);

            var missing = await client.GetBooleanDetailsAsync("missing", true, cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal(ErrorType.FlagNotFound, missing.ErrorType);

            var broken = await client.GetBooleanDetailsAsync("broken", true, cancellationToken: TestContext.Current.CancellationToken);

            Assert.Equal(ErrorType.ParseError, broken.ErrorType);

            for (var i = 0; i < 200 && Volatile.Read(ref conditionalRequests) == 0; i++)
            {
                await Task.Delay(10, TestContext.Current.CancellationToken);
            }

            Assert.True(Volatile.Read(ref conditionalRequests) > 0);

            // A 304 keeps the current snapshot.
            Assert.Equal("treatment", await client.GetStringValueAsync("rollout", "fallback", context, cancellationToken: TestContext.Current.CancellationToken));
        }
        finally
        {
            await api.ShutdownAsync();
        }
    }

    [Fact]
    public async Task LocalEvaluationIsNotReadyBeforeInitializationAndFailsInitializationOnError()
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json("{}", HttpStatusCode.Forbidden)));
        using var http = new HttpClient(handler);
        using var provider = new FlagshipServerProvider(LocalOptions, http);

        var result = await provider.ResolveBooleanValueAsync("flag", true, cancellationToken: TestContext.Current.CancellationToken);

        Assert.Equal(ErrorType.ProviderNotReady, result.ErrorType);
        Assert.Equal(0, handler.Calls);

        await Assert.ThrowsAsync<FlagshipException>(
            () => provider.InitializeAsync(EvaluationContext.Empty, TestContext.Current.CancellationToken));
    }

    [Fact]
    public async Task FailedDefinitionsDownloadPutsOfficialClientInErrorState()
    {
        using var handler = new TestHandler((_, _) =>
            Task.FromResult(TestHandler.Json("{}", HttpStatusCode.Forbidden)));
        using var http = new HttpClient(handler);
        var api = OpenFeatureFactory.CreateIsolated();

        await api.SetProviderAsync(new FlagshipServerProvider(LocalOptions, http), TestContext.Current.CancellationToken);

        try
        {
            var client = api.GetClient();

            Assert.Equal(ProviderStatus.Error, client.ProviderStatus);

            var result = await client.GetBooleanDetailsAsync("flag", true, cancellationToken: TestContext.Current.CancellationToken);

            Assert.True(result.Value);
            Assert.Equal(Reason.Error, result.Reason);
            Assert.NotEqual(ErrorType.None, result.ErrorType);
        }
        finally
        {
            await api.ShutdownAsync();
        }
    }

    [Fact]
    public async Task ProviderPreservesCallerCancellation()
    {
        using var cancel = CancellationTokenSource.CreateLinkedTokenSource(TestContext.Current.CancellationToken);
        cancel.Cancel();

        using var provider = new FlagshipServerProvider(ClientTests.Options);

        await Assert.ThrowsAnyAsync<OperationCanceledException>(
            () => provider.ResolveBooleanValueAsync("flag", false, cancellationToken: cancel.Token));
    }
}
