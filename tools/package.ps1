<#
.SYNOPSIS
  Builds the release exe, signs it when a certificate is configured, and
  creates the portable zip: dist\ArchDesk-<version>-portable.zip with
  ArchDesk.exe, a default ArchDesk.toml (no secrets), README.md, LICENSE.txt,
  NOTICE, THIRD-PARTY-NOTICES.txt and checksums.txt (SHA-256).
.EXAMPLE
  .\tools\package.ps1            # build + package
  .\tools\package.ps1 -NoBuild   # package the existing release exe
#>
param([switch]$NoBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$env:Path += ";$env:USERPROFILE\.cargo\bin"
$target = 'x86_64-pc-windows-msvc'
if (-not $NoBuild) {
    cargo build --release --target $target -p archdesk
    if ($LASTEXITCODE -ne 0) { throw 'release build failed' }
}
$exe = Join-Path $root "target\$target\release\ArchDesk.exe"
if (-not (Test-Path $exe)) { throw "missing $exe" }
$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value

# Signing: only when a code-signing certificate is configured (test cert on dev PCs).
if ($env:ARCHDESK_SIGN_THUMBPRINT) {
    & (Join-Path $PSScriptRoot 'sign.ps1') -Path $exe -Thumbprint $env:ARCHDESK_SIGN_THUMBPRINT -TimestampUrl ''
} else {
    Write-Warning 'ARCHDESK_SIGN_THUMBPRINT not set: the exe in the zip is unsigned'
}

$stage = Join-Path $root "dist\ArchDesk-$version"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item $exe $stage
# Default config written by the exe itself (all defaults, no secrets, no ID).
$cfg = Join-Path $stage 'ArchDesk.toml'
& cmd /c "`"$exe`" --config `"$cfg`" --paths >nul 2>&1"
if (-not (Test-Path $cfg)) { throw 'default ArchDesk.toml was not created' }
# Nothing machine-specific in the zip (log, identity, keys).
Get-ChildItem $stage -File | Where-Object { $_.Name -notin 'ArchDesk.exe', 'ArchDesk.toml' } | Remove-Item -Force
if (Select-String -Path $cfg -Pattern 'permanent_password\s*=\s*"[^"]+"') { throw 'config contains a password' }
Copy-Item (Join-Path $root 'README.md') $stage
# The client is Apache-2.0 (the server crate is AGPL-3.0 and not in this zip).
$lic = Join-Path $root 'LICENSE-APACHE'
if (Test-Path $lic) {
    Copy-Item $lic (Join-Path $stage 'LICENSE.txt')
} else {
    @"
ArchDesk $version - licensed under the Apache License, Version 2.0
(https://www.apache.org/licenses/LICENSE-2.0). Third-party components are
listed in THIRD-PARTY-NOTICES.txt; their licences (MIT / Apache-2.0 / BSD /
ISC / Zlib / Unicode) are permissive.
"@ | Set-Content -Path (Join-Path $stage 'LICENSE.txt') -Encoding utf8
}
if (Test-Path (Join-Path $root 'NOTICE')) { Copy-Item (Join-Path $root 'NOTICE') $stage }
if (Test-Path (Join-Path $root 'THIRD-PARTY-NOTICES.txt')) { Copy-Item (Join-Path $root 'THIRD-PARTY-NOTICES.txt') $stage }
$sums = Get-ChildItem $stage -File | ForEach-Object {
    "{0}  {1}" -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
}
$sums | Set-Content -Path (Join-Path $stage 'checksums.txt') -Encoding ascii
$zip = Join-Path $root "dist\ArchDesk-$version-portable.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
$h = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
Write-Host ("==> {0} ({1:N0} bytes) sha256 {2}" -f $zip, (Get-Item $zip).Length, $h) -ForegroundColor Cyan
