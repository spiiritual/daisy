<#
.SYNOPSIS
  Installs (or removes) Daisy, the Millennium plugin for Steam, from its GitHub release.

.DESCRIPTION
  irm https://raw.githubusercontent.com/spiiritual/daisy/main/install.ps1 | iex

  Downloads the latest release of spiiritual/daisy (only from github.com/spiiritual/daisy over HTTPS, redirects only
  to GitHub's asset hosts), checks its SHA256 against the release's .sha256 file, unpacks it (refusing the whole zip
  on any unsafe entry) and moves it into <Steam>\millennium\plugins\daisy. A reinstall or upgrade keeps backend\data\
  (Daisy's saved state) and backend\daisy.json; a running daisy-daemon.exe is renamed aside, and on any failure every
  file is put back. With Steam closed it also enables Daisy in Millennium's config; with Steam running it says what to
  click instead (Millennium rewrites its config when Steam exits).

  With arguments (or as a file):
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/spiiritual/daisy/main/install.ps1))) -Uninstall
    .\install.ps1 -Version 0.2.0

  Nothing here needs administrator rights. Plain ASCII on purpose: Windows PowerShell 5.1 reads a BOM-less file as
  the ANSI code page.
#>
[CmdletBinding()]
param(
    # Install this release (X.Y.Z) instead of the latest.
    [string]$Version,
    # Remove Daisy (stopping its listener first).
    [switch]$Uninstall,
    # With -Uninstall: remove the plugin even while Replace Ubisoft Connect is on, or when that can't be checked.
    [switch]$Force,
    # Steam's folder. Default: HKCU\Software\Valve\Steam SteamPath, then Program Files (x86)\Steam.
    [string]$SteamDir
)

