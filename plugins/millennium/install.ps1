<#
.SYNOPSIS
  Installs the Daisy Millennium plugin into Steam (or removes it).

.DESCRIPTION
  Copies plugin.json, backend\ and .millennium\Dist\ to <Steam>\millennium\plugins\daisy, keeping the plugin's
  saved state (backend\data\) across reinstalls, and writes backend\daisy.json with the daisy-daemon path.

  Enabling: either toggle "Daisy" in Steam > Millennium > Plugins (recommended; Steam asks to reload), or pass
  -Enable while Steam is closed (Millennium rewrites config.json on exit, so editing it under a running Steam
  doesn't stick).

.EXAMPLE
  .\plugins\millennium\install.ps1                      # build, copy, point at target\release or target\debug
.EXAMPLE
  .\plugins\millennium\install.ps1 -Enable              # same, and enable it in Millennium's config (Steam closed)
.EXAMPLE
  .\plugins\millennium\install.ps1 -Uninstall
#>
[CmdletBinding(SupportsShouldProcess)]
param(
    # Steam's install directory. Default: HKCU\Software\Valve\Steam SteamPath.
    [string]$SteamDir,
    # daisy-daemon.exe to launch games with. Default: the repo's target\release, then target\debug build.
    [string]$DaemonPath,
    # Add "daisy" to Millennium's enabledPlugins (only while Steam is closed).
    [switch]$Enable,
    # Remove the plugin (and its entry in enabledPlugins).
    [switch]$Uninstall,
    # Skip `node build.mjs` (use the committed .millennium\Dist\index.js).
    [switch]$NoBuild
)

$ErrorActionPreference = 'Stop'
$PluginName = 'daisy'
$Here = $PSScriptRoot
$Repo = (Resolve-Path (Join-Path $Here '..\..')).Path

if (-not $SteamDir) {
    $SteamDir = (Get-ItemProperty 'HKCU:\Software\Valve\Steam' -ErrorAction SilentlyContinue).SteamPath
    if (-not $SteamDir) { $SteamDir = 'C:\Program Files (x86)\Steam' }
}
$SteamDir = $SteamDir -replace '/', '\'
$Millennium = Join-Path $SteamDir 'millennium'
if (-not (Test-Path $Millennium)) { throw "Millennium is not installed in $SteamDir (no millennium\ folder)." }
$Target = Join-Path $Millennium "plugins\$PluginName"
$ConfigPath = Join-Path $Millennium 'config\config.json'
$SteamRunning = [bool](Get-Process steam -ErrorAction SilentlyContinue)

# UTF-8 without BOM (Windows PowerShell 5.1's -Encoding utf8 adds one, which JSON parsers may reject).
function Write-Utf8([string]$Path, [string]$Text) { [IO.File]::WriteAllText($Path, $Text, [Text.UTF8Encoding]::new($false)) }

function Set-PluginEnabled([bool]$On) {
    if (-not (Test-Path $ConfigPath)) { Write-Warning "No $ConfigPath; enable Daisy in Steam > Millennium > Plugins."; return }
    if ($SteamRunning) {
        Write-Warning 'Steam is running: Millennium would overwrite config.json on exit. Toggle Daisy in Steam > Millennium > Plugins instead, or close Steam and rerun.'
        return
    }
    $cfg = Get-Content $ConfigPath -Raw | ConvertFrom-Json
    if (-not $cfg.plugins) { $cfg | Add-Member -NotePropertyName plugins -NotePropertyValue ([pscustomobject]@{ enabledPlugins = @() }) }
    $list = @($cfg.plugins.enabledPlugins | Where-Object { $_ -and $_ -ne $PluginName })
    if ($On) { $list += $PluginName }
    $cfg.plugins.enabledPlugins = $list
    if ($PSCmdlet.ShouldProcess($ConfigPath, "enabledPlugins = [$($list -join ', ')]")) {
        Copy-Item $ConfigPath "$ConfigPath.daisy-backup" -Force
        Write-Utf8 $ConfigPath ($cfg | ConvertTo-Json -Depth 20)
        Write-Host "enabledPlugins: [$($list -join ', ')] (backup: config.json.daisy-backup)"
    }
}

if ($Uninstall) {
    if ((Test-Path $Target) -and $PSCmdlet.ShouldProcess($Target, 'remove')) {
        Remove-Item $Target -Recurse -Force
        Write-Host "Removed $Target"
    }
    Set-PluginEnabled $false
    return
}

if (-not $NoBuild) {
    $node = Get-Command node -ErrorAction SilentlyContinue
    if ($node) { & $node.Source (Join-Path $Here 'build.mjs'); if ($LASTEXITCODE) { throw 'build failed' } }
    else { Write-Warning 'node not found; installing the committed .millennium\Dist\index.js' }
}

if (-not $DaemonPath) {
    $DaemonPath = @(
        (Join-Path $Repo 'target\release\daisy-daemon.exe'),
        (Join-Path $Repo 'target\debug\daisy-daemon.exe')
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if ($DaemonPath) { $DaemonPath = (Resolve-Path $DaemonPath).Path }
else { Write-Warning 'No daisy-daemon.exe found (cargo build -p daisy-daemon); the plugin will look in %DAISY_DAEMON%, %LOCALAPPDATA%\daisy and the Ubisoft launcher.' }

if ($PSCmdlet.ShouldProcess($Target, 'install')) {
    New-Item -ItemType Directory -Force (Join-Path $Target 'backend'), (Join-Path $Target '.millennium\Dist') | Out-Null
    Copy-Item (Join-Path $Here 'plugin.json') $Target -Force
    Get-ChildItem (Join-Path $Here 'backend') -File | Where-Object { $_.Name -ne 'daisy.json' } |
        Copy-Item -Destination (Join-Path $Target 'backend') -Force
    Copy-Item (Join-Path $Here '.millennium\Dist\index.js') (Join-Path $Target '.millennium\Dist') -Force
    if ($DaemonPath) {
        Write-Utf8 (Join-Path $Target 'backend\daisy.json') (@{ daemon_path = $DaemonPath } | ConvertTo-Json)
    }
    Write-Host "Installed to $Target"
    if ($DaemonPath) { Write-Host "daisy-daemon: $DaemonPath" }
}

if ($Enable) { Set-PluginEnabled $true }
else { Write-Host 'Next: enable "Daisy" in Steam > Millennium > Plugins (or rerun with -Enable while Steam is closed).' }
