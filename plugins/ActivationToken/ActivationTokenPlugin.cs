using System.Composition;
using System.Text.Json.Serialization;
using ArchiSteamFarm.Plugins.Interfaces;

namespace ActivationToken;

[Export(typeof(IPlugin))]
internal sealed class ActivationTokenPlugin : IPlugin
{
    [JsonInclude]
    public string Name => nameof(ActivationTokenPlugin);

    [JsonInclude]
    public Version Version => typeof(ActivationTokenPlugin).Assembly.GetName().Version ?? new Version(1, 0, 0, 0);

    public Task OnLoaded(CancellationToken cancellationToken = default) => Task.CompletedTask;
}
