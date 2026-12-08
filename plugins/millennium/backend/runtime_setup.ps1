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
#>
[CmdletBinding()]
param(
    [string]$Daemon,
    [ValidateSet('enable', 'restore')][string]$Action = 'enable',
    [string]$JobFile,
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
    try {
        $p = [Diagnostics.Process]::Start($psi) # returns once the UAC prompt is answered
    } catch {
        Write-DaisyJob (Get-DaisyStartFailure $_.Exception)
        exit 0
    }
    if ($null -eq $p) { throw 'Windows started nothing' }
    Write-DaisyJob @{ state = 'running' }
    $p.WaitForExit()
    Write-DaisyJob @{ state = 'finished'; exit_code = $p.ExitCode }
} catch {
    $f = Get-DaisyStartFailure $_.Exception
    $f.state = 'error'
    try { Write-DaisyJob $f } catch {}
    exit 1
}
