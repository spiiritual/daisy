<#
.SYNOPSIS
  Daisy's background self-updater. backend\main.lua's CheckForUpdates starts it (detached, hidden); it is not meant to
  be run by hand.

.DESCRIPTION
  1. Reads the latest release of the hardcoded GitHub repo (spiiritual/daisy) from the GitHub API (HTTPS, 10 s).
  2. Compares its tag (vX.Y.Z) with plugin.json's version; stops unless it is strictly newer (drafts / pre-releases
     never count).
  3. Downloads the release's daisy-v<version>.zip and daisy-v<version>.zip.sha256 assets: only from
     https://github.com/spiiritual/daisy/releases/download/... (no %), following redirects only to github.com,
     objects.githubusercontent.com or release-assets.githubusercontent.com over HTTPS, with size limits and
     deadlines (a stalled or trickling download times out).
  4. Verifies the zip's SHA256 against the .sha256 file; any mismatch stops here, before the plugin folder is touched.
  5. Extracts it to a temporary staging folder, refusing the whole zip on any unsafe entry (.., absolute paths, drive
     letters, ~ short names, device names such as CON or NUL, backend\data\, backend\daisy.json), and checks that its
     plugin.json is Daisy at that version.
  6. Moves the files into the plugin folder one by one, plugin.json last. An existing file is first renamed to
     <name>.old (which a running daisy-daemon.exe / daisy-app.exe allows, unlike overwriting it); if anything fails,
     every file is put back as it was. backend\data\ (state, accounts' avatars, this script's status) is never
     written, except for the status file. .old files are removed now if possible, else on the next run.
  7. Writes backend\data\update-status.json: { state = checking | current | updated | error, current, latest /
     version, from, error, checked_at }.
