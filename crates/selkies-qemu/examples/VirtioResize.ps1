# Dot-source in a normal desktop PowerShell session, then keep the returned
# process until the session ends. The 3D helper exits when its stdin closes.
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

# A null handle means the service already supplied the helper for this user.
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
