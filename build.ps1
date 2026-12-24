<#
.SYNOPSIS
  ArchDesk local CI (ROADMAP M0 "CI ... локальный build.ps1"): the same steps as
  .github/workflows/ci.yml, runnable on the build PC.

.DESCRIPTION
  fmt -> clippy -D warnings -> tests -> release build (ArchDesk.exe + archdesk-server)
  -> dependency check (static CRT: only system DLLs) -> size gate -> cargo deny
  -> Linux musl server (if the toolchain is present) -> Authenticode signing
  -> dist\ with SHA256SUMS.txt.

  Signing (ARCHITECTURE §10): set ARCHDESK_SIGN_THUMBPRINT to the SHA-1 thumbprint of a
  code-signing certificate in Cert:\CurrentUser\My (self-signed for the test PCs, see
  tools\new-codesign-cert.ps1). Without it the build is unsigned and a warning is printed.
  ARCHDESK_TIMESTAMP_URL overrides the RFC 3161 timestamp server. -Sign makes signing
  mandatory (the build fails without a certificate); -NoTimestamp signs offline.
  Steps for test PCs: docs\signing.md.

.EXAMPLE
  .\build.ps1
  .\build.ps1 -SkipTests -SizeGateMB 10
  .\build.ps1 -Sign -NoTimestamp
#>
param(
    [switch]$SkipTests,
    [switch]$SkipLinux,
    [int]$SizeGateMB = 10,
    [switch]$Sign,
    [switch]$NoTimestamp
)

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $env:Path += ";$env:USERPROFILE\.cargo\bin"
}

function Invoke-Step([string]$Name, [scriptblock]$Body) {
    Write-Host "==> $Name" -ForegroundColor Cyan
    # Native tools write progress to stderr; in Windows PowerShell 5.1 that must not
    # be treated as a terminating error. Success is decided by the exit code.
    $ErrorActionPreference = 'Continue'
    $why = New-Object System.Collections.Generic.List[string]
    & $Body | ForEach-Object {
        $_
        if ("$_" -match '\.\.\. FAILED$|panicked at ') { $why.Add("$_".Trim()) }
    }
    if ($LASTEXITCODE -ne 0) {
        $code = $LASTEXITCODE
        # On GitHub: the failed tests as an annotation, readable without the job log.
        if ($env:GITHUB_ACTIONS) {
            Write-Host "::error title=$Name::exit $code; $(($why | Select-Object -First 12) -join ' | ')"
        }
        throw "$Name failed (exit $code)"
    }
}

function Find-VsTool([string]$Exe) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path $vswhere)) { return $null }
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    Get-ChildItem "$vs\VC\Tools\MSVC\*\bin\Hostx64\x64\$Exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName | Select-Object -Last 1 -ExpandProperty FullName
}

$target = 'x86_64-pc-windows-msvc'
$relDir = "target\$target\release"

Invoke-Step 'cargo fmt --check' { cargo fmt --all -- --check }
Invoke-Step 'cargo clippy -D warnings' { cargo clippy --workspace --all-targets -- -D warnings }
if (-not $SkipTests) {
    # One test at a time inside each test binary: the session tests measure real time
    # (RTT, jitter, "within N s") over loopback proxies, and on a 2-core CI runner
    # parallel tests starve each other. The tests themselves are unchanged.
    Invoke-Step 'cargo test' { cargo test --workspace -- --test-threads=1 }
}
# The Android core has its own workspace and lock file (no rustls in the desktop build).
$mobile = Join-Path $PSScriptRoot 'crates\mobile\Cargo.toml'
Invoke-Step 'crates/mobile: fmt' { cargo fmt --manifest-path $mobile -- --check }
Invoke-Step 'crates/mobile: clippy' { cargo clippy --manifest-path $mobile --target $target --all-targets -- -D warnings }
if (-not $SkipTests) {
    Invoke-Step 'crates/mobile: test' { cargo test --manifest-path $mobile --target $target }
}
Invoke-Step 'release build (Windows)' {
    cargo build --release --target $target -p archdesk -p archdesk-server
}

$exe = Join-Path $relDir 'ArchDesk.exe'
$srvWin = Join-Path $relDir 'archdesk-server.exe'

# --- static CRT check: only system DLLs ------------------------------------
$dumpbin = Find-VsTool 'dumpbin.exe'
if ($dumpbin) {
    Write-Host '==> dependency check (dumpbin /dependents)' -ForegroundColor Cyan
    $deps = & $dumpbin /nologo /dependents $exe | Where-Object { $_ -match '^\s+\S+\.dll\s*$' } | ForEach-Object { $_.Trim().ToLower() }
    $bad = $deps | Where-Object { $_ -match '^(vcruntime|msvcp|ucrtbase|api-ms-win-crt)' }
    Write-Host ("    " + ($deps -join ', '))
    if ($bad) { throw "ArchDesk.exe depends on the VC++ runtime: $($bad -join ', ')" }
} else {
    Write-Warning 'dumpbin.exe not found; skipping the static-CRT dependency check'
}

