# ArchDesk: publish an in-app update (owner + lead only; never run by agents).
# ASCII only (Windows PowerShell 5.1 reads BOM-less files as ANSI). No secrets in this file:
# hosts, user names and key PATHS come from deploy.local.json in the repo root (gitignored).
#
# Usage (PowerShell, repo root):
#   powershell -ExecutionPolicy Bypass -File tools\publish-update.ps1             # build + sign + upload
#   ... -SkipBuild                                                              # reuse the last release build
#
# Steps: 1. release build  2. Authenticode signing (when signThumbprint is set)  3. refuse unless the
# version is greater than the published manifest's  4. signed manifest (ArchDesk.exe --sign-update)
# 5. upload to the private ~/archdesk-upload, then on the server: exe under a temp name + mv, manifest
# under a temp name + mv (exe first, manifest last; each step atomic)  6. read the public manifest back.
#
# deploy.local.json, block "updates" (falls back to "nl" for the SSH part):
#   "updates": { "host": "...", "user": "root", "key": "C:\\path\\to\\ssh_key", "kex": "",
#                "publicHost": "<domain of [server] url>", "signKey": "C:\\path\\to\\update.key" }
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$env:Path += ";$env:USERPROFILE\.cargo\bin"

function Need([string]$what) {
  Write-Host ""
  Write-Host "deploy.local.json lacks $what. Add a block like this (values are yours):" -ForegroundColor Yellow
  Write-Host '  "updates": {'
  Write-Host '    "host": "<ssh host of the server with /var/www/archdesk-dl>",'
  Write-Host '    "user": "root",'
  Write-Host '    "key": "<path of the SSH private key>",'
  Write-Host '    "publicHost": "<domain used in [server] url, e.g. desk.example.org>",'
  Write-Host '    "signKey": "<path of the update signing seed from ArchDesk.exe --gen-update-key>"'
  Write-Host '  }'
  exit 1
}

$cfgPath = Join-Path $root 'deploy.local.json'
if (-not (Test-Path -LiteralPath $cfgPath)) { Need 'the whole file (deploy.local.json)' }
$cfg = Get-Content -LiteralPath $cfgPath -Raw | ConvertFrom-Json
$u = $cfg.updates
$ssh = $null
if ($u -and $u.host -and $u.user -and $u.key) { $ssh = $u } elseif ($cfg.nl -and $cfg.nl.host) { $ssh = $cfg.nl }
if (-not $ssh) { Need 'SSH settings (updates.host / user / key)' }
if (-not $u -or -not $u.publicHost) { Need 'updates.publicHost' }
if (-not $u.signKey) { Need 'updates.signKey' }
if (-not (Test-Path -LiteralPath $u.signKey)) { throw "update signing key not found at the configured signKey path" }
if ($u.publicHost -notmatch '^[A-Za-z0-9.-]+(:[0-9]+)?$') { throw 'updates.publicHost must be a bare host name' }

