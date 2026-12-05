<#
.SYNOPSIS
  Builds the release exe, signs it when a certificate is configured, and
  creates the portable zip: dist\ArchDesk-<version>-portable.zip with
  ArchDesk.exe, a default ArchDesk.toml (no secrets), README.md, LICENSE.txt,
  NOTICE, THIRD-PARTY-NOTICES.txt and checksums.txt (SHA-256).
.EXAMPLE
  .\tools\package.ps1            # build + package
  .\tools\package.ps1 -NoBuild   # package the existing release exe
  .\tools\package.ps1 -RequireDefaultServer   # official release: fail without a built-in server
.NOTES
  Official release builds compile in the default signaling server from the
  ARCHDESK_DEFAULT_SERVER environment variable (set it in the build shell or
  a CI secret, never in a tracked file). Without it the exe contacts nothing
  until the user enters a server. The address is never printed here, and the
  packaged ArchDesk.toml always keeps an empty [server] url.
#>
param([switch]$NoBuild, [switch]$RequireDefaultServer)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$env:Path += ";$env:USERPROFILE\.cargo\bin"
$target = 'x86_64-pc-windows-msvc'
$defaultServer = "$env:ARCHDESK_DEFAULT_SERVER".Trim()
if ($RequireDefaultServer -and -not $defaultServer) {
    throw '-RequireDefaultServer: ARCHDESK_DEFAULT_SERVER is empty (an official build needs the built-in server)'
}
if (-not $NoBuild) {
    . (Join-Path $PSScriptRoot 'path-remap.ps1')
    cargo build --release --target $target -p archdesk
    if ($LASTEXITCODE -ne 0) { throw 'release build failed' }
}
$exe = Join-Path $root "target\$target\release\ArchDesk.exe"
if (-not (Test-Path $exe)) { throw "missing $exe" }
# Built-in server: checked in the exe itself (the address is not printed).
if ($defaultServer) {
    $bytes = [IO.File]::ReadAllBytes($exe)
    $text = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
    if ($text.IndexOf($defaultServer, [StringComparison]::Ordinal) -lt 0) {
        throw 'ARCHDESK_DEFAULT_SERVER is set but the exe does not contain it (stale build? run without -NoBuild)'
    }
    Write-Host '==> built-in server: YES (official build; address from ARCHDESK_DEFAULT_SERVER, verified in the exe)' -ForegroundColor Cyan
} else {
    Write-Warning 'built-in server: NONE (ARCHDESK_DEFAULT_SERVER not set): users must enter a server in Settings'
}
# The client has its own version (apps/archdesk/Cargo.toml): read it from the built exe.
. (Join-Path $PSScriptRoot 'exe-version.ps1')
$version = Get-ArchDeskVersion $exe
if (-not $version) { throw 'could not read the version from ArchDesk.exe --version' }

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
# The built-in server is resolved at run time, never written to the config.
if (Select-String -Path $cfg -Pattern '^\s*url\s*=\s*"[^"]+"') { throw 'packaged config has a server url (must stay empty)' }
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