# --- size gate ----------------------------------------------------------------
$size = (Get-Item $exe).Length
Write-Host ("==> size gate: ArchDesk.exe = {0:N0} bytes ({1:N2} MB), gate {2} MB" -f $size, ($size / 1MB), $SizeGateMB) -ForegroundColor Cyan
if ($size -gt $SizeGateMB * 1MB) { throw "ArchDesk.exe exceeds the $SizeGateMB MB size gate" }

# --- cargo deny ---------------------------------------------------------------
if (Get-Command cargo-deny -ErrorAction SilentlyContinue) {
    Invoke-Step 'cargo deny (licenses, advisories, bans, sources)' { cargo deny check }
    Invoke-Step 'cargo deny (crates/mobile: advisories)' { cargo deny --manifest-path $mobile --config (Join-Path $PSScriptRoot 'deny.toml') check advisories }
} else {
    Write-Warning 'cargo-deny is not installed (cargo install cargo-deny); skipping licence/advisory check'
}

# --- third-party notices (warning only: Dependabot lock updates must not fail CI) ---
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'tools\gen-third-party.ps1') -Check
if ($LASTEXITCODE -ne 0) { Write-Warning 'THIRD-PARTY-NOTICES.txt is stale: run tools\gen-third-party.ps1' }
# A warning only: the exit code must not become the script's (it failed CI from 0.2.4 to 0.2.6).
$global:LASTEXITCODE = 0

# --- Linux musl server ------------------------------------------------------------
$srvLinux = $null
if (-not $SkipLinux) {
    $haveMusl = (rustup target list --installed) -contains 'x86_64-unknown-linux-musl'
    $haveZig = [bool](Get-Command cargo-zigbuild -ErrorAction SilentlyContinue)
    if ($haveMusl -and $haveZig) {
        Invoke-Step 'release build (Linux musl server, zig)' {
            cargo zigbuild --release -p archdesk-server --target x86_64-unknown-linux-musl
        }
        $srvLinux = 'target\x86_64-unknown-linux-musl\release\archdesk-server'
    } elseif ($haveMusl) {
        # No C compiler needed: the server's dependency tree is pure Rust (redb, not SQLite),
        # and rust-lld links against the self-contained musl CRT shipped with the target.
        Invoke-Step 'release build (Linux musl server, rust-lld)' {
            $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = 'rust-lld'
            $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = '-C linker-flavor=ld.lld -C link-self-contained=yes'
            cargo build --release -p archdesk-server --target x86_64-unknown-linux-musl
        }
        $srvLinux = 'target\x86_64-unknown-linux-musl\release\archdesk-server'
    } else {
        Write-Warning 'musl target missing (rustup target add x86_64-unknown-linux-musl): Linux server not built here'
    }
}

# --- Authenticode signing ------------------------------------------------------------
$thumb = $env:ARCHDESK_SIGN_THUMBPRINT
if ($Sign -and -not $thumb) {
    throw '-Sign: set ARCHDESK_SIGN_THUMBPRINT first (tools\new-codesign-cert.ps1, docs\signing.md)'
}
if ($thumb) {
    $ts = if ($NoTimestamp) { '' } elseif ($env:ARCHDESK_TIMESTAMP_URL) { $env:ARCHDESK_TIMESTAMP_URL } else { 'http://timestamp.digicert.com' }
    Write-Host '==> sign ArchDesk.exe' -ForegroundColor Cyan
    & (Join-Path $PSScriptRoot 'tools\sign.ps1') -Path $exe -Thumbprint $thumb -TimestampUrl $ts
} else {
    Write-Warning 'ARCHDESK_SIGN_THUMBPRINT not set: ArchDesk.exe is NOT signed'
}
# --- dist ------------------------------------------------------------------------------
$dist = Join-Path $PSScriptRoot 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null
Copy-Item $exe, $srvWin $dist -Force
if ($srvLinux) { Copy-Item $srvLinux $dist -Force }
$sums = Get-ChildItem $dist -File | Where-Object Name -ne 'SHA256SUMS.txt' | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
}
$sums | Set-Content -Encoding ascii (Join-Path $dist 'SHA256SUMS.txt')
Write-Host '==> artifacts' -ForegroundColor Cyan
Get-ChildItem $dist -File | ForEach-Object { '    {0,-24} {1,12:N0} bytes' -f $_.Name, $_.Length }
Write-Host 'OK' -ForegroundColor Green
