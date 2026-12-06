using ArchiSteamFarm.Core;
using ArchiSteamFarm.IPC.Controllers.Api;
using ArchiSteamFarm.IPC.Responses;
using ArchiSteamFarm.Steam;
using Microsoft.AspNetCore.Mvc;
using SteamKit2;

namespace ActivationToken;

[Route("Api/ActivationToken")]
public sealed class ActivationTokenController : ArchiController
{
    [HttpGet("{botNames:required}/GetPackageInfo/{packageID:required}")]
    public async Task<ActionResult<GenericResponse>> GetPackageInfo(string botNames, uint packageID)
    {
        HashSet<Bot>? bots = Bot.GetBots(botNames);
        if (bots is null || bots.Count == 0)
        {
            return BadRequest(new GenericResponse(false, "Bot not found"));
        }

        Bot? bot = bots.FirstOrDefault(static candidate => candidate.IsConnectedAndLoggedOn);
        if (bot is null)
        {
            return BadRequest(new GenericResponse(false, "Bot not connected"));
        }

        try
        {
            SteamApps.PICSTokensCallback tokens = await bot.SteamApps.PICSGetAccessTokens(null, packageID).ToLongRunningTask();
            if (tokens.PackageTokensDenied.Contains(packageID))
            {
                return BadRequest(new GenericResponse(false, "Steam denied the package access token"));
            }

            if (!tokens.PackageTokens.TryGetValue(packageID, out ulong accessToken))
            {
                return BadRequest(new GenericResponse(false, "Steam returned no package access token"));
            }

            SteamApps.PICSRequest[] packages = [new(packageID, accessToken)];
            var productInfo = await bot.SteamApps.PICSGetProductInfo([], packages).ToLongRunningTask();
            if (productInfo.Results is null)
            {
                return BadRequest(new GenericResponse(false, "Steam returned no package product info"));
            }

            return Ok(new GenericResponse<IEnumerable<SteamApps.PICSProductInfoCallback>>(true, productInfo.Results));
        }
        catch
        {
            return BadRequest(new GenericResponse(false, "Steam package token request failed"));
        }
    }
}