function SshArgs($h) {
  $a = @('-i', $h.key, '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=25', '-o', 'StrictHostKeyChecking=accept-new')
  if ($h.kex) { $a += @('-o', "KexAlgorithms=$($h.kex)", '-o', 'IdentitiesOnly=yes') }
  return $a
}
function Remote($h, [string]$cmd) { $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'; $o = & ssh @(SshArgs $h) "$($h.user)@$($h.host)" $cmd 2>&1; $rc = $LASTEXITCODE; $ErrorActionPreference = $ea; if ($rc -ne 0) { throw "ssh failed ($($h.host)): $($o | Out-String)" }; return $o }
function Put($h, [string[]]$files, [string]$dest) { $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'; & scp @(SshArgs $h) @files "$($h.user)@$($h.host):$dest" 2>&1 | Out-Null; $rc = $LASTEXITCODE; $ErrorActionPreference = $ea; if ($rc -ne 0) { throw "scp failed to $($h.host)" } }

# Semver core compare (pre-release sorts before the release; enough for the refusal check).
function Parse-Ver([string]$v) {
  $v = $v.Trim().Split('+')[0]
  $pre = ''
  if ($v.Contains('-')) { $pre = $v.Substring($v.IndexOf('-') + 1); $v = $v.Substring(0, $v.IndexOf('-')) }
  $n = @($v.Split('.') | ForEach-Object { [int64]$_ })
  while ($n.Count -lt 3) { $n += 0 }
  return @{ n = $n; pre = $pre }
}
function Ver-Greater([string]$a, [string]$b) {
  $x = Parse-Ver $a; $y = Parse-Ver $b
  for ($i = 0; $i -lt 3; $i++) { if ($x.n[$i] -ne $y.n[$i]) { return $x.n[$i] -gt $y.n[$i] } }
  if ($x.pre -eq $y.pre) { return $false }
  if ($x.pre -eq '') { return $true }
  if ($y.pre -eq '') { return $false }
  return [string]::CompareOrdinal($x.pre, $y.pre) -gt 0
}

# 1. build
$exe = Join-Path $root 'target\x86_64-pc-windows-msvc\release\ArchDesk.exe'
if (-not $SkipBuild) {
  Write-Host '== release build' -ForegroundColor Cyan
  . (Join-Path $PSScriptRoot 'path-remap.ps1')
  $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
  cargo build --release --target x86_64-pc-windows-msvc -p archdesk 2>&1 | Select-Object -Last 1 | Out-Host
  $rc = $LASTEXITCODE; $ErrorActionPreference = $ea
  if ($rc -ne 0) { throw 'cargo build failed' }
}
if (-not (Test-Path -LiteralPath $exe)) { throw 'release exe missing (build first or drop -SkipBuild)' }

# Version of the built exe itself (`ArchDesk.exe --version` -> "ArchDesk X.Y.Z";
# set in apps/archdesk/Cargo.toml), so the manifest always matches the file.
. (Join-Path $PSScriptRoot 'exe-version.ps1')
$ver = Get-ArchDeskVersion $exe
if (-not $ver -or $ver -notmatch '^[0-9][0-9A-Za-z.+-]*$') { throw 'could not read the version from ArchDesk.exe --version' }
Write-Host "version $ver"

# 2. Authenticode signing (optional, like deploy-all).
$out = Join-Path $root 'target\update-publish'
New-Item -ItemType Directory -Force -Path $out | Out-Null
$pubExe = Join-Path $out "ArchDesk-$ver.exe"
Copy-Item -LiteralPath $exe -Destination $pubExe -Force
if ($cfg.signThumbprint) {
  Write-Host '== Authenticode signing' -ForegroundColor Cyan
  $cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Thumbprint -eq $cfg.signThumbprint
  if (-not $cert) { throw 'signing certificate not found (see docs\signing.md)' }
  $sig = Set-AuthenticodeSignature -FilePath $pubExe -Certificate $cert -HashAlgorithm SHA256
  if ($sig.Status -ne 'Valid') { throw "signature status $($sig.Status)" }
} else {
  Write-Host 'note: no signThumbprint in deploy.local.json: the exe is not Authenticode-signed' -ForegroundColor Yellow
}

# 3. Refuse unless newer than the published manifest.
Write-Host '== published version' -ForegroundColor Cyan
$dir = '/var/www/archdesk-dl/updates'
$cur = Remote $ssh "test -f $dir/manifest.txt && cat $dir/manifest.txt || true"
$curVer = $null
foreach ($l in @($cur)) { if ("$l" -match '^\s*version\s*=\s*"?([^"\s]+)') { $curVer = $Matches[1] } }
if ($curVer) {
  Write-Host "published: $curVer"
  if (-not (Ver-Greater $ver $curVer)) { throw "version $($ver) is not greater than the published $($curVer): bump version in apps/archdesk/Cargo.toml" }
} else {
  Write-Host 'published: none (first update manifest)'
}

# 4. Signed manifest (the private key is read by ArchDesk.exe and never printed).
Write-Host '== manifest' -ForegroundColor Cyan
$url = "https://$($u.publicHost)/archdesk/dl/updates/ArchDesk-$ver.exe"
$manifest = Join-Path $out 'manifest.txt'
if (Test-Path -LiteralPath $manifest) { Remove-Item -LiteralPath $manifest -Force }
& cmd /c "`"$exe`" --sign-update --key `"$($u.signKey)`" --file `"$pubExe`" --url $url --version $ver --out `"$manifest`"" | Out-Host
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $manifest)) { throw '--sign-update failed' }
Get-Content -LiteralPath $manifest | Out-Host

# 5. Upload: private dir first, then exe (temp name + mv), then manifest (temp name + mv).
Write-Host '== upload' -ForegroundColor Cyan
Remote $ssh 'umask 077; test ! -L ~/archdesk-upload && mkdir -p ~/archdesk-upload && chmod 0700 ~/archdesk-upload && test -O ~/archdesk-upload' | Out-Null
Put $ssh @($pubExe, $manifest) 'archdesk-upload/'
$name = "ArchDesk-$ver.exe"
$sha = (Get-FileHash -Algorithm SHA256 -LiteralPath $pubExe).Hash.ToLowerInvariant()
$cmd = "set -e; U=`$HOME/archdesk-upload; D=$dir; mkdir -p `$D; " +
  "test `$(sha256sum `$U/$name | cut -d' ' -f1) = $sha; " +
  "install -m 0644 `$U/$name `$D/.$name.tmp; mv -f `$D/.$name.tmp `$D/$name; " +
  "install -m 0644 `$U/manifest.txt `$D/.manifest.txt.tmp; mv -f `$D/.manifest.txt.tmp `$D/manifest.txt; " +
  "rm -f `$U/$name `$U/manifest.txt; ls -l `$D"
Remote $ssh $cmd | Out-Host

# 6. Read it back over https.
Write-Host '== check' -ForegroundColor Cyan
$pub = (Invoke-WebRequest -UseBasicParsing -Uri "https://$($u.publicHost)/archdesk/dl/updates/manifest.txt").Content
if ($pub -notmatch "version = $([regex]::Escape($ver))") { throw 'the public manifest does not show the new version' }
Write-Host "published $ver -> $url" -ForegroundColor Green
