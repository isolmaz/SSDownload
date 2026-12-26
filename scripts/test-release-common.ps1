# Tests scripts/release-common.ps1 in temporary folders and repositories; it needs git and curl.exe
# and no network. scripts/check.ps1 and CI run it.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'release-common.ps1')

# A git hook that runs this script names its own repository in these variables, and git would use
# that one instead of the temporary ones.
foreach ($name in (& git rev-parse --local-env-vars)) {
    Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue
}
$Root = Join-Path ([System.IO.Path]::GetTempPath()) ('ssdownload-release-test-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Root | Out-Null

function Assert-Equal($Actual, $Expected, [string]$What) {
    if ($Actual -ne $Expected) { throw "${What}: expected '$Expected', got '$Actual'" }
}
function Assert-Stops([scriptblock]$Body, [string]$Message, [string]$What) {
    try { & $Body | Out-Null } catch {
        if ($_.Exception.Message -notlike "*$Message*") { throw "${What}: unexpected error '$($_.Exception.Message)'" }
        return
    }
    throw "${What}: it did not stop"
}
function Invoke-Git {
    & git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false -c core.autocrlf=false @args
    if ($LASTEXITCODE -ne 0) { throw "git $args failed" }
}

try {
    # Keys: the folder of their own wins, a key left in the profile is still found.
    $data = Join-Path $Root 'data'
    $own = Join-Path $data 'SSDownload-release-keys\test.key'
    $inProfile = Join-Path $data 'SSDownload\keys\test.key'
    Assert-Equal (Resolve-ReleaseKey 'test.key' $data) $own 'no key anywhere'
    New-Item -ItemType File -Path $inProfile -Force | Out-Null
    $found = Resolve-ReleaseKey 'test.key' $data -WarningVariable warned -WarningAction SilentlyContinue
    Assert-Equal $found $inProfile 'a key in the profile'
    Assert-Equal (@($warned).Count) 1 'warnings about a key in the profile'
    New-Item -ItemType File -Path $own -Force | Out-Null
    Assert-Equal (Resolve-ReleaseKey 'test.key' $data) $own 'a key in both places'

    # Update feed: every key the application accepts is found, and a source without any stops.
    $source = "x`nconst FEED_PUBLIC_KEYS: [&str; 2] = [`r`n    `"first=`",`r`n    `"second=`",`r`n];`nconst OTHER: &str = `"third=`";"
    Assert-Equal (@(Get-FeedPublicKeys $source) -join ' ') 'first= second=' 'the accepted feed keys'
    Assert-Stops { Get-FeedPublicKeys 'const OTHER: &str = "third=";' } 'FEED_PUBLIC_KEYS is missing' 'a source without feed keys'
    $shipped = @(Get-FeedPublicKeys (Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\src\update.rs') -Raw))
    Assert-Equal (@($shipped | Select-Object -Unique).Count) 2 'different feed keys in src/update.rs'

    # Commits: only a clean tree has one, and it counts once a remote branch holds it.
    $origin = Join-Path $Root 'origin.git'
    $work = Join-Path $Root 'work'
    Invoke-Git init --quiet --bare $origin
    Invoke-Git init --quiet --initial-branch=main $work
    Invoke-Git -C $work remote add origin $origin
    [System.IO.File]::WriteAllText((Join-Path $work 'file.txt'), 'one')
    Assert-Stops { Get-CleanCommit $work } 'uncommitted changes' 'an untracked file'
    Invoke-Git -C $work add file.txt
    Invoke-Git -C $work commit --quiet --message one
    $commit = Get-CleanCommit $work
    Assert-Equal $commit (& git -C $work rev-parse HEAD) 'a clean tree'
    Assert-Stops { Assert-Pushed $work $commit } 'push it first' 'a commit that is only local'
    Invoke-Git -C $work push --quiet origin main
    Assert-Pushed $work $commit
    [System.IO.File]::WriteAllText((Join-Path $work 'file.txt'), 'two')
    Assert-Stops { Get-CleanCommit $work } 'uncommitted changes' 'a changed file'

    # Extension: both folders must have the version of the release.
    foreach ($browser in 'chromium', 'firefox') {
        New-Item -ItemType Directory -Path (Join-Path $Root "browser\$browser") -Force | Out-Null
    }
    foreach ($case in @('1.2.3', '1.2.3', ''), @('1.2.2', '1.2.3', 'browser/chromium'), @('1.2.3', '1.2.2', 'browser/firefox')) {
        [System.IO.File]::WriteAllText((Join-Path $Root 'browser\chromium\manifest.json'), "{`"version`":`"$($case[0])`"}")
        [System.IO.File]::WriteAllText((Join-Path $Root 'browser\firefox\manifest.json'), "{`"version`":`"$($case[1])`"}")
        if ($case[2]) {
            Assert-Stops { Assert-ExtensionVersion $Root '1.2.3' } "$($case[2])/manifest.json reports version 1.2.2" $case[2]
        }
        else { Assert-ExtensionVersion $Root '1.2.3' }
    }

    # The Python steps of check.ps1 run before a release and leave compiled files in the tree.
    & git -C (Split-Path $PSScriptRoot) check-ignore --quiet 'src/media/yt_dlp_plugin/__pycache__/plugin.pyc'
    Assert-Equal $LASTEXITCODE 0 'compiled Python files are ignored'

    # Published files: the bytes decide.
    $local = Join-Path $Root 'local.bin'
    $served = Join-Path $Root 'served.bin'
    $url = 'file:///' + $served.Replace('\', '/')
    [System.IO.File]::WriteAllText($local, 'release')
    if (-not (Get-PublishedDifference $url $local)) { throw 'a missing file was accepted' }
    [System.IO.File]::WriteAllText($served, 'another')
    if (-not (Get-PublishedDifference $url $local)) { throw 'a different file was accepted' }
    [System.IO.File]::WriteAllText($served, 'release')
    Assert-Equal (Get-PublishedDifference $url $local) $null 'the same file'
}
finally {
    Remove-Item -LiteralPath $Root -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host 'Release checks: all tests passed.'
exit 0
