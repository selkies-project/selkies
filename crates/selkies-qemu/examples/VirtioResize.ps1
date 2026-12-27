# SPDX-License-Identifier: MPL-2.0
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Dot-source in a regular 64-bit desktop PowerShell session so the example
# can check the executable path of a running 64-bit helper. Keep the returned
# process and call Stop-VirtioResize in a finally block to send 'q'.
# Closing stdin alone can leave the helper running.
<#
.SYNOPSIS
Start the matching vgpu3d resize helper on the signed-in desktop if missing.
.PARAMETER Sha256
The SHA-256 of viogpuap.exe from the trusted driver package.
.OUTPUTS
System.Diagnostics.Process for a new helper. Keep it until the session ends
and pass it to Stop-VirtioResize. A matching existing helper returns no
output ($null) and remains under its original owner's control.
.NOTES
Throws for an elevated or noninteractive session, an inactive service, a
service command other than the bare driver-store executable, an unexpected
helper hash or process, or a startup failure.
#>
function Start-VirtioResize {
    [CmdletBinding()]
    param([Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$Sha256)

    $ErrorActionPreference = 'Stop'
    $user = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
    if ($session -eq 0 -or $user.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this helper in the signed-in desktop without elevation.'
    }

    $service = Get-CimInstance Win32_Service -Filter "Name='vgpusrv'"
    if ($service.State -ne 'Running') { throw 'Start the vgpu3d resolution service first.' }
    $binary = $service.PathName.Trim('"')
    $store = [IO.Path]::Combine([Environment]::SystemDirectory, 'DriverStore', 'FileRepository')
    $pattern = '^' + [regex]::Escape($store) + '\\vgpu3d\.inf_amd64_[a-f0-9]+\\vgpusrv\.exe$'
    if ($binary -notmatch $pattern) { throw 'Expected the vgpu3d service in the driver store.' }
    $folder = [IO.Path]::GetDirectoryName($binary)
    $helper = Join-Path $folder 'viogpuap.exe'
    if ((Get-FileHash -LiteralPath $helper -Algorithm SHA256).Hash -ine $Sha256) {
        throw 'Unexpected viogpuap.exe. Use the hash from the trusted 3D driver package.'
    }

    $existing = @([Diagnostics.Process]::GetProcessesByName('viogpuap') |
        Where-Object { $_.SessionId -eq $session })
    if ($existing.Count) {
        if ($existing.Count -ne 1 -or $existing[0].MainModule.FileName -ine $helper) {
            throw 'Unexpected resolution helper in this session.'
        }
        return
    }

    $info = [Diagnostics.ProcessStartInfo]::new($helper)
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $folder
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    return [Diagnostics.Process]::Start($info)
}

<#
.SYNOPSIS
Ask the helper started by Start-VirtioResize to exit and dispose its handle.
.PARAMETER Process
Pass the result of Start-VirtioResize. A null handle leaves the session alone.
.NOTES
Throws if the command fails, the process exits with an error, or it takes
more than three seconds. A timeout does not guarantee that the helper exited.
#>
function Stop-VirtioResize {
    [CmdletBinding()]
    param([Parameter(Mandatory)][AllowNull()][Diagnostics.Process]$Process)

    if ($null -eq $Process) { return }
    try {
        if (!$Process.HasExited) {
            $Process.StandardInput.WriteLine('q')
            $Process.StandardInput.Close()
            if (!$Process.WaitForExit(3000)) { throw 'Resolution helper did not exit.' }
        }
        if ($Process.ExitCode -ne 0) { throw 'Resolution helper exited with an error.' }
    } finally {
        $Process.Dispose()
    }
}
