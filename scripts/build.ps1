# Build drime-od (CLI + desktop app) with live cargo progress.
#   .\scripts\build.ps1            fast profile (thin LTO, quick)    -> target\fast\
#   .\scripts\build.ps1 release    full optimisation for installers  -> target\release\
param([string]$Profile = "fast")
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin;$env:PATH"
# from the repository root (this script is in scripts\)
Set-Location (Split-Path $PSScriptRoot)
# a JavaScript syntax error only shows up as an empty window: check before stopping the app
python -I tools\check_ui.py
if ($LASTEXITCODE -ne 0) { "`n=== build FAILED: fix the UI scripts first ==="; return }
Get-Process drime-od-app -ErrorAction SilentlyContinue | Stop-Process -Force
$sw = [Diagnostics.Stopwatch]::StartNew()
cargo build --profile $Profile -p drime-od-cli -p drime-od-app -p opendrime-shell
$ok = $LASTEXITCODE -eq 0
if ($ok) { try { & "$PSScriptRoot\build-shellext.ps1" -Profile $Profile } catch { "shell extension not packaged: $_" } }
if ($ok -and $Profile -ne "release") { Copy-Item "target\$Profile\drime-od.exe" "target\release\drime-od.exe" -Force }
"`n=== build {0} in {1:N0} s ===" -f ($(if ($ok) { "OK" } else { "FAILED" }), $sw.Elapsed.TotalSeconds)
