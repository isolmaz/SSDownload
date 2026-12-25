# Collects the final release artifact set into one folder, generates and signs the
# update feed and either prints the publication command or creates the GitHub
# release of this repository (`isolmaz/SSDownload`). The release assets are the
# application's distribution channel: the desktop application reads
# `releases/latest/download/version.json`. The browser extension is published
# separately on the Chrome Web Store (scripts/package-extension.ps1).
#
# Expected inputs (produced by scripts/package.ps1):
#   <PackageDir>\SSDownload-<version>-Setup.exe
#   <PackageDir>\SSDownload-<version>-win64.zip
#   <PackageDir>\SHA256SUMS
#
# Usage:
#   powershell -File scripts\prepare-release.ps1 -PackageDir artifacts/<v>/app -Notes "<text>"
#   powershell -File scripts\prepare-release.ps1 ... -Publish
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$PackageDir,
    [string]$OutputDirectory = '',   # artifacts/<version>/release by default
    [string]$Notes = '',
    [string]$Repository = 'isolmaz/SSDownload',
    [string]$SigningKeyPath = $env:SSDOWNLOAD_UPDATE_KEY,   # else update-signing.key of the release keys folder
    [switch]$Publish
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'release-common.ps1')
if (-not $SigningKeyPath) { $SigningKeyPath = Resolve-ReleaseKey 'update-signing.key' }

$ProjectRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$CargoText = Get-Content -LiteralPath (Join-Path $ProjectRoot 'Cargo.toml') -Raw
$Version = [regex]::Match($CargoText, '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value
if (-not $Version) { throw 'Cargo.toml version is missing' }

if (-not $OutputDirectory) { $OutputDirectory = "artifacts/$Version/release" }
$PackageRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ProjectRoot, $PackageDir))
$SetupName = "SSDownload-$Version-Setup.exe"
$ZipName = "SSDownload-$Version-win64.zip"
$Inputs = @(
    @{ Source = (Join-Path $PackageRoot $SetupName); Name = $SetupName },
    @{ Source = (Join-Path $PackageRoot $ZipName); Name = $ZipName }
)
foreach ($input in $Inputs) {
    if (-not (Test-Path -LiteralPath $input.Source -PathType Leaf)) {
        throw "Missing release input: $($input.Source)"
    }
}

# The release tag must name the source the artifacts were built from.
$commit = Get-CleanCommit $ProjectRoot
Assert-Pushed $ProjectRoot $commit
$commitPath = Join-Path $PackageRoot 'SOURCE-COMMIT'
$packaged = if (Test-Path -LiteralPath $commitPath -PathType Leaf) { (Get-Content -LiteralPath $commitPath -Raw).Trim() } else { 'uncommitted source' }
if ($packaged -ne $commit) { throw "$PackageRoot was built from $packaged, not from $commit; run scripts\package.ps1 again" }

