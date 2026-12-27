# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Run scripts/install.ps1 as the line in the docs does, over a release that is a
# folder here: its installer, and the SHA256SUMS this makes. What others make is
# downloaded from them. With -Exchange the
# file becomes another one once it was checked, as Windows asks for the
# administrator.
#
# Usage: install-from-folder.ps1 <installer> [-Exchange]
param([Parameter(Mandatory)][string]$Installer, [switch]$Exchange)
$ErrorActionPreference = 'Stop'

# A function goes before a command of PowerShell of the same name
function Invoke-RestMethod([string]$Uri, [switch]$UseBasicParsing) {
    if ($Uri -like '*/attestations/sha256:*') { return [pscustomobject]@{ attestations = @('one') } }
    if ($Uri -notlike '*/releases/download/here/SHA256SUMS') { throw "nobody serves $Uri" }
    "$((Get-FileHash $Installer -Algorithm SHA256).Hash.ToLower())  $(Split-Path -Leaf $Installer)`n"
}
function Invoke-WebRequest([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
    if ($Uri -like "*/releases/download/here/$(Split-Path -Leaf $Installer)") { Copy-Item $Installer $OutFile }
    else { Microsoft.PowerShell.Utility\Invoke-WebRequest @PSBoundParameters }
}
if ($Exchange) {
    function Start-Process {
        Get-ChildItem "$([IO.Path]::GetTempPath())selkies-*\selkies-*.msi" | ForEach-Object { [IO.File]::AppendAllText($_.FullName, 'x') }
        Microsoft.PowerShell.Management\Start-Process @args
    }
}
if (-not $env:SELKIES_VERSION) { $env:SELKIES_VERSION = 'here' }
Get-Content -Raw "$PSScriptRoot\..\install.ps1" | Invoke-Expression
