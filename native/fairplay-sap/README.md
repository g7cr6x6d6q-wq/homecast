# fairplay_sap helper

FairPlay SAP client used by HomeCast for AirServer classic RAOP.

**Source:** FairPlay crypto adapted from [omarroth/doubletake](https://github.com/omarroth/doubletake) (`internal/airplay`), **LGPL-3.0-or-later**.

## Build

Requires [Go 1.22+](https://go.dev/dl/) on your PATH (the checked-in `fairplay_sap.exe` is enough to run HomeCast):

```powershell
$env:CGO_ENABLED = "0"
cd native\fairplay-sap
go build -trimpath -ldflags="-s -w -buildid=" -o fairplay_sap.exe .
copy fairplay_sap.exe ..\..\target\release\
```

## Runtime

HomeCast looks for `fairplay_sap.exe` next to the app binary, under `target/{debug,release}/`, or path in env `FAIRPLAY_SAP_HELPER`.

## Protocol (stdin/stdout)

Line-oriented: `NEW`, `M1 <id>`, `M3 <id> <m2-hex>`, `M4 <id> <m4-hex>`, `WRAP <id> <key16-hex> <mask16-hex>`, `FREE`, `QUIT`.
