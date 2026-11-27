# Releases of OpenDrime. You choose the version; GitHub Actions does the rest.
#
#   .\release.ps1 -SetVersion 0.2.0   write 0.2.0 into every manifest and commit "Version 0.2.0"
#                                     (locally). Pushing it to main releases it: the Release workflow
#                                     (.github/workflows/release.yml) sees a version without a tag.
#   .\release.ps1                     publish the version main has, if it has no tag yet: unit tests,
#                                     release build, installer (OpenDrime-Setup-<version>.exe), tag
#                                     v<version> on this commit, push the tag, GitHub release with
#                                     notes and the installer. This is what the workflow runs.
#   .\release.ps1 -DryRun             the same up to the installer and notes, without tag or release
#
# Publishing needs the GitHub CLI signed in (`gh auth login`, on GitHub's runners GH_TOKEN) or
# $env:GITHUB_TOKEN with "contents: write" on the repository.
param(
  [string]$SetVersion = '',
  [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin;$env:PATH"
function Step($t) { Write-Host "`n== $t" -ForegroundColor Cyan }
function Invoke-Git { & git.exe @args; if ($LASTEXITCODE -ne 0) { throw "git $($args -join ' ') failed" } }

$versioned = @('Cargo.toml', 'app/Cargo.toml', 'shellext/Cargo.toml', 'setup/Cargo.toml', 'app/tauri.conf.json')
$cargoVersion = [regex]'(?m)^(version\s*=\s*")([^"]+)(")'   # the first one: [package]
$jsonVersion = [regex]'("version"\s*:\s*")([^"]+)(")'
function Get-Versions {
  $v = [ordered]@{}
  foreach ($f in $versioned) {
    $re = if ($f -like '*.json') { $jsonVersion } else { $cargoVersion }
    $v[$f] = $re.Match([IO.File]::ReadAllText("$PWD/$f")).Groups[2].Value
  }
  $v
}
# rewrite a text file, keeping whether it starts with a UTF-8 BOM
function Write-Text($f, $text) {
  $b = [IO.File]::ReadAllBytes("$PWD/$f")
  $bom = $b.Length -ge 3 -and $b[0] -eq 0xEF -and $b[1] -eq 0xBB -and $b[2] -eq 0xBF
  [IO.File]::WriteAllText("$PWD/$f", $text, (New-Object Text.UTF8Encoding($bom)))
}
function Test-Newer($a, $b) {
  $x = $a.Split('.') | ForEach-Object { [int]$_ }; $y = $b.Split('.') | ForEach-Object { [int]$_ }
  for ($i = 0; $i -lt 3; $i++) { if ($x[$i] -ne $y[$i]) { return $x[$i] -gt $y[$i] } }
  $false
}

Invoke-Git fetch --quiet --tags origin
$remote = (git remote get-url origin).Trim()
if ($remote -notmatch 'github\.com[:/](?<repo>[^/]+/[^/.]+?)(\.git)?$') { throw "origin is not a GitHub repository: $remote" }
$repo = $Matches.repo
$versions = Get-Versions
$current = $versions['Cargo.toml']

# ================================================================ choose the version
if ($SetVersion) {
  $SetVersion = $SetVersion.TrimStart('v')
  if ($SetVersion -notmatch '^\d+\.\d+\.\d+$') { throw "the version must look like 1.2.3 (got $SetVersion)" }
  if (git tag --list "v$SetVersion") { throw "v$SetVersion is released already" }
  if (-not (Test-Newer $SetVersion $current)) { Write-Warning "$SetVersion is not newer than $current" }
  if (git status --porcelain -- $versioned Cargo.lock) { throw 'the version files have uncommitted changes; commit or stash them first' }
  Step "version $current -> $SetVersion"
  foreach ($f in $versioned) {
    $re = if ($f -like '*.json') { $jsonVersion } else { $cargoVersion }
    Write-Text $f ($re.Replace([IO.File]::ReadAllText("$PWD/$f"), "`${1}$SetVersion`${3}", 1))
  }
  # Cargo.lock lists the workspace's own versions too
  cargo update --workspace --offline --quiet
  if ($LASTEXITCODE -ne 0) { throw 'cargo update --workspace failed' }
  Invoke-Git add -- $versioned Cargo.lock
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
  $env:GIT_COMMITTER_DATE = "@$now +0000"
  try { Invoke-Git commit --quiet --date "@$now +0000" -m "Version $SetVersion" } finally { Remove-Item Env:\GIT_COMMITTER_DATE }
  Write-Host "committed 'Version $SetVersion'. Push it to main to release v$SetVersion."
  return
}

# ================================================================ publish the version main has
Step 'checking the repository'
$Version = $current
$odd = $versions.GetEnumerator() | Where-Object { $_.Value -ne $Version }
if ($odd) { throw "the manifests disagree: $(($odd | ForEach-Object { "$($_.Key) has $($_.Value)" }) -join ', ') (Cargo.toml: $Version); use -SetVersion" }
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "the version must look like 1.2.3 (got $Version)" }
$tag = "v$Version"
if ((git tag --list $tag) -and -not $DryRun) { Write-Host "$tag is released already: nothing to do"; return }
function Stop-Or-Warn($m) { if ($DryRun) { Write-Warning "$m (ignored for a dry run)" } else { throw $m } }
if (git status --porcelain) { Stop-Or-Warn 'the working tree has uncommitted changes' }
if (-not $env:GITHUB_ACTIONS -and (git rev-parse HEAD) -ne (git rev-parse origin/main)) { Stop-Or-Warn 'this is not the commit origin/main has; push or pull first' }
# the newest version tag before this one (git describe writes to stderr when there is none)
$prev = git tag --list 'v*' --sort=-v:refname | Where-Object { $_ -ne $tag } | Select-Object -First 1
Write-Host "$tag at $((git rev-parse --short HEAD).Trim()), previous release: $(if ($prev) { $prev } else { 'none' })"

# ---- build and test
Step 'unit tests'
cargo test -p drime-od --lib -q
if ($LASTEXITCODE -ne 0) { throw 'unit tests failed' }
Step 'release build (app, command line tool, context-menu extension)'
& "$PSScriptRoot\build.ps1" release | Write-Host
foreach ($f in 'drime-od-app.exe', 'drime-od.exe') { if (-not (Test-Path "target/release/$f")) { throw "target/release/$f missing: the build failed" } }

# ---- installer
Step 'installer'
$payload = Join-Path $PWD 'target/setup-payload'
Remove-Item $payload -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $payload | Out-Null
Copy-Item target/release/drime-od-app.exe (Join-Path $payload 'OpenDrime.exe')
Copy-Item target/release/drime-od.exe $payload
if (Test-Path target/release/WebView2Loader.dll) { Copy-Item target/release/WebView2Loader.dll $payload } else { Write-Warning 'WebView2Loader.dll not built' }
# the context-menu extension only as a whole: its package is signed only once the certificate is
# there (without it the package may exist unsigned, and Windows would refuse it)
$shell = 'OpenDrimeShell.dll', 'OpenDrime.ShellExt.msix', 'OpenDrime-signing.cer'
if (($shell | Where-Object { -not (Test-Path "target/release/$_") }).Count -eq 0) {
  $shell | ForEach-Object { Copy-Item "target/release/$_" $payload }
} else {
  Write-Warning 'the context-menu extension was not packaged and signed; the installer goes without it'
}
$env:OPENDRIME_SETUP_PAYLOAD = $payload
try {
  cargo build --profile release -p opendrime-setup
  if ($LASTEXITCODE -ne 0) { throw 'installer build failed' }
} finally { Remove-Item Env:\OPENDRIME_SETUP_PAYLOAD }
$dist = Join-Path $PWD 'target/dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$setup = Join-Path $dist "OpenDrime-Setup-$Version.exe"
Copy-Item target/release/opendrime-setup.exe $setup -Force
$sha = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
Write-Host "$setup ($([math]::Round((Get-Item $setup).Length / 1MB, 1)) MB)"

# ---- release notes
if ($prev) {
  $changes = git log "$prev..HEAD" --no-merges --format='- %s' | Where-Object { $_ -notmatch '^- Version \d' }
  if (-not $changes) { $changes = @('- Maintenance release') }
  $intro = "Changes since $prev`:"
} else {
  $changes = @("- On-demand sync of Drime's Drive and the encrypted Vault, folder backups, restore and a storage check. See the [README](https://github.com/$repo#readme) for everything it does.")
  $intro = 'First release.'
}
$notes = @"
$intro

$($changes -join "`n")

## Install

Download **OpenDrime-Setup-$Version.exe** below and run it. OpenDrime installs for your Windows user
(no admin rights) to ``%LOCALAPPDATA%\Programs\OpenDrime``, adds a Start menu entry and starts.
An installed OpenDrime is updated in place; your settings and files stay.

The installer isn't code-signed, so Windows SmartScreen may warn: choose **More info -> Run anyway**.
Windows 10/11, x64.

SHA-256 of the installer: ``$sha``

Disclaimer: OpenDrime is not affiliated with Drime, and it was created with Claude (Anthropic's AI
coding assistant). Use it at your own risk and keep other copies of data you can't lose.
"@
$notesFile = Join-Path $dist "release-notes-$Version.md"
[IO.File]::WriteAllText($notesFile, $notes)

if ($DryRun) {
  Step 'dry run: nothing tagged or published'
  Write-Host "installer: $setup`nnotes:     $notesFile"
  return
}

# ---- tag this commit and publish
Step "tag $tag"
Invoke-Git tag -a $tag -m "OpenDrime $Version"
Invoke-Git push --quiet origin $tag
Step 'GitHub release'
$title = "OpenDrime $Version"
if (Get-Command gh -ErrorAction SilentlyContinue) {
  gh release create $tag $setup --repo $repo --title $title --notes-file $notesFile --verify-tag
  if ($LASTEXITCODE -ne 0) { throw 'gh release create failed' }
  $url = "https://github.com/$repo/releases/tag/$tag"
} elseif ($env:GITHUB_TOKEN) {
  $h = @{ Authorization = "Bearer $env:GITHUB_TOKEN"; Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2022-11-28' }
  $body = @{ tag_name = $tag; name = $title; body = $notes; draft = $false; prerelease = $false } | ConvertTo-Json
  $rel = Invoke-RestMethod -Method Post -Uri "https://api.github.com/repos/$repo/releases" -Headers $h -Body ([Text.Encoding]::UTF8.GetBytes($body)) -ContentType 'application/json; charset=utf-8'
  $name = [uri]::EscapeDataString((Split-Path $setup -Leaf))
  Invoke-RestMethod -Method Post -Uri "https://uploads.github.com/repos/$repo/releases/$($rel.id)/assets?name=$name" -Headers $h -InFile $setup -ContentType 'application/octet-stream' | Out-Null
  $url = $rel.html_url
} else {
  throw "$tag is pushed, but no release was created: sign in the GitHub CLI (gh auth login) or set GITHUB_TOKEN, then create it from $notesFile with $setup"
}
Step "released: $url"
