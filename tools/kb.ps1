<#
.SYNOPSIS
  Search the ArchDesk knowledge base (docs\kb).
.EXAMPLE
  tools\kb.ps1 resume grace       # topic files + matching lines (all words, any order)
  tools\kb.ps1 -Update            # what to re-verify after a change
#>
param(
    [switch]$Update,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$Query
)
$kb = Join-Path (Split-Path $PSScriptRoot -Parent) 'docs\kb'
$files = Get-ChildItem $kb -Filter *.md | Where-Object { $_.Name -notin 'README.md' }

if ($Update) {
    foreach ($f in ($files | Where-Object { $_.Name -ne 'INDEX.md' })) {
        $head = Get-Content $f.FullName -TotalCount 5 -Encoding UTF8
        $date = ($head | Where-Object { $_ -like 'Last verified:*' }) -replace 'Last verified:\s*', ''
        $src = ($head | Where-Object { $_ -like 'Files:*' }) -replace 'Files:\s*', ''
        if ($src.Length -gt 110) { $src = $src.Substring(0, 110) + '...' }
        '{0,-30} {1,-11} {2}' -f $f.BaseName, $date, $src
    }
    'Re-verify the topics whose Files you changed; update facts + "Last verified:" in the same change.'
    return
}
if (-not $Query) { Get-Content (Join-Path $kb 'INDEX.md') -Encoding UTF8; return }

$words = $Query | ForEach-Object { $_.ToLowerInvariant() }
foreach ($f in $files) {
    $lines = Get-Content $f.FullName -Encoding UTF8
    $text = ($lines -join "`n").ToLowerInvariant()
    if (($words | Where-Object { -not $text.Contains($_) }).Count -gt 0) { continue }
    "== docs/kb/$($f.Name)"
    $n = 0
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $l = $lines[$i].ToLowerInvariant()
        if ($words | Where-Object { $l.Contains($_) }) {
            '  {0,4}: {1}' -f ($i + 1), $lines[$i].Trim()
            if (++$n -ge 12) { '  ...'; break }
        }
    }
}
