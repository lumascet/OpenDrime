# Package and sign the Windows 11 context-menu extension (sparse MSIX + OpenDrimeShell.dll).
#   .\scripts\build-shellext.ps1 [-Profile fast|release]
# Output in target\<profile>\: OpenDrimeShell.dll, OpenDrime.ShellExt.msix, OpenDrime-signing.cer
# Signing uses a self-signed code-signing certificate "CN=OpenDrime" in CurrentUser\My (created on
# first run, no password, private key never leaves the store). Windows only installs the package once
# that certificate is trusted on the PC (see the printed command; needs admin once).
param([string]$Profile = "fast")
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot
$out = Join-Path $root "target\$Profile"
$sdk = Join-Path $root "target\tools\sdkbt\bin\10.0.28000.0\x64"
if (-not (Test-Path (Join-Path $sdk "makeappx.exe"))) {
    # an installed Windows SDK (GitHub's Windows runners have one)
    $kit = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\makeappx.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $kit) { throw "Windows SDK tools (makeappx, signtool) not found" }
    $sdk = $kit.DirectoryName
}
# the workspace's one version ([workspace.package] in the root Cargo.toml)
$version = ([regex]'(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"').Match((Get-Content (Join-Path $root "Cargo.toml") -Raw)).Groups[1].Value
if (-not $version) { throw "no [workspace.package] version in Cargo.toml" }
$v4 = (($version -split '[.-]')[0..2] + '0') -join '.'

$dll = Join-Path $out "opendrime_shell.dll"
if (-not (Test-Path $dll)) { throw "build the workspace first ($dll missing)" }
Copy-Item $dll (Join-Path $out "OpenDrimeShell.dll") -Force

$stage = Join-Path $root "target\shellext-stage"
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $stage | Out-Null
(Get-Content (Join-Path $root "crates\shell\AppxManifest.xml") -Raw).Replace("@VERSION@", $v4) |
    Set-Content (Join-Path $stage "AppxManifest.xml") -Encoding utf8
Copy-Item (Join-Path $root "crates\app\icons\128x128.png") (Join-Path $stage "logo.png")

$msix = Join-Path $out "OpenDrime.ShellExt.msix"
& "$sdk\makeappx.exe" pack /d $stage /p $msix /nv /o | Out-Null
if ($LASTEXITCODE -ne 0) { throw "makeappx failed" }

# CI: the signing certificate comes from a secret (base64 PFX). Every release must be signed with the
# same one, or users would have to trust a new certificate each time.
if ($env:OPENDRIME_SIGNING_PFX) {
    $pfx = Join-Path $env:TEMP "opendrime-signing.pfx"
    [IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($env:OPENDRIME_SIGNING_PFX))
    $pw = if ($env:OPENDRIME_SIGNING_PASSWORD) { ConvertTo-SecureString $env:OPENDRIME_SIGNING_PASSWORD -AsPlainText -Force } else { New-Object Security.SecureString }
    try { Import-PfxCertificate -FilePath $pfx -CertStoreLocation Cert:\CurrentUser\My -Password $pw | Out-Null } finally { Remove-Item $pfx -Force }
}
$cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Subject -eq "CN=OpenDrime" |
    Sort-Object NotAfter -Descending | Select-Object -First 1
if (-not $cert -and $env:CI) { throw "no signing certificate: add the OPENDRIME_SIGNING_PFX secret (see README)" }
if (-not $cert) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=OpenDrime" -CertStoreLocation Cert:\CurrentUser\My `
        -KeyUsage DigitalSignature -FriendlyName "OpenDrime package signing" -NotAfter (Get-Date).AddYears(10) `
        -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
}
Export-Certificate -Cert $cert -FilePath (Join-Path $out "OpenDrime-signing.cer") | Out-Null
& "$sdk\signtool.exe" sign /fd SHA256 /sha1 $cert.Thumbprint /s My $msix | Out-Null
if ($LASTEXITCODE -ne 0) { throw "signtool failed" }
"shell extension $v4 packaged: $msix (cert $($cert.Thumbprint))"
