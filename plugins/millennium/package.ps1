<#
.SYNOPSIS
  Builds the Daisy release zip for a GitHub Release of spiiritual/daisy.

.DESCRIPTION
  Builds daisy-daemon and daisy-app (cargo --release) and .millennium\Dist\index.js (node build.mjs), then writes

    dist\daisy-v<version>.zip          the plugin folder, ready to unzip into <Steam>\millennium\plugins\daisy:
                                         plugin.json, .millennium\Dist\index.js, backend\ (without backend\data\,
                                         backend\daisy.json or temp files), bin\daisy-daemon.exe, bin\daisy-app.exe,
                                         daisy.ico (Mark #2, when Python is available)
    dist\daisy-v<version>.zip.sha256   "<sha256>  daisy-v<version>.zip"

  <version> is plugin.json's. Upload both files to a GitHub Release tagged v<version>: installed plugins find it with
  their background self-updater (backend\updater.ps1), which only installs a zip whose SHA256 matches.

.EXAMPLE
  .\plugins\millennium\package.ps1
.EXAMPLE
  .\plugins\millennium\package.ps1 -SkipBuild        # package what is already built (target\release, Dist)
#>
[CmdletBinding()]
param(
    # Don't run cargo / node; package the existing target\release executables and .millennium\Dist\index.js.
    [switch]$SkipBuild,
    # Where to write the zip and its .sha256. Default: plugins\millennium\dist.
    [string]$OutDir,
    # The executables to package. Default: <repo>\target\release\daisy-daemon.exe / daisy-app.exe.
    [string]$DaemonExe,
    [string]$AppExe,
    # Leave daisy.ico out (no Python needed).
    [switch]$NoIcon
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$Here = $PSScriptRoot
$Repo = (Resolve-Path (Join-Path $Here '..\..')).Path
if (-not $OutDir) { $OutDir = Join-Path $Here 'dist' }

$manifest = Get-Content -LiteralPath (Join-Path $Here 'plugin.json') -Raw | ConvertFrom-Json
$version = [string]$manifest.version
if ($version -cnotmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') { throw "plugin.json's version '$version' isn't X.Y.Z" }
if ($manifest.name -cne 'daisy') { throw "plugin.json's name is '$($manifest.name)', not 'daisy'" }
$zipName = "daisy-v$version.zip"

if (-not $SkipBuild) {
    Write-Host "Building daisy-daemon and daisy-app (release)..."
    Push-Location $Repo
    try {
        & cargo build --release -j 4 -p daisy-daemon -p daisy-app
        if ($LASTEXITCODE) { throw "cargo build failed ($LASTEXITCODE)" }
    } finally { Pop-Location }
    $node = Get-Command node -ErrorAction SilentlyContinue
    if (-not $node) { throw 'node is needed to build .millennium\Dist\index.js (or pass -SkipBuild)' }
    & $node.Source (Join-Path $Here 'build.mjs')
    if ($LASTEXITCODE) { throw 'node build.mjs failed' }
}

if (-not $DaemonExe) { $DaemonExe = Join-Path $Repo 'target\release\daisy-daemon.exe' }
if (-not $AppExe) { $AppExe = Join-Path $Repo 'target\release\daisy-app.exe' }
foreach ($f in $DaemonExe, $AppExe, (Join-Path $Here '.millennium\Dist\index.js')) {
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { throw "missing $f (build it, or run without -SkipBuild)" }
}

# Stage the plugin folder exactly as it is installed.
$stage = Join-Path ([IO.Path]::GetTempPath()) ('daisy-package-' + [guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Force (Join-Path $stage 'backend'), (Join-Path $stage 'bin'), (Join-Path $stage '.millennium\Dist') | Out-Null
    Copy-Item -LiteralPath (Join-Path $Here 'plugin.json') -Destination $stage
    Copy-Item -LiteralPath (Join-Path $Here '.millennium\Dist\index.js') -Destination (Join-Path $stage '.millennium\Dist')
    $backend = Join-Path $Here 'backend'
    # backend\ without the user's data (data\), the per-machine daemon path (daisy.json) and anything temporary.
    $skip = '\.(tmp|part|old|bak|log|err)$|~$'
    Get-ChildItem -LiteralPath $backend -Recurse -File -Force | ForEach-Object {
        $rel = $_.FullName.Substring($backend.Length + 1)
        $lower = $rel.ToLowerInvariant()
        if ($lower -eq 'daisy.json' -or $lower.StartsWith('data\') -or $lower -match $skip -or $lower -match '(^|\\)__pycache__\\') { return }
        $dest = Join-Path (Join-Path $stage 'backend') $rel
        New-Item -ItemType Directory -Force (Split-Path $dest) | Out-Null
        Copy-Item -LiteralPath $_.FullName -Destination $dest
    }
    Copy-Item -LiteralPath $DaemonExe -Destination (Join-Path $stage 'bin\daisy-daemon.exe')
    Copy-Item -LiteralPath $AppExe -Destination (Join-Path $stage 'bin\daisy-app.exe')

    if (-not $NoIcon) {
        $py = @('python', 'py') | ForEach-Object { Get-Command $_ -ErrorAction SilentlyContinue } | Select-Object -First 1
        if ($py) {
            & $py.Source (Join-Path $Here 'tools\make_icon.py') (Join-Path $Repo 'crates\daisy-app\assets\soft-2.svg') (Join-Path $stage 'daisy.ico')
            if ($LASTEXITCODE) { Write-Warning 'make_icon.py failed; packaging without daisy.ico' }
        } else {
            Write-Warning 'Python not found; packaging without daisy.ico'
        }
    }

    # The zip, with / separators and the plugin folder's contents at its root.
    New-Item -ItemType Directory -Force $OutDir | Out-Null
    $zipPath = Join-Path (Resolve-Path $OutDir).Path $zipName
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::Open($zipPath, [IO.Compression.ZipArchiveMode]::Create)
    try {
        $root = $stage.TrimEnd('\') + '\'
        Get-ChildItem -LiteralPath $stage -Recurse -File -Force | Sort-Object FullName | ForEach-Object {
            $entry = $_.FullName.Substring($root.Length) -replace '\\', '/'
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $_.FullName, $entry, [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally { $zip.Dispose() }

    $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$zipPath.sha256", "$hash  $zipName`n", (New-Object Text.UTF8Encoding($false)))

    Write-Host "Wrote $zipPath"
    Write-Host "      $zipPath.sha256 ($hash)"
    Write-Host "Next: create a GitHub Release of spiiritual/daisy tagged v$version and upload both files."
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
