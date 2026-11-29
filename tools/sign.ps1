<#
.SYNOPSIS
  Signs an executable with the ArchDesk code-signing certificate (Authenticode,
  SHA-256). Used by build.ps1 -Sign; can also be run on its own.

.DESCRIPTION
  The certificate is looked up by thumbprint in Cert:\CurrentUser\My (created by
  tools\new-codesign-cert.ps1). signtool.exe (Windows SDK) is used when present,
  otherwise PowerShell's Set-AuthenticodeSignature (no SDK needed).

  Timestamping needs network access to an RFC 3161 server. It is optional:
  -TimestampUrl '' (or build.ps1 -NoTimestamp) signs offline. An offline
  signature stops validating when the certificate expires; a timestamped one
  stays valid.

.EXAMPLE
  .\tools\sign.ps1 -Path target\x86_64-pc-windows-msvc\release\ArchDesk.exe -TimestampUrl ''
#>
param(
    [Parameter(Mandatory = $true)][string]$Path,
    [string]$Thumbprint = $env:ARCHDESK_SIGN_THUMBPRINT,
    [string]$TimestampUrl = 'http://timestamp.digicert.com'
)
$ErrorActionPreference = 'Stop'
if (-not $Thumbprint) {
    throw 'No certificate: set ARCHDESK_SIGN_THUMBPRINT (see tools\new-codesign-cert.ps1) or pass -Thumbprint'
}
$Thumbprint = ($Thumbprint -replace '\s', '').ToUpperInvariant()
$cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Thumbprint -eq $Thumbprint
if (-not $cert) {
    throw "Code-signing certificate $Thumbprint not found in Cert:\CurrentUser\My"
}
$file = (Resolve-Path $Path).Path
$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName | Select-Object -Last 1 -ExpandProperty FullName
if ($signtool) {
    $sa = @('sign', '/sha1', $Thumbprint, '/fd', 'sha256', '/d', 'ArchDesk')
    if ($TimestampUrl) { $sa += @('/tr', $TimestampUrl, '/td', 'sha256') }
    & $signtool @sa $file
    if ($LASTEXITCODE -ne 0) { throw "signtool sign failed (exit $LASTEXITCODE)" }
} else {
    $p = @{ FilePath = $file; Certificate = $cert; HashAlgorithm = 'SHA256' }
    if ($TimestampUrl) { $p.TimestampServer = $TimestampUrl }
    $r = Set-AuthenticodeSignature @p
    if (-not $r.SignerCertificate) { throw "Set-AuthenticodeSignature failed: $($r.StatusMessage)" }
}
$sig = Get-AuthenticodeSignature $file
if ($sig.SignerCertificate.Thumbprint -ne $Thumbprint) {
    throw "Signature check failed: $($sig.Status) $($sig.StatusMessage)"
}
# On a PC that has not imported the certificate the status is UnknownError
# (untrusted root): the signature itself is present and intact.
Write-Host ("Signed {0}: {1} (signer {2}, timestamp: {3})" -f (Split-Path $file -Leaf), $sig.Status,
    $sig.SignerCertificate.Subject, [bool]$sig.TimeStamperCertificate)
