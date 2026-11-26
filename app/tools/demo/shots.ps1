# Capture README screenshots of the demo UI (target/demo-ui, built by build_demo.py) with headless Edge.
# Needs the demo served first:  python -m http.server 8765 --bind 127.0.0.1 --directory target/demo-ui
param([int]$Port = 8765, [string]$Only = '', [ValidateSet('dark','light')][string]$Theme = 'dark')
$scheme = if ($Theme -eq 'dark') { 0 } else { 1 }
$repo = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$out = Join-Path $repo 'docs\screenshots'
New-Item -ItemType Directory -Force $out | Out-Null
$edge = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
$prof = Join-Path $env:TEMP 'od-demo-edge'
$shots = @(
  @{ n = 'popup';             w = 400; h = 660; u = 'popup.html' },
  @{ n = 'popup-syncing';     w = 400; h = 660; u = 'popup.html?scene=syncing&tab=transfers' },
  @{ n = 'popup-issues';      w = 400; h = 660; u = 'popup.html?tab=issues' },
  @{ n = 'settings-account';  w = 880; h = 620; u = 'settings.html?s=account' },
  @{ n = 'settings-status';   w = 880; h = 620; u = 'settings.html?s=status' },
  @{ n = 'settings-backups';  w = 880; h = 620; u = 'settings.html?s=backup' },
  @{ n = 'settings-storage';  w = 880; h = 760; u = 'settings.html?s=sync&at=bd&off=46' },
  @{ n = 'login';             w = 460; h = 620; u = 'login.html' }
)
foreach ($s in $shots) {
  if ($Only -and $s.n -notlike $Only) { continue }
  $file = Join-Path $out "$($s.n).png"
  $url = "http://127.0.0.1:$Port/$($s.u)"
  # headless windows are at least ~500 px wide: narrower pages go into an iframe of the exact size
  if ($s.w -lt 500) { $url = "http://127.0.0.1:$Port/frame.html?w=$($s.w)&h=$($s.h)&src=" + [uri]::EscapeDataString($s.u) }
  & $edge --headless=new --disable-gpu --hide-scrollbars --lang=en-US --blink-settings=preferredColorScheme=$scheme --default-background-color=00000000 --user-data-dir="$prof" `
    --force-device-scale-factor=2 --window-size="$($s.w),$($s.h)" --virtual-time-budget=4000 `
    --screenshot="$file" "$url" 2>$null | Out-Null
  "$file"
}

