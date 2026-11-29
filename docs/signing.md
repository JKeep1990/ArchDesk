# Code signing (test builds)

ArchDesk.exe is signed with a free self-signed Authenticode certificate
(SHA-256). It is trusted only on PCs where the public certificate was
imported. Public releases are signed through SignPath Foundation by the
release workflow (see CODE_SIGNING_POLICY.md); this self-signed path is for
local test builds only. No network access is needed unless you want a timestamp.

## 1. Create the certificate (once, on the build PC)

```powershell
.\tools\new-codesign-cert.ps1
```

* The private key stays in `Cert:\CurrentUser\My` and cannot be exported.
  It is never stored in the repository.
* The public part is written to `ArchDesk-TestSigning.cer`.
* The script prints the thumbprint.

## 2. Build and sign

```powershell
$env:ARCHDESK_SIGN_THUMBPRINT = '<thumbprint>'
.\build.ps1 -Sign -NoTimestamp      # offline
.\build.ps1 -Sign                   # with an RFC 3161 timestamp (network)
```

To sign an existing file:
`.\tools\sign.ps1 -Path dist\ArchDesk.exe -TimestampUrl ''`

* `-Sign` makes signing mandatory: the build fails without a certificate.
* `tools\sign.ps1` uses `signtool.exe` from the Windows SDK when it is
  installed. Otherwise it uses `Set-AuthenticodeSignature`, so the SDK is not
  required.
* Without a timestamp the signature stops validating when the certificate
  expires (3 years by default). With a timestamp it stays valid after that.

## 3. Trust the certificate on each test PC

Copy `ArchDesk-TestSigning.cer` to the PC and run in an **elevated**
PowerShell:

```powershell
Import-Certificate -FilePath .\ArchDesk-TestSigning.cer -CertStoreLocation Cert:\LocalMachine\Root
Import-Certificate -FilePath .\ArchDesk-TestSigning.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher
```

Check the signature:

```powershell
Get-AuthenticodeSignature .\ArchDesk.exe   # Status: Valid
```

On a PC without the imported certificate the status is `UnknownError`
(untrusted root). The signature is still present and intact.

To remove the trust again, delete the "ArchDesk Test Signing" certificate
from both stores (`certlm.msc`).

## 4. Verify the signed build

1. `ArchDesk.exe --version` prints the version. A signature does not change
   the behaviour of the program.
2. Elevated: `ArchDesk.exe --install-service`, then
   `ArchDesk.exe --service-status` reports *running*. The service starts the
   same signed file. Remove it with `ArchDesk.exe --uninstall-service`.
3. File properties > *Digital Signatures* shows "ArchDesk Test Signing".

## Caveats

* **SmartScreen**: a self-signed certificate has no reputation. On PCs
  without the imported certificate, SmartScreen still shows "Windows protected
  your PC" for files downloaded from the internet (Mark of the Web). Use
  *More info > Run anyway*, or `Unblock-File` for test copies.
* **Antivirus**: heuristics may still flag a remote-desktop tool that
  installs a service and injects input. Signing lowers false positives but
  does not remove them. Add an exclusion for the test folder if needed.
* Re-signing replaces the old signature. Sign the final file only: any later
  change (for example a resource edit) invalidates the signature.
* The thumbprint is not secret. The private key is, and it never leaves the
  build PC's certificate store.
