# Checks the release scripts share. Dot-source this file; it only defines functions.
# scripts/test-release-common.ps1 tests them.

# The path of the private key $Name. Keys belong into a folder of their own, because users and
# maintainers may delete the application's profile. A key that is still in the profile is used, with
# a warning.
function Resolve-ReleaseKey {
    [CmdletBinding()]
    param([string]$Name, [string]$LocalAppData = $env:LOCALAPPDATA)
    $path = Join-Path $LocalAppData "SSDownload-release-keys\$Name"
    $inProfile = Join-Path $LocalAppData "SSDownload\keys\$Name"
    if (-not (Test-Path -LiteralPath $path -PathType Leaf) -and (Test-Path -LiteralPath $inProfile -PathType Leaf)) {
        Write-Warning "$inProfile is inside the application's profile and is lost when that folder is deleted. Move it to $path."
        return $inProfile
    }
    return $path
}

# The public keys the application accepts for the update feed, from the text of src/update.rs. The
# first one belongs to the key that signs the releases, the others to its backups.
function Get-FeedPublicKeys {
    param([string]$UpdateSource)
    $list = [regex]::Match($UpdateSource, '(?s)\nconst FEED_PUBLIC_KEYS: \[&str; \d+\] = \[(.*?)\];').Groups[1].Value
    $keys = @([regex]::Matches($list, '"([^"]+)"') | ForEach-Object { $_.Groups[1].Value })
    if ($keys.Count -eq 0) { throw 'FEED_PUBLIC_KEYS is missing from src/update.rs' }
    return $keys
}

# The commit the working tree is on. Stops when the tree differs from it, because the artifacts
# would then come from source that no commit holds.
function Get-CleanCommit {
    param([string]$Root)
    $changes = & git -C $Root status --porcelain
    if ($LASTEXITCODE -ne 0) { throw "git status failed in $Root" }
    if ($changes) { throw "The working tree has uncommitted changes:`n$($changes -join "`n")" }
    $commit = & git -C $Root rev-parse HEAD
    if ($LASTEXITCODE -ne 0) { throw "git rev-parse failed in $Root" }
    return $commit
}

# Stops unless a branch of the remote contains the commit, so that a release tag can point to it.
function Assert-Pushed {
    param([string]$Root, [string]$Commit, [string]$Remote = 'origin')
    & git -C $Root fetch --quiet $Remote
    if ($LASTEXITCODE -ne 0) { throw "Fetching $Remote failed" }
    $branches = & git -C $Root branch --remotes --contains $Commit --list "$Remote/*"
    if ($LASTEXITCODE -ne 0) { throw "git branch failed in $Root" }
    if (-not $branches) { throw "Commit $Commit is not on $Remote; push it first" }
}

# Stops unless both extension folders, which the Setup and the portable ZIP ship, have the version
# of the release.
function Assert-ExtensionVersion {
    param([string]$Root, [string]$Version)
    foreach ($browser in 'chromium', 'firefox') {
        $manifest = Get-Content -LiteralPath (Join-Path $Root "browser\$browser\manifest.json") -Raw | ConvertFrom-Json
        if ($manifest.version -ne $Version) {
            throw "browser/$browser/manifest.json reports version $($manifest.version) instead of $Version; update it and repackage."
        }
    }
}

# Downloads $Url without credentials, as an installed copy does, and tells how it differs from the
# file $Path. Returns nothing when both are the same.
function Get-PublishedDifference {
    param([string]$Url, [string]$Path)
    $copy = Join-Path ([System.IO.Path]::GetTempPath()) ('ssdownload-published-' + [Guid]::NewGuid().ToString('N'))
    try {
        & curl.exe --silent --show-error --location --fail --output $copy $Url
        if ($LASTEXITCODE -ne 0) { return "$Url is not publicly readable" }
        $published = (Get-FileHash -Algorithm SHA256 -LiteralPath $copy).Hash
        if ($published -ne (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash) {
            return "$Url differs from $Path"
        }
    }
    finally {
        Remove-Item -LiteralPath $copy -Force -ErrorAction SilentlyContinue
    }
}
