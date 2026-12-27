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
#                     and Camera, with commas between
#   SELKIES_OPTIONAL_DRIVERS  optional third-party drivers to install: vdd, audio, gamepad
#                     (default: none; installs only Selkies; comma-separated), in a
#                     PowerShell started as administrator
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
    $Drivers = @()
    if ($env:SELKIES_OPTIONAL_DRIVERS) {
        $rawDrivers = $env:SELKIES_OPTIONAL_DRIVERS.ToLowerInvariant()
        $driverAliases = @{
            "vdd" = "vdd"
            "display" = "vdd"
            "audio" = "audio"
            "sound" = "audio"
            "vb-cable" = "audio"
            "cable" = "audio"
            "gamepad" = "gamepad"
            "vigembus" = "gamepad"
        }
        foreach ($item in ($rawDrivers -split "[,\s]+")) {
            if (-not $item) { continue }
            if (-not $driverAliases.ContainsKey($item)) {
                throw "Unknown SELKIES_OPTIONAL_DRIVERS entry '$item'. Use a comma-separated list of vdd, audio, and gamepad."
            }
            $driverName = $driverAliases[$item]
            if ($Drivers -notcontains $driverName) { $Drivers += $driverName }
        }
    }

    function Assert-FileHash([string]$Path, [string]$Expected, [string]$What) {
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
        if ($actual -ne $Expected.ToLowerInvariant()) {
            throw "Checksum mismatch for $What."
        }
    }

    function Assert-SignedBy([string]$Path, [string]$SubjectPrefix, [string]$What) {
        $signature = Get-AuthenticodeSignature -LiteralPath $Path
        $signer = $signature.SignerCertificate
        if ($signature.Status -ne "Valid" -or -not $signer -or -not $signer.Subject.StartsWith($SubjectPrefix)) {
            throw "$What signature is not valid or is not from $SubjectPrefix ($($signature.Status))."
        }
    }

    $what = if ($client) { 'Selkies Client' } else { 'Selkies' }
    # The list names the file: a pre-release's tag is a commit, its files' version is not
    $file = if ($client) { 'selkies-client-\d[^-]*-x86_64\.msi' } else { 'selkies-\d[^-]*-x86_64\.msi' }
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

    function Install-VirtualDisplayDriver([string]$TempRoot) {
        $existing = @(Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object { $_.InstanceId -like "ROOT\MTTVDD*" })
        if ($existing.Count -gt 0) {
            Write-Host "Virtual Display Driver is already installed."
            return
        }
        Write-Host "Installing Virtual Display Driver..."
        $vddUrl = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip"
        $vddSha256 = "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066"
        $nefUrl = "https://github.com/nefarius/nefcon/releases/download/v1.21.1/nefcon_v1.21.1.zip"
        $nefSha256 = "28292f4b1417484db6ad23c47ffc18ea99d3de3bdb3bbbe60c8ed11703a3780a"
        $vddZip = Join-Path $TempRoot "vdd.zip"
        $nefZip = Join-Path $TempRoot "nefcon.zip"
        Invoke-WebRequest -Uri $vddUrl -OutFile $vddZip -UseBasicParsing
        Invoke-WebRequest -Uri $nefUrl -OutFile $nefZip -UseBasicParsing
        Assert-FileHash $vddZip $vddSha256 "Virtual Display Driver 26.12.3"
        Assert-FileHash $nefZip $nefSha256 "nefcon 1.21.1"

        $vddDir = Join-Path $TempRoot "vdd"
        $nefDir = Join-Path $TempRoot "nefcon"
        Expand-Archive -LiteralPath $vddZip -DestinationPath $vddDir -Force
        Expand-Archive -LiteralPath $nefZip -DestinationPath $nefDir -Force
        $cat = Join-Path $vddDir "MttVDD.cat"
        $dll = Join-Path $vddDir "MttVDD.dll"
        $inf = Join-Path $vddDir "MttVDD.inf"
        foreach ($file in @($cat, $dll, $inf)) {
            if (-not (Test-Path -LiteralPath $file)) {
                throw "Virtual Display Driver package is missing $(Split-Path -Leaf $file)."
            }
        }
        Assert-SignedBy $cat "CN=SignPath Foundation" "Virtual Display Driver catalog"
        Assert-SignedBy $dll "CN=SignPath Foundation" "Virtual Display Driver DLL"

        $settingsDir = "C:\VirtualDisplayDriver"
        if (-not (Test-Path -LiteralPath $settingsDir)) {
            New-Item -ItemType Directory -Force -Path $settingsDir | Out-Null
        }
        $settingsSrc = Join-Path $vddDir "vdd_settings.xml"
        $settingsDst = Join-Path $settingsDir "vdd_settings.xml"
        if ((Test-Path -LiteralPath $settingsSrc) -and -not (Test-Path -LiteralPath $settingsDst)) {
            Copy-Item -LiteralPath $settingsSrc -Destination $settingsDst
        }

        $nefExe = Join-Path $nefDir "x64\nefconw.exe"
        if (-not (Test-Path -LiteralPath $nefExe)) {
            throw "nefcon package is missing x64\nefconw.exe."
        }
        Assert-SignedBy $nefExe "CN=Nefarius Software Solutions e.U." "nefcon"
        Push-Location $vddDir
        try {
            & $nefExe install $inf "Root\MttVDD" | Out-Null
            $code = $LASTEXITCODE
        } finally {
            Pop-Location
        }
        if ($code -ne 0) {
            throw "Virtual Display Driver installation exited with $code."
        }
        $found = $false
        for ($i = 0; $i -lt 20; $i++) {
            if (@(Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object { $_.InstanceId -like "ROOT\MTTVDD*" }).Count -gt 0) {
                $found = $true
                break
            }
            Start-Sleep -Seconds 1
        }
        if ($found) {
            Write-Host "Virtual Display Driver installed."
        } else {
            Write-Host "Virtual Display Driver installed; Windows may need a moment to enumerate it."
        }
    }

    function Install-VbCable([string]$TempRoot) {
        $existing = @(Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object {
            $_.FriendlyName -like "*CABLE*" -or $_.FriendlyName -like "*VB-Audio*"
        })
        if ($existing.Count -gt 0 -or (Get-Service -Name "VBAudioVBCable" -ErrorAction SilentlyContinue)) {
            Write-Host "VB-CABLE is already installed."
            return
        }
        Write-Host "Installing VB-CABLE..."
        $zipUrl = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip"
        $zipSha256 = "bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90"
        $zip = Join-Path $TempRoot "vbcable.zip"
        $dir = Join-Path $TempRoot "vbcable"
        Invoke-WebRequest -Uri $zipUrl -OutFile $zip -UseBasicParsing
        Assert-FileHash $zip $zipSha256 "VB-CABLE Driver Pack 46"
        Expand-Archive -LiteralPath $zip -DestinationPath $dir -Force
        $setup = Join-Path $dir "VBCABLE_Setup_x64.exe"
        if (-not (Test-Path -LiteralPath $setup)) {
            throw "VB-CABLE package is missing VBCABLE_Setup_x64.exe."
        }
        Assert-SignedBy $setup "CN=BUREL VINCENT" "VB-CABLE setup"
        $proc = Start-Process -FilePath $setup -ArgumentList @("-i", "-h") -WorkingDirectory $dir -Wait -PassThru
        if ($proc.ExitCode -notin @(0, 3010, 1641)) {
            throw "VB-CABLE setup exited with $($proc.ExitCode)."
        }
        Write-Host "VB-CABLE installed. Restart Windows if the device does not appear yet."
    }

    function Install-ViGEmBus([string]$TempRoot) {
        if (Get-Service -Name "ViGEmBus" -ErrorAction SilentlyContinue) {
            Write-Host "ViGEmBus is already installed."
            return
        }
        Write-Host "Installing ViGEmBus..."
        $url = "https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe"
        $expected = "89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a"
        $exe = Join-Path $TempRoot "ViGEmBusSetup.exe"
        Invoke-WebRequest -Uri $url -OutFile $exe -UseBasicParsing
        Assert-FileHash $exe $expected "ViGEmBus 1.22.0"
        Assert-SignedBy $exe "CN=Nefarius Software Solutions e.U." "ViGEmBus setup"
        $proc = Start-Process -FilePath $exe -ArgumentList @("/exenoui", "/qn", "/norestart") -Wait -PassThru
        if ($proc.ExitCode -notin @(0, 3010, 1641)) {
            throw "ViGEmBus setup exited with $($proc.ExitCode)."
        }
        Write-Host "ViGEmBus installed. Start Selkies with --gamepad-driver=vigembus to use gamepads."
    }

    $folder = Join-Path ([IO.Path]::GetTempPath()) "selkies-$([guid]::NewGuid())"
    New-Item -ItemType Directory $folder | Out-Null
    try {
        # Each file by its name here, and what its SHA-256 has to be
        $files = [ordered]@{}
        function Get-File([string]$as, [string]$from, [string]$sum) {
            try { Invoke-WebRequest $from -OutFile (Join-Path $folder $as) -UseBasicParsing }
            catch { Stop-Download $from $_ }
            if ((Get-FileHash (Join-Path $folder $as) -Algorithm SHA256).Hash -ne $sum) { Stop-Install "$from is not the file the release lists" }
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

        $how = ''
        if ($features) { $how = "ADDLOCAL=$((@('Selkies') + $features | Select-Object -Unique) -join ',')" }
        # The installer's last page would set the password of the administrator Windows asks for, who
        # may be somebody else; it is asked for below
        if (-not $client) { $how = "$how PASSWORDLATER=1" }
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
            $steps = "`$msi, `$how, `$channel = $(($file, $how, $channel | ForEach-Object $literal) -join ', ')`n" + @'
# What is said here is read in the window of the user, who could not see it in this one. The
# program there learns nothing of who speaks, and cannot act in their name
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $channel, [IO.Pipes.PipeDirection]::Out,
    [IO.Pipes.PipeOptions]::None, [Security.Principal.TokenImpersonationLevel]::Anonymous)
$pipe.Connect(30000)
$say = [IO.StreamWriter]::new($pipe)
$say.AutoFlush = $true

function Invoke-Program([string]$program, [string]$words) {
    $start = [Diagnostics.ProcessStartInfo]::new($program, $words)
    $start.UseShellExecute = $false
    foreach ($name in 'TEMP', 'TMP') { $start.EnvironmentVariables[$name] = $folder }
    foreach ($name in 'windir', 'SystemRoot') { $start.EnvironmentVariables[$name] = [Environment]::GetFolderPath('Windows') }
    $process = [Diagnostics.Process]::Start($start)
    $process.WaitForExit()
    $process.ExitCode
}
# A file that is open yet stays behind, where only administrators write
function Remove-Folder([string]$path) { try { [IO.Directory]::Delete($path, $true) } catch { } }

try {
    # Windows Installer keeps the path a product came from, and copies from there as SYSTEM to repair
    # it or to add a choice. So that folder stays, and nobody else can make one of its name. By the
    # registry, since a PowerShell of 32 bits is told of the folder for those programs
    $machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
    $programs = $machine.OpenSubKey('SOFTWARE\Microsoft\Windows\CurrentVersion').GetValue('ProgramFilesDir')
    $kept = [IO.Path]::Combine($programs, 'Selkies Setup')
    $own = [IO.Path]::Combine($kept, $files[1].Substring(0, 16))
    $isNew = -not [IO.Directory]::Exists($own)
    $rights = New-Rights
    Add-Right $rights 'S-1-5-32-545' 'ReadAndExecute'
    if (-not [IO.Directory]::Exists($kept)) { [void][IO.Directory]::CreateDirectory($kept, $rights) }
    if ($isNew) { [void][IO.Directory]::CreateDirectory($own, $rights) }
    [IO.File]::Copy([IO.Path]::Combine($folder, $msi), [IO.Path]::Combine($own, $msi), $true)

    $code = Invoke-Program ([IO.Path]::Combine([Environment]::SystemDirectory, 'msiexec.exe')) "/i `"$([IO.Path]::Combine($own, $msi))`" $how"

    # The version that is there keeps its installer, and no other does
    if (-not [IO.File]::Exists([IO.Path]::Combine($programs, 'Selkies', 'selkies.exe'))) { Remove-Folder $kept }
    elseif ($code -in 0, 3010) { foreach ($other in [IO.Directory]::GetDirectories($kept)) { if ($other -ne $own) { Remove-Folder $other } } }
    elseif ($isNew) { Remove-Folder $own }
} catch {
    $say.WriteLine($_.Exception.Message)
    $code = 24
} finally { $say.Dispose() }
$code
'@
            [IO.File]::WriteAllText((Join-Path $folder 'steps.ps1'), $steps)
            $files['steps.ps1'] = (Get-FileHash (Join-Path $folder 'steps.ps1') -Algorithm SHA256).Hash

            # The server's service runs as SYSTEM what is installed here, and any program of this
            # user can exchange a file in their folder while Windows asks. So the files are copied
            # to where only administrators write, and the copies checked. The sums stand in the
            # command Windows asks about, which is short, as Windows cuts a long one off.
            $given = $files.GetEnumerator() | ForEach-Object { $_.Key; $_.Value } | ForEach-Object $literal
            $script = "`$from = $($folder | ForEach-Object $literal); `$files = $($given -join ',');" + @'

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
    $good = $true;
    for ($i = 0; $i -lt $files.Count; $i += 2) {
        $copy = [IO.Path]::Combine($folder, $files[$i]);
        [IO.File]::Copy([IO.Path]::Combine($from, $files[$i]), $copy);
        $sum = [Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($copy));
        if ([BitConverter]::ToString($sum).Replace('-', '') -ne $files[$i + 1]) { $good = $false };
    };
    if ($good) { $code = & ([scriptblock]::Create([IO.File]::ReadAllText($copy))) };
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
        foreach ($driverName in $Drivers) {
            switch ($driverName) {
                "vdd" { Install-VirtualDisplayDriver $folder }
                "audio" { Install-VbCable $folder }
                "gamepad" { Install-ViGEmBus $folder }
            }
        }
    } finally { Remove-Item $folder -Recurse -Force -ErrorAction SilentlyContinue }

    Write-Host ''
    if ($client) {
        Write-Host "Selkies Client $version is installed, and in the Start menu. The rest: https://docs.selkies.io/main/client"
        return
    }
    $program = "$env:ProgramW6432\Selkies\selkies.exe"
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
}
