# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's program for Windows on a machine that has none of the tools it was built
# with: it says its version and answers its interface's checks into a pipe, states its product and
# publisher, puts its window up without a console beside it, and leaves the processor alone while
# nothing moves in it. Then the installer puts it in for
# this user, without taking selkies:// links unless they are asked for, is upgraded with that choice
# kept, refuses to go back, and is removed with nothing left behind.
#
# Usage: verify-client.ps1 <folder of the program and the installer> <folder of the later installers>
#                          [<picture of the screen>]
param([Parameter(Mandatory)][string]$Media, [Parameter(Mandatory)][string]$Later, [string]$Picture)
$ErrorActionPreference = 'Stop'
$Program = (Get-Item "$Media/*.exe").FullName

function Assert([bool]$holds, [string]$what) {
    if (-not $holds) { throw "not so: $what" }
    Write-Host "ok: $what"
}

$version = & $Program --version | Out-String
Assert ($LASTEXITCODE -eq 0 -and $version -match '^selkies-client \d') "the program runs: $version"
$decoders = & $Program --decoders | Out-String
Assert ($LASTEXITCODE -eq 0 -and $decoders -match '(?m)^H.264 +\w') "it decodes H.264; in all: `n$decoders"
# A Windows for servers has its decoders as a feature that is not there from the start
$foundation = "$env:SystemRoot\System32\mfplat.dll"
if (-not (Test-Path $foundation) -and (Get-Command Install-WindowsFeature -ErrorAction Ignore)) {
    Install-WindowsFeature Server-Media-Foundation | Out-Null
}
if (Test-Path $foundation) {
    $env:SELKIES_DECODERS = 'hardware,system'
    $decoders = & $Program --decoders | Out-String
    Remove-Item Env:SELKIES_DECODERS
    Assert ($decoders -match '(?m)^H.264 +[^-\s]') "Windows' own decoder shows H.264; in all: `n$decoders"
} else {
    Write-Host '::warning::this Windows has no Media Foundation, so its own decoders were not tried'
}
$answer = '{"cmd":"hello"}' | & $Program --agent | Out-String
Assert ($answer.StartsWith('{')) 'the interface answers'
$fields = (Get-Item $Program).VersionInfo
Assert ($fields.ProductName -eq 'Selkies' -and $fields.CompanyName -eq 'Selkies Project') 'it names its product and publisher'
Add-Type -AssemblyName System.Drawing
Assert ($null -ne [Drawing.Icon]::ExtractAssociatedIcon((Get-Item $Program).FullName)) 'it has an icon'

$data = Join-Path ([IO.Path]::GetTempPath()) 'selkies-client-check'
$log = "$data.log"
# So that it writes down each frame it draws
$env:SELKIES_LOG = 'debug'
$client = Start-Process $Program -ArgumentList '--data-dir', $data -RedirectStandardError $log -PassThru
Remove-Item Env:SELKIES_LOG
# Taken while it runs, or its exit code is not to be had afterwards
$null = $client.Handle
try {
    for ($waited = 0; $waited -lt 30 -and -not $client.HasExited -and $client.MainWindowTitle -notlike 'Selkies*'; $waited++) {
        Start-Sleep 1
        $client.Refresh()
    }
    Assert (-not $client.HasExited -and $client.MainWindowTitle -like 'Selkies*') "its window is up: $($client.MainWindowTitle)"
    Start-Sleep 10
    $before = $client.TotalProcessorTime, @(Select-String 'frame \d+ is drawn$' "$data/client.log").Count
    Start-Sleep 20
    $client.Refresh()
    $busy = ($client.TotalProcessorTime - $before[0]).TotalSeconds / 20
    $frames = @(Select-String 'frame \d+ is drawn$' "$data/client.log").Count - $before[1]
    $threads = $client.Threads | Sort-Object TotalProcessorTime -Descending | Select-Object -First 3 |
        ForEach-Object { '{0:n1} s' -f $_.TotalProcessorTime.TotalSeconds }
    Assert ($busy -lt 0.05) ('at rest it takes {0:p1} of a processor and draws {1} frames in 20 s; its busiest threads since it started: {2}' -f $busy, $frames, ($threads -join ', '))
    if ($Picture) {
        Add-Type -AssemblyName System.Windows.Forms, System.Drawing
        $screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
        $bitmap = [Drawing.Bitmap]::new($screen.Width, $screen.Height)
        [Drawing.Graphics]::FromImage($bitmap).CopyFromScreen($screen.Location, [Drawing.Point]::Empty, $screen.Size)
        $bitmap.Save([IO.Path]::GetFullPath($Picture))
    }
    $client.Refresh()
    Assert (-not $client.HasExited) 'it stays up'
}
finally {
    if ($client.HasExited) { Write-Host ('it ended by itself with 0x{0:X8}' -f $client.ExitCode) } else { $client.Kill() }
    $client.WaitForExit()
    foreach ($file in $log, "$data/client.log") {
        Write-Host "${file}:"
        Get-Content $file -ErrorAction Continue | Write-Host
    }
}
Assert ((Get-Item "$data/client.log").Length -gt 0) 'it keeps a log'

$folder = Join-Path $env:LOCALAPPDATA 'Programs\Selkies Client'
$shortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Selkies Client.lnk'
$links = 'HKCU:\Software\Classes\selkies'
$first = (Get-Item "$Media/*.msi").FullName
# A pre-release and its release (later-installers.sh), whose programs have the same version
$candidate = (Get-Item "$Later/selkies-client-255.0.0rc1-*.msi").FullName
$second = (Get-Item "$Later/selkies-client-255.0.0-*.msi").FullName
$log = "$data-msi.log"

# Run Windows Installer without a dialog, and show its log where it ends with another code
function Invoke-Installer([string]$arguments, [int]$expected = 0) {
    $run = Start-Process msiexec.exe "$arguments /qn /l*v `"$log`"" -Wait -PassThru
    if ($run.ExitCode -ne $expected) { Get-Content $log | Select-Object -Last 200 | Write-Host }
    Assert ($run.ExitCode -eq $expected) "msiexec $arguments ends with $expected (it was $($run.ExitCode))"
}
function Assert-Gone {
    foreach ($left in $folder, $shortcut, $links, 'HKCU:\Software\Selkies\Client') {
        Assert (-not (Test-Path $left)) "$left is gone"
    }
}

Invoke-Installer "/i `"$first`""
Assert ((Test-Path "$folder\selkies-client.exe") -and (Test-Path $shortcut)) 'the program and its shortcut are there'
Assert (-not (Test-Path $links)) 'nobody asked for the links'
Invoke-Installer "/x `"$first`""
Assert-Gone
Invoke-Installer "/i `"$first`" ADDLOCAL=ALL"
$command = "`"$folder\selkies-client.exe`" --open-url `"%1`""
Assert ((Get-ItemPropertyValue "$links\shell\open\command" '(default)') -eq $command) "links open with $command"
Assert ((Get-ItemPropertyValue $links 'URL Protocol') -eq '') 'and are marked as links'
foreach ($next in $candidate, $second) {
    Invoke-Installer "/i `"$next`""
    Assert (Test-Path "$folder\selkies-client.exe") "the program is there after the upgrade to $next"
    Assert ((Get-ItemPropertyValue "$links\shell\open\command" '(default)') -eq $command) 'and links still open with it'
}
Invoke-Installer "/i `"$first`"" 1603
Assert (Test-Path "$folder\selkies-client.exe") 'an older version is refused and changes nothing'
Invoke-Installer "/x `"$second`""
Assert-Gone
