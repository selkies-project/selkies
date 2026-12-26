# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's program for Windows on a machine that has none of the tools it was built
# with: it says its version and answers its interface's checks into a pipe, states its product and
# publisher, and puts its window up without a console beside it.
#
# Usage: verify-client.ps1 <the program> [<picture of the screen>]
param([Parameter(Mandatory)][string]$Program, [string]$Picture)
$ErrorActionPreference = 'Stop'

function Assert([bool]$holds, [string]$what) {
    if (-not $holds) { throw "not so: $what" }
    Write-Host "ok: $what"
}

$version = & $Program --version | Out-String
Assert ($LASTEXITCODE -eq 0 -and $version -match '^selkies-client \d') "the program runs: $version"
$answer = '{"cmd":"hello"}' | & $Program --agent | Out-String
Assert ($answer.StartsWith('{')) 'the interface answers'
$fields = (Get-Item $Program).VersionInfo
Assert ($fields.ProductName -eq 'Selkies' -and $fields.CompanyName -eq 'Selkies Project') 'it names its product and publisher'
Add-Type -AssemblyName System.Drawing
Assert ($null -ne [Drawing.Icon]::ExtractAssociatedIcon((Get-Item $Program).FullName)) 'it has an icon'

$data = Join-Path ([IO.Path]::GetTempPath()) 'selkies-client-check'
$log = "$data.log"
$client = Start-Process $Program -ArgumentList '--data-dir', $data -RedirectStandardError $log -PassThru
try {
    for ($waited = 0; $waited -lt 30 -and -not $client.HasExited -and -not $client.MainWindowHandle; $waited++) {
        Start-Sleep 1
        $client.Refresh()
    }
    if ($client.HasExited -or -not $client.MainWindowHandle) { Get-Content $log | Write-Host }
    Assert (-not $client.HasExited -and $client.MainWindowHandle) "its window is up: $($client.MainWindowTitle)"
    Start-Sleep 5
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
    if (-not $client.HasExited) { $client.Kill() }
}