#>
[CmdletBinding()]
param(
    # The installed plugin's folder (the one holding plugin.json).
    [string]$PluginDir,
    # Tests only (honoured only with DAISY_UPDATER_TEST=1 in the environment): a local stand-in for the GitHub API
    # URL; asset downloads must then come from the same origin.
    [string]$TestApiUrl,
    # Only define the functions (tests dot-source the script this way).
    [switch]$LibraryOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

# -TestApiUrl only counts in the test suite, which also sets DAISY_UPDATER_TEST=1; production passes neither.
if ($TestApiUrl -and $env:DAISY_UPDATER_TEST -cne '1') {
    [Console]::Error.WriteLine('-TestApiUrl is only for tests (DAISY_UPDATER_TEST=1); not checking for updates')
    exit 2
}

$UpdateRepo = 'spiiritual/daisy'
$ApiUrl = "https://api.github.com/repos/$UpdateRepo/releases/latest"
$MaxApiBytes = 2MB
$MaxShaBytes = 4KB
$MaxZipBytes = 300MB
$MaxEntries = 5000
$MaxUnpackedBytes = 1GB

# -- Versions -----------------------------------------------------------------------------------------------------

# [major, minor, patch] of a strict "X.Y.Z" or "vX.Y.Z" (no leading zeros, no pre-release / build suffix), else $null.
function ConvertTo-DaisyVersion([string]$Text) {
    if ($Text -cmatch '^v?(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$') {
        return , @([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])
    }
    return $null
}

# -1, 0 or 1 as version A is older than, the same as or newer than version B (numerically: 0.10.0 > 0.2.0).
function Compare-DaisyVersion([string]$A, [string]$B) {
    $x = ConvertTo-DaisyVersion $A
    $y = ConvertTo-DaisyVersion $B
    if ($null -eq $x -or $null -eq $y) { throw "not a version: '$A' / '$B'" }
    for ($i = 0; $i -lt 3; $i++) {
        if ($x[$i] -lt $y[$i]) { return -1 }
        if ($x[$i] -gt $y[$i]) { return 1 }
    }
    return 0
}

# -- Where downloads may come from -------------------------------------------------------------------------------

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

# -- HTTP ---------------------------------------------------------------------------------------------------------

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
    [void]$client.DefaultRequestHeaders.UserAgent.TryParseAdd('daisy-updater')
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

# -- Checksum -----------------------------------------------------------------------------------------------------

# The SHA256 (hex) in a "<hex>  <file name>" (or bare "<hex>") .sha256 file; the name, when given, must be $ZipName.
function Read-DaisySha256([string]$ShaFile, [string]$ZipName) {
    $line = @([IO.File]::ReadAllLines($ShaFile) | Where-Object { $_.Trim() -ne '' }) | Select-Object -First 1
    if ($null -eq $line -or $line -notmatch '^\s*([0-9a-fA-F]{64})(?:\s+\*?(\S.*?))?\s*$') { throw "$ZipName.sha256 isn't a SHA256 checksum file" }
    $hex = $Matches[1]
    if ($Matches.Count -gt 2 -and $Matches[2] -and $Matches[2] -cne $ZipName) { throw "$ZipName.sha256 is for '$($Matches[2])'" }
    return $hex.ToUpperInvariant()
}

# -- Unpacking and installing -------------------------------------------------------------------------------------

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
    $lower = $Name.TrimEnd('/').ToLowerInvariant()
    if ($lower -eq 'backend/data' -or $lower.StartsWith('backend/data/') -or $lower -eq 'backend/daisy.json') { return $false }
    return $true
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

# Whether a path relative to the plugin folder (with \) is the user's and never replaced.
function Test-DaisyProtectedPath([string]$Rel) {
    $lower = $Rel.ToLowerInvariant()
    return $lower -eq 'backend\data' -or $lower.StartsWith('backend\data\') -or $lower -eq 'backend\daisy.json'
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

# Remove the .old files an earlier update couldn't (its .exe was running then), outside backend\data\.
function Remove-DaisyLeftovers([string]$Dir) {
    $root = $Dir.TrimEnd('\') + '\'
    Get-ChildItem -LiteralPath $Dir -Recurse -File -Force -Filter '*.old' -ErrorAction SilentlyContinue |
        Where-Object { -not (Test-DaisyProtectedPath $_.FullName.Substring($root.Length)) } |
        ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }
}

function Get-DaisyProp($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $p = $Object.PSObject.Properties[$Name]
    if ($null -eq $p) { return $null }
    return $p.Value
}

if ($LibraryOnly) { return }

# -- The update ---------------------------------------------------------------------------------------------------

if (-not $PluginDir) { throw '-PluginDir is required' }
$PluginDir = [IO.Path]::GetFullPath($PluginDir).TrimEnd('\')
$DataDir = Join-Path $PluginDir 'backend\data'
$StatusFile = Join-Path $DataDir 'update-status.json'
if ($TestApiUrl) { $ApiUrl = $TestApiUrl }

function Write-DaisyStatus([hashtable]$Status) {
    $Status.checked_at = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    [void][IO.Directory]::CreateDirectory($DataDir)
    $tmp = "$StatusFile.tmp"
    [IO.File]::WriteAllText($tmp, ($Status | ConvertTo-Json -Compress), (New-Object Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $StatusFile -Force
}

# One updater at a time.
$mutex = New-Object Threading.Mutex($false, 'Local\DaisyPluginUpdater')
$owned = $false
try { $owned = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $owned = $true }
if (-not $owned) {
    'another update is already running'
    $mutex.Dispose()
    exit 0
}

$work = $null
$from = $null
$exitCode = 0
try {
    $manifest = [IO.File]::ReadAllText((Join-Path $PluginDir 'plugin.json')) | ConvertFrom-Json
    $from = [string](Get-DaisyProp $manifest 'version')
    if ($null -eq (ConvertTo-DaisyVersion $from)) { throw "plugin.json's version '$from' isn't X.Y.Z" }
    Write-DaisyStatus @{ state = 'checking'; current = $from }
    Remove-DaisyLeftovers $PluginDir
    $work = Join-Path ([IO.Path]::GetTempPath()) ('daisy-update-' + [guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($work)

    "checking $ApiUrl (installed: v$from)"
    $releaseFile = Join-Path $work 'release.json'
    try {
        Invoke-DaisyGet -Url $ApiUrl -OutFile $releaseFile -MaxBytes $MaxApiBytes -TimeoutSec 10 -DeadlineSec 30 -FirstUrlOk { $true } -Accept 'application/vnd.github+json'
    } catch {
        if ($_.Exception.Message -like 'HTTP 404 *') {
            'no release published yet'
            Write-DaisyStatus @{ state = 'current'; current = $from }
            return
        }
        throw
    }
    $release = [IO.File]::ReadAllText($releaseFile) | ConvertFrom-Json
    $tag = [string](Get-DaisyProp $release 'tag_name')
    $latest = ConvertTo-DaisyVersion $tag
    if ($null -eq $latest) { throw "the latest release's tag '$tag' isn't vX.Y.Z" }
    $version = $latest -join '.'
    if ((Get-DaisyProp $release 'draft') -or (Get-DaisyProp $release 'prerelease') -or (Compare-DaisyVersion $version $from) -le 0) {
        "up to date (latest release: v$version)"
        Write-DaisyStatus @{ state = 'current'; current = $from; latest = $version }
        return
    }

    $zipName = "daisy-v$version.zip"
    $shaName = "$zipName.sha256"
    $assets = @(Get-DaisyProp $release 'assets')
    $zipAsset = @($assets | Where-Object { [string](Get-DaisyProp $_ 'name') -ceq $zipName }) | Select-Object -First 1
    $shaAsset = @($assets | Where-Object { [string](Get-DaisyProp $_ 'name') -ceq $shaName }) | Select-Object -First 1
    if ($null -eq $zipAsset -or $null -eq $shaAsset) { throw "release v$version has no $zipName and $shaName" }
    $zipUrl = [string](Get-DaisyProp $zipAsset 'browser_download_url')
    $shaUrl = [string](Get-DaisyProp $shaAsset 'browser_download_url')
    foreach ($u in $zipUrl, $shaUrl) {
        if (-not (Test-DaisyAssetUrl $u)) { throw "refusing a release asset that isn't on github.com/$UpdateRepo over HTTPS: $u" }
    }

    "downloading v$version"
    $zipFile = Join-Path $work $zipName
    $shaFile = Join-Path $work $shaName
    # The zip's 12-minute deadline stays under main.lua's 15-minute give-up on the whole updater.
    Invoke-DaisyGet -Url $shaUrl -OutFile $shaFile -MaxBytes $MaxShaBytes -TimeoutSec 30 -DeadlineSec 60 -FirstUrlOk { param($u) Test-DaisyAssetUrl $u }
    Invoke-DaisyGet -Url $zipUrl -OutFile $zipFile -MaxBytes $MaxZipBytes -TimeoutSec 60 -DeadlineSec 720 -FirstUrlOk { param($u) Test-DaisyAssetUrl $u }
    $expected = Read-DaisySha256 $shaFile $zipName
    $actual = (Get-FileHash -LiteralPath $zipFile -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($actual -cne $expected) { throw "checksum mismatch for ${zipName}: expected $expected, got $actual" }
    "checksum ok ($actual)"

    $staging = Join-Path $work 'staging'
    Expand-DaisyZip $zipFile $staging
    $newManifestFile = Join-Path $staging 'plugin.json'
    if (-not (Test-Path -LiteralPath $newManifestFile)) { throw "$zipName has no plugin.json" }
    $newManifest = [IO.File]::ReadAllText($newManifestFile) | ConvertFrom-Json
    if ([string](Get-DaisyProp $newManifest 'name') -cne 'daisy' -or [string](Get-DaisyProp $newManifest 'version') -cne $version) {
        throw "$zipName's plugin.json isn't Daisy v$version"
    }

    Install-DaisyFiles $staging $PluginDir
    "updated v$from -> v$version"
    Write-DaisyStatus @{ state = 'updated'; version = $version; from = $from }
} catch {
    $msg = ($_.Exception.Message -replace '\s+', ' ').Trim()
    if ($msg.Length -gt 300) { $msg = $msg.Substring(0, 300) }
    "error: $msg"
    try { Write-DaisyStatus @{ state = 'error'; current = $from; error = $msg } } catch {}
    $exitCode = 1
} finally {
    if ($work) { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }
    if ($owned) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
exit $exitCode
