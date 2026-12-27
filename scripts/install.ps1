# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Installs Selkies on this Windows computer, or upgrades it:
#   irm https://docs.selkies.io/install.ps1 | iex
#
# Takes the installer of the newest release that has one, or else of the newest
# pre-release, checks it against the release's SHA256SUMS, and opens it, for
# which Windows asks for an administrator.
#
# Settings, by environment:
#   SELKIES_VERSION   the release to install in place of the newest, by its tag
#   SELKIES_CLIENT    1 for the native client in place of the server, for you
#                     alone and without an administrator
#   SELKIES_SILENT    1 to install without a dialog
#   SELKIES_FEATURES  what the dialog would have asked: any of Service, Firewall,
#                     and Camera, with commas between
#
# Runs in Windows PowerShell 5.1 and in PowerShell 7. A block of its own, so that
# nothing of it stays in the window it was pasted into, and half a download runs
# nothing. Such a window closes on `exit`, so what fails is thrown.
& {
    Set-StrictMode -Off
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell takes many times as long where it shows how far a download is
    $ProgressPreference = 'SilentlyContinue'

    $name = 'selkies-project/selkies'
    $repo = "https://github.com/$name"

    function Stop-Install([string]$why) { throw "install.ps1: $why" }

    # The lines of a release's SHA256SUMS; none where it cannot be had. Kept in
    # memory, where no other program changes them.
    function Get-Sums([string]$tag) {
        try { "$(Invoke-RestMethod "$repo/releases/download/$tag/SHA256SUMS" -UseBasicParsing)" -split '\r?\n' } catch { }
    }

    # The tag the newest release's page redirects to; no API, whose limit an address shares
    function Get-Newest {
        try { $answer = (Invoke-WebRequest "$repo/releases/latest" -Method Head -UseBasicParsing).BaseResponse } catch { return }
        $page = if ($answer.ResponseUri) { $answer.ResponseUri } else { $answer.RequestMessage.RequestUri }
        if ("$page" -match '/tag/([^/]+)$') { $Matches[1] }
    }

    if ($env:OS -ne 'Windows_NT') { Stop-Install 'this installs on Windows; for Linux see https://docs.selkies.io/native' }
    if ('AMD64' -notin $env:PROCESSOR_ARCHITECTURE, $env:PROCESSOR_ARCHITEW6432) {
        Stop-Install "there is no installer for $env:PROCESSOR_ARCHITECTURE"
    }
    $client = $env:SELKIES_CLIENT -in '1', 'true'
    $silent = $env:SELKIES_SILENT -in '1', 'true'
    $features = @("$env:SELKIES_FEATURES" -split '[,\s]+' | Where-Object { $_ })
    if ($client -and $features) { Stop-Install 'the native client has no SELKIES_FEATURES' }
    if ($features -and -not $silent) { Stop-Install 'SELKIES_FEATURES goes with SELKIES_SILENT=1; the dialog asks for them' }
    foreach ($feature in $features) {
        if ($feature -cnotin 'Selkies', 'Service', 'Firewall', 'Camera') {
            Stop-Install "there is no feature ${feature}: Service, Firewall, or Camera"
        }
    }
    $what = if ($client) { 'Selkies Client' } else { 'Selkies' }
    # The list names the file: a pre-release's tag is a commit, its files' version is not
    $file = if ($client) { 'selkies-client-\d[^-]*-x86_64\.msi' } else { 'selkies-\d[^-]*-x86_64\.msi' }
    $line = "^([0-9a-f]{64}) [ *]($file)`$"

    $kind = 'release'
    $version = $env:SELKIES_VERSION
    if ($version) {
        $sums = @(Get-Sums $version)
        if (-not $sums) { Stop-Install "could not download SHA256SUMS of $version" }
    } else {
        $version = Get-Newest
        if ($version) { $sums = @(Get-Sums $version) }
        if (-not ($sums -match $line)) {
            try { $all = Invoke-RestMethod "https://api.github.com/repos/$name/releases?per_page=100" -UseBasicParsing }
            catch { Stop-Install 'could not ask GitHub for its releases; name one in SELKIES_VERSION' }
            # A release goes before a pre-release, and then the newest
            $found = $all | Where-Object { -not $_.draft -and ($_.assets.name -match "^$file`$") } |
                Sort-Object prerelease, @{ Expression = 'created_at'; Descending = $true } | Select-Object -First 1
            if (-not $found) { Stop-Install "no release has an installer of $what for Windows" }
            $version = $found.tag_name
            if ($found.prerelease) {
                $kind = 'pre-release'
                Write-Host "No release has an installer of $what for Windows yet, so this is the newest pre-release."
            }
            $sums = @(Get-Sums $version)
            if (-not $sums) { Stop-Install "could not download SHA256SUMS of $version" }
        }
    }
    $listed = @($sums -match $line)[0]
    if (-not $listed) { Stop-Install "$kind $version has no installer of $what for Windows" }
    $sum, $file = $listed -split ' [ *]'
    Write-Host "$what ${version}: $file"

    $folder = Join-Path ([IO.Path]::GetTempPath()) "selkies-$([guid]::NewGuid())"
    New-Item -ItemType Directory $folder | Out-Null
    try {
        $msi = Join-Path $folder $file
        try { Invoke-WebRequest "$repo/releases/download/$version/$file" -OutFile $msi -UseBasicParsing }
        catch { Stop-Install "could not download $file" }
        $wrong = "$file is not the file the release lists"
        if ((Get-FileHash $msi -Algorithm SHA256).Hash -ne $sum) { Stop-Install $wrong }

        $how = ''
        if ($features) { $how = "ADDLOCAL=$((@('Selkies') + $features | Select-Object -Unique) -join ',')" }
        if ($silent) { $how = "$how /qn /norestart".Trim() }
        if ($client) {
            $run = Start-Process msiexec.exe "/i `"$msi`" $how" -Wait -PassThru
        } else {
            # The server's service runs as SYSTEM what is installed here, and any program of this
            # user can exchange a file in their folder while Windows asks. So what runs as
            # administrator takes a copy where only administrators write, and checks that one. It
            # calls .NET alone: a command of PowerShell may come out of a folder of the user's.
            $given = $msi, $sum, $how | ForEach-Object {
                "'$([Management.Automation.Language.CodeGeneration]::EscapeSingleQuotedStringContent($_))'"
            }
            $script = "`$msi, `$sum, `$how = $($given -join ', ');" + @'

$ErrorActionPreference = 'Stop';
$code = 23;
$rights = [Security.AccessControl.DirectorySecurity]::new();
$rights.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'));
$rights.SetAccessRuleProtection($true, $false);
foreach ($who in 'S-1-5-32-544', 'S-1-5-18') {
    $who = [Security.Principal.SecurityIdentifier]::new($who);
    $rights.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($who, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'));
};
$folder = [IO.Path]::Combine([Environment]::GetFolderPath('Windows'), 'Temp', 'selkies-' + [guid]::NewGuid());
[void][IO.Directory]::CreateDirectory($folder, $rights);
try {
    $copy = [IO.Path]::Combine($folder, [IO.Path]::GetFileName($msi));
    [IO.File]::Copy($msi, $copy);
    $hash = [Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($copy));
    if ([BitConverter]::ToString($hash).Replace('-', '') -eq $sum) {
        $installer = [IO.Path]::Combine([Environment]::SystemDirectory, 'msiexec.exe');
        $run = [Diagnostics.Process]::Start($installer, ('/i {0}{1}{0} {2}' -f [char]34, $copy, $how));
        $run.WaitForExit();
        $code = $run.ExitCode;
    };
} finally { try { [IO.Directory]::Delete($folder, $true) } catch { } };
exit $code
'@ -replace '\r?\n\s*', ' '
            $window = if ($silent) { 'Hidden' } else { 'Normal' }
            $shell = "$env:windir\System32\WindowsPowerShell\v1.0\powershell.exe"
            Write-Host 'Windows asks for an administrator now.'
            try { $run = Start-Process $shell "-NoProfile -Command `"$script`"" -Verb RunAs -WindowStyle $window -Wait -PassThru }
            catch { Stop-Install "nothing was installed: $_" }
        }
        switch ($run.ExitCode) {
            0 { }
            23 { Stop-Install $wrong }
            1602 { Stop-Install 'nothing was installed: the installer was closed' }
            3010 { Write-Host 'Restart Windows to finish.' }
            default {
                $why = if ($silent) { '; without SELKIES_SILENT it says why' }
                Stop-Install "Windows Installer ended with $_$why"
            }
        }
    } finally { Remove-Item $folder -Recurse -Force -ErrorAction SilentlyContinue }

    Write-Host ''
    if ($client) {
        Write-Host "Selkies Client $version is installed, and in the Start menu. The rest: https://docs.selkies.io/main/client"
        return
    }
    Write-Host "Selkies $version is installed. In the Start menu:"
    Write-Host ''
    Write-Host '    Selkies password    sets the password, unless the installer did, and says where the page is'
    Write-Host '    Selkies server      starts the server, unless it starts when somebody signs in'
    Write-Host ''
    Write-Host 'The rest: https://docs.selkies.io/main/windows'
}
