# Version of a built ArchDesk.exe ("ArchDesk X.Y.Z ..." -> "X.Y.Z").
# The exe is a GUI-subsystem program: captured through a PowerShell pipeline its console output can
# be empty, so stdout is redirected to a temp file instead.
# Dot-source, then: $ver = Get-ArchDeskVersion $exe
function Get-ArchDeskVersion([string]$Exe) {
    $tmp = [IO.Path]::GetTempFileName()
    try {
        Start-Process -FilePath $Exe -ArgumentList '--version' -NoNewWindow -Wait -RedirectStandardOutput $tmp | Out-Null
        foreach ($l in @(Get-Content -LiteralPath $tmp)) {
            if ("$l" -match '^ArchDesk\s+([0-9][0-9A-Za-z.+-]*)') { return $Matches[1] }
        }
        return $null
    } finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}
