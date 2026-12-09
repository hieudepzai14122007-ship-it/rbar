# Fetches current Claude usage into %TEMP%\claude-quota.json, which rbar's Claude quota plugin reads.
# rbar runs it once a minute with -Detached. It can also run from Claude Code's Stop hook after each
# reply: without -Detached it relaunches itself in the background so the hook returns immediately.
# Needs Claude Code logged in (it reads ~/.claude/.credentials.json); it never writes the credentials.
# Uses the unofficial usage endpoint Claude Code's /usage calls, so it may break without notice.
param([switch]$Detached)

if (-not $Detached) {
    Start-Process -FilePath powershell.exe -WindowStyle Hidden -ArgumentList @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $PSCommandPath, '-Detached'
    )
    exit 0
}

$utf8 = [System.Text.UTF8Encoding]::new($false)
$QuotaFile = Join-Path $env:TEMP 'claude-quota.json'
$CredentialsFile = Join-Path $env:USERPROFILE '.claude\.credentials.json'
$ClaudeExe = Join-Path $env:USERPROFILE '.local\bin\claude.exe'
$AuthCheckFile = Join-Path $env:TEMP 'claude-quota-auth-check.txt'
$AuthCheckEverySeconds = 600
$MinSecondsBetweenFetches = 15

# Give the server a moment to count the reply that just finished.
Start-Sleep -Seconds 3
$now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()

# When the login has expired, let Claude Code renew it rather than touching the
# credentials ourselves. `/usage` is a built-in command that runs locally (no
# model call, no tokens) but needs a valid login, so Claude Code renews it.
# (`claude auth status` does not renew.) Throttled so a failed renewal doesn't
# start claude after every reply.
function Request-LoginRenewal {
    if (-not (Test-Path -LiteralPath $ClaudeExe)) { return }
    if (Test-Path -LiteralPath $AuthCheckFile) {
        $last = [long]([System.IO.File]::ReadAllText($AuthCheckFile).Trim())
        if ($now - $last -lt $AuthCheckEverySeconds) { return }
    }
    [System.IO.File]::WriteAllText($AuthCheckFile, [string]$now)
    $proc = Start-Process -FilePath $ClaudeExe -ArgumentList '-p', '/usage' -WindowStyle Hidden -PassThru
    if (-not $proc.WaitForExit(30000)) { $proc.Kill() }
}

# Ask Claude's servers for current usage (the same unofficial endpoint /usage
# uses; it is a status read and does not spend tokens). Uses the terminal Claude
# Code login; renewal is left to Claude Code (see Request-LoginRenewal).
function Update-QuotaFromServer {
    if (Test-Path -LiteralPath $QuotaFile) {
        $age = $now - [long]((Get-Content -LiteralPath $QuotaFile -Raw | ConvertFrom-Json).updated)
        if ($age -lt $MinSecondsBetweenFetches) { return }
    }
    if (-not (Test-Path -LiteralPath $CredentialsFile)) { return }

    $oauth = (Get-Content -LiteralPath $CredentialsFile -Raw | ConvertFrom-Json).claudeAiOauth
    if ([long]$oauth.expiresAt -le ($now + 300) * 1000) {
        Request-LoginRenewal
        $oauth = (Get-Content -LiteralPath $CredentialsFile -Raw | ConvertFrom-Json).claudeAiOauth
    }
    # No usable login: drop the old numbers so the bar says "not connected" instead of showing stale ones.
    if (-not $oauth.accessToken -or [long]$oauth.expiresAt -le $now * 1000) {
        Remove-Item -LiteralPath $QuotaFile -ErrorAction SilentlyContinue
        return
    }

    try {
        $usage = Invoke-RestMethod -Uri 'https://api.anthropic.com/api/oauth/usage' -TimeoutSec 8 -Headers @{
            Authorization    = "Bearer $($oauth.accessToken)"
            'anthropic-beta' = 'oauth-2025-04-20'
        }
    } catch {
        # 401/403 means the login is no good; network errors keep the last numbers.
        $code = [int]$_.Exception.Response.StatusCode
        if ($code -eq 401 -or $code -eq 403) { Remove-Item -LiteralPath $QuotaFile -ErrorAction SilentlyContinue }
        return
    }

    $limits = @{}
    foreach ($name in 'five_hour', 'seven_day') {
        $window = $usage.$name
        if ($window -and $window.resets_at) {
            $limits[$name] = @{
                used_percentage = [double]$window.utilization
                resets_at       = [DateTimeOffset]::Parse($window.resets_at).ToUnixTimeSeconds()
            }
        }
    }
    if ($limits.Count -eq 0) { return }

    $payload = @{ updated = $now; rate_limits = $limits } | ConvertTo-Json -Depth 5 -Compress
    $tmp = "$QuotaFile.tmp"
    [System.IO.File]::WriteAllText($tmp, $payload, $utf8)
    Move-Item -LiteralPath $tmp -Destination $QuotaFile -Force
}

try { Update-QuotaFromServer } catch { }
