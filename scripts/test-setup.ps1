# Installs, upgrades and removes a packaged Setup silently and checks what each step leaves behind.
# It works on the profile of the current user, where it would replace an installed copy, so it runs
# only on a CI machine.
#
# Usage:
#   powershell -File scripts\test-setup.ps1 -PackageDir artifacts/<version>/app
[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$PackageDir)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (-not $env:CI) { throw 'This script replaces the installed copy of the current user; it runs only on CI.' }

$Setup = @(Get-ChildItem -LiteralPath $PackageDir -Filter 'SSDownload-*-Setup.exe')
if ($Setup.Count -ne 1) { throw "Expected one Setup in $PackageDir" }
$Version = [regex]::Match($Setup[0].Name, '^SSDownload-(.+)-Setup\.exe$').Groups[1].Value
$InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\SSDownload'
$Program = Join-Path $InstallDir 'ssdownload.exe'
$Uninstaller = Join-Path $InstallDir 'Uninstall.exe'
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SSDownload'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$HostKey = 'HKCU:\Software\Google\Chrome\NativeMessagingHosts\com.ssdownload.desktop'
$Profile1 = Join-Path $env:RUNNER_TEMP 'SSDownload profile'
$ToolsFile = Join-Path $env:LOCALAPPDATA 'SSDownload\tools\kept.txt'

