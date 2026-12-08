<#
.SYNOPSIS
  Installs the Daisy Millennium plugin into Steam (or removes it).

.DESCRIPTION
  Copies plugin.json, backend\ and .millennium\Dist\ to <Steam>\millennium\plugins\daisy, keeping the plugin's
  saved state (backend\data\) across reinstalls, and copies daisy-daemon.exe (and daisy-app.exe, the overlay, when it
  is built next to it) into the plugin's bin\, plus daisy.ico, the same layout as a release zip from package.ps1. The plugin prefers
  bin\daisy-daemon.exe; backend\daisy.json (daemon_path) is only a fallback for setups without one.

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
    # daisy-daemon.exe to copy into the plugin's bin\ (with daisy-app.exe from the same folder, if there).
    # Default: the repo's target\release, then target\debug build.
    [string]$DaemonPath,
    # Add "daisy" to Millennium's enabledPlugins (only while Steam is closed).
    [switch]$Enable,
    # Remove the plugin (and its entry in enabledPlugins).
    [switch]$Uninstall,
    # Skip `node build.mjs` (use an already built .millennium\Dist\index.js; it isn't committed).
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

$Bundle = Join-Path $Here '.millennium\Dist\index.js'
if (-not $NoBuild) {
    $node = Get-Command node -ErrorAction SilentlyContinue
    if ($node) { & $node.Source (Join-Path $Here 'build.mjs'); if ($LASTEXITCODE) { throw 'build failed' } }
    elseif (Test-Path $Bundle) { Write-Warning "node not found; installing the existing $Bundle" }
    else { throw 'node is needed to build .millennium\Dist\index.js (it is generated, not committed)' }
}
if (-not (Test-Path $Bundle)) { throw "No $Bundle; run without -NoBuild (needs node)." }

if (-not $DaemonPath) {
    $DaemonPath = @(
        (Join-Path $Repo 'target\release\daisy-daemon.exe'),
        (Join-Path $Repo 'target\debug\daisy-daemon.exe')
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if ($DaemonPath) { $DaemonPath = (Resolve-Path $DaemonPath).Path }
else { Write-Warning 'No daisy-daemon.exe found (cargo build -p daisy-daemon); the plugin will look in %DAISY_DAEMON%, %LOCALAPPDATA%\daisy and the Ubisoft launcher.' }
$AppPath = $null
if ($DaemonPath) {
    $AppPath = Join-Path (Split-Path $DaemonPath) 'daisy-app.exe'
    if (-not (Test-Path $AppPath)) {
        Write-Warning "No daisy-app.exe next to $DaemonPath (cargo build -p daisy-app); installing without the overlay UI."
        $AppPath = $null
    }
}

# Copy an executable that may be running (daisy-daemon / daisy-app during a game): a running .exe can't be
# overwritten but can be renamed, so the old one moves aside to <name>.old (removed by the next install or update).
function Copy-Executable([string]$From, [string]$To) {
    $old = "$To.old"
    if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }
    if (Test-Path $To) {
        try { Copy-Item $From $To -Force; return }
        catch { Move-Item $To $old -Force }
    }
    Copy-Item $From $To -Force
}

if ($PSCmdlet.ShouldProcess($Target, 'install')) {
    New-Item -ItemType Directory -Force (Join-Path $Target 'backend'), (Join-Path $Target '.millennium\Dist') | Out-Null
    Copy-Item (Join-Path $Here 'plugin.json') $Target -Force
    Get-ChildItem (Join-Path $Here 'backend') -File | Where-Object { $_.Name -ne 'daisy.json' } |
        Copy-Item -Destination (Join-Path $Target 'backend') -Force
    Copy-Item $Bundle (Join-Path $Target '.millennium\Dist') -Force
    if ($DaemonPath) {
        New-Item -ItemType Directory -Force (Join-Path $Target 'bin') | Out-Null
        Copy-Executable $DaemonPath (Join-Path $Target 'bin\daisy-daemon.exe')
        if ($AppPath) { Copy-Executable $AppPath (Join-Path $Target 'bin\daisy-app.exe') }
    }
    # daisy.ico at the plugin root, as in a release zip: a prebuilt one next to this script if present, else rendered
    # from the Mark #2 SVG the way package.ps1 does (needs Python), else left out.
    $Icon = Join-Path $Here 'daisy.ico'
    $IconTo = Join-Path $Target 'daisy.ico'
    if (Test-Path $Icon) { Copy-Item $Icon $IconTo -Force }
    else {
        $py = @('python', 'py') | ForEach-Object { Get-Command $_ -ErrorAction SilentlyContinue } | Select-Object -First 1
        if ($py) {
            & $py.Source (Join-Path $Here 'tools\make_icon.py') (Join-Path $Repo 'crates\daisy-app\assets\soft-2.svg') $IconTo
            if ($LASTEXITCODE) { Write-Warning 'make_icon.py failed; installing without daisy.ico' }
        } else { Write-Warning 'No daisy.ico and Python not found; installing without daisy.ico' }
    }
    Write-Host "Installed to $Target"
    if ($DaemonPath) { Write-Host "daisy-daemon: $DaemonPath -> bin\daisy-daemon.exe" }
    if ($AppPath) { Write-Host "daisy-app:    $AppPath -> bin\daisy-app.exe" }
}

if ($Enable) { Set-PluginEnabled $true }
else { Write-Host 'Next: enable "Daisy" in Steam > Millennium > Plugins (or rerun with -Enable while Steam is closed).' }
