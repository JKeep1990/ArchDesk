<#
.SYNOPSIS
  Creates the free self-signed Authenticode certificate used to sign test builds
  (ARCHITECTURE §10, ROADMAP M0 [ENV]). Run once on the build PC, by the owner.

.DESCRIPTION
  * Creates a code-signing certificate in Cert:\CurrentUser\My (private key stays
    in the user's certificate store, never in the repository).
  * Exports the PUBLIC certificate to ArchDesk-TestSigning.cer.
  * Prints the thumbprint to put into ARCHDESK_SIGN_THUMBPRINT for build.ps1.

  On each test PC (PC-A, PC-B, and the build PC itself), in an elevated PowerShell:
      Import-Certificate -FilePath ArchDesk-TestSigning.cer -CertStoreLocation Cert:\LocalMachine\Root
      Import-Certificate -FilePath ArchDesk-TestSigning.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher
  Then `Get-AuthenticodeSignature ArchDesk.exe` reports Valid on that PC.

  This trust is limited to the PCs where the certificate was imported; other PCs see an
  untrusted publisher. Public distribution needs Azure Trusted Signing or an OV
  certificate (ROADMAP M8).
#>
param(
    [string]$Subject = 'CN=ArchDesk Test Signing',
    [int]$Years = 3,
    [string]$OutFile = 'ArchDesk-TestSigning.cer'
)
$ErrorActionPreference = 'Stop'
$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $Subject `
    -CertStoreLocation Cert:\CurrentUser\My -KeyAlgorithm RSA -KeyLength 3072 `
    -HashAlgorithm SHA256 -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddYears($Years)
Export-Certificate -Cert $cert -FilePath $OutFile -Type CERT | Out-Null
Write-Host "Certificate created: $($cert.Subject)"
Write-Host "Public certificate : $((Resolve-Path $OutFile).Path)"
Write-Host "Thumbprint         : $($cert.Thumbprint)"
Write-Host ''
Write-Host "Next: `$env:ARCHDESK_SIGN_THUMBPRINT = '$($cert.Thumbprint)'; .\build.ps1"
