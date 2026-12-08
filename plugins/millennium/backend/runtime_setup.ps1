<#
.SYNOPSIS
  "Replace Ubisoft Connect" (Daisy's settings panel): runs `daisy-daemon setup --json` (turn on) or
  `daisy-daemon setup --restore --json` (turn off) as administrator, and reports how it went.

.DESCRIPTION
  backend\main.lua's SetRuntimeEnabled starts this script detached and hidden, so Steam never waits on the UAC
  prompt. The script asks Windows to run daisy-daemon elevated (the UAC prompt names daisy-daemon itself), waits
  for it, and writes the outcome to -JobFile (backend\data\runtime-job.json):

    { action: enable|restore, state: waiting|running|finished|cancelled|error, exit_code, error, at }

    waiting    the UAC prompt is open (nothing has run yet)
    running    approved: daisy-daemon is running elevated
    finished   it exited; exit_code 0 is success
    cancelled  the person said No to the UAC prompt (nothing ran, nothing changed)
    error      it couldn't be started at all (error says why)

  The arguments daisy-daemon gets are fixed strings chosen by -Action; nothing from the caller reaches them.

  -ListenWatchPid (restore only): main.lua stopped Daisy's dormant listener before turning Replace Ubisoft Connect
  off. If the restore doesn't happen (No at the UAC prompt, an error, a non-zero exit), it is still on, so this
  script starts `daisy-daemon listen --watch-pid <ListenWatchPid>` again (not elevated, hidden) without waiting for
  anyone to look at the outcome.
#>
[CmdletBinding()]
param(
    [string]$Daemon,
    [ValidateSet('enable', 'restore')][string]$Action = 'enable',
    [string]$JobFile,
    [ValidatePattern('^[1-9][0-9]{0,9}$')][string]$ListenWatchPid,
    # With -ListenWatchPid: the Steam user's SteamID64, passed on as `--steam-id`.
    [ValidatePattern('^[1-9][0-9]{0,19}$')][string]$ListenSteamId,
    # Only define the functions (tests dot-source the script this way).
    [switch]$LibraryOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$ERROR_CANCELLED = 1223 # ShellExecuteEx: "The operation was canceled by the user" (No on the UAC prompt)

# 'cancelled' or 'error' for what starting the elevated process threw (unwrapping PowerShell's MethodInvocation
# wrapper), with a short message for 'error'. Judged by the Win32 error code, so it works in every Windows language.
function Get-DaisyStartFailure($Exception) {
    $e = $Exception
    while ($null -ne $e) {
        if ($e -is [ComponentModel.Win32Exception]) {
            if ($e.NativeErrorCode -eq $ERROR_CANCELLED) { return @{ state = 'cancelled' } }
            break
        }
        $e = $e.InnerException
    }
    if ($null -eq $e) { $e = $Exception }
    while ($e -is [Management.Automation.MethodInvocationException] -and $null -ne $e.InnerException) { $e = $e.InnerException }
    $msg = ([string]$e.Message -replace '\s+', ' ').Trim()
    if ($msg.Length -gt 200) { $msg = $msg.Substring(0, 200) }
    return @{ state = 'error'; error = $msg }
}

# The daisy-daemon arguments for an action (fixed strings).
function Get-DaisySetupArguments([string]$Action) {
    switch -CaseSensitive ($Action) {
        'enable' { return 'setup --json' }
        'restore' { return 'setup --restore --json' }
    }
    throw "unknown action '$Action'"
}

function Write-DaisyJob([hashtable]$Job) {
    $Job.action = $Action
    $Job.at = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $tmp = "$JobFile.tmp"
    [IO.File]::WriteAllText($tmp, ($Job | ConvertTo-Json -Compress), (New-Object Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $JobFile -Force
}

if ($LibraryOnly) { return }

[void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($JobFile))
$code = 0
$succeeded = $false
try {
    if (-not [IO.File]::Exists($Daemon)) { throw "daisy-daemon isn't at $Daemon" }
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $Daemon
    $psi.Arguments = Get-DaisySetupArguments $Action
    $psi.WorkingDirectory = [IO.Path]::GetDirectoryName($Daemon)
    $psi.UseShellExecute = $true
    $psi.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
    # The tests run a stand-in daemon without a UAC prompt; everywhere else this is always "runas".
    $psi.Verb = if ($env:DAISY_RUNTIME_SETUP_TEST -ceq '1') { '' } else { 'runas' }
    Write-DaisyJob @{ state = 'waiting' }
    $p = $null
    $failure = $null
    try {
        $p = [Diagnostics.Process]::Start($psi) # returns once the UAC prompt is answered
    } catch {
        $failure = Get-DaisyStartFailure $_.Exception
    }
    if ($null -ne $failure) {
        Write-DaisyJob $failure
    } else {
        if ($null -eq $p) { throw 'Windows started nothing' }
        Write-DaisyJob @{ state = 'running' }
        $p.WaitForExit()
        Write-DaisyJob @{ state = 'finished'; exit_code = $p.ExitCode }
        $succeeded = $p.ExitCode -eq 0
    }
} catch {
    $f = Get-DaisyStartFailure $_.Exception
    $f.state = 'error'
    try { Write-DaisyJob $f } catch {}
    $code = 1
}

# Not turned off after all: Replace Ubisoft Connect is still on, so the listener main.lua stopped comes back.
if ($Action -ceq 'restore' -and $ListenWatchPid -and -not $succeeded -and [IO.File]::Exists($Daemon)) {
    $listenArgs = @('listen', '--watch-pid', $ListenWatchPid)
    if ($ListenSteamId) { $listenArgs += @('--steam-id', $ListenSteamId) }
    try {
        Start-Process -FilePath $Daemon -ArgumentList $listenArgs `
            -WorkingDirectory ([IO.Path]::GetDirectoryName($Daemon)) -WindowStyle Hidden
    } catch {}
}
exit $code