# Fail before anything is written or published: a feed signed by a key the
# application does not embed is rejected by every shipped build, so the signing
# key must match one of FEED_PUBLIC_KEYS before an output folder exists at all.
if (-not (Test-Path -LiteralPath $SigningKeyPath -PathType Leaf)) {
    throw "Update signing key missing: $SigningKeyPath (create it with: openssl genpkey -algorithm ED25519 -out <path>)"
}
$preflightDer = Join-Path ([System.IO.Path]::GetTempPath()) ("ssdownload-feed-key-" + [Guid]::NewGuid().ToString('N') + '.der')
try {
    & openssl pkey -in $SigningKeyPath -pubout -outform DER -out $preflightDer 2>$null
    if ($LASTEXITCODE -ne 0) { throw 'Exporting the update signing public key failed' }
    $preflightBytes = [IO.File]::ReadAllBytes($preflightDer)
    $feedPublicKey = [Convert]::ToBase64String($preflightBytes[($preflightBytes.Length - 32)..($preflightBytes.Length - 1)])
}
finally {
    Remove-Item -LiteralPath $preflightDer -Force -ErrorAction SilentlyContinue
}
$updateSource = Get-Content -LiteralPath (Join-Path $ProjectRoot 'src\update.rs') -Raw
$acceptedKeys = @(Get-FeedPublicKeys $updateSource)
# Base64 is case-sensitive, so a mixed-case literal decodes to a different key:
# the comparison must be case-sensitive or the release would be signed for a key
# the shipped application cannot derive.
if ($acceptedKeys -cnotcontains $feedPublicKey) {
    throw "The update signing key matches none of FEED_PUBLIC_KEYS in src/update.rs; the published feed could not be verified by the application."
}
if ($acceptedKeys[0] -cne $feedPublicKey) {
    Write-Warning 'This is a backup key. Versions up to 1.12.1 know only the first key, so they cannot update to this release from the app.'
}
# The application only ever reads DEFAULT_FEED_BASE, so a release published to any other
# repository is invisible to every installed copy.
$feedBase = "https://github.com/$Repository/releases/latest/download"
$expectedFeedBase = [regex]::Match($updateSource, '(?m)^const DEFAULT_FEED_BASE: &str = "([^"]+)";').Groups[1].Value
if ($expectedFeedBase -ne $feedBase) {
    throw "Release feed $feedBase does not match DEFAULT_FEED_BASE in src/update.rs ($expectedFeedBase); installed copies would never see this release."
}

$Dist = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ProjectRoot, $OutputDirectory))
if (Test-Path -LiteralPath $Dist) {
    # NO-DELETE policy: a stale release folder moves into a timestamped
    # quarantine folder instead of being deleted.
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $quarantineRoot = Join-Path $ProjectRoot ".qa\release-quarantine\$stamp"
    New-Item -ItemType Directory -Path $quarantineRoot -Force | Out-Null
    Move-Item -LiteralPath $Dist -Destination (Join-Path $quarantineRoot (Split-Path $Dist -Leaf)) -Force
    Write-Warning "Previous release folder moved to $quarantineRoot"
}
New-Item -ItemType Directory -Path $Dist | Out-Null
foreach ($input in $Inputs) {
    Copy-Item -LiteralPath $input.Source -Destination (Join-Path $Dist $input.Name)
}

# Update feed: the app checks <feed>/version.json for the version, the Setup URL and
# its checksum; `notes` is written for older clients, which show it. The app
# reads the newest release's copy of the feed, while the Setup URL must stay
# resolvable after a later release becomes "latest", so the two bases differ:
# the feed is read from /latest/download and the asset is pinned to its tag.
$releaseBase = "https://github.com/$Repository/releases/download/v$Version"
$setupHash = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Dist $SetupName)).Hash.ToLowerInvariant()
$feed = [ordered]@{
    version = $Version
    url     = "$releaseBase/$SetupName"
    sha256  = $setupHash
    notes   = $Notes
}
$feedPath = Join-Path $Dist 'version.json'
$feedJson = $feed | ConvertTo-Json -Depth 3
[System.IO.File]::WriteAllText($feedPath, $feedJson + "`n", [System.Text.UTF8Encoding]::new($false))

# Feed integrity: Ed25519 signature over the exact version.json bytes. The
# application verifies it against the public key embedded in src/update.rs, so a
# compromised feed host cannot substitute a different Setup. The key itself was
# already proven to match one of FEED_PUBLIC_KEYS before this folder existed.
$signaturePath = Join-Path $Dist 'version.json.sig'
& openssl pkeyutl -sign -rawin -inkey $SigningKeyPath -in $feedPath -out $signaturePath
if ($LASTEXITCODE -ne 0) { throw 'Signing version.json failed' }
$signatureBase64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($signaturePath))
[System.IO.File]::WriteAllText($signaturePath, $signatureBase64, [System.Text.Encoding]::ASCII)
Write-Host "version.json signed (Ed25519). Public key: $feedPublicKey (one of FEED_PUBLIC_KEYS)"

