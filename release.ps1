# Release OpenDrime: bump the version, build everything in release mode, build the installer
# (OpenDrime-Setup-<version>.exe), commit, tag v<version>, push, and publish a GitHub release with
# notes and the installer attached.
#
#   .\release.ps1                    next patch version (0.1.0 -> 0.1.1)
#   .\release.ps1 -Bump minor        0.1.0 -> 0.2.0   (also: major)
#   .\release.ps1 -Version 1.0.0     a given version
#   .\release.ps1 -DryRun            build the installer and notes only: no commit, tag, push or release
#
# Publishing needs the GitHub CLI signed in (`gh auth login`) or $env:GITHUB_TOKEN with
# "contents: write" on the repository. Commits use the repository's git author and UTC times.
param(
  [string]$Version = '',
  [ValidateSet('patch', 'minor', 'major')][string]$Bump = 'patch',
  [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin;$env:PATH"
function Step($t) { Write-Host "`n== $t" -ForegroundColor Cyan }
function Git { & git @args; if ($LASTEXITCODE -ne 0) { throw "git $($args -join ' ') failed" } }

# ---- preconditions
Step 'checking the repository'
if (git status --porcelain) { throw 'the working tree has uncommitted changes; commit or stash them first' }
$branch = (git rev-parse --abbrev-ref HEAD).Trim()
if ($branch -ne 'main') { throw "releases are made from main (this is $branch)" }
Git fetch --quiet --tags origin
if ((git rev-parse HEAD) -ne (git rev-parse origin/main)) { throw 'main is not the same as origin/main; pull or push first' }
$remote = (git remote get-url origin).Trim()
if ($remote -notmatch 'github\.com[:/](?<repo>[^/]+/[^/.]+?)(\.git)?$') { throw "origin is not a GitHub repository: $remote" }
$repo = $Matches.repo

# ---- version
$current = ((Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value)
if (-not $Version) {
  $p = $current.Split('.') | ForEach-Object { [int]$_ }
  switch ($Bump) { 'major' { $p = @($p[0] + 1, 0, 0) } 'minor' { $p = @($p[0], $p[1] + 1, 0) } default { $p = @($p[0], $p[1], $p[2] + 1) } }
  $Version = $p -join '.'
}
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "version must look like 1.2.3 (got $Version)" }
$tag = "v$Version"
if (git tag --list $tag) { throw "$tag exists already" }
$prev = (git describe --tags --abbrev=0 2>$null)
Write-Host "$current -> $Version ($tag), previous tag: $(if ($prev) { $prev } else { 'none' })"

$versioned = @('Cargo.toml', 'app/Cargo.toml', 'shellext/Cargo.toml', 'setup/Cargo.toml', 'app/tauri.conf.json')
function Set-Versions($v) {
  foreach ($f in $versioned[0..3]) {
    $t = [IO.File]::ReadAllText("$PWD/$f")
    $t = [regex]::Replace($t, '(?m)^(version\s*=\s*")[^"]+(")', "`${1}$v`${2}", 1)
    [IO.File]::WriteAllText("$PWD/$f", $t)
  }
  $t = [IO.File]::ReadAllText("$PWD/app/tauri.conf.json")
  $t = [regex]::Replace($t, '("version"\s*:\s*")[^"]+(")', "`${1}$v`${2}", 1)
  [IO.File]::WriteAllText("$PWD/app/tauri.conf.json", $t)
}

try {
  Set-Versions $Version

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
  foreach ($f in 'WebView2Loader.dll', 'OpenDrimeShell.dll', 'OpenDrime.ShellExt.msix', 'OpenDrime-signing.cer') {
    if (Test-Path "target/release/$f") { Copy-Item "target/release/$f" $payload } else { Write-Warning "$f not built; the installer goes without it" }
  }
  $env:OPENDRIME_SETUP_PAYLOAD = $payload
  cargo build --profile release -p opendrime-setup
  if ($LASTEXITCODE -ne 0) { throw 'installer build failed' }
  Remove-Item Env:\OPENDRIME_SETUP_PAYLOAD
  $dist = Join-Path $PWD 'target/dist'
  New-Item -ItemType Directory -Force $dist | Out-Null
  $setup = Join-Path $dist "OpenDrime-Setup-$Version.exe"
  Copy-Item target/release/opendrime-setup.exe $setup -Force
  $sha = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
  $mb = [math]::Round((Get-Item $setup).Length / 1MB, 1)
  Write-Host "$setup ($mb MB)"

  # ---- release notes
  $range = if ($prev) { "$prev..HEAD" } else { 'HEAD' }
  $changes = git log $range --no-merges --format='- %s' | Where-Object { $_ -notmatch '^- Release v\d' }
  if (-not $changes) { $changes = @('- Maintenance release') }
  $intro = if ($prev) { "Changes since $prev`:" } else { 'First release.' }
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
    Step 'dry run: nothing committed, tagged, pushed or published'
    Write-Host "installer: $setup`nnotes:     $notesFile"
    return
  }

  # ---- commit, tag, push
  Step "commit and tag $tag"
  Git add -- $versioned Cargo.lock
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
  $env:GIT_COMMITTER_DATE = "@$now +0000"
  Git commit --quiet --date "@$now +0000" -m "Release $tag"
  Git tag -a $tag -m "OpenDrime $Version"
  Remove-Item Env:\GIT_COMMITTER_DATE
  Git push --quiet origin main
  Git push --quiet origin $tag

  # ---- GitHub release
  Step 'GitHub release'
  $title = "OpenDrime $Version"
  if (Get-Command gh -ErrorAction SilentlyContinue) {
    gh release create $tag $setup --repo $repo --title $title --notes-file $notesFile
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
    throw "$tag is pushed, but no release was created: install the GitHub CLI and run 'gh auth login' (or set GITHUB_TOKEN), then create it from $notesFile with $setup"
  }
  Step "released: $url"
} finally {
  # a dry run or a failure before the commit leaves the version files as they were
  if ($DryRun -or -not (git tag --list $tag)) { git checkout -- $versioned 2>$null; git checkout -- Cargo.lock 2>$null }
}
