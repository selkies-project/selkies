# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the gamepad driver on a machine that may be thrown away, as an
# administrator: install it with the server's own command, plug each gamepad in,
# read it as a game does, shake it, kill the process that held it, have another
# account refused, remove the driver, and find nothing of it left. The tests are
# those of tests/installed.rs.
#
# The package is signed with a certificate made for this run, which this machine
# is told to trust. No user is ever asked for that: a release has a publisher's.
#
# Usage: check.ps1 <folder of the package and its certificate> <the tests' program>
param([Parameter(Mandatory)][string]$Package, [Parameter(Mandatory)][string]$Tests)
$ErrorActionPreference = 'Stop'

function Assert([bool]$holds, [string]$what) {
    if (-not $holds) { throw "not so: $what" }
    Write-Host "ok: $what"
}
function Get-Devices { @(Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object { $_.HardwareID -contains 'ROOT\SelkiesPads' }) }
function Get-Packages { @(Get-WindowsDriver -Online | Where-Object { $_.OriginalFileName -like '*\selkies-pads.inf' }) }
# The gamepads by what they are to Windows, the device they come from being none
function Get-Pads { @(Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object { "$($_.HardwareID)" -match 'HID\\VID_(045E&PID_0B12|054C&PID_09CC)' }) }

# The program and its package as an installation has them, where every account may read them
$folder = Join-Path $env:ProgramData 'selkies-pads-check'
New-Item -ItemType Directory (Join-Path $folder 'driver') | Out-Null
Copy-Item "$Package/selkies-pads.*" (Join-Path $folder 'driver')
$program = Join-Path $folder 'installed.exe'
Copy-Item $Tests $program

# A name that is no test ends well too, with none passed
function Assert-Passed([int]$code, [string[]]$output, [string]$name) {
    $output | Write-Host
    Assert ($code -eq 0 -and "$output" -match 'test result: ok\. 1 passed') $name
}
function Invoke-Step([string]$name) {
    $output = & $program --ignored --exact --nocapture $name 2>&1 | ForEach-Object { "$_" }
    Assert-Passed $LASTEXITCODE $output $name
}

$version = [Environment]::OSVersion.Version
$filter = Test-Path (Join-Path $env:SystemRoot 'INF\xinputhid.inf')
Write-Host "Windows $version; its filter for XInput pads is here: $filter"
# What the package takes from Windows, whose reference does not say in which editions they are
foreach ($part in 'System32\VhfUm.dll', 'System32\drivers\vhf.sys', 'INF\hidvhf.inf', 'INF\wudfrd.inf') {
    Assert (Test-Path (Join-Path $env:SystemRoot $part)) "this Windows has $part"
}
Assert (-not (& bcdedit.exe | Select-String 'testsigning\s+Yes')) 'test signing is off'

$certificate = (Get-Item "$Package/*.cer").FullName
foreach ($store in 'Root', 'TrustedPublisher') {
    Import-Certificate $certificate -CertStoreLocation "Cert:\LocalMachine\$store" | Out-Null
}
$signature = Get-AuthenticodeSignature (Join-Path $folder 'driver\selkies-pads.cat')
Assert ($signature.Status -eq 'Valid') "the catalog is signed: $($signature.StatusMessage)"

try {
    Invoke-Step 'step_1_install'
    Assert ((Get-Devices).Count -eq 1) 'there is one device'
    Assert ((Get-Devices)[0].Status -eq 'OK') "it runs ($((Get-Devices)[0].Problem))"
    Assert ((Get-Packages).Count -eq 1) 'and one package'
    # Once more, as after an upgrade
    Invoke-Step 'step_1_install'
    Assert ((Get-Devices).Count -eq 1) 'there is still one device'

    Invoke-Step 'step_2_an_xbox_pad_is_read_and_shaken'
    Invoke-Step 'step_3_a_dualshock_4_is_read_shaken_and_lit'
    Invoke-Step 'step_4_the_pads_go_with_a_process_that_is_killed'
    Assert ((Get-Pads).Count -eq 0) 'no gamepad is left'

    # An account of the machine the driver was not installed for
    $password = ConvertTo-SecureString "Aa1!$([guid]::NewGuid())" -AsPlainText -Force
    New-LocalUser selkies-other -Password $password | Out-Null
    $other = [pscredential]::new("$env:COMPUTERNAME\selkies-other", $password)
    $said = Join-Path $folder 'step_5.txt'
    $run = Start-Process $program '--ignored --exact step_5_another_account_is_refused' `
        -Credential $other -WorkingDirectory $folder -RedirectStandardOutput $said -Wait -PassThru
    Assert-Passed $run.ExitCode (Get-Content $said) 'step_5_another_account_is_refused'
} catch {
    # What Windows itself wrote about it
    Get-Devices | Format-List * | Out-String | Write-Host
    Get-Content (Join-Path $env:SystemRoot 'INF\setupapi.dev.log') -Tail 200 | Write-Host
    Get-WinEvent 'Microsoft-Windows-DriverFrameworks-UserMode/Operational' -MaxEvents 50 -ErrorAction SilentlyContinue |
        Format-List TimeCreated, Message | Out-String | Write-Host
    throw
}

Invoke-Step 'step_6_uninstall'
Assert ((Get-Devices).Count -eq 0) 'the device is gone'
Assert ((Get-Packages).Count -eq 0) 'the package is gone'
Assert ((Get-Pads).Count -eq 0) 'no gamepad is left'
if (-not $filter) {
    Write-Host '::warning::XInput was not checked: this Windows has no filter for it (xinputhid), which Windows 11 has.'
}
