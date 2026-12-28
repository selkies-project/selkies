# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Installs Selkies on this Windows computer, or upgrades it:
#   irm https://docs.selkies.io/install.ps1 | iex
#
# Takes the installer of the newest release that has one, or else of the newest
# pre-release, checks it against the release's SHA256SUMS, asks GitHub whether
# the project built it, and opens it, for which Windows asks for an administrator.
# It stays in Program Files\Selkies Setup, where Windows finds it for a repair.
#
# Settings, by environment:
#   SELKIES_VERSION   the release to install in place of the newest, by its tag
#   SELKIES_CLIENT    1 for the native client in place of the server, for you
#                     alone and without an administrator
#   SELKIES_SILENT    1 to install without a dialog
#   SELKIES_FEATURES  what the dialog would have asked: any of Service, Firewall,
#                     and Camera, with commas between. What is installed and not
#                     named is taken back, as by a box without its tick
#   SELKIES_OPTIONAL_DRIVERS  drivers of others to install as well, with a comma
#                     between: vdd (Virtual Display Driver), audio (VB-CABLE)
#
# Runs in Windows PowerShell 5.1 and in PowerShell 7. A block of its own, so that
# nothing of it stays in the window it was pasted into, and half a download runs
# nothing. Such a window closes on `exit`, so what fails is thrown.
& {
    if ($ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') {
        throw 'install.ps1: a policy of this computer limits PowerShell; install by hand: https://docs.selkies.io/main/windows#by-hand'
    }
    Set-StrictMode -Off
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell takes many times as long where it shows how far a download is
    $ProgressPreference = 'SilentlyContinue'

    $name = 'selkies-project/selkies'
    $repo = "https://github.com/$name"

    function Stop-Install([string]$why) { throw "install.ps1: $why" }
    # What $what failed with, in the words of the system: a proxy, a name, a limit
    function Stop-Download([string]$what, $failed) {
        Stop-Install "could not download ${what}: $($failed.Exception.Message) The releases are at $repo/releases"
    }

    # By .NET: Get-FileHash is in a module, which Windows PowerShell does not find where it was started
    # with the module path of PowerShell 7
    function Get-Sha256([string]$path) {
        $stream = [IO.File]::OpenRead($path)
        try { [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($stream)).Replace('-', '') }
        finally { $stream.Dispose() }
    }

    # The lines of a release's SHA256SUMS, kept in memory, where no other program changes them
    function Get-Sums([string]$tag) {
        try { $list = Invoke-RestMethod "$repo/releases/download/$tag/SHA256SUMS" -UseBasicParsing }
        catch { Stop-Download "SHA256SUMS of $tag" $_ }
        "$list" -split '\r?\n'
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
    if (-not $silent -and -not [Environment]::UserInteractive) {
        Stop-Install 'nobody sees a dialog here; set SELKIES_SILENT=1'
    }
    if ($client -and $features) { Stop-Install 'the native client has no SELKIES_FEATURES' }
    if ($features -and -not $silent) { Stop-Install 'SELKIES_FEATURES goes with SELKIES_SILENT=1; the dialog asks for them' }
    foreach ($feature in $features) {
        if ($feature -cnotin 'Selkies', 'Service', 'Firewall', 'Camera') {
            Stop-Install "there is no feature ${feature}: Service, Firewall, or Camera"
        }
    }
    # Each is had from its maker, in this version alone. The device is known by its hardware ID;
    # Windows names it for its class, and a second one of the display would be a second monitor.
    $offered = @{
        vdd = @{
            Name = 'Virtual Display Driver 26.12.3'
            Device = 'Root\MttVDD'
            Say = 'Windows asks about its publisher, SignPath Foundation: choose Install if you trust it.'
            Files = @{
                'vdd.zip' = 'https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip',
                    '9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066'
                'nefcon.zip' = 'https://github.com/nefarius/nefcon/releases/download/v1.21.1/nefcon_v1.21.1.zip',
                    '28292f4b1417484db6ad23c47ffc18ea99d3de3bdb3bbbe60c8ed11703a3780a'
            }
        }
        audio = @{
            Name = 'VB-CABLE'
            Device = 'VBAudioVACWDM'
            # What its author asks of whoever installs it for others
            Say = 'It is donationware by VB-Audio, www.vb-cable.com: all participations are welcome, and professional use takes a licence.'
            Files = @{
                'cable.zip' = 'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip',
                    'bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90'
            }
        }
    }
    function Test-Device([string]$id) {
        $devices = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Enum\ROOT\*\*' -ErrorAction SilentlyContinue
        # One that Windows was refused the driver for has the ID, and no driver
        @($devices | Where-Object { $_.Driver -and @($_.HardwareID -like $id) }).Count -gt 0
    }
    $drivers = @()
    foreach ($driver in "$env:SELKIES_OPTIONAL_DRIVERS".ToLowerInvariant() -split '[,\s]+' | Where-Object { $_ } | Select-Object -Unique) {
        if (-not $offered.ContainsKey($driver)) { Stop-Install "there is no driver ${driver}: vdd or audio" }
        if ($client) { Stop-Install 'the native client has no SELKIES_OPTIONAL_DRIVERS' }
        $its = $offered[$driver]
        if (Test-Device $its.Device) { Write-Host "$($its.Name): a driver of this kind is there already, and stays as it is." }
        elseif ($silent -and $driver -eq 'vdd') {
            Write-Host "$($its.Name): left out. Windows asks about its publisher, and with SELKIES_SILENT nobody answers."
        } else { $drivers += $driver }
    }
    $what = if ($client) { 'Selkies Client' } else { 'Selkies' }
    # The list names the file: a pre-release's tag is a commit, its files' version is not. No other
    # character: the name becomes a path here, an address, and a word in what runs as administrator
    $file = if ($client) { 'selkies-client-\d[0-9A-Za-z._+]*-x86_64\.msi' } else { 'selkies-\d[0-9A-Za-z._+]*-x86_64\.msi' }
    $line = "^([0-9a-f]{64}) [ *]($file)`$"

    $kind = 'release'
    $version = $env:SELKIES_VERSION
    if ($version) {
        # A path in it would lead to the files of another repository
        if ($version -notmatch '^[0-9A-Za-z][0-9A-Za-z._+-]*$') { Stop-Install "$version is not the tag of a release" }
        $sums = @(Get-Sums $version)
    } else {
        $version = Get-Newest
        # The question below tells why, where GitHub is out of reach
        if ($version) { try { $sums = @(Get-Sums $version) } catch { } }
        if (-not ($sums -match $line)) {
            try { $all = Invoke-RestMethod "https://api.github.com/repos/$name/releases?per_page=100" -UseBasicParsing }
            catch { Stop-Download 'the list of releases' $_ }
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
        }
    }
    $listed = @($sums -match $line)[0]
    if (-not $listed) { Stop-Install "$kind $version has no installer of $what for Windows" }
    $sum, $file = $listed -split ' [ *]'
    Write-Host "$what ${version}: $file"

    $folder = Join-Path ([IO.Path]::GetTempPath()) "selkies-$([guid]::NewGuid())"
    New-Item -ItemType Directory $folder | Out-Null
    try {
        # Each file by its name here, and what its SHA-256 has to be
        $files = [ordered]@{}
        function Get-File([string]$as, [string]$from, [string]$sum) {
            try { Invoke-WebRequest $from -OutFile (Join-Path $folder $as) -UseBasicParsing }
            catch { Stop-Download $from $_ }
            if ((Get-Sha256 (Join-Path $folder $as)) -ne $sum) { Stop-Install "$from is not the file it is known as" }
            $files[$as] = $sum
        }
        Get-File $file "$repo/releases/download/$version/$file" $sum

        # Who can exchange the file of a release can exchange its SHA256SUMS as well. GitHub also keeps
        # which files the workflows of this repository have built
        try { $built = @((Invoke-RestMethod "https://api.github.com/repos/$name/attestations/sha256:$sum" -UseBasicParsing).attestations).Count -gt 0 }
        catch {
            $built = [int]$_.Exception.Response.StatusCode -ne 404
            if ($built) { Write-Host "GitHub does not say whether the project built this file, which the release lists: $($_.Exception.Message)" }
        }
        if (-not $built) { Stop-Install "GitHub knows of no build of the project that made $file" }

        foreach ($driver in $drivers) {
            $its = $offered[$driver]
            Write-Host "$($its.Name): $($its.Say)"
            foreach ($as in $its.Files.Keys) { Get-File $as $its.Files[$as][0] $its.Files[$as][1] }
        }

        $how = ''
        if ($features) {
            $how = "ADDLOCAL=$((@('Selkies') + $features | Select-Object -Unique) -join ',')"
            $without = 'Service', 'Firewall', 'Camera' | Where-Object { $_ -notin $features }
            if ($without) { $how = "$how REMOVE=$($without -join ',')" }
        }
        # The installer's last page would set the password of the administrator Windows asks for, who
        # may be somebody else; it is asked for below
        if (-not $client) { $how = "$how PASSWORDLATER=1" }
        # With a removal the program is gone, which alone knows all that it keeps of a user. Where this
        # window has an administrator's rights already, the installer runs as the same user and clears it
        $program = "$env:ProgramW6432\Selkies\selkies.exe"
        $copy = Join-Path $folder 'selkies.exe'
        $user = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
        $elevated = $user.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
        if (-not $client -and -not $elevated -and (Test-Path $program)) {
            try { Copy-Item $program $copy } catch { Remove-Item $copy -Force -ErrorAction SilentlyContinue }
        }
        if ($silent) { $how = "$how /qn /norestart" }
        $how = $how.Trim()
        if ($client) {
            $run = Start-Process msiexec.exe "/i `"$(Join-Path $folder $file)`" $how" -Wait -PassThru
        } else {
            $literal = { "'$([Management.Automation.Language.CodeGeneration]::EscapeSingleQuotedStringContent($_))'" }
            $channel = "selkies-$([guid]::NewGuid())"

            # What runs as administrator, once the loader below has checked it. It calls .NET alone, and
            # names no program by a variable of the user's: a command of PowerShell may come out of a
            # folder of theirs. What .NET itself is told by their variables stays with them.
            $steps = "`$msi, `$how, `$channel = $(($file, $how, $channel | ForEach-Object $literal) -join ', ')`n" +
                "`$drivers = @($(($drivers | ForEach-Object $literal) -join ', '))`n" +
                "`$patience = $(if ($silent) { 600000 } else { -1 })`n" +
                "`$files = [ordered]@{ $(($files.Keys | ForEach-Object { "$($_ | ForEach-Object $literal) = '$($files[$_])'" }) -join '; ') }`n" + @'
# What is said here is read in the window of the user, who could not see it in this one. The
# program there learns nothing of who speaks, and cannot act in their name
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $channel, [IO.Pipes.PipeDirection]::Out,
    [IO.Pipes.PipeOptions]::None, [Security.Principal.TokenImpersonationLevel]::Anonymous)
$pipe.Connect(30000)
$say = [IO.StreamWriter]::new($pipe)
$say.AutoFlush = $true

# A file of the user's folder, copied to where only administrators write. The copy is checked
function Copy-Checked([string]$name) {
    $copy = [IO.Path]::Combine($folder, $name)
    [IO.File]::Copy([IO.Path]::Combine($from, $name), $copy)
    $hash = [Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($copy))
    [BitConverter]::ToString($hash).Replace('-', '') -eq $files[$name]
}
function Invoke-Program([string]$program, [string]$words, [int]$limit = -1) {
    $start = [Diagnostics.ProcessStartInfo]::new($program, $words)
    $start.UseShellExecute = $false
    $start.WorkingDirectory = [IO.Path]::GetDirectoryName($program)
    foreach ($name in 'TEMP', 'TMP') { $start.EnvironmentVariables[$name] = $folder }
    foreach ($name in 'windir', 'SystemRoot') { $start.EnvironmentVariables[$name] = [Environment]::GetFolderPath('Windows') }
    $process = [Diagnostics.Process]::Start($start)
    if (-not $process.WaitForExit($limit)) {
        $process.Kill()
        throw "it did not end within $($limit / 60000) minutes"
    }
    $process.ExitCode
}
function Expand-File([string]$zip) {
    [void][Reflection.Assembly]::Load('System.IO.Compression.FileSystem, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089')
    $to = [IO.Path]::Combine($folder, [IO.Path]::GetFileNameWithoutExtension($zip))
    [IO.Compression.ZipFile]::ExtractToDirectory([IO.Path]::Combine($folder, $zip), $to)
    $to
}
function Install-Display {
    # The folder of its settings, where everybody reads and administrators alone write. One that is
    # there has to be the administrators' or SYSTEM's, and no link to one
    $place = 'C:\VirtualDisplayDriver'
    $is = [IO.Directory]::Exists($place)
    if ($is) {
        $owner = [IO.Directory]::GetAccessControl($place, 'Owner').GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -notin 'S-1-5-32-544', 'S-1-5-18' -or ([IO.File]::GetAttributes($place) -band [IO.FileAttributes]::ReparsePoint)) {
            throw "$place is there already and is not the administrators', so it was left out. Remove that folder, or hand it to them: https://docs.selkies.io/main/windows-drivers"
        }
    }
    $from = Expand-File 'vdd.zip'
    # Made elsewhere and moved there whole, which fails where there is one
    if (-not $is) {
        $settings = [IO.Path]::Combine($folder, 'settings')
        [void][IO.Directory]::CreateDirectory($settings, $rights)
        [IO.File]::Copy([IO.Path]::Combine($from, 'vdd_settings.xml'), [IO.Path]::Combine($settings, 'vdd_settings.xml'))
        [IO.Directory]::Move($settings, $place)
    }
    $nefcon = [IO.Path]::Combine((Expand-File 'nefcon.zip'), 'x64', 'nefconw.exe')
    $ended = Invoke-Program $nefcon "install `"$([IO.Path]::Combine($from, 'MttVDD.inf'))`" Root\MttVDD --no-duplicates" $patience
    # It makes the device before Windows asks, and leaves it there when the answer is no
    if ($ended -notin 0, 3010) { [void](Invoke-Program $nefcon 'remove Root\MttVDD' $patience) }
    $ended
}
# A file that is open yet stays behind, where only administrators write
function Remove-Folder([string]$path) { try { [IO.Directory]::Delete($path, $true) } catch { } }

$code = 23
try {
    $good = $true
    foreach ($name in $files.Keys) { if (-not (Copy-Checked $name)) { $good = $false } }
    if (-not $good) { return $code }

    # Windows Installer keeps the path a product came from, and copies from there as SYSTEM to repair
    # it or to add a choice. So that folder stays, and nobody else can make one of its name. By the
    # registry, since a PowerShell of 32 bits is told of the folder for those programs
    $machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
    $programs = $machine.OpenSubKey('SOFTWARE\Microsoft\Windows\CurrentVersion').GetValue('ProgramFilesDir')
    $selkies = [IO.Path]::Combine($programs, 'Selkies', 'selkies.exe')
    $installer = [IO.Path]::Combine([Environment]::SystemDirectory, 'msiexec.exe')
    $kept = [IO.Path]::Combine($programs, 'Selkies Setup')
    $own = [IO.Path]::Combine($kept, $files[$msi].Substring(0, 16))
    $isNew = -not [IO.Directory]::Exists($own)
    $rights = New-Rights
    Add-Right $rights 'S-1-5-32-545' 'ReadAndExecute'
    if (-not [IO.Directory]::Exists($kept)) { [void][IO.Directory]::CreateDirectory($kept, $rights) }
    if ($isNew) { [void][IO.Directory]::CreateDirectory($own, $rights) }
    [IO.File]::Copy([IO.Path]::Combine($folder, $msi), [IO.Path]::Combine($own, $msi), $true)

    $code = Invoke-Program $installer "/i `"$([IO.Path]::Combine($own, $msi))`" $how"

    # The version that is there keeps its installer, and no other does. Where it was installed by hand,
    # it has kept one itself, which stays the one that Windows knows
    if (-not [IO.File]::Exists($selkies)) { Remove-Folder $kept }
    elseif ($code -in 0, 3010) {
        $known = $own
        $products = $machine.OpenSubKey('SOFTWARE\Classes\Installer\Products')
        foreach ($name in $products.GetSubKeyNames()) {
            $product = $products.OpenSubKey($name)
            if ($product.GetValue('ProductName') -ne 'Selkies') { continue }
            $source = "$($product.OpenSubKey('SourceList').GetValue('LastUsedSource'))" -replace '^n;\d+;' -replace '\\$'
            if ($source -and [IO.Path]::GetDirectoryName($source) -eq $kept -and [IO.Directory]::Exists($source)) { $known = $source }
        }
        foreach ($other in [IO.Directory]::GetDirectories($kept)) { if ($other -ne $known) { Remove-Folder $other } }
    } elseif ($isNew) { Remove-Folder $own }

    # Somebody who has Selkies closes its installer, and wants the drivers
    if ($code -eq 1602 -and $drivers -and [IO.File]::Exists($selkies)) { $code = 0 }
    if ($code -in 0, 3010 -and [IO.File]::Exists($selkies)) {
        foreach ($driver in $drivers) {
            try {
                $ended = switch ($driver) {
                    'vdd' { Install-Display }
                    'audio' { Invoke-Program ([IO.Path]::Combine((Expand-File 'cable.zip'), 'VBCABLE_Setup_x64.exe')) '-i -h' $patience }
                }
                if ($ended -in 3010, 1641) { $code = 3010 }
                elseif ($ended -ne 0) { $say.WriteLine(('{0}: its setup ended with 0x{1:X8}' -f $driver, $ended)) }
            } catch { $say.WriteLine("${driver}: $($_.Exception.Message)") }
        }
    }
} catch {
    $say.WriteLine($_.Exception.Message)
    $code = 24
} finally { $say.Dispose() }
$code
'@
            [IO.File]::WriteAllText((Join-Path $folder 'steps.ps1'), $steps)
            $sum = Get-Sha256 (Join-Path $folder 'steps.ps1')

            # The server's service runs as SYSTEM what is installed here, and any program of this
            # user can exchange a file in their folder while Windows asks. So the steps are copied to
            # where only administrators write, the copy is checked, and it does the same with each
            # file it needs. The command Windows asks about has the sum of the steps, which have the
            # others: it stays short, as Windows cuts a long one off.
            $script = "`$from, `$sum = $(($folder, $sum | ForEach-Object $literal) -join ', ');" + @'

$ErrorActionPreference = 'Stop';
function Add-Right($to, $who, $may) {
    $who = [Security.Principal.SecurityIdentifier]::new($who);
    $to.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($who, $may, 'ContainerInherit, ObjectInherit', 'None', 'Allow'));
};
function New-Rights {
    $new = [Security.AccessControl.DirectorySecurity]::new();
    $new.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'));
    $new.SetAccessRuleProtection($true, $false);
    Add-Right $new 'S-1-5-32-544' 'FullControl';
    Add-Right $new 'S-1-5-18' 'FullControl';
    $new;
};
$folder = [IO.Path]::Combine([Environment]::GetFolderPath('Windows'), 'Temp', 'selkies-' + [guid]::NewGuid());
[void][IO.Directory]::CreateDirectory($folder, (New-Rights));
$code = 23;
try {
    $steps = [IO.Path]::Combine($folder, 'steps.ps1');
    [IO.File]::Copy([IO.Path]::Combine($from, 'steps.ps1'), $steps);
    $hash = [Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($steps));
    if ([BitConverter]::ToString($hash).Replace('-', '') -eq $sum) { $code = & ([scriptblock]::Create([IO.File]::ReadAllText($steps))) };
} catch { $code = 24 } finally { try { [IO.Directory]::Delete($folder, $true) } catch { } };
exit $code
'@ -replace '\r?\n\s*', ' '
            $window = if ($silent) { 'Hidden' } else { 'Normal' }
            $shell = "$([Environment]::SystemDirectory)\WindowsPowerShell\v1.0\powershell.exe"
            $pipe = [IO.Pipes.NamedPipeServerStream]::new($channel, 'In', 1, 'Byte', 'Asynchronous')
            try {
                $come = $pipe.BeginWaitForConnection($null, $null)
                Write-Host 'Windows asks for an administrator now.'
                try { $run = Start-Process $shell "-NoProfile -Command `"$script`"" -Verb RunAs -WindowStyle $window -PassThru }
                catch { Stop-Install "nothing was installed: $_" }
                while (-not $come.IsCompleted -and -not $run.HasExited) { Start-Sleep -Milliseconds 100 }
                if ($come.IsCompleted) {
                    $pipe.EndWaitForConnection($come)
                    $reader = [IO.StreamReader]::new($pipe)
                    while ($null -ne ($said = $reader.ReadLine())) { Write-Host $said }
                }
                $run.WaitForExit()
            } finally { $pipe.Dispose() }
        }
        switch ($run.ExitCode) {
            0 { }
            23 { Stop-Install 'nothing was installed: a file changed after it was checked' }
            24 { Stop-Install "the administrator's part broke off. Is there room on the disk, and may that administrator read your files?" }
            1602 { Stop-Install 'nothing was installed: the installer was closed' }
            3010 { Write-Host 'Restart Windows to finish.' }
            default {
                $why = if ($silent) { '; without SELKIES_SILENT it says why' }
                Stop-Install "the installer ended with $_$why"
            }
        }
        # The installer has cleared the profile of the administrator Windows asked for, who may be
        # somebody else as well
        if ((Test-Path $copy) -and -not (Test-Path $program) -and (Test-Path "$env:LOCALAPPDATA\Selkies")) { & $copy service forget }
    } finally { Remove-Item $folder -Recurse -Force -ErrorAction SilentlyContinue }

    Write-Host ''
    if ($client) {
        Write-Host "Selkies Client $version is installed, and in the Start menu. The rest: https://docs.selkies.io/main/client"
        return
    }
    if (-not (Test-Path $program)) {
        Write-Host 'Selkies is removed.'
        return
    }
    if (-not $silent -and -not (Test-Path "$env:LOCALAPPDATA\Selkies\password.txt")) {
        & $program service password
        Write-Host ''
    }
    Write-Host "Selkies $version is installed. In the Start menu:"
    Write-Host ''
    Write-Host '    Selkies password    sets the password again, and says where the page is'
    Write-Host '    Selkies server      starts the server, unless it starts when somebody signs in'
    Write-Host ''
    Write-Host 'The rest: https://docs.selkies.io/main/windows'

    $missing = foreach ($driver in $drivers) {
        $its = $offered[$driver]
        if (Test-Device $its.Device) { Write-Host "$($its.Name) is installed." } else { $its.Name }
    }
    if ($missing) { Stop-Install "Selkies is installed, and these are not: $($missing -join ', ')" }
}
