# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Run scripts/install.ps1 as the line in the docs does, over a release that is a
# folder here: its installer, and the SHA256SUMS this makes. What others make is
# downloaded from them. With -Exchange the installer, or the steps the
# administrator's part runs, become another file once they were checked, as
# Windows asks for the administrator, and it says so. The other steps leave
# selkies-exchanged.txt in the public folder where they run. With -ListAs the
# SHA256SUMS has another name for the installer.
#
# Usage: install-from-folder.ps1 <installer> [-Exchange installer|steps] [-ListAs <name>]
param([Parameter(Mandatory)][string]$Installer, [ValidateSet('installer', 'steps')][string]$Exchange,
    [string]$ListAs = (Split-Path -Leaf $Installer))
$ErrorActionPreference = 'Stop'

function Get-Sum([string]$Path) {
    $stream = [IO.File]::OpenRead($Path)
    try { [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($stream)).Replace('-', '') }
    finally { $stream.Dispose() }
}

# A function goes before a command of PowerShell of the same name
function Invoke-RestMethod([string]$Uri, [switch]$UseBasicParsing) {
    if ($Uri -like '*/attestations/sha256:*') { return [pscustomobject]@{ attestations = @('one') } }
    if ($Uri -notlike '*/releases/download/here/SHA256SUMS') { throw "nobody serves $Uri" }
    "$((Get-Sum $Installer).ToLower())  $ListAs`n"
}
function Invoke-WebRequest([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
    if ($Uri -like "*/releases/download/here/$(Split-Path -Leaf $Installer)") {
        Copy-Item $Installer $OutFile
        $script:got = $OutFile
    }
    else { Microsoft.PowerShell.Utility\Invoke-WebRequest @PSBoundParameters }
}
if ($Exchange) {
    function Start-Process {
        $file = if ($Exchange -eq 'steps') { Join-Path (Split-Path $got) 'steps.ps1' } else { $got }
        $before = Get-Sum $file
        if ($Exchange -eq 'steps') { [IO.File]::WriteAllText($file, "[IO.File]::WriteAllText('$env:PUBLIC\selkies-exchanged.txt', 'ran'); 0") }
        else { [IO.File]::AppendAllText($file, 'x') }
        Write-Host "exchanged $(Split-Path -Leaf $file): $before is now $(Get-Sum $file)"
        Microsoft.PowerShell.Management\Start-Process @args
    }
}
if (-not $env:SELKIES_VERSION) { $env:SELKIES_VERSION = 'here' }
Get-Content -Raw "$PSScriptRoot\..\install.ps1" | Invoke-Expression