function Assert-True([bool]$Condition, [string]$What) {
    if (-not $Condition) { throw "FAILED: $What" }
    Write-Host "ok: $What"
}
function Invoke-Program([string]$Path, [string]$Arguments) {
    $process = Start-Process -FilePath $Path -ArgumentList $Arguments -Wait -PassThru
    return $process.ExitCode
}
# Starts the installed program on the other profile and returns once it answers.
function Start-OnProfile1 {
    $app = Start-Process -FilePath $Program -ArgumentList "--background --data-dir `"$Profile1`"" -PassThru
    $deadline = (Get-Date).AddSeconds(60)
    while ((Invoke-Program $Program "--status --data-dir `"$Profile1`"") -ne 0) {
        if ($app.HasExited -or (Get-Date) -gt $deadline) { throw 'FAILED: the program does not run on another profile' }
        Start-Sleep -Milliseconds 500
    }
    return $app
}
function Get-RegisteredProfile {
    $manifest = (Get-Item -LiteralPath $HostKey).GetValue('')
    return Get-Content -LiteralPath (Join-Path (Split-Path $manifest) 'profile.json') -Raw | ConvertFrom-Json
}
function Get-StartEntries {
    $names = (Get-Item -LiteralPath $RunKey).GetValueNames()
    return @($names | Where-Object { $_ -like 'SSDownload*' }).Count
}
# Makes the installed copy look like an earlier version. Bytes after the end of a program do not
# keep it from running.
function Set-EarlierVersion {
    foreach ($name in 'LICENSE.txt', 'README.md', 'app.ico', 'browser\chromium\background.js', 'browser\firefox\manifest.json', 'ssdownload-cli.exe', 'ssdownload.exe') {
        [System.IO.File]::AppendAllText((Join-Path $InstallDir $name), 'earlier')
    }
    [System.IO.File]::WriteAllText((Join-Path $InstallDir 'ssdownload.install'), 'SSDownload 0.0.1')
    Set-ItemProperty -LiteralPath $UninstallKey -Name DisplayVersion -Value '0.0.1'
}
# The path and hash of every installed file, and the version Windows lists.
function Get-InstalledState {
    $files = Get-ChildItem -LiteralPath $InstallDir -Recurse -File | Sort-Object FullName |
        ForEach-Object { "$($_.FullName) $((Get-FileHash -LiteralPath $_.FullName).Hash)" }
    return (@($files) + (Get-ItemProperty -LiteralPath $UninstallKey).DisplayVersion) -join "`n"
}
# Returns the exit code of a Setup that runs while a program reads the installed file $Name, for
# $Seconds or, with 0, until Setup has ended.
function Invoke-SetupWhileRead([string]$Name, [int]$Seconds) {
    $reader = [System.IO.File]::Open((Join-Path $InstallDir $Name), [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
    try {
        $process = Start-Process -FilePath $Setup[0].FullName -ArgumentList '/S' -PassThru
        $null = $process.Handle   # without it, the exit code is lost
        if ($Seconds) {
            Start-Sleep -Seconds $Seconds
            $reader.Dispose()
        }
        $process.WaitForExit()
        return $process.ExitCode
    }
    finally { $reader.Dispose() }
}
# Setup replaces all files or none, also while a program reads one of them.
function Test-SetupWhileRead([string]$Name) {
    $current = Get-InstalledState
    Set-EarlierVersion
    $earlier = Get-InstalledState
    Assert-True ((Invoke-SetupWhileRead $Name 0) -eq 2) "Setup stops while $Name stays in use"
    Assert-True ((Get-InstalledState) -eq $earlier) 'the earlier version is still complete'
    Assert-True ((Invoke-SetupWhileRead $Name 8) -eq 0) "Setup waits until $Name is free"
    Assert-True ((Get-InstalledState) -eq $current) 'the new version is complete'
}

$foreign = Join-Path $env:RUNNER_TEMP 'other-program'
New-Item -ItemType Directory -Path (Join-Path $foreign 'browser') -Force | Out-Null
Set-Content -LiteralPath (Join-Path $foreign 'other.txt') -Value 'kept'
Assert-True ((Invoke-Program $Setup[0].FullName "/S /D=$foreign") -eq 2) 'Setup refuses the folder of another program'
Assert-True (((Get-ChildItem -LiteralPath $foreign).Name -join ' ') -eq 'browser other.txt') 'and leaves it as it was'

Assert-True ((Invoke-Program $Setup[0].FullName '/S') -eq 0) 'Setup installs silently'
foreach ($name in 'ssdownload.exe', 'ssdownload-cli.exe', 'Uninstall.exe', 'LICENSE.txt', 'THIRD-PARTY-NOTICES.txt', 'browser\chromium\manifest.json', 'browser\firefox\manifest.json') {
    Assert-True (Test-Path -LiteralPath (Join-Path $InstallDir $name) -PathType Leaf) "$name is installed"
}
Assert-True ((Get-ItemProperty -LiteralPath $UninstallKey).DisplayVersion -eq $Version) "Windows lists version $Version"
$printed = & (Join-Path $InstallDir 'ssdownload-cli.exe') --version | Out-String
Assert-True ($printed -like "SSDownload $Version *") 'the installed program starts'
Assert-True (Test-Path -LiteralPath $HostKey) 'the browser connection is registered'

# An upgrade closes the program on the profile it was registered for and leaves the browser
# connected to that profile.
Assert-True ((Invoke-Program $Program "--register-host --data-dir `"$Profile1`"") -eq 0) 'another profile is registered'
Assert-True ((Invoke-Program $Program "--enable-autostart --data-dir `"$Profile1`"") -eq 0) 'it starts with Windows'
$app = Start-OnProfile1
Assert-True ((Invoke-Program $Setup[0].FullName '/S') -eq 0) 'Setup installs over the installed copy'
Assert-True $app.HasExited 'Setup closed the program that ran on the other profile'
Assert-True ((Get-RegisteredProfile) -eq $Profile1) 'the upgrade keeps the registered profile'

Test-SetupWhileRead 'browser\chromium\background.js'
Test-SetupWhileRead 'README.md'

# With `_?=` the uninstaller runs in place, so its exit code can be read; it then cannot delete
# itself and its folder.
$uninstall = "/S _?=$InstallDir"
$held = [System.IO.File]::Open($Program, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
try {
    Assert-True ((Invoke-Program $Uninstaller $uninstall) -eq 2) 'the uninstall stops while the program is in use'
}
finally { $held.Dispose() }
Assert-True (Test-Path -LiteralPath $UninstallKey) 'Windows still lists the program'
Assert-True (Test-Path -LiteralPath $Program -PathType Leaf) 'the program is still there'
Assert-True (Test-Path -LiteralPath $HostKey) 'the browser connection is still registered'

New-Item -ItemType File -Path $ToolsFile -Force | Out-Null
$app = Start-OnProfile1
Assert-True ((Invoke-Program $Uninstaller $uninstall) -eq 0) 'the uninstall finishes'
Assert-True $app.HasExited 'the uninstall closed the program that ran on the other profile'
Assert-True (-not (Test-Path -LiteralPath $UninstallKey)) 'Windows lists the program no more'
Assert-True (-not (Test-Path -LiteralPath $Program)) 'the program is gone'
Assert-True (-not (Test-Path -LiteralPath $HostKey)) 'the registration for the other profile is gone'
Assert-True ((Get-StartEntries) -eq 0) 'the start entry of the other profile is gone'
Assert-True (Test-Path -LiteralPath $ToolsFile -PathType Leaf) 'a silent uninstall keeps the media components'
Write-Host 'Setup: all checks passed.'
exit 0