# Validate every checksum-manifest row against the bytes it names, then build the
# public list from the artifacts this run actually publishes. The package
# manifest covers the Setup, the win64 ZIP and the local-only symbols ZIP. A
# mismatch aborts the release instead of
# being silently rewritten, because this folder is what users verify against.
# A row must be a bare file name: a duplicate row, a missing required row or a
# path that escapes the staging folder is rejected rather than parsed loosely.
function Assert-ManifestBytes {
    param([string]$ManifestPath, [string[]]$RequiredNames, [string]$Directory)
    $seen = @{}
    foreach ($line in Get-Content -LiteralPath $ManifestPath) {
        if (-not $line.Trim()) { continue }
        $parts = $line -split '\s+', 2
        if ($parts.Count -ne 2 -or -not $parts[1].Trim()) { throw "Malformed checksum row in ${ManifestPath}: $line" }
        $expected = $parts[0].ToLowerInvariant()
        $name = $parts[1].Trim()
        if ($expected -notmatch '^[0-9a-f]{64}$') { throw "Malformed checksum value in ${ManifestPath}: $expected" }
        if ($name -ne [System.IO.Path]::GetFileName($name) -or [System.IO.Path]::IsPathRooted($name) -or $name -in @('.', '..')) {
            throw "Checksum row does not name a plain artifact file in ${ManifestPath}: $name"
        }
        if ($seen.ContainsKey($name)) { throw "Duplicate checksum row for $name in $ManifestPath" }
        $target = Join-Path $Directory $name
        if (-not (Test-Path -LiteralPath $target -PathType Leaf)) { throw "Checksum row names a missing artifact: $name ($ManifestPath)" }
        $seen[$name] = $true
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $target).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { throw "Checksum mismatch for $name in $ManifestPath" }
    }
    foreach ($required in $RequiredNames) {
        if (-not $seen.ContainsKey($required)) { throw "Checksum manifest $ManifestPath is missing a row for $required" }
    }
}
Assert-ManifestBytes -ManifestPath (Join-Path $PackageRoot 'SHA256SUMS') -Directory $PackageRoot `
    -RequiredNames @($SetupName, $ZipName, "SSDownload-$Version-symbols.zip")

# The Setup and the portable ZIP ship browser/chromium; its version must be
# this release's.
$extensionManifest = Get-Content -LiteralPath (Join-Path $ProjectRoot 'browser\chromium\manifest.json') -Raw | ConvertFrom-Json
if ($extensionManifest.version -ne $Version) {
    throw "browser/chromium/manifest.json reports version $($extensionManifest.version) instead of $Version; update it and repackage."
}

# The public list covers exactly the published artifacts, so every row resolves
# to an asset of this release. The symbols ZIP stays local to the package folder.
$publishedNames = @($SetupName, $ZipName, 'version.json', 'version.json.sig')
$checksumRows = foreach ($name in $publishedNames) {
    $target = Join-Path $Dist $name
    if (-not (Test-Path -LiteralPath $target -PathType Leaf)) { throw "Missing published artifact: $target" }
    "{0}  {1}" -f (Get-FileHash -Algorithm SHA256 -LiteralPath $target).Hash.ToLowerInvariant(), $name
}
[System.IO.File]::WriteAllText((Join-Path $Dist 'SHA256SUMS'), (($checksumRows -join "`n") + "`n"), [System.Text.Encoding]::ASCII)

# Release notes: the maintainer's text followed by the checksums of the
# downloads people run.
$notesPath = Join-Path $Dist 'notes.md'
$body = if ($Notes) { $Notes } else { "SSDownload $Version" }
$body += "`n`nSHA-256:`n"
foreach ($name in @($SetupName, $ZipName)) {
    $body += "- ``{0}``: ``{1}```n" -f $name, (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Dist $name)).Hash.ToLowerInvariant()
}
[System.IO.File]::WriteAllText($notesPath, $body, [System.Text.UTF8Encoding]::new($false))

Write-Host ''
Write-Host 'Release folder ready:'
Get-ChildItem -LiteralPath $Dist | ForEach-Object { Write-Host ("  {0}  ({1} bytes)" -f $_.Name, $_.Length) }

