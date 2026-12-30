# AirServer helper

`fairplay_sap.exe` lets HomeCast play to AirServer on Xbox. Everyday HomeCast use does not need to rebuild it. The checked-in EXE is enough.

The helper is adapted from [omarroth/doubletake](https://github.com/omarroth/doubletake) and is licensed under **LGPL-3.0-or-later**. See [LICENSE.LGPL](LICENSE.LGPL).

## Rebuild

Install [Go 1.22+](https://go.dev/dl/), then:

```powershell
$env:CGO_ENABLED = "0"
cd native\fairplay-sap
go build -trimpath -ldflags="-s -w -buildid=" -o fairplay_sap.exe .
```

HomeCast looks for `fairplay_sap.exe` next to `homecast.exe`. You can also set `FAIRPLAY_SAP_HELPER` to the helper path.
