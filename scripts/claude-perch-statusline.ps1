$ErrorActionPreference = "SilentlyContinue"

function Get-WindowLabel {
    param($entry, [string]$name)
    $minutes = $entry.window_minutes
    if ($minutes) {
        if (($minutes % 1440) -eq 0) { return "{0}d" -f ($minutes / 1440) }
        if (($minutes % 60) -eq 0) { return "{0}h" -f ($minutes / 60) }
        return "{0}m" -f $minutes
    }
    switch ($name) {
        "primary" { return "5h" }
        "secondary" { return "7d" }
        "five_hour" { return "5h" }
        "seven_day" { return "7d" }
        default { return $name }
    }
}

try {
    $raw = [Console]::In.ReadToEnd()
    if (-not $raw) { exit 0 }
    $data = $raw | ConvertFrom-Json

    $model = $null
    if ($data.model) {
        $model = $data.model.display_name
        if (-not $model) { $model = $data.model.id }
        if (-not $model -and $data.model -is [string]) { $model = $data.model }
    }

    $context = $data.context_window
    $limit = $null
    $used = $null
    $usedPercent = $null
    if ($context) {
        $limit = $context.context_window_size
        $usedPercent = $context.used_percentage
        if ($null -eq $usedPercent -and $null -ne $context.remaining_percentage) {
            $usedPercent = 100 - [double]$context.remaining_percentage
        }
        if ($null -ne $usedPercent -and $limit) {
            $used = [math]::Round(([double]$usedPercent / 100.0) * [double]$limit)
        } elseif ($context.current_usage) {
            $usage = $context.current_usage
            $used = 0
            foreach ($key in @("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")) {
                if ($null -ne $usage.$key) { $used += [int64]$usage.$key }
            }
            if ($limit -and $used -gt 0) {
                $usedPercent = [math]::Round(([double]$used * 100.0) / [double]$limit, 1)
            }
        }
    }

    $quota = @()
    if ($data.rate_limits) {
        foreach ($property in $data.rate_limits.PSObject.Properties) {
            $entry = $property.Value
            if ($entry -isnot [System.Management.Automation.PSCustomObject]) { continue }
            if ($null -ne $entry.used_percent) {
                $usedValue = [double]$entry.used_percent
            } elseif ($null -ne $entry.remaining_percent) {
                $usedValue = 100.0 - [double]$entry.remaining_percent
            } else {
                continue
            }
            $quota += @{
                type = "window"
                label = Get-WindowLabel $entry $property.Name
                used_percent = $usedValue
                resets_at = $entry.resets_at
            }
        }
    }

    $sessionId = [System.IO.Path]::GetFileNameWithoutExtension([string]$data.transcript_path)
    if (-not $sessionId) { $sessionId = $data.session_id }
    if ($sessionId) {
        $statusDir = Join-Path $env:LOCALAPPDATA "Perch\agent-status"
        New-Item -ItemType Directory -Path $statusDir -Force | Out-Null
        $sidecar = @{
            provider = "Claude"
            model = $model
            context = @{ used = $used; limit = $limit }
            quota = $quota
            updated_at = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        }
        $json = $sidecar | ConvertTo-Json -Depth 8
        $path = Join-Path $statusDir ("claude-" + $sessionId + ".json")
        [System.IO.File]::WriteAllText($path, $json, (New-Object System.Text.UTF8Encoding($false)))
    }

    $parts = @()
    if ($model) { $parts += $model }
    if ($null -ne $usedPercent) { $parts += ("ctx {0}%" -f [math]::Round($usedPercent)) }
    foreach ($window in $quota) {
        $remaining = [math]::Round(100.0 - [double]$window.used_percent)
        $parts += ("{0} {1}% left" -f $window.label, $remaining)
    }
    if ($parts.Count -gt 0) {
        Write-Output ("[Claude] " + ($parts -join " | "))
    } else {
        Write-Output "[Claude]"
    }
} catch {
    Write-Output "[Claude]"
}
