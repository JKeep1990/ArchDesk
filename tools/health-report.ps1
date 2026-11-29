<#
.SYNOPSIS
  Compact health summary of an ArchDesk primary from saved data (no SSH here).

.DESCRIPTION
  The lead fetches the data and pipes / saves it, e.g.
    ssh nl "curl -s http://127.0.0.1:8951/metrics" > metrics.txt
    ArchDesk.exe --nodes > nodes.txt
    .\tools\health-report.ps1 -Metrics metrics.txt -Nodes nodes.txt
  or:  Get-Content metrics.txt | .\tools\health-report.ps1
#>
param(
    [string]$Metrics,
    [string]$Nodes,
    [Parameter(ValueFromPipeline = $true)][string[]]$InputLines
)
begin { $piped = New-Object System.Collections.Generic.List[string] }
process { if ($InputLines) { $piped.AddRange($InputLines) } }
end {
    $lines = if ($Metrics) { Get-Content -LiteralPath $Metrics } else { $piped }
    $m = @{}
    foreach ($l in $lines) {
        if ($l -match '^(archdesk_[A-Za-z0-9_]+(\{[^}]*\})?)\s+([0-9.eE+-]+)$') {
            $m[$Matches[1]] = [double]$Matches[3]
        }
    }
    function V([string]$k) { if ($m.ContainsKey($k)) { $m[$k] } else { 0 } }
    function Labeled([string]$name) {
        $m.Keys | Where-Object { $_ -like "$name{*" } | Sort-Object | ForEach-Object {
            $label = ($_ -replace '^.*\{[a-z_]+="([^"]*)"\}$', '$1')
            "{0}={1}" -f $label, $m[$_]
        }
    }
    $warn = New-Object System.Collections.Generic.List[string]
    "ArchDesk health"
    "  online devices    : {0}" -f (V 'archdesk_online_devices')
    "  signaling sessions: {0}" -f (V 'archdesk_signaling_sessions')
    "  calls active      : {0}" -f (V 'archdesk_calls_active')
    "  relay sessions    : {0} (dropped {1}, full {2})" -f (V 'archdesk_relay_sessions'), (V 'archdesk_relay_dropped_total'), (V 'archdesk_relay_full_total')
    $failed = @(Labeled 'archdesk_calls_joins_failed_total')
    "  call joins failed : {0}" -f ($(if ($failed) { $failed -join ', ' } else { 'none' }))
    $moves = @(Labeled 'archdesk_calls_node_moves_total')
    "  call node moves   : {0}" -f ($(if ($moves) { $moves -join ', ' } else { 'none' }))
    "  half-open removed : {0}, cooldowns {1}" -f (V 'archdesk_calls_half_open_removed_total'), (V 'archdesk_calls_cooldown_total')
    $del = V 'archdesk_invites_delivered_total'; $ring = V 'archdesk_invites_ringing_total'
    "  invitations       : delivered {0}, ringing {1}, expired {2}, declined {3}" -f $del, $ring, (V 'archdesk_invites_expired_total'), (V 'archdesk_invites_declined_total')
    if ($del -gt 0 -and $ring / $del -lt 0.5) { $warn.Add("less than half of the delivered invitations rang (agent / window not confirming?)") }
    if ((V 'archdesk_calls_half_open_removed_total') -gt 0) { $warn.Add("members never bound media (UDP to the node blocked?)") }
    $nd = $m['archdesk_calls_node_moves_total{reason="node_down"}']
    if ($nd -gt 3) { $warn.Add("calls moved because a node went quiet $nd times") }
    "  auth failures     : {0}, rate limited {1}, slow disconnects {2}" -f (V 'archdesk_auth_failures_total'), (V 'archdesk_rate_limited_total'), (V 'archdesk_slow_disconnects_total')
    if ($Nodes) {
        ""
        "Relay nodes (--nodes)"
        foreach ($l in Get-Content -LiteralPath $Nodes) {
            if ($l.Trim()) {
                "  $l"
                if ($l -match '(?i)down|unreachable|timeout|full') { $warn.Add("node: $($l.Trim())") }
            }
        }
    }
    ""
    if ($warn.Count) { "Warnings:"; $warn | ForEach-Object { "  - $_" } } else { "No warnings." }
}
