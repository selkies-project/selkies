# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the gamepad driver's package for Windows on x86_64: selkies-pads.dll,
# selkies-pads.inf, and selkies-pads.cat, the catalog Windows checks the other
# two against. It needs Visual Studio's C++ tools, the Windows Driver Kit, and
# Rust with the target x86_64-pc-windows-msvc.
#
# Nothing here signs. The catalog is what a signature belongs on, once the other
# two are as they will be; Windows installs no package without one.
#
# Usage: build.ps1 <output directory> [<version>]
param([Parameter(Mandatory)][string]$Out, [string]$Version = '0.0.1.dev0')
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'

# Run a tool and stop where it fails
function Invoke-Tool([string]$tool, [string[]]$arguments) {
    Write-Host "$(Split-Path -Leaf $tool) $arguments"
    & $tool @arguments
    if ($LASTEXITCODE -ne 0) { throw "$tool ended with $LASTEXITCODE" }
}

if ($Version -notmatch '^(\d+)\.(\d+)\.(\d+)') { throw "$Version does not begin with three numbers" }
$numbers = $Matches[1..3] + '0'

# The newest kit with VHF's library for user mode
$kits = 'WOW6432Node\', '' |
    ForEach-Object { Get-ItemProperty "HKLM:\SOFTWARE\${_}Microsoft\Windows Kits\Installed Roots" -ErrorAction SilentlyContinue } |
    Where-Object KitsRoot10 | Select-Object -First 1 -ExpandProperty KitsRoot10
if (-not $kits) { throw 'no Windows kit' }
$sdk = Get-ChildItem (Join-Path $kits 'Lib') -Directory |
    Where-Object { Test-Path (Join-Path $_ 'um\x64\VhfUm.lib') } |
    Sort-Object { [version]$_.Name } | Select-Object -Last 1 -ExpandProperty Name
if (-not $sdk) { throw "no Windows Driver Kit under $kits" }
function Get-Kit([string]$path) {
    $found = Join-Path $kits $path
    if (-not (Test-Path $found)) { throw "the kit has no $path" }
    $found
}

# The C++ tools' environment, as their own script sets it for this kit
$where = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vars = & $where -latest -products * -find 'VC\Auxiliary\Build\vcvars64.bat' | Select-Object -First 1
if (-not $vars) { throw 'no C++ tools of Visual Studio' }
cmd /d /c "`"$vars`" $sdk > nul && set" | ForEach-Object {
    $name, $value = $_ -split '=', 2
    if ($name) { Set-Item "env:$name" $value }
}

New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path
$work = Join-Path $Out 'obj'
New-Item -ItemType Directory -Force $work | Out-Null

# What reads a client's and a game's bytes, in Rust, as a static library
$env:RUSTFLAGS = '-C target-feature=+crt-static'
$env:CARGO_TARGET_DIR = Join-Path $work 'target'
Invoke-Tool 'cargo' @('rustc', '--locked', '--release', '--manifest-path', (Join-Path $here '..\Cargo.toml'),
    '--features', 'driver', '--crate-type', 'staticlib', '--target', $target, '--', '-C', 'panic=abort')

Set-Content (Join-Path $work 'version.h') "#define NUMBERS $($numbers -join ',')", "#define VERSION `"$Version`""
Invoke-Tool 'rc' @('/nologo', "/i$work", "/fo$work\selkies-pads.res", (Join-Path $here 'selkies-pads.rc'))
# The framework's version is the one the INF names. The C library is linked in, as the host process
# has none to offer. C4324, a structure padded for its alignment, is of the framework's own headers.
Invoke-Tool 'cl' @('/nologo', '/c', '/W4', '/wd4324', '/WX', '/O2', '/GS', '/guard:cf', '/Zi', '/MT',
    '/D_WIN64', '/D_AMD64_', '/DWIN32_LEAN_AND_MEAN', '/DUMDF_DRIVER',
    '/DUMDF_VERSION_MAJOR=2', '/DUMDF_VERSION_MINOR=15',
    '/D_WIN32_WINNT=0x0A00', '/DWINVER=0x0A00', '/DNTDDI_VERSION=0x0A00000B',
    "/I$(Get-Kit 'Include\wdf\umdf\2.15')", "/Fo$work\driver.obj", "/Fd$work\driver.pdb",
    (Join-Path $here 'driver.c'))
# Not /integritycheck: Windows would load nothing then that Microsoft did not sign itself
Invoke-Tool 'link' @('/nologo', '/dll', '/debug', '/release', '/opt:ref', '/opt:icf', '/guard:cf',
    '/dynamicbase', '/nxcompat', '/subsystem:windows,10.0',
    "/out:$Out\selkies-pads.dll", "/pdb:$work\selkies-pads.pdb", "/implib:$work\selkies-pads.lib",
    "/libpath:$(Get-Kit "Lib\$sdk\um\x64")", "/libpath:$(Get-Kit 'Lib\wdf\umdf\x64\2.15')",
    "$work\driver.obj", "$work\selkies-pads.res",
    (Join-Path $env:CARGO_TARGET_DIR "$target\release\selkies_pads.lib"),
    'WdfDriverStubUm.lib', 'VhfUm.lib', 'ntdll.lib', 'kernel32.lib')

$inf = Join-Path $Out 'selkies-pads.inf'
Copy-Item (Join-Path $here 'selkies-pads.inf') $inf
Invoke-Tool (Get-Kit "bin\$sdk\x64\stampinf.exe") @('-f', $inf, '-a', 'amd64', '-d', '*', '-v', ($numbers -join '.'))
Invoke-Tool (Get-Kit "Tools\$sdk\x64\infverif.exe") @('/v', '/w', $inf)
# The catalog names the Windows versions it is for, those of the INF that every release of this kit
# knows: 25H2, which later ones do, is 24H2 (GE) to a driver. The tool takes a folder of the
# package's files and nothing else.
$package = Join-Path $work 'package'
New-Item -ItemType Directory -Force $package | Out-Null
Copy-Item $inf, (Join-Path $Out 'selkies-pads.dll') $package
Invoke-Tool (Get-Kit "bin\$sdk\x86\Inf2Cat.exe") @("/driver:$package",
    '/os:10_CO_X64,10_NI_X64,10_GE_X64,Server2025_X64', '/uselocaltime')
Copy-Item (Join-Path $package 'selkies-pads.cat') $Out
Get-ChildItem $Out -File | Format-Table Name, Length
