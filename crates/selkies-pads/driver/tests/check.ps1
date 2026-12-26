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
    Assert ($code -eq 0 -and "$output" -match 'test result: ok\. 1 passed') $name
}
function Invoke-Step([string]$name) {
    # Shown as it comes, for a step that hangs
    $output = & $program --ignored --exact --nocapture $name 2>&1 | ForEach-Object { Write-Host $_; "$_" }
    Assert-Passed $LASTEXITCODE $output $name
}

$version = [Environment]::OSVersion.Version
$filter = Test-Path (Join-Path $env:SystemRoot 'INF\xinputhid.inf')
Write-Host "Windows $version; its filter for XInput pads is here: $filter"
# What the package takes from Windows, whose reference does not say in which editions they are
$missing = 'System32\VhfUm.dll', 'System32\drivers\vhf.sys', 'INF\hidvhf.inf', 'INF\wudfrd.inf' |
    Where-Object { -not (Test-Path (Join-Path $env:SystemRoot $_)) }
Assert (-not $missing) "this Windows has all the package takes from it (missing: $missing)"
# GitHub's images have it on. The driver does not ask for it, which only a machine without it shows.
if (& bcdedit.exe | Select-String 'testsigning\s+Yes') {
    Write-Host '::warning::Test signing is on here, so this run does not show that the driver goes without it.'
}
# What the framework writes about a driver that fails, off by default
& wevtutil.exe set-log Microsoft-Windows-DriverFrameworks-UserMode/Operational /enabled:true /quiet:true

$certificate = (Get-Item "$Package/*.cer").FullName
foreach ($store in 'Root', 'TrustedPublisher') {
    & certutil.exe -f -addstore $store $certificate | Out-Null
    Assert ($LASTEXITCODE -eq 0) "this machine trusts the certificate of this run ($store)"
}
$signature = Get-AuthenticodeSignature (Join-Path $folder 'driver\selkies-pads.cat')
Assert ($signature.Status -eq 'Valid') "the catalog is signed: $($signature.StatusMessage)"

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
# Not New-LocalUser, which some releases of PowerShell 7 cannot load; no more than 14 characters, as
# `net user` asks about a longer password
$password = "Aa1!$("$([guid]::NewGuid())".Substring(0, 8))"
& net.exe user selkies-other $password /add | Out-Null
Assert ($LASTEXITCODE -eq 0) 'there is another account'
$other = [pscredential]::new("$env:COMPUTERNAME\selkies-other", (ConvertTo-SecureString $password -AsPlainText -Force))
$said = Join-Path $folder 'step_5.txt'
$run = Start-Process $program '--ignored --exact step_5_another_account_is_refused' `
    -Credential $other -WorkingDirectory $folder -RedirectStandardOutput $said -Wait -PassThru
Get-Content $said | Write-Host
Assert-Passed $run.ExitCode (Get-Content $said) 'step_5_another_account_is_refused'

Invoke-Step 'step_6_uninstall'
Assert ((Get-Devices).Count -eq 0) 'the device is gone'
Assert ((Get-Packages).Count -eq 0) 'the package is gone'
Assert ((Get-Pads).Count -eq 0) 'no gamepad is left'
if (-not $filter) {
    Write-Host '::warning::XInput was not checked: this Windows has no filter for it (xinputhid), which Windows 11 has.'
}
