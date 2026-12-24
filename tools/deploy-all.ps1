# ArchDesk: one-command deployment in the safe order: RU relay node -> NL primary -> clients (this PC + mini PC).
# ASCII only (Windows PowerShell 5.1 reads BOM-less files as ANSI). No secrets in this file:
# hosts, user names and key PATHS come from deploy.local.json in the repo root (gitignored).
#
# Usage (PowerShell, repo root):
#   powershell -ExecutionPolicy Bypass -File tools\deploy-all.ps1                # build + deploy everything + verify
#   ... -Only ru,primary                                                         # subset: ru | primary | clients | mini
#   ... -SkipBuild                                                               # reuse the last build outputs
#   ... -Rollback ru,primary                                                     # swap back the previous server binary + config (.prev pair)
# Order matters (nodes first, then the primary, then clients). The script stops at the first failed step.
# Never uninstalls the unattended service: the mini PC service is updated in place (identity is kept).
param(
  [string[]]$Only = @('ru','primary','clients','mini'),
  [switch]$SkipBuild,
  [switch]$NoVerify,
  [string[]]$Rollback = @()
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$cfgPath = Join-Path $root 'deploy.local.json'
if (-not (Test-Path -LiteralPath $cfgPath)) { throw "deploy.local.json not found next to the repo root (see docs\kb\build-test-deploy.md)" }
$cfg = Get-Content -LiteralPath $cfgPath -Raw | ConvertFrom-Json
$env:Path += ";$env:USERPROFILE\.cargo\bin"
$results = New-Object System.Collections.Generic.List[object]
function Step([string]$name, [scriptblock]$body) {
  Write-Host "== $name" -ForegroundColor Cyan
  $t0 = Get-Date
  try { & $body; $results.Add([pscustomobject]@{ Step = $name; Result = 'ok'; Sec = [int]((Get-Date) - $t0).TotalSeconds }) }
  catch { $results.Add([pscustomobject]@{ Step = $name; Result = "FAILED: $($_.Exception.Message)"; Sec = [int]((Get-Date) - $t0).TotalSeconds }); Show-Summary; exit 1 }
}
function Show-Summary { Write-Host ""; $results | Format-Table -AutoSize | Out-String | Write-Host }
function SshArgs($h) {
  $a = @('-i', $h.key, '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=25', '-o', 'StrictHostKeyChecking=accept-new')
  if ($h.kex) { $a += @('-o', "KexAlgorithms=$($h.kex)", '-o', 'IdentitiesOnly=yes') }
  return $a
}
function Remote($h, [string]$cmd) { $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'; $o = & ssh @(SshArgs $h) "$($h.user)@$($h.host)" $cmd 2>&1; $rc = $LASTEXITCODE; $ErrorActionPreference = $ea; if ($rc -ne 0) { throw "ssh failed ($($h.host)): $($o | Out-String)" }; return $o }
function Put($h, [string[]]$files, [string]$dest) { $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'; & scp @(SshArgs $h) @files "$($h.user)@$($h.host):$dest" 2>&1 | Out-Null; $rc = $LASTEXITCODE; $ErrorActionPreference = $ea; if ($rc -ne 0) { throw "scp failed to $($h.host)" } }
function WriteLf([string]$path, [string]$text) { [IO.File]::WriteAllText($path, ($text -replace "`r`n", "`n"), (New-Object Text.UTF8Encoding($false))) }
function WritePs([string]$path, [string]$text) { [IO.File]::WriteAllText($path, $text, (New-Object Text.UTF8Encoding($true))) }

$serverBin = Join-Path $root 'target\x86_64-unknown-linux-musl\release\archdesk-server'
$clientSrc = Join-Path $root 'target\x86_64-pc-windows-msvc\release\ArchDesk.exe'
$clientSigned = Join-Path $root 'target\ArchDesk-signed.exe'
$want = { param($n) ($Only -contains $n) -or ($Only -contains 'all') }

# Uploads go to the SSH user's private ~/archdesk-upload (0700), never to world-writable /tmp
# (audit #4: a local user could pre-create or swap files there before root runs them).
# The SSH user is root on both servers (the remote scripts refuse otherwise).
# No double quotes in ssh command strings (Windows PowerShell 5.1 mangles them for native exes).
function PrepUpload($h) {
  Remote $h 'umask 077; test ! -L ~/archdesk-upload && mkdir -p ~/archdesk-upload && chmod 0700 ~/archdesk-upload && test -O ~/archdesk-upload' | Out-Null
}
# SHA-256 of the server binary that is uploaded; the install scripts verify it before using the file.
$script:serverSha = $null
function ServerSha {
  if (-not $script:serverSha) {
    $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $serverBin).Hash.ToLowerInvariant()
    if ($h -notmatch '^[0-9a-f]{64}$') { throw 'could not hash the server binary' }
    $script:serverSha = $h
  }
  return $script:serverSha
}

# ------------------------------------------------------------------ rollback (servers only)
# Restores the .prev PAIR (binary + config): an old binary rejects the newer config key
# proxy_secret_file (deny_unknown_fields). The nginx snippet and /etc/archdesk/proxy.secret stay:
# the old server ignores the extra X-ArchDesk-Proxy header, and keeping them means no nginx reload.
if ($Rollback.Count -gt 0) {
  $rb = @'
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "rollback expects the SSH user to be root"; exit 1; }
B=/opt/archdesk/archdesk-server
C=__CFG__
test -f "$B.prev" || { echo "no .prev binary"; exit 1; }
if [ "__NEEDCFG__" = 1 ] && [ ! -f "$C.prev" ]; then
  echo "no $C.prev (deployed before the config was backed up): restore the config by hand"; exit 1
fi
USE_C=$C
if [ -f "$C.prev" ]; then USE_C=$C.prev; fi
# The old pair must be valid before anything changes.
"$B.prev" --config "$USE_C" __ARGS__ --check-config
cp -a "$B" "$B.bad"
if [ -f "$C" ]; then cp -a "$C" "$C.bad"; fi
cp -a "$B.prev" "$B.rb"
mv -f "$B.rb" "$B"
if [ -f "$C.prev" ]; then cp -a "$C.prev" "$C"; fi
systemctl restart __UNIT__; sleep 2; systemctl is-active __UNIT__
'@
  function RunRollback($h, [string]$unit, [string]$conf, [string]$need, [string]$extra) {
    $f = Join-Path $env:TEMP 'ad_rb.sh'
    WriteLf $f ($rb.Replace('__UNIT__', $unit).Replace('__CFG__', $conf).Replace('__NEEDCFG__', $need).Replace('__ARGS__', $extra))
    PrepUpload $h
    Put $h @($f) 'archdesk-upload/ad_rb.sh'
    Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue
    Remote $h 'bash ~/archdesk-upload/ad_rb.sh; rc=$?; rm -f ~/archdesk-upload/ad_rb.sh; exit $rc' | Out-Host
  }
  foreach ($t in $Rollback) {
    if ($t -eq 'ru')      { Step 'rollback RU node' { RunRollback $cfg.ru 'archdesk-relay' '/etc/archdesk/relay.toml' '0' '--relay-only' } }
    if ($t -eq 'primary') { Step 'rollback NL primary' { RunRollback $cfg.nl 'archdesk-server' '/etc/archdesk/archdesk-server.toml' '1' '' } }
  }
  Show-Summary; exit 0
}

# ------------------------------------------------------------------ build + sign
if (-not $SkipBuild) {
  Step 'build server (musl) + client (msvc)' {
    $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = 'rust-lld'
    $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = '-C linker-flavor=ld.lld -C link-self-contained=yes'
    $ea = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    cargo build --release --target x86_64-unknown-linux-musl -p archdesk-server 2>&1 | Select-Object -Last 1 | Out-Host
    if ($LASTEXITCODE -ne 0) { $ErrorActionPreference = $ea; throw 'cargo build (server, musl) failed' }
    cargo build --release --target x86_64-pc-windows-msvc -p archdesk 2>&1 | Select-Object -Last 1 | Out-Host
    if ($LASTEXITCODE -ne 0) { $ErrorActionPreference = $ea; throw 'cargo build (client) failed' }
    $ErrorActionPreference = $ea
    if (-not (Test-Path -LiteralPath $serverBin) -or -not (Test-Path -LiteralPath $clientSrc)) { throw 'build outputs missing' }
  }
}
Step 'sign client' {
  Copy-Item -LiteralPath $clientSrc -Destination $clientSigned -Force
  $cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Thumbprint -eq $cfg.signThumbprint
  if (-not $cert) { throw 'signing certificate not found (see docs\signing.md)' }
  $sig = Set-AuthenticodeSignature -FilePath $clientSigned -Certificate $cert -HashAlgorithm SHA256
  if ($sig.Status -ne 'Valid') { throw "signature status $($sig.Status)" }
  Write-Host ("server {0} bytes, client {1} bytes (signed)" -f (Get-Item -LiteralPath $serverBin).Length, (Get-Item -LiteralPath $clientSigned).Length)
}

# ------------------------------------------------------------------ RU relay node (one ssh connection)
if (& $want 'ru') {
  Step 'RU relay node' {
    $pack = Join-Path $env:TEMP 'ad_ru_pack'; if (Test-Path -LiteralPath $pack) { Remove-Item -LiteralPath $pack -Recurse -Force }
    New-Item -ItemType Directory $pack | Out-Null
    Copy-Item -LiteralPath $serverBin -Destination (Join-Path $pack 'archdesk-server')
    Copy-Item -LiteralPath (Join-Path $root 'deploy\install_relay_node.sh') -Destination (Join-Path $pack 'install_relay_node.sh')
    # The pack lands in root's private ~/archdesk-upload/ad_ru_pack (never /tmp). install_relay_node.sh
    # verifies the SHA-256 and runs the NEW binary's --check-config on the live relay.toml before the swap.
    WriteLf (Join-Path $pack 'remote.sh') (@'
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "deploy-all expects the SSH user to be root"; exit 1; }
U="$HOME/archdesk-upload"
P="$U/ad_ru_pack"
LOG="$U/ru_inst.txt"
H=__SHA256__
B=/opt/archdesk/archdesk-server
C=/etc/archdesk/relay.toml
# .prev pair (binary + config) only when the binary changes: a re-run keeps the real previous one.
if [ -f "$B" ] && [ "$(sha256sum "$B" | cut -d' ' -f1)" != "$H" ]; then
  cp -a "$B" "$B.prev"
  if [ -f "$C" ]; then cp -a "$C" "$C.prev"; fi
fi
bash "$P/install_relay_node.sh" --upload-dir "$P" --sha256 "$H" > "$LOG" 2>&1 || { echo INSTALL_FAILED; tail -n 12 "$LOG"; exit 1; }
grep -E "Active:|== done" "$LOG"
systemctl is-active archdesk-relay
ss -lunpH | grep -E ':8953|:8954' | cut -c1-80 || true
rm -rf "${P:?}"
rm -f "$U/ad_ru_pack.tgz" "$LOG"
'@).Replace('__SHA256__', (ServerSha))
    $tgz = Join-Path $env:TEMP 'ad_ru_pack.tgz'; if (Test-Path -LiteralPath $tgz) { Remove-Item -LiteralPath $tgz -Force }
    tar -czf $tgz -C $env:TEMP ad_ru_pack
    $k = $cfg.ru
    # No double quotes here (the string sits inside cmd's quotes). Symlink check before chmod.
    $remote = 'umask 077; test ! -L ~/archdesk-upload && mkdir -p ~/archdesk-upload && chmod 0700 ~/archdesk-upload && test -O ~/archdesk-upload && rm -rf ~/archdesk-upload/ad_ru_pack && cat > ~/archdesk-upload/ad_ru_pack.tgz && tar --no-same-owner --no-same-permissions -xzf ~/archdesk-upload/ad_ru_pack.tgz -C ~/archdesk-upload && bash ~/archdesk-upload/ad_ru_pack/remote.sh'
    $o = cmd /c "ssh -i `"$($k.key)`" -o BatchMode=yes -o ConnectTimeout=25 -o StrictHostKeyChecking=accept-new -o IdentitiesOnly=yes -o KexAlgorithms=$($k.kex) $($k.user)@$($k.host) `"$remote`" < `"$tgz`" 2>&1" | Out-String
    $o | Out-Host
    Remove-Item -LiteralPath $pack, $tgz -Recurse -Force -ErrorAction SilentlyContinue
    if ($o -notmatch 'active' -or $o -match 'INSTALL_FAILED|rror') { throw 'RU deployment did not report an active service' }
  }
}

# ------------------------------------------------------------------ NL primary
if (& $want 'primary') {
  Step 'NL primary' {
    # Order: .prev pair -> proxy secret + proxy_secret_file (install_server.sh --prepare-secret) ->
    # pre-check of the NEW binary (hash + --check-config on the live config) -> install (swap, nginx
    # snippet + nginx -t + reload, then server restart). Any failure while the old binary is still in
    # place restores the config from .prev (the old binary rejects proxy_secret_file).
    $sh = (@'
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "deploy-all expects the SSH user to be root"; exit 1; }
U="$HOME/archdesk-upload"
LOG="$U/inst_out.txt"
H=__SHA256__
B=/opt/archdesk/archdesk-server
CFG=/etc/archdesk/archdesk-server.toml
MADE_PREV=0
# .prev pair (binary + config) only when the binary changes: a re-run keeps the real previous one.
if [ -f "$B" ] && [ "$(sha256sum "$B" | cut -d' ' -f1)" != "$H" ]; then
  cp -a "$B" "$B.prev"
  if [ -f "$CFG" ]; then cp -a "$CFG" "$CFG.prev"; fi
  MADE_PREV=1
  echo "previous binary and config kept as .prev"
fi
restore_cfg() {
  if [ "$MADE_PREV" = 1 ] && [ -f "$CFG.prev" ] && cmp -s "$B" "$B.prev"; then
    cp -a "$CFG.prev" "$CFG"
    echo "old binary still installed: config restored from $CFG.prev"
  fi
}
mkdir -p /var/backups/archdesk
cp -a /var/lib/archdesk "/var/backups/archdesk/pre-deploy-$(date +%Y%m%d_%H%M%S)" 2>/dev/null || true
# The new binary refuses trust_proxy_headers = true without proxy_secret_file (exit 2), so the
# secret comes first (same code path as the install; idempotent).
bash "$U/install_server.sh" --prepare-secret || { echo PREPARE_FAILED; restore_cfg; exit 1; }
bash "$U/install_server.sh" --check-only --upload-dir "$U" --sha256 "$H" || { echo PRECHECK_FAILED; restore_cfg; exit 1; }
bash "$U/install_server.sh" --upload-dir "$U" --sha256 "$H" > "$LOG" 2>&1 || { echo INSTALL_FAILED; tail -n 15 "$LOG"; restore_cfg; exit 1; }
grep -E "Active:|== done|syntax" "$LOG"
systemctl is-active archdesk-server nginx docker x-ui
sleep 1; curl -s 127.0.0.1:8950/api/v1/version; echo
rm -f "$LOG" "$U/archdesk-server" "$U/archdesk-server.toml.example" "$U/install_server.sh" "$U/ad_nl_deploy.sh"
'@).Replace('__SHA256__', (ServerSha))
    $f = Join-Path $env:TEMP 'ad_nl_deploy.sh'; WriteLf $f $sh
    PrepUpload $cfg.nl
    Put $cfg.nl @($serverBin) 'archdesk-upload/archdesk-server'
    Put $cfg.nl @((Join-Path $root 'deploy\install_server.sh'), (Join-Path $root 'deploy\archdesk-server.toml.example'), $f) 'archdesk-upload/'
    Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue
    $o = Remote $cfg.nl 'bash ~/archdesk-upload/ad_nl_deploy.sh' | Out-String
    $o | Out-Host
    if ($o -match 'INSTALL_FAILED|PRECHECK_FAILED|PREPARE_FAILED') { throw 'NL install failed (previous binary + config kept as .prev)' }
  }
}

# ------------------------------------------------------------------ clients: this PC
if (& $want 'clients') {
  Step 'client on this PC' {
    $d = $cfg.localDir
    Get-Process ArchDesk, ArchDesk_new -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep 1
    if (Test-Path -LiteralPath (Join-Path $d 'ArchDesk.exe')) { Copy-Item -LiteralPath (Join-Path $d 'ArchDesk.exe') -Destination (Join-Path $d 'ArchDesk.prev.exe') -Force }
    Copy-Item -LiteralPath $clientSigned -Destination (Join-Path $d 'ArchDesk.exe') -Force
    Copy-Item -LiteralPath $clientSigned -Destination (Join-Path $d 'ArchDesk_new.exe') -Force
  }
}

# ------------------------------------------------------------------ clients: mini PC (service updated in place, as SYSTEM)
if (& $want 'mini') {
  Step 'mini PC client + service (in place)' {
    $m = $cfg.mini; $d = $m.dir
    $ping = (Remote $m "ping -n 1 $($cfg.nl.host)" | Out-String)
    if ($ping -notmatch 'TTL=') { Write-Host 'WARNING: mini PC has no Internet right now; the service will come online later.' -ForegroundColor Yellow }
    Remote $m 'taskkill /f /im ArchDesk.exe 2>nul & exit /b 0' | Out-Null
    Remote $m "copy /y $d\ArchDesk.exe $d\ArchDesk.prev.exe >nul & exit /b 0" | Out-Null
    Put $m @($clientSigned) "$d/ArchDesk.exe"
    $payload = @'
$e = 'C:\AD\ArchDesk.exe'; $o = 'C:\AD\deploy_out'
Remove-Item -LiteralPath 'C:\AD\deploy_out.done' -Force -ErrorAction SilentlyContinue
function Run($a, $n) { $p = Start-Process -FilePath $e -ArgumentList $a -WorkingDirectory 'C:\AD' -RedirectStandardOutput "$o.$n.txt" -RedirectStandardError "$o.$n.err" -PassThru -WindowStyle Hidden; $p.WaitForExit(120000) | Out-Null }
Run @('--install-service') 'install'
Start-Sleep 15
Run @('--service-status') 'status'
'done' | Set-Content 'C:\AD\deploy_out.done'
'@
    $maker = @'
Remove-Item -LiteralPath 'C:\AD\deploy_out.done' -Force -ErrorAction SilentlyContinue
schtasks /delete /tn ADDeploy /f 2>$null | Out-Null
schtasks /create /tn ADDeploy /tr "powershell -NoProfile -ExecutionPolicy Bypass -File C:\AD\deploy_payload.ps1" /sc once /st 00:00 /ru SYSTEM /rl HIGHEST /f | Out-Null
schtasks /run /tn ADDeploy | Out-Null
for ($i = 0; $i -lt 60 -and -not (Test-Path 'C:\AD\deploy_out.done'); $i++) { Start-Sleep 2 }
schtasks /delete /tn ADDeploy /f 2>$null | Out-Null
foreach ($n in 'install','status') { "=== $n ==="; Get-Content "C:\AD\deploy_out.$n.txt","C:\AD\deploy_out.$n.err" -ErrorAction SilentlyContinue | Where-Object { $_ -notmatch 'key [0-9a-f]{8}' } }
'@
    $p1 = Join-Path $env:TEMP 'deploy_payload.ps1'; $p2 = Join-Path $env:TEMP 'deploy_maker.ps1'
    WritePs $p1 $payload; WritePs $p2 $maker
    Put $m @($p1, $p2) "$d/"
    $o = (Remote $m "powershell -NoProfile -ExecutionPolicy Bypass -File $d\deploy_maker.ps1" | Where-Object { $_ -notmatch 'WARNING|/ST' } | Out-String)
    $o | Out-Host
    if ($o -notmatch 'online: true' -and $ping -match 'TTL=') { throw 'service did not report online: true' }
    if ($o -notmatch '\(kept\)') { Write-Host 'WARNING: install output does not say "(kept)" for the identity: check the ID!' -ForegroundColor Yellow }
  }
}

# ------------------------------------------------------------------ verification
if (-not $NoVerify) {
  Step 'verify: public version + nodes + regression session' {
    $v = (& curl.exe -s -m 10 $cfg.publicVersionUrl); Write-Host "public version: $v"
    $d = $cfg.localDir; $exe = Join-Path $d 'ArchDesk.exe'
    $o = Join-Path $d 'deploy_nodes.txt'; cmd /c "`"$exe`" --server $($cfg.serverUrl) --nodes > `"$o`" 2>&1"; Get-Content -LiteralPath $o | Select-Object -First 4 | Out-Host
    if ($cfg.controllerTargetId) {
      $log = Join-Path $d 'deploy_session.log'
      # A login right after the --nodes login of the same ID is cut by the server (WinHTTP 12030):
      # wait a few seconds, and try once more if the first attempt still fails.
      $st = @()
      foreach ($try in 1..2) {
        Start-Sleep -Seconds 5
        $p = Start-Process -FilePath $exe -ArgumentList '--server', $cfg.serverUrl, '--connect', $cfg.controllerTargetId, '--stats', '--seconds', '12' -RedirectStandardOutput $log -RedirectStandardError "$log.err" -PassThru -WindowStyle Hidden
        $p.WaitForExit(90000) | Out-Null
        $all = Get-Content -LiteralPath $log, "$log.err" -ErrorAction SilentlyContinue
        $st = @($all | Where-Object { $_ -match '^\[stats\]' })
        if ($st.Count -ge 3) { break }
      }
      if ($st.Count -lt 3) { Write-Host ($all | Select-Object -First 6 | Out-String); throw 'regression session produced no stats (host offline or connect failed)' }
      Write-Host ("session OK: " + (($st[-1] -replace '^\[stats\] \d+ ', '') -replace ' dropped=.*', ''))
    }
  }
}
Show-Summary