$releaseTag = "v$Version"
$uploadNames = @($SetupName, $ZipName, 'version.json', 'version.json.sig', 'SHA256SUMS')
$assetPaths = $uploadNames | ForEach-Object { Join-Path $Dist $_ }

if (-not $Publish) {
    Write-Host ''
    Write-Host 'Verify gh authentication, then publish with:'
    $assetList = $uploadNames | ForEach-Object { "$OutputDirectory/$_" }
    Write-Host ("  gh release create {0} --repo {1} --target {2} --title `"SSDownload {3}`" --notes-file {4} --draft {5}" -f $releaseTag, $Repository, $commit, $Version, $notesPath, ($assetList -join ' '))
    Write-Host ("  gh release edit {0} --repo {1} --draft=false" -f $releaseTag, $Repository)
    Write-Host '  (or rerun this script with -Publish)'
    exit 0
}

# --- Publication -------------------------------------------------------------
# Native stderr becomes a terminating error under $ErrorActionPreference='Stop',
# so the "does the release exist" probe runs with errors suppressed.
$probePreference = $ErrorActionPreference
$ErrorActionPreference = 'SilentlyContinue'
$existingDraft = & gh release view $releaseTag --repo $Repository --json isDraft --jq '.isDraft' 2>$null
$releaseExists = $LASTEXITCODE -eq 0
$tagged = & gh api "repos/$Repository/commits/tags/$releaseTag" --jq '.sha' 2>$null
$tagExists = $LASTEXITCODE -eq 0
$ErrorActionPreference = $probePreference
if ($releaseExists -and $existingDraft -ne 'true') {
    throw "Release $releaseTag is already published. Installed copies may have read it, so its files never change; raise the version instead."
}
# GitHub ignores --target for a tag that exists.
if ($tagExists -and $tagged -ne $commit) { throw "Tag $releaseTag exists on $tagged, not on $commit" }
# A published release is visible to `releases/latest/download` the moment it exists, so a
# client could read version.json before the Setup it names is uploaded. The release is
# therefore created as a draft, every asset is uploaded, and only then is it published.
if ($releaseExists) {
    Write-Host "Draft $releaseTag exists; uploading the current artifacts"
    & gh release upload $releaseTag --repo $Repository --clobber @assetPaths
    if ($LASTEXITCODE -ne 0) { throw 'gh release upload failed' }
}
else {
    & gh release create $releaseTag --repo $Repository --target $commit --title "SSDownload $Version" --notes-file $notesPath --draft @assetPaths
    if ($LASTEXITCODE -ne 0) { throw 'gh release create failed' }
}
& gh release edit $releaseTag --repo $Repository --target $commit --notes-file $notesPath --draft=false
if ($LASTEXITCODE -ne 0) { throw "gh release edit --draft=false failed; the draft $releaseTag is complete but unpublished" }

# Read every file an installed copy or a user reads, anonymously as they do. A private repository
# or a missing asset answers 404 here, which the application reports as SSD-UPD-001. The
# "latest" redirect may still name the previous release for a moment after publishing.
$published = @(
    @{ Url = "$feedBase/version.json"; Path = $feedPath },
    @{ Url = "$feedBase/version.json.sig"; Path = $signaturePath },
    @{ Url = "$releaseBase/$SetupName"; Path = (Join-Path $Dist $SetupName) },
    @{ Url = "$releaseBase/$ZipName"; Path = (Join-Path $Dist $ZipName) }
)
foreach ($file in $published) {
    for ($attempt = 1; $attempt -le 12; $attempt++) {
        $difference = Get-PublishedDifference $file.Url $file.Path
        if (-not $difference) { break }
        Start-Sleep -Seconds 10
    }
    if ($difference) { throw "$difference (checked for two minutes)" }
}

Write-Host ''
Write-Host 'Published:'
Write-Host "  feed:      $feedBase/version.json"
Write-Host "  release:   https://github.com/$Repository/releases/tag/$releaseTag"
