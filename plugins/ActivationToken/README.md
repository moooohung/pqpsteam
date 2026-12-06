# ActivationToken

This optional ASF plugin requests a package PICS access token and returns only the resulting product info. It never serializes the token. It targets the ASF 7.0.0.11 API, SteamKit2 4.0.0-beta.2, and .NET 11.0.100.

Build against an ASF 7.0.0.11 installation:

```powershell
dotnet build plugins/ActivationToken/ActivationToken.csproj -c Release -p:ASFHome=C:\path\to\asf
```

The IPC route is `GET /Api/ActivationToken/{botNames}/GetPackageInfo/{packageID}`. pqpsteam calls it only after FreePackages reports `MissingToken`.
