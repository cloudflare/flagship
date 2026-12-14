using Cloudflare.Flagship;
using Cloudflare.Flagship.OpenFeature;
using OpenFeature;
using OpenFeature.Constant;
using OpenFeature.Model;

// Definitions are downloaded once at initialization and refreshed in the background.
var provider = new FlagshipServerProvider(new FlagshipOptions
{
    AppId = Environment.GetEnvironmentVariable("FLAGSHIP_APP_ID"),
    AccountId = Environment.GetEnvironmentVariable("CLOUDFLARE_ACCOUNT_ID"),
    AuthToken = Environment.GetEnvironmentVariable("CLOUDFLARE_API_TOKEN"),
    LocalEvaluation = true,
    RefreshInterval = TimeSpan.FromSeconds(30)
});

await Api.Instance.SetProviderAsync(provider);

try
{
    var client = Api.Instance.GetClient();

    if (client.ProviderStatus != ProviderStatus.Ready)
    {
        Console.Error.WriteLine("Flag definitions could not be loaded.");

        return;
    }

    var context = EvaluationContext.Builder()
        .SetTargetingKey("user-123")
        .Set("user", new Value(new Structure(new Dictionary<string, Value> { ["plan"] = new Value("premium") })))
        .Build();

    // Evaluated in-process: no HTTP request per evaluation.
    var details = await client.GetBooleanDetailsAsync("dark-mode", false, context);

    Console.WriteLine($"Dark mode: {details.Value} ({details.Reason}, {details.Variant})");
}
finally
{
    await Api.Instance.ShutdownAsync();
}