# Everything runs in this script block, so nothing (functions, $ErrorActionPreference, strict mode) leaks into the
# session of someone who piped the script to iex, and `exit` is only used when run as a file.
& {
param([string]$Version, [bool]$Uninstall, [bool]$Force, [string]$SteamDir, [bool]$AsFile)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$ProgressPreference = 'SilentlyContinue'

$UpdateRepo = 'spiiritual/daisy'
$ApiRoot = "https://api.github.com/repos/$UpdateRepo"
$PluginName = 'daisy'
$MaxApiBytes = 2MB
$MaxShaBytes = 4KB
$MaxZipBytes = 300MB
$MaxEntries = 5000
$MaxUnpackedBytes = 1GB
# Tests only: a local stand-in for the GitHub API (downloads must then come from the same origin) and a stand-in
# Steam folder, honoured only with DAISY_INSTALLER_TEST=1.
$TestApiUrl = $null
if ($env:DAISY_INSTALLER_TEST -ceq '1') {
    if ($env:DAISY_INSTALLER_TEST_API) { $TestApiUrl = $env:DAISY_INSTALLER_TEST_API; $ApiRoot = $TestApiUrl.TrimEnd('/') }
    if (-not $SteamDir -and $env:DAISY_INSTALLER_TEST_STEAM) { $SteamDir = $env:DAISY_INSTALLER_TEST_STEAM }
}

# ---- Shared with plugins\millennium\backend\updater.ps1 (a test keeps these copies identical) ----------------------

# [major, minor, patch] of a strict "X.Y.Z" or "vX.Y.Z" (no leading zeros, no pre-release / build suffix), else $null.
function ConvertTo-DaisyVersion([string]$Text) {
    if ($Text -cmatch '^v?(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$') {
        return , @([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])
    }
    return $null
}

function Get-DaisyUri([string]$Url) {
    $u = $null
    if ([Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$u)) { return $u }
    return $null
}

function Test-DaisySameOrigin([Uri]$U) {
    $t = Get-DaisyUri $TestApiUrl
    return $null -ne $t -and $U.Scheme -eq $t.Scheme -and $U.Host -eq $t.Host -and $U.Port -eq $t.Port
}

# A release asset's browser_download_url: https://github.com/spiiritual/daisy/releases/download/... GitHub never
# percent-encodes these, so any % is refused (no %2e%2e or %2f tricks past the path prefix check).
function Test-DaisyAssetUrl([string]$Url) {
    $u = Get-DaisyUri $Url
    if ($null -eq $u -or $u.UserInfo -or $Url.Contains('%') -or $u.AbsolutePath.Contains('%')) { return $false }
    if ($TestApiUrl) { return (Test-DaisySameOrigin $u) }
    return $u.Scheme -eq 'https' -and $u.Host -eq 'github.com' -and $u.IsDefaultPort -and
        $u.AbsolutePath.StartsWith("/$UpdateRepo/releases/download/", [StringComparison]::Ordinal)
}

# Where GitHub may redirect a download: github.com or its release-asset CDN hosts, HTTPS on the default port only.
$RedirectHosts = @('github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com')
function Test-DaisyRedirectUrl([string]$Url) {
    $u = Get-DaisyUri $Url
    if ($null -eq $u -or $u.UserInfo) { return $false }
    if ($TestApiUrl) { return (Test-DaisySameOrigin $u) }
    return $u.Scheme -eq 'https' -and $u.IsDefaultPort -and $RedirectHosts -contains $u.Host.ToLowerInvariant()
}

# $Task's result, waiting at most $TimeoutSec and never past $Token's cancellation (the download's deadline), even if
# the task itself ignores the token. Throws "timed out <what>" / "<what> failed: <innermost error>".
function Wait-DaisyTask($Task, [int]$TimeoutSec, [Threading.CancellationToken]$Token, [string]$What) {
    try {
        if (-not $Task.Wait($TimeoutSec * 1000, $Token)) { throw (New-Object TimeoutException) }
    } catch {
        $e = $_.Exception
        while ($null -ne $e.InnerException) { $e = $e.InnerException }  # MethodInvocation / Aggregate wrappers
        if ($e -is [OperationCanceledException] -or $e -is [TimeoutException]) { throw "timed out $What" }
        throw "$What failed: $($e.Message)"
    }
    return $Task.Result
}

# GET $Url into $OutFile (at most $MaxBytes), following up to 5 redirects, each checked with Test-DaisyRedirectUrl
# ($FirstUrlOk checks the first). Throws "HTTP <code>" for an error status. Each step (the response headers, every
# read of the body) must make progress within $TimeoutSec, and the whole download must end within $DeadlineSec, so a
# stalled or trickling server can't hold the updater forever.
function Invoke-DaisyGet {
    param([string]$Url, [string]$OutFile, [long]$MaxBytes, [int]$TimeoutSec, [int]$DeadlineSec, [scriptblock]$FirstUrlOk, [string]$Accept)
    Add-Type -AssemblyName System.Net.Http
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    if ($DeadlineSec -le 0) { $DeadlineSec = $TimeoutSec }
    $cts = New-Object Threading.CancellationTokenSource
    $cts.CancelAfter([TimeSpan]::FromSeconds($DeadlineSec))
    $handler = New-Object System.Net.Http.HttpClientHandler
    $handler.AllowAutoRedirect = $false
    $handler.UseCookies = $false
    $client = New-Object System.Net.Http.HttpClient($handler)
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    [void]$client.DefaultRequestHeaders.UserAgent.TryParseAdd('daisy-installer')
    try {
        $next = $Url
        for ($hop = 0; $hop -le 5; $hop++) {
            $allowed = if ($hop -eq 0) { [bool](& $FirstUrlOk $next) } else { Test-DaisyRedirectUrl $next }
            if (-not $allowed) { throw "refusing to download from $next" }
            $req = New-Object System.Net.Http.HttpRequestMessage([System.Net.Http.HttpMethod]::Get, $next)
            if ($Accept) { [void]$req.Headers.TryAddWithoutValidation('Accept', $Accept) }
            $resp = Wait-DaisyTask ($client.SendAsync($req, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead, $cts.Token)) $TimeoutSec $cts.Token "requesting $next"
            try {
                $code = [int]$resp.StatusCode
                if ($code -in 301, 302, 303, 307, 308) {
                    $loc = $resp.Headers.Location
                    if ($null -eq $loc) { throw "HTTP $code without a Location" }
                    if (-not $loc.IsAbsoluteUri) { $loc = New-Object Uri((New-Object Uri($next)), $loc) }
                    $next = $loc.AbsoluteUri
                    continue
                }
                if ($code -ne 200) { throw "HTTP $code from $next" }
                $len = $resp.Content.Headers.ContentLength
                if ($null -ne $len -and $len -gt $MaxBytes) { throw "$next is too large ($len bytes)" }
                $in = Wait-DaisyTask ($resp.Content.ReadAsStreamAsync()) $TimeoutSec $cts.Token "reading $next"
                try { $in.ReadTimeout = $TimeoutSec * 1000 } catch {}
                $out = [IO.File]::Open($OutFile, [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::None)
                try {
                    $buf = New-Object byte[] 65536
                    $total = 0L
                    while ($true) {
                        # A read that times out is abandoned; disposing the stream (below) aborts it.
                        $n = [int](Wait-DaisyTask ($in.ReadAsync($buf, 0, $buf.Length, $cts.Token)) $TimeoutSec $cts.Token "downloading $next")
                        if ($n -le 0) { break }
                        $total += $n
                        if ($total -gt $MaxBytes) { throw "$next is too large (over $MaxBytes bytes)" }
                        $out.Write($buf, 0, $n)
                    }
                } finally {
                    $out.Dispose()
                    $in.Dispose()
                }
                return
            } finally {
                $resp.Dispose()
            }
        }
        throw "too many redirects from $Url"
    } finally {
        $client.Dispose()
        $cts.Dispose()
    }
}

# The SHA256 (hex) in a "<hex>  <file name>" (or bare "<hex>") .sha256 file; the name, when given, must be $ZipName.
function Read-DaisySha256([string]$ShaFile, [string]$ZipName) {
    $line = @([IO.File]::ReadAllLines($ShaFile) | Where-Object { $_.Trim() -ne '' }) | Select-Object -First 1
    if ($null -eq $line -or $line -notmatch '^\s*([0-9a-fA-F]{64})(?:\s+\*?(\S.*?))?\s*$') { throw "$ZipName.sha256 isn't a SHA256 checksum file" }
    $hex = $Matches[1]
    if ($Matches.Count -gt 2 -and $Matches[2] -and $Matches[2] -cne $ZipName) { throw "$ZipName.sha256 is for '$($Matches[2])'" }
    return $hex.ToUpperInvariant()
}

# Whether a path relative to the plugin folder (with \) is the user's and never replaced.
function Test-DaisyProtectedPath([string]$Rel) {
    $lower = $Rel.ToLowerInvariant()
    return $lower -eq 'backend\data' -or $lower.StartsWith('backend\data\') -or $lower -eq 'backend\daisy.json'
}

# Whether a zip entry name (with /) may be extracted: relative, no ./.. segment, no drive letter or Windows-reserved
# character, no ~ (an 8.3 short name such as DAISY~1.JSO could alias a protected file), no device name (CON, NUL,
# COM1, LPT1.txt, ...), no segment ending in a dot or space, and nothing that is the user's (backend/data/,
# backend/daisy.json).
function Test-DaisyZipEntryName([string]$Name) {
    if ([string]::IsNullOrEmpty($Name) -or $Name.StartsWith('/') -or $Name -match '[\\:*?"<>|~]' -or $Name -match '[\x00-\x1f]') { return $false }
    foreach ($part in ($Name.TrimEnd('/') -split '/')) {
        if ($part -eq '' -or $part -eq '.' -or $part -eq '..' -or $part -match '[. ]$') { return $false }
        $stem = ($part -split '\.')[0].TrimEnd(' ')
        if ($stem -match '^(con|prn|aux|nul|com[0-9]|lpt[0-9]|conin\$|conout\$)$') { return $false }
    }
    return -not (Test-DaisyProtectedPath ($Name.TrimEnd('/') -replace '/', '\'))
}

# Extract $Zip into $Dest (which must be empty / new), refusing the whole zip if any entry is unsafe.
function Expand-DaisyZip([string]$Zip, [string]$Dest) {
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $root = [IO.Path]::GetFullPath($Dest).TrimEnd('\') + '\'
    $archive = [IO.Compression.ZipFile]::OpenRead($Zip)
    try {
        if ($archive.Entries.Count -gt $MaxEntries) { throw 'the release zip has too many entries' }
        # Check every name before writing anything.
        $total = 0L
        foreach ($e in $archive.Entries) {
            $name = $e.FullName -replace '\\', '/'
            if (-not (Test-DaisyZipEntryName $name)) { throw "unsafe path in the release zip: '$($e.FullName)'" }
            $target = [IO.Path]::GetFullPath([IO.Path]::Combine($root, ($name -replace '/', '\')))
            if (-not ($target + '\').StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) { throw "unsafe path in the release zip: '$($e.FullName)'" }
            $total += $e.Length
            if ($total -gt $MaxUnpackedBytes) { throw 'the release zip is too large unpacked' }
        }
        [void][IO.Directory]::CreateDirectory($root)
        foreach ($e in $archive.Entries) {
            $name = $e.FullName -replace '\\', '/'
            if ($name.EndsWith('/')) { continue }
            $target = [IO.Path]::GetFullPath([IO.Path]::Combine($root, ($name -replace '/', '\')))
            [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($target))
            [IO.Compression.ZipFileExtensions]::ExtractToFile($e, $target, $false)
        }
    } finally {
        $archive.Dispose()
    }
}

# Move every file of $Staging into $Dir (plugin.json last). All or nothing: on any failure the files already moved
# are taken out again and the originals put back.
function Install-DaisyFiles([string]$Staging, [string]$Dir) {
    $root = [IO.Path]::GetFullPath($Staging).TrimEnd('\') + '\'
    $rels = @(Get-ChildItem -LiteralPath $Staging -Recurse -File -Force | ForEach-Object { $_.FullName.Substring($root.Length) })
    $rels = @($rels | Where-Object { $_ -ne 'plugin.json' }) + @($rels | Where-Object { $_ -eq 'plugin.json' })
    $done = New-Object System.Collections.ArrayList
    try {
        foreach ($rel in $rels) {
            if (Test-DaisyProtectedPath $rel) { throw "refusing to replace $rel" }
            $src = Join-Path $root $rel
            $dest = Join-Path $Dir $rel
            [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest))
            $old = $null
            if (Test-Path -LiteralPath $dest) {
                $old = "$dest.old"
                if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
                if (Test-Path -LiteralPath $old) { $old = "$dest.$([guid]::NewGuid().ToString('N')).old" }
                [IO.File]::Move($dest, $old) # a running .exe may be renamed (not overwritten)
            }
            $entry = @{ Dest = $dest; Old = $old }
            [void]$done.Add($entry)
            [IO.File]::Copy($src, $dest, $false)
        }
    } catch {
        $err = $_
        for ($i = $done.Count - 1; $i -ge 0; $i--) {
            $e = $done[$i]
            try {
                if (Test-Path -LiteralPath $e.Dest) { Remove-Item -LiteralPath $e.Dest -Force }
                if ($e.Old) { [IO.File]::Move($e.Old, $e.Dest) }
            } catch {
                "rollback: could not restore $($e.Dest): $($_.Exception.Message)"
            }
        }
        throw $err
    }
    foreach ($e in $done) {
        if ($e.Old) { Remove-Item -LiteralPath $e.Old -Force -ErrorAction SilentlyContinue } # a running .exe's stays
    }
}

# Tidy the .old files of an earlier update or install, outside backend\data\. "<file>.old" (or
# "<file>.<guid>.old") next to its <file> is a leftover (its .exe was running then): removed. Without its <file> it is
# all that's left of a swap interrupted between moving the old copy aside and copying the new one: put back.
function Remove-DaisyLeftovers([string]$Dir) {
    $root = $Dir.TrimEnd('\') + '\'
    $olds = @(Get-ChildItem -LiteralPath $Dir -Recurse -File -Force -Filter '*.old' -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '\.old$' -and -not (Test-DaisyProtectedPath $_.FullName.Substring($root.Length)) })
    foreach ($f in $olds) {
        $target = $f.FullName -replace '(\.[0-9a-f]{32})?\.old$', ''
        try {
            if (Test-Path -LiteralPath $target) {
                Remove-Item -LiteralPath $f.FullName -Force
            } else {
                [IO.File]::Move($f.FullName, $target)
            }
        } catch {}
    }
}

function Get-DaisyProp($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $p = $Object.PSObject.Properties[$Name]
    if ($null -eq $p) { return $null }
    return $p.Value
}

# ---- The installer's own -------------------------------------------------------------------------------------------

function Write-DaisyStep([string]$Text) { Write-Host "  $Text" }
function Write-DaisyDone([string]$Text) { Write-Host $Text -ForegroundColor Green }
function Write-DaisyNote([string]$Text) { Write-Host $Text -ForegroundColor Yellow }

# Steam's folder: the one given, else the registry's SteamPath, else the usual place; $null when there is none.
function Find-DaisySteam([string]$Given) {
    if ($Given) { return [IO.Path]::GetFullPath($Given).TrimEnd('\') }
    $candidates = @()
    try { $candidates += [string](Get-ItemProperty 'HKCU:\Software\Valve\Steam' -ErrorAction Stop).SteamPath } catch {}
    if (${env:ProgramFiles(x86)}) { $candidates += (Join-Path ${env:ProgramFiles(x86)} 'Steam') }
    $candidates += 'C:\Program Files (x86)\Steam'
    foreach ($c in $candidates) {
        if (-not $c) { continue }
        $c = [IO.Path]::GetFullPath(($c -replace '/', '\')).TrimEnd('\')
        if (Test-Path -LiteralPath (Join-Path $c 'steam.exe') -PathType Leaf) { return $c }
    }
    return $null
}

# Whether Millennium is installed in $Steam: its millennium\ folder and its DLL (millennium\lib\ in current
# versions, Steam's own folder in older ones).
function Test-DaisyMillennium([string]$Steam) {
    if (-not (Test-Path -LiteralPath (Join-Path $Steam 'millennium') -PathType Container)) { return $false }
    foreach ($dll in 'millennium\lib\millennium.dll', 'millennium.dll') {
        if (Test-Path -LiteralPath (Join-Path $Steam $dll) -PathType Leaf) { return $true }
    }
    return $false
}

# Whether the steam.exe in $Steam is running (another Steam folder's doesn't count).
function Test-DaisySteamRunning([string]$Steam) {
    $exe = [IO.Path]::GetFullPath((Join-Path $Steam 'steam.exe'))
    foreach ($p in @(Get-Process -Name steam -ErrorAction SilentlyContinue)) {
        try {
            if ($p.Path -and [string]::Equals([IO.Path]::GetFullPath($p.Path), $exe, [StringComparison]::OrdinalIgnoreCase)) { return $true }
        } catch {}
    }
    return $false
}

# The processes running an .exe from inside $Dir (a game session's daisy-daemon, the overlay).
function Get-DaisyProcessesIn([string]$Dir) {
    $root = [IO.Path]::GetFullPath($Dir).TrimEnd('\') + '\'
    @(Get-Process -ErrorAction SilentlyContinue | Where-Object {
        try { $_.Path -and $_.Path.StartsWith($root, [StringComparison]::OrdinalIgnoreCase) } catch { $false }
    })
}

# Run $Exe with fixed $Arguments (hidden), waiting at most $TimeoutMs: its stdout, or $null if it didn't finish.
function Invoke-DaisyDaemon([string]$Exe, [string]$Arguments, [int]$TimeoutMs) {
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = [IO.Path]::GetDirectoryName($Exe)
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $p = [Diagnostics.Process]::Start($psi)
    $out = $p.StandardOutput.ReadToEndAsync()
    if (-not $p.WaitForExit($TimeoutMs)) { return $null }
    return $out.Result
}

# Whether Replace Ubisoft Connect is on, by `daisy-daemon setup --status --json` (read-only); $null if unknown.
function Get-DaisyRuntimeActive([string]$Daemon) {
    try {
        $out = Invoke-DaisyDaemon $Daemon 'setup --status --json' 20000
        $line = @(([string]$out) -split "`r?`n" | Where-Object { $_.TrimStart().StartsWith('{') }) | Select-Object -Last 1
        if (-not $line) { return $null }
        $data = $line | ConvertFrom-Json
        if ((Get-DaisyProp $data 'ok') -ne $true) { return $null }
        return (Get-DaisyProp (Get-DaisyProp $data 'status') 'active') -eq $true
    } catch {
        return $null
    }
}

# Millennium's config.json (plugins.enabledPlugins): $true = enabled, $false = not, $null = no readable config.
function Get-DaisyEnabled([string]$ConfigPath) {
    try {
        $cfg = [IO.File]::ReadAllText($ConfigPath) | ConvertFrom-Json
        return @(Get-DaisyProp (Get-DaisyProp $cfg 'plugins') 'enabledPlugins') -contains $PluginName
    } catch {
        return $null
    }
}

# Add Daisy to (or take it out of) enabledPlugins, keeping everything else; a backup goes next to it first. Only while
# Steam is closed: Millennium writes the file back when Steam exits. Returns whether it was written.
function Set-DaisyEnabled([string]$ConfigPath, [bool]$On) {
    if (-not (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) { return $false }
    $cfg = [IO.File]::ReadAllText($ConfigPath) | ConvertFrom-Json
    if ($null -eq $cfg) { return $false }
    $plugins = Get-DaisyProp $cfg 'plugins'
    if ($null -eq $plugins) {
        $plugins = New-Object psobject
        $cfg | Add-Member -NotePropertyName plugins -NotePropertyValue $plugins
    }
    $list = @(@(Get-DaisyProp $plugins 'enabledPlugins') | Where-Object { $_ -and $_ -cne $PluginName })
    if ($On) { $list += $PluginName }
    if ($null -eq $plugins.PSObject.Properties['enabledPlugins']) {
        $plugins | Add-Member -NotePropertyName enabledPlugins -NotePropertyValue $list
    } else {
        $plugins.enabledPlugins = $list
    }
    Copy-Item -LiteralPath $ConfigPath -Destination "$ConfigPath.daisy-backup" -Force
    $tmp = "$ConfigPath.daisy-tmp"
    [IO.File]::WriteAllText($tmp, ($cfg | ConvertTo-Json -Depth 32), (New-Object Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $ConfigPath -Force
    return $true
}

function Install-Daisy([string]$Steam, [string]$Version) {
    $millennium = Join-Path $Steam 'millennium'
    $target = Join-Path $millennium "plugins\$PluginName"
    $config = Join-Path $millennium 'config\config.json'
    $work = Join-Path ([IO.Path]::GetTempPath()) ('daisy-install-' + [guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($work)
    try {
        $releaseUrl = if ($Version) { "$ApiRoot/releases/tags/v$Version" } else { "$ApiRoot/releases/latest" }
        Write-DaisyStep "Looking up $(if ($Version) { "Daisy v$Version" } else { 'the latest Daisy release' })..."
        $releaseFile = Join-Path $work 'release.json'
        try {
            Invoke-DaisyGet -Url $releaseUrl -OutFile $releaseFile -MaxBytes $MaxApiBytes -TimeoutSec 15 -DeadlineSec 45 -FirstUrlOk { $true } -Accept 'application/vnd.github+json'
        } catch {
            if ($_.Exception.Message -like 'HTTP 404 *') {
                throw $(if ($Version) { "there is no Daisy release v$Version" } else { 'no Daisy release has been published yet' })
            }
            throw
        }
        $release = [IO.File]::ReadAllText($releaseFile) | ConvertFrom-Json
        $tag = [string](Get-DaisyProp $release 'tag_name')
        $parsed = ConvertTo-DaisyVersion $tag
        if ($null -eq $parsed) { throw "the release's tag '$tag' isn't vX.Y.Z" }
        $ver = $parsed -join '.'
        if ($Version -and $ver -cne $Version) { throw "asked for v$Version, GitHub answered v$ver" }
        if (Get-DaisyProp $release 'draft') { throw "v$ver is a draft" }

        # package.ps1 names it daisy-v<version>.zip; a -windows-x64 name is taken first when a release has one.
        $assets = @(Get-DaisyProp $release 'assets')
        $zipName = $null; $zipAsset = $null; $shaAsset = $null
        foreach ($name in "daisy-v$ver-windows-x64.zip", "daisy-v$ver.zip") {
            $z = @($assets | Where-Object { [string](Get-DaisyProp $_ 'name') -ceq $name }) | Select-Object -First 1
            $s = @($assets | Where-Object { [string](Get-DaisyProp $_ 'name') -ceq "$name.sha256" }) | Select-Object -First 1
            if ($null -ne $z -and $null -ne $s) { $zipName = $name; $zipAsset = $z; $shaAsset = $s; break }
        }
        if (-not $zipName) { throw "release v$ver has no daisy-v$ver(-windows-x64).zip with its .sha256" }
        $zipUrl = [string](Get-DaisyProp $zipAsset 'browser_download_url')
        $shaUrl = [string](Get-DaisyProp $shaAsset 'browser_download_url')
        foreach ($u in $zipUrl, $shaUrl) {
            if (-not (Test-DaisyAssetUrl $u)) { throw "refusing a release asset that isn't on github.com/$UpdateRepo over HTTPS: $u" }
        }

        Write-DaisyStep "Downloading $zipName..."
        $zipFile = Join-Path $work $zipName
        $shaFile = Join-Path $work "$zipName.sha256"
        Invoke-DaisyGet -Url $shaUrl -OutFile $shaFile -MaxBytes $MaxShaBytes -TimeoutSec 30 -DeadlineSec 60 -FirstUrlOk { param($u) Test-DaisyAssetUrl $u }
        Invoke-DaisyGet -Url $zipUrl -OutFile $zipFile -MaxBytes $MaxZipBytes -TimeoutSec 60 -DeadlineSec 1800 -FirstUrlOk { param($u) Test-DaisyAssetUrl $u }
        $expected = Read-DaisySha256 $shaFile $zipName
        $actual = (Get-FileHash -LiteralPath $zipFile -Algorithm SHA256).Hash.ToUpperInvariant()
        if ($actual -cne $expected) { throw "checksum mismatch for ${zipName}: expected $expected, got $actual. Nothing was installed." }
        Write-DaisyStep "SHA256 verified ($actual)"

        $staging = Join-Path $work 'staging'
        Expand-DaisyZip $zipFile $staging
        $manifestFile = Join-Path $staging 'plugin.json'
        if (-not (Test-Path -LiteralPath $manifestFile)) { throw "$zipName has no plugin.json" }
        $manifest = [IO.File]::ReadAllText($manifestFile) | ConvertFrom-Json
        if ([string](Get-DaisyProp $manifest 'name') -cne $PluginName -or [string](Get-DaisyProp $manifest 'version') -cne $ver) {
            throw "$zipName's plugin.json isn't Daisy v$ver"
        }

        $from = $null
        if (Test-Path -LiteralPath $target) { Remove-DaisyLeftovers $target } # (first: it may put plugin.json back)
        if (Test-Path -LiteralPath (Join-Path $target 'plugin.json')) {
            try { $from = [string](Get-DaisyProp ([IO.File]::ReadAllText((Join-Path $target 'plugin.json')) | ConvertFrom-Json) 'version') } catch {}
        }
        Write-DaisyStep "Installing into $target..."
        [void][IO.Directory]::CreateDirectory($target)
        Install-DaisyFiles $staging $target | ForEach-Object { Write-DaisyNote $_ }
        return @{ Version = $ver; From = $from; Target = $target; Config = $config }
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Uninstall-Daisy([string]$Steam, [bool]$Force) {
    $target = Join-Path $Steam "millennium\plugins\$PluginName"
    $config = Join-Path $Steam 'millennium\config\config.json'
    if (-not (Test-Path -LiteralPath $target)) {
        Write-DaisyDone "Daisy isn't installed in $Steam; nothing to remove."
        return
    }
    $daemon = Join-Path $target 'bin\daisy-daemon.exe'
    $hasDaemon = Test-Path -LiteralPath $daemon -PathType Leaf
    if (-not $Force) {
        # Unknown (no daisy-daemon, no answer, an error) counts as on: removing Daisy while it is on leaves Ubisoft
        # games pointing at a launcher that is gone.
        $active = if ($hasDaemon) { Get-DaisyRuntimeActive $daemon } else { $null }
        if ($active -eq $true) {
            throw ('Replace Ubisoft Connect is still ON, so Ubisoft games still start through Daisy. Turn it off first ' +
                '(Steam > Millennium > Plugins > Daisy > Replace Ubisoft Connect), then run this again. ' +
                '(-Force removes the plugin anyway.) Nothing was removed.')
        }
        if ($null -eq $active) {
            $why = if ($hasDaemon) { "daisy-daemon didn't say" } else { "$daemon is missing" }
            throw ("Couldn't tell whether Replace Ubisoft Connect is on ($why). If it is on, Ubisoft games stop " +
                'starting once Daisy is gone. If you are sure it is OFF, run this again with -Force. Nothing was removed.')
        }
    }
    if ($hasDaemon) {
        Write-DaisyStep 'Stopping the Daisy listener...'
        try { [void](Invoke-DaisyDaemon $daemon 'listen --stop' 5000) } catch {}
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while (@(Get-DaisyProcessesIn $target).Count -gt 0 -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    $busy = @(Get-DaisyProcessesIn $target)
    if ($busy.Count -gt 0) {
        throw ("Daisy is still running ($((@($busy | ForEach-Object { "$($_.ProcessName) $($_.Id)" })) -join ', ')): " +
            'close the Ubisoft game first, then run this again. Nothing was removed.')
    }
    Remove-Item -LiteralPath $target -Recurse -Force
    Write-DaisyDone "Removed $target"
    if (Test-DaisySteamRunning $Steam) {
        Write-DaisyNote 'Steam is running: restart Steam to finish (Millennium forgets the plugin then).'
    } elseif (Set-DaisyEnabled $config $false) {
        Write-DaisyStep 'Disabled Daisy in Millennium (backup: config.json.daisy-backup)'
    }
}

# ---- Main ------------------------------------------------------------------------------------------------------

# 0 done, 1 failed (nothing changed: every step before the move is read-only, and the move rolls back), 2 no Millennium.
function Invoke-DaisyMain {
    $mutex = $null
    $owned = $false
    try {
        if ($Version) {
            $v = ConvertTo-DaisyVersion $Version
            if ($null -eq $v) { throw "-Version '$Version' isn't X.Y.Z" }
            $Version = $v -join '.'
        }
        $steam = Find-DaisySteam $SteamDir
        if (-not $steam) { throw "Steam wasn't found. Install Steam (https://store.steampowered.com), or pass -SteamDir <folder>." }
        if (-not (Test-DaisyMillennium $steam)) {
            Write-DaisyNote ("Millennium isn't installed in $steam. Daisy is a Millennium plugin: install Millennium " +
                'first from https://steambrew.app, start Steam once, then run this again. Nothing was changed.')
            return 2
        }
        # One install / self-update at a time (the plugin's updater takes the same lock).
        $mutex = New-Object Threading.Mutex($false, 'Local\DaisyPluginUpdater')
        try { $owned = $mutex.WaitOne(60000) } catch [Threading.AbandonedMutexException] { $owned = $true }
        if (-not $owned) { throw 'Daisy is being updated right now; try again in a minute.' }

        if ($Uninstall) {
            Uninstall-Daisy $steam $Force
            return 0
        }

        Write-Host "Installing Daisy into Steam ($steam)"
        $r = @(Install-Daisy $steam $Version)[-1]
        $verb = if (-not $r.From) { 'Installed' } elseif ($r.From -ceq $r.Version) { 'Reinstalled' } else { "Updated v$($r.From) ->" }
        Write-DaisyDone "$verb Daisy v$($r.Version)"
        if (Test-DaisySteamRunning $steam) {
            if ((Get-DaisyEnabled $r.Config) -eq $true) {
                Write-DaisyNote 'Next: restart Steam to load this version.'
            } else {
                Write-DaisyNote ('Next: open Steam > Millennium > Plugins, enable Daisy, and reload Steam - then open the ' +
                    'Daisy settings to sign in and turn Replace Ubisoft Connect ON.')
            }
        } elseif (Set-DaisyEnabled $r.Config $true) {
            Write-DaisyStep 'Enabled Daisy in Millennium (backup: config.json.daisy-backup)'
            Write-DaisyNote ('Next: start Steam, open Steam > Millennium > Plugins > Daisy to sign in, and turn Replace ' +
                'Ubisoft Connect ON.')
        } else {
            Write-DaisyNote ('No Millennium config yet: start Steam, enable Daisy in Steam > Millennium > Plugins, then ' +
                'sign in and turn Replace Ubisoft Connect ON.')
        }
        return 0
    } catch {
        $msg = ($_.Exception.Message -replace '\s+', ' ').Trim()
        Write-Host "Daisy: $msg" -ForegroundColor Red
        return 1
    } finally {
        if ($owned) { $mutex.ReleaseMutex() }
        if ($mutex) { $mutex.Dispose() }
    }
}

$exitCode = @(Invoke-DaisyMain)[-1]
if ($AsFile) { exit $exitCode } # (never under iex: that would close the person's PowerShell window)
} $Version ([bool]$Uninstall) ([bool]$Force) $SteamDir ($MyInvocation.MyCommand.CommandType -eq 'ExternalScript')
