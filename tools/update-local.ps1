<#
.SYNOPSIS
  Puts the freshly built ArchDesk.exe into the local portable folder, updates the
  installed service from it (UAC prompt) and keeps the desktop shortcut on it.

.DESCRIPTION
  - Builds the release exe unless -SkipBuild.
  - Waits for the copy running from the portable folder to exit (asks it to close first).
  - Keeps the previous exe as ArchDesk.prev.exe, copies the new one, checks the SHA-256.
  - If the ArchDesk service is installed and its exe differs, runs
    "<dest>\ArchDesk.exe --install-service" (UAC prompt; the service keeps its ID).
  - Points Desktop\ArchDesk.lnk at <dest>\ArchDesk.exe.

.EXAMPLE
  .\tools\update-local.ps1
  .\tools\update-local.ps1 -SkipBuild -NoService
#>
param(
    [string]$Dest = "C:\AD",
    [switch]$SkipBuild,
    [switch]$NoService
)
$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
$src = Join-Path $repo "target\x86_64-pc-windows-msvc\release\ArchDesk.exe"
$exe = Join-Path $Dest "ArchDesk.exe"
$prev = Join-Path $Dest "ArchDesk.prev.exe"

if (-not $SkipBuild) {
    $env:Path += ";$env:USERPROFILE\.cargo\bin"
    Push-Location $repo
    try {
        cargo build --release --target x86_64-pc-windows-msvc -p archdesk
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally { Pop-Location }
}
if (-not (Test-Path -LiteralPath $src)) { throw "no build at $src" }
New-Item -ItemType Directory -Force -Path $Dest | Out-Null

$newHash = (Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash
$same = (Test-Path -LiteralPath $exe) -and ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -eq $newHash)
if ($same) {
    Write-Host "portable copy is already current: $exe"
} else {
    # The running window copy must exit before its exe can be replaced.
    $running = @(Get-Process ArchDesk -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe })
    foreach ($p in $running) { [void]$p.CloseMainWindow() }
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Process ArchDesk -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
    }
    if (Get-Process ArchDesk -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
        throw "ArchDesk is still running from $Dest (tray?). Quit it from the tray menu and run this again."
    }
    if (Test-Path -LiteralPath $exe) { Copy-Item -LiteralPath $exe -Destination $prev -Force }
    Copy-Item -LiteralPath $src -Destination $exe -Force
    if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $newHash) { throw "copy check failed: $exe" }
    Write-Host "updated $exe (previous kept as $prev)"
}

if (-not $NoService) {
    $svcExe = Join-Path $env:ProgramFiles "ArchDesk\ArchDesk.exe"
    $installed = [bool](Get-Service ArchDeskSvc -ErrorAction SilentlyContinue)
    if ($installed -and (Test-Path -LiteralPath $svcExe) -and
        (Get-FileHash -LiteralPath $svcExe -Algorithm SHA256).Hash -ne $newHash) {
        Write-Host "updating the service from $exe (confirm the UAC prompt)..."
        $p = Start-Process -FilePath $exe -ArgumentList "--install-service" -WorkingDirectory $Dest -Wait -PassThru
        if ($p.ExitCode -ne 0) { throw "--install-service exited with $($p.ExitCode)" }
        if ((Get-FileHash -LiteralPath $svcExe -Algorithm SHA256).Hash -ne $newHash) { throw "service exe was not updated" }
        Write-Host "service updated"
    } elseif ($installed) {
        Write-Host "service is already current"
    } else {
        Write-Host "service not installed: skipped"
    }
}

$lnkPath = Join-Path ([Environment]::GetFolderPath("Desktop")) "ArchDesk.lnk"
$sh = New-Object -ComObject WScript.Shell
$lnk = $sh.CreateShortcut($lnkPath)
if ($lnk.TargetPath -ne $exe -or $lnk.WorkingDirectory -ne $Dest) {
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $Dest
    $lnk.IconLocation = "$exe,0"
    $lnk.Save()
    Write-Host "desktop shortcut now opens $exe"
} else {
    Write-Host "desktop shortcut already opens $exe"
}
