# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the Windows program and its installer on a machine that has neither, as
# an administrator. The bare program says its version. Then the installer
# refuses a folder it did not make, puts the programs in without a service or a
# firewall rule, and is removed; puts them in with both, repairs them, is
# upgraded with the arguments of the service kept, and is removed with nothing
# left behind but the user's own files. The programs state one product, version,
# and publisher. It breaks off at two places, which leaves things as they were,
# and is opened under the name of a second download. Then it takes the place of
# pre-releases that are out. Last, the one line of the docs (scripts/install.ps1)
# installs it.
#
# Usage: verify-msi.ps1 <folder of the program and the installer> <folder of the later installers>
param([Parameter(Mandatory)][string]$Media, [Parameter(Mandatory)][string]$Later)
$ErrorActionPreference = 'Stop'

$folder = Join-Path $env:ProgramFiles 'Selkies'
$first = (Get-Item "$Media/*.msi").FullName
# A pre-release and its release (later-installers.sh), whose programs have the same version
$candidate = (Get-Item "$Later/selkies-255.0.0rc1-*.msi").FullName
$second = (Get-Item "$Later/selkies-255.0.0-*.msi").FullName
$camera = 'HKLM:\Software\Classes\CLSID\{95F8F9F6-9056-4F2E-9038-F9480ABCF663}'
# Where the line for PowerShell keeps the installer
$setup = Join-Path $env:ProgramFiles 'Selkies Setup'
$source = 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\Selkies'
$shortcuts = 'Selkies server', 'Selkies password' | ForEach-Object { Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\$_.lnk" }
$log = Join-Path ([IO.Path]::GetTempPath()) 'selkies-msi.log'

function Assert([bool]$holds, [string]$what) {
    if (-not $holds) { throw "not so: $what" }
    Write-Host "ok: $what"
}

# Run Windows Installer without a dialog, and show its log where it ends with another code
function Invoke-Installer([string]$arguments, [int]$expected = 0) {
    $run = Start-Process msiexec.exe "$arguments /qn /l*v `"$log`"" -Wait -PassThru
    if ($run.ExitCode -ne $expected) {
        # Which files it wrote and why, then how it ended
        Select-String -SimpleMatch 'File: ', 'in use' $log | ForEach-Object Line | Write-Host
        Get-Content $log | Select-Object -Last 200 | Write-Host
    }
    Assert ($run.ExitCode -eq $expected) "msiexec $arguments ends with $expected (it was $($run.ExitCode))"
}

# A part the rest does not hang on: where it fails, the rest runs, and the script fails at its end
$failed = @()
function Invoke-Part([scriptblock]$part) {
    try { & $part }
    catch {
        $script:failed += "$_"
        Write-Host "::error::$_"
    }
}

function Get-Rules { @(Get-NetFirewallRule -DisplayName Selkies, 'Selkies in public networks', 'Selkies from other computers' -ErrorAction SilentlyContinue) }
# What is there once the rules are taken back and the service stays, however they were taken back
function Assert-Refused {
    $does = Get-Rules | ForEach-Object { "$($_.DisplayName) $($_.Action) $($_.Profile) $(($_ | Get-NetFirewallPortFilter).Protocol)" } | Sort-Object
    Assert (($does -join ', ') -eq 'Selkies from other computers Block Any TCP, Selkies from other computers Block Any UDP') "two rules keep every other computer out: $($does -join ', ')"
}
function Get-Installed { Get-CimInstance Win32_Service -Filter "Name='Selkies'" }

# The path Windows Installer copies from for a repair or another choice, as SYSTEM
function Get-Source {
    $product = Get-ChildItem HKLM:\SOFTWARE\Classes\Installer\Products | Where-Object { $_.GetValue('ProductName') -eq 'Selkies' }
    $list = Get-ItemProperty "$($product.PSPath)\SourceList"
    Join-Path ($list.LastUsedSource -replace '^n;\d+;') $list.PackageName
}
# Run a script as an account without rights, and give back what it left in $left
function Invoke-Plain([string]$script) {
    $try, $left = "$env:PUBLIC\selkies-try.ps1", "$env:PUBLIC\selkies-done.txt"
    Set-Content $try "`$left = '$left'`n$script"
    # net.exe asks about a password of more than 14 characters, and nobody answers
    $password = 'Aa1!' + [guid]::NewGuid().ToString('N').Substring(0, 10)
    net.exe user selkies-plain $password /add | Out-Null
    try {
        $who = [pscredential]::new("$env:COMPUTERNAME\selkies-plain", (ConvertTo-SecureString $password -AsPlainText -Force))
        $words = "-NoProfile -ExecutionPolicy Bypass -File `"$try`""
        Start-Process powershell.exe $words -Credential $who -WorkingDirectory $env:windir -WindowStyle Hidden -Wait
        Get-Content -Raw $left
    } finally {
        net.exe user selkies-plain /delete | Out-Null
        Remove-Item $try, $left -ErrorAction Ignore
    }
}
# What it can do to the installer at $msi: the names of all it was let do
function Get-Done([string]$msi) {
    Invoke-Plain @"
`$msi, `$setup = '$msi', '$setup'
`$own = [IO.Path]::GetDirectoryName(`$msi)
`$tries = [ordered]@{
    read = { [IO.File]::OpenRead(`$msi).Dispose() }
    write = { [IO.File]::OpenWrite(`$msi).Dispose() }
    delete = { [IO.File]::Delete(`$msi) }
    add = { [IO.File]::WriteAllText("`$own\other.msi", 'x') }
    'add beside it' = { [void][IO.Directory]::CreateDirectory("`$setup\other") }
    'move the folder' = { [IO.Directory]::Move(`$setup, "`$setup 2") }
    'make another' = { [void][IO.Directory]::CreateDirectory("`$setup 3") }
    'take rights' = { icacls.exe `$msi /grant 'Users:F' | Out-Null; if (`$LASTEXITCODE) { throw 'no' } }
}
`$done = foreach (`$name in `$tries.Keys) { try { & `$tries[`$name]; `$name } catch { } }
[IO.File]::WriteAllText(`$left, (`$done -join ', '))
"@
}

function Assert-Gone {
    Assert (-not (Test-Path $folder)) 'the folder is gone'
    Assert (-not (Test-Path $setup)) 'nor is the one of the installer left'
    Assert ($null -eq (Get-Installed)) 'no service is left'
    Assert ((Get-Rules).Count -eq 0) 'no firewall rule is left'
    Assert (-not (Test-Path 'HKLM:\Software\Selkies')) 'no key is left'
    Assert (-not (Test-Path $camera)) 'the class of the camera is gone'
    Assert ($null -eq (Get-Printer Selkies -ErrorAction SilentlyContinue)) 'no printer is left'
    Assert (@(Get-PrinterPort -ErrorAction SilentlyContinue | Where-Object Name -Like '*\Selkies\print\*').Count -eq 0) 'no port is left'
    Assert (-not (Test-Path $source)) 'no source of events is left'
    foreach ($shortcut in $shortcuts) { Assert (-not (Test-Path $shortcut)) "$shortcut is gone" }
}

Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
// The windows of consoles that come up at the screen while it looks
public static class Consoles {
    delegate bool Each(IntPtr window, IntPtr data);
    [DllImport("user32")] static extern bool EnumWindows(Each each, IntPtr data);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr window, StringBuilder name, int size);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder name, int size);
    static volatile bool looks;
    static Thread thread;
    static Dictionary<IntPtr, string> seen;
    static void Look(Dictionary<IntPtr, string> to) {
        EnumWindows((window, data) => {
            var name = new StringBuilder(256);
            GetClassNameW(window, name, 256);
            var kind = name.ToString();
            if (IsWindowVisible(window) && (kind == "ConsoleWindowClass" || kind == "CASCADIA_HOSTING_WINDOW_CLASS")) {
                GetWindowTextW(window, name, 256);
                if (!to.ContainsKey(window)) to[window] = name.ToString();
            }
            return true;
        }, IntPtr.Zero);
    }
    public static void Begin() {
        var before = new Dictionary<IntPtr, string>();
        Look(before);
        seen = new Dictionary<IntPtr, string>(before);
        looks = true;
        thread = new Thread(() => {
            while (looks) { Look(seen); Thread.Sleep(5); }
            foreach (var window in before.Keys) seen.Remove(window);
        });
        thread.Start();
    }
    public static string[] End() {
        looks = false;
        thread.Join();
        var titles = new string[seen.Count];
        seen.Values.CopyTo(titles, 0);
        return titles;
    }
}
'@
# Do something, and say which consoles came up meanwhile
function Get-Consoles([scriptblock]$act) {
    [Consoles]::Begin()
    try { & $act | Out-Host } finally { $script:consoles = [Consoles]::End() }
    $consoles
}

$version = & (Get-Item "$Media/*.exe").FullName --version
Assert ($LASTEXITCODE -eq 0 -and "$version" -match 'selkies .* web client: embedded') "the program runs: $version"

# A signature is held to these fields, so every program states the same: the version in the files' names
$expected = (Get-Item "$Media/*.exe").BaseName -replace '^selkies-(.+)-x86_64$', '$1'
function Assert-Fields([string]$program) {
    $fields = (Get-Item $program).VersionInfo
    Assert ($fields.ProductName -eq 'Selkies' -and $fields.CompanyName -eq 'Selkies Project') "$program names its product and publisher"
    Assert ($fields.ProductVersion -eq $expected -and $fields.FileVersion -eq $expected) `
        "$program is of version $expected (it says $($fields.ProductVersion) and $($fields.FileVersion))"
}
Assert-Fields (Get-Item "$Media/*.exe").FullName

# What changes the computer as SYSTEM is the library of the installer alone, which shows no window
Invoke-Part {
    $steps = pwsh -NoProfile -Command {
        $view = (New-Object -ComObject WindowsInstaller.Installer).OpenDatabase($args[0], 0).OpenView('SELECT `Action`, `Type` FROM `CustomAction`')
        $view.Execute()
        while ($row = $view.Fetch()) { (1, 2 | ForEach-Object { $row.GetType().InvokeMember('StringData', 'GetProperty', $null, $row, $_) }) -join ' ' }
    } -args $first
    $steps = @($steps | Where-Object { [int]($_ -split ' ')[1] -band 0x400 })
    $others = @($steps | Where-Object { ([int]($_ -split ' ')[1] -band 0x3f) -ne 1 })
    Assert ($steps.Count -gt 10 -and $others.Count -eq 0) "of $($steps.Count) steps none is a program that Windows Installer starts itself: $others"
}

New-Item -ItemType Directory $folder | Out-Null
Set-Content (Join-Path $folder 'version.dll') 'x'
Invoke-Installer "/i `"$first`"" 1603
Assert ([bool](Select-String -Quiet -SimpleMatch 'was not made by this installer' $log)) 'a folder made by hand is refused, and the log says so'
Remove-Item -Recurse $folder

# A service that the installer cannot see and that is in the way of its own
sc.exe create Selkies binPath= "$env:windir\System32\cmd.exe" | Out-Null
Remove-ItemProperty HKLM:\SYSTEM\CurrentControlSet\Services\Selkies ImagePath
Invoke-Installer "/i `"$first`" ADDLOCAL=Selkies,Service" 1603
Assert ([bool](Select-String -Quiet -SimpleMatch 'the Event Viewer has the reason' $log)) 'a service that cannot be made is told, and where the reason is'
sc.exe delete Selkies | Out-Null
Assert-Gone

# A file where the folder has to be, in place of a full disk
Set-Content $setup 'x'
Invoke-Part {
    try {
        Invoke-Installer "/i `"$first`""
        Assert ([bool](Select-String -Quiet -SimpleMatch 'could not keep a copy of itself' $log)) 'an installer that cannot keep itself is told, and Selkies is installed'
        $from = Get-Source
        Assert ($from -eq $first) "Windows still has the file that was opened: $from"
    } finally { Start-Process msiexec.exe "/x `"$first`" /qn" -Wait }
}
Remove-Item -Recurse $setup -ErrorAction Ignore
Assert-Gone

Invoke-Installer "/i `"$first`""
$listed = Get-ItemProperty HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object DisplayName -eq 'Selkies'
Assert ($null -ne $listed -and $listed.NoModify -ne 1) "Windows' settings offer to change the choices"
foreach ($program in 'selkies.exe', 'selkies-display-agent.exe') { Assert-Fields (Join-Path $folder $program) }
foreach ($shortcut in $shortcuts) { Assert (Test-Path $shortcut) "$shortcut is there" }
Assert ($null -eq (Get-Installed)) 'nobody asked for the service'
Assert ((Get-Rules).Count -eq 0) 'nobody asked for the firewall rule'
Assert (-not (Test-Path $camera) -and -not (Test-Path "$folder\selkies-camera.dll")) 'nobody asked for the camera'
Invoke-Part {
    $from = Get-Source
    Assert ($from.StartsWith("$setup\") -and (Test-Path $from)) "Windows has the installer at $from, and not where it was opened"
    Assert ((Get-FileHash $from).Hash -eq (Get-FileHash $first).Hash) 'which is the one that was opened'
    $done = Get-Done $from
    Assert ($done -eq 'read') "an account without rights reads it, and that is all: $done"
    Remove-Item (Join-Path $folder 'LICENSE.txt')
    Invoke-Installer "/fomus $($listed.PSChildName)"
    Assert (Test-Path (Join-Path $folder 'LICENSE.txt')) 'a repair brings a file back out of it'
}
Invoke-Installer "/i `"$first`" ADDLOCAL=Service"
$path = (Get-Installed).PathName
Assert ($path -notmatch '--public') "the service alone answers this computer alone: $path"
# By its top feature, and further down as Windows' settings do it
Invoke-Installer "/i `"$first`" REMOVE=Selkies"
Assert-Gone

Invoke-Installer "/i `"$first`" ADDLOCAL=ALL"
$service = Get-Installed
Assert ($service.State -eq 'Running') 'the service runs'
Assert ($service.PathName.StartsWith("`"$folder\selkies.exe`" ")) "its path is quoted: $($service.PathName)"
Assert ((Get-Item "$camera\InprocServer32").GetValue('') -eq "$folder\selkies-camera.dll") 'the class of the camera names its library'
Assert ((Get-Item "$camera\InprocServer32").GetValue('ThreadingModel') -eq 'Both') 'and any thread may use it'
Assert-Fields "$folder\selkies-camera.dll"
# In processes of their own, here and for the event log: what they load stays in use until they end
$made = pwsh -NoProfile -Command { $null -ne [Activator]::CreateInstance([Type]::GetTypeFromCLSID('95F8F9F6-9056-4F2E-9038-F9480ABCF663', $true)) }
Assert ($made -eq $true) 'COM makes the camera out of it'
# A password among the arguments is refused, which the event log keeps
& "$folder\selkies.exe" service install --basic-auth-password=secret
$entries = @(pwsh -NoProfile -Command { Get-WinEvent -LogName Application -MaxEvents 50 | Where-Object ProviderName -eq 'Selkies' | ForEach-Object Message })
Assert (@($entries -like 'The service was not installed: *').Count -gt 0) "the Event Viewer has the text of an entry: $($entries -join ' | ')"
$rules = Get-Rules
Assert ($rules.Count -eq 4) 'there are four rules, TCP and UDP for private and for public networks'
Assert ($service.PathName -match ' --public --enable-https ') 'the service beside them answers other computers, over HTTPS'
foreach ($rule in $rules) {
    $program = ($rule | Get-NetFirewallApplicationFilter).Program
    $does = if ($rule.DisplayName -eq 'Selkies') { 'Allow Private' } else { 'Block Public' }
    Assert ("$($rule.Action) $($rule.Profile)" -eq $does -and $rule.Direction -eq 'Inbound' -and $program -eq "$folder\selkies.exe") `
        "a rule is for $program alone, and what it does is $does"
}
$changes = [Security.AccessControl.FileSystemRights]'Write, Delete, DeleteSubdirectoriesAndFiles, ChangePermissions, TakeOwnership'
$others = (Get-Acl $folder).GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) | Where-Object {
    # Users, whoever is signed in, and everyone
    $_.IdentityReference.Value -in 'S-1-5-32-545', 'S-1-5-11', 'S-1-1-0' -and ($_.FileSystemRights -band $changes)
}
Assert ($null -eq $others) 'users only read the folder'

function Assert-Repair([string]$installer) {
    $before = Get-Installed
    Remove-Item (Join-Path $folder 'LICENSE.txt')
    Invoke-Installer "/fomus `"$installer`""
    Assert (Test-Path (Join-Path $folder 'LICENSE.txt')) 'a repair brings a file back'
    Assert ((Get-Installed).ProcessId -eq $before.ProcessId) 'a repair leaves the service running'
}
Invoke-Part { Assert-Repair $first }
# As the button of the installer has it, which writes the programs that are there anew
Invoke-Part {
    $before = Get-Installed
    Invoke-Installer "/fecmus `"$first`""
    $repaired = Get-Installed
    Assert ($repaired.State -eq 'Running' -and $repaired.ProcessId -ne $before.ProcessId) 'one that writes every program anew starts the service again, and asks for no restart of Windows'
    Assert ($repaired.PathName -eq $service.PathName) 'with its arguments'
}
Invoke-Part {
    Set-Service Selkies -StartupType Disabled
    try {
        Remove-Item (Join-Path $folder 'LICENSE.txt')
        Invoke-Installer "/fecmus `"$first`""
        Assert (Test-Path (Join-Path $folder 'LICENSE.txt')) 'a service that does not start is no reason to take a repair back'
        Assert ((Get-Installed).State -eq 'Stopped' -and [bool](Select-String -Quiet -SimpleMatch 'Step StartService: ' $log)) 'and the log has why it does not'
    } finally {
        Set-Service Selkies -StartupType Automatic
        Start-Service Selkies
    }
}
Invoke-Part {
    $shown = @(Get-Consoles { Start-Process ping.exe '-n 3 127.0.0.1' -Wait })
    if (-not $shown) { Write-Host '::warning::this session shows no consoles, so none of the installer was looked for' }
    $shown = @(Get-Consoles {
        Invoke-Installer "/i `"$first`" REMOVE=Service,Firewall"
        Invoke-Installer "/i `"$first`" ADDLOCAL=Service,Firewall"
        Invoke-Installer "/fecmus `"$first`""
    })
    Assert ($shown.Count -eq 0) "the installer's steps show none: $($shown -join ', ')"
    Assert ((Get-Installed).State -eq 'Running' -and (Get-Rules).Count -eq 4) 'and the service and the rules are there again'
}
# Whether Windows lets an account without rights have it repaired is Windows' affair
Invoke-Part {
    $before = Get-Installed
    $shown = @(Get-Consoles {
        $script:ended = Invoke-Plain @"
`$run = Start-Process msiexec.exe '/fa $($listed.PSChildName) /qn' -PassThru
`$null = `$run.Handle
`$ended = if (`$run.WaitForExit(180000)) { `$run.ExitCode } else { 'no end within 3 minutes' }
[IO.File]::WriteAllText(`$left, `$ended)
"@
    })
    Assert ($ended -match '^\d+\s*$') "a repair by an account without rights ends with $ended"
    # But for the one of the account's own shell
    $shown = @($shown | Where-Object { $_ -notmatch 'powershell' })
    Assert ($shown.Count -eq 0) "and shows no console: $($shown -join ', ')"
    $after = Get-Installed
    Assert ($after.State -eq 'Running' -and $after.PathName -eq $before.PathName) 'the service runs, with its arguments'
}
Invoke-Part {
    $before = Get-Installed
    Invoke-Installer "/i `"$first`" REMOVE=Camera"
    Assert (-not (Test-Path $camera)) 'the camera alone is removed'
    Invoke-Installer "/i `"$first`" ADDLOCAL=Camera"
    Assert (Test-Path $camera) 'and comes back'
    Assert ((Get-Installed).ProcessId -eq $before.ProcessId) 'and the service runs on through both'
}

& "$folder\selkies.exe" service uninstall
Assert (-not (Test-Path $source)) 'the program takes the source of events away with the service'
& "$folder\selkies.exe" service install --port 8099 --basic-auth-password-file AppData\Local\Selkies\password.txt
Assert ($LASTEXITCODE -eq 0) 'the service is installed with arguments of our own'
Assert ((Get-Item $source).GetValue('EventMessageFile') -eq "$folder\selkies.exe") 'and the program is the source of its events again'
$path = (Get-Installed).PathName
# As a release has it, whose programs have a version: these have none but zeros
Copy-Item "$env:windir\System32\where.exe" "$folder\selkies-display-agent.exe" -Force
Get-Rules | Where-Object { ($_ | Get-NetFirewallPortFilter).Protocol -eq 'TCP' } | Set-NetFirewallRule -RemoteAddress 192.0.2.1
$kept = Join-Path $env:LOCALAPPDATA 'Selkies'
'the password' | & "$folder\selkies.exe" service password
Assert ($LASTEXITCODE -eq 0 -and (Test-Path "$kept\password.txt")) 'a password is kept'
foreach ($next in $candidate, $second) {
    Invoke-Installer "/i `"$next`""
    Write-Host "upgraded to $next"
    Assert (Test-Path "$kept\password.txt") 'an upgrade leaves the password'
    $service = Get-Installed
    foreach ($program in 'selkies.exe', 'selkies-display-agent.exe', 'selkies-camera.dll') { Assert-Fields "$folder\$program" }
    Assert ($service.PathName -eq $path) "an upgrade keeps the arguments: $path"
    Assert ($service.State -eq 'Running') 'the service runs after the upgrade'
}
Assert ((Get-Rules).Count -eq 4) 'the rules are there once after the upgrade'
Assert (Test-Path $camera) 'and the camera'
Invoke-Part {
    $from = Get-Source
    Assert ((Get-FileHash $from).Hash -eq (Get-FileHash $second).Hash -and @(Get-ChildItem $setup).Count -eq 1) "an upgrade keeps its own installer, and that one alone: $from"
}
Assert ('192.0.2.1' -in (Get-Rules | Get-NetFirewallAddressFilter).RemoteAddress) 'a rule that was narrowed stays narrow'
# These programs have a version, by which Windows Installer goes and not by the hash
Invoke-Part { Assert-Repair $second }
Invoke-Installer "/i `"$first`"" 1603
Assert ([bool](Select-String -Quiet -SimpleMatch 'has a higher version than this one' $log)) 'an older version is refused, and the log says so'
Assert ((Get-Installed).State -eq 'Running') 'and changes nothing'
# Windows keeps a removed service until the last program that holds it open lets go of it
$held = (Get-Service Selkies).ServiceHandle
Invoke-Installer "/i `"$second`" REMOVE=Service"
Invoke-Installer "/i `"$second`" ADDLOCAL=Service" 1603
Assert ([bool](Select-String -Quiet -SimpleMatch 'the Event Viewer has the reason' $log)) 'a service that is still held is not taken for one that is there'
$held.Dispose()
Assert ($null -eq (Get-Installed)) 'the service alone is removed'
Invoke-Installer "/i `"$second`" ADDLOCAL=Service"
Assert ((Get-Installed).PathName -match ' --public --enable-https ') 'one made beside rules that are there answers other computers too'
Invoke-Part {
    $before = Get-Installed
    Invoke-Installer "/i `"$second`" REMOVE=Firewall"
    Assert-Refused
    Assert ((Get-Installed).ProcessId -eq $before.ProcessId) 'while the service runs on'
    Invoke-Installer "/i `"$second`" ADDLOCAL=Firewall"
    Assert ((Get-Rules).Count -eq 4) 'the four are back, alone'
    Invoke-Installer "/i `"$second`" REMOVE=Firewall"
    Invoke-Installer "/i `"$second`" REMOVE=Service"
    Assert ((Get-Rules).Count -eq 0) 'and the two go with the service'
}
Invoke-Installer "/i `"$second`" ADDLOCAL=Service,Firewall"
# What a server started by hand leaves: a rule Windows made as it asked, which has the path in lower
# case, and what is kept of the user
$rule = @{ DisplayName = 'selkies.exe'; Program = "$folder\selkies.exe".ToLower(); Direction = 'Inbound'; Action = 'Block' }
New-NetFirewallRule @rule | Out-Null
Set-Content "$kept\rtc.json" '{}'
$said = & "$folder\selkies.exe" printer install 2>&1
if ($LASTEXITCODE -eq 0) {
    Assert ((Get-Printer Selkies).PortName -eq "$kept\print\job.part") 'the printer writes into the spool of the user'
} else {
    Assert ("$said" -match 'Microsoft Print to PDF') "a Windows without the driver is told so: $said"
}
Invoke-Installer "/x `"$second`""
Assert-Gone
Assert (@(Get-NetFirewallRule -DisplayName selkies.exe -ErrorAction SilentlyContinue).Count -eq 0) 'nor the rule Windows made'
Assert (-not (Test-Path "$kept\password.txt")) 'the password is gone'
Assert (Test-Path "$kept\rtc.json") "the user's own file stays"

# A copy of the installer $from that fails where it is told to, after which Windows Installer rolls back:
# with BREAKS=1 as its last step, with BREAKSEARLY=1 once the links in the Start menu are made
function New-Breaking([string]$from, [string]$name) {
    $breaks = Join-Path ([IO.Path]::GetTempPath()) $name
    Copy-Item $from $breaks -Force
    # What its calls answer would come back with the path
    pwsh -NoProfile -Command {
        $ErrorActionPreference = 'Stop'
        $tables = (New-Object -ComObject WindowsInstaller.Installer).OpenDatabase($args[0], 1)
        $tables.OpenView("INSERT INTO ``Property`` (``Property``, ``Value``) VALUES ('BreakWith', '$env:windir\System32\cmd.exe')").Execute()
        foreach ($step in @('BreakOff', 'BREAKS', 6450), @('BreakEarly', 'BREAKSEARLY', 4501)) {
            $tables.OpenView("INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('$($step[0])', 3122, 'BreakWith', '/d /c exit 1')").Execute()
            $tables.OpenView("INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('$($step[0])', '$($step[1])', $($step[2]))").Execute()
        }
        $tables.Commit()
    } -args $breaks | Out-Null
    if ($LASTEXITCODE) { throw "$name was not made" }
    $breaks
}
Invoke-Part {
    $breaks = New-Breaking $first 'selkies-breaks.msi'
    function Get-Kept {
        $rules = Get-Rules | ForEach-Object { "$($_.DisplayName) from $(($_ | Get-NetFirewallAddressFilter).RemoteAddress)" } | Sort-Object
        ((sc.exe qfailure Selkies) + (sc.exe qprivs Selkies) + $rules | ForEach-Object Trim | Where-Object { $_ }) -join ', '
    }
    try {
        Invoke-Installer "/i `"$breaks`" ADDLOCAL=Selkies,Service,Firewall"
        Get-NetFirewallRule -DisplayName Selkies | Set-NetFirewallRule -RemoteAddress 192.0.2.7
        $before = Get-Kept
        foreach ($words in "/x `"$breaks`"", "/i `"$breaks`" REMOVE=Firewall") {
            Invoke-Installer "$words BREAKS=1" 1603
            $after = Get-Kept
            Assert ($after -eq $before) "the service and the rules are as they were, an administrator's change among them: $after"
            $from = Get-Source
            Assert ($from.StartsWith("$setup\") -and (Test-Path $from)) "and the installer is where Windows has it: $from"
        }
        Assert ((Get-Installed).State -eq 'Running') 'and the service runs'
        # By its top feature again, with the rules there
        Invoke-Installer "/i `"$breaks`" REMOVE=Selkies"
    } finally { Start-Process msiexec.exe "/x `"$breaks`" /qn" -Wait }
    Assert-Gone
}

# Between the links in the Start menu and the first registry value Windows Installer leaves the links
Invoke-Part {
    $breaks = New-Breaking $first 'selkies-breaks.msi'
    $later = New-Breaking $second 'selkies-breaks-later.msi'
    function Assert-Broken([string]$words) {
        Invoke-Installer "$words BREAKSEARLY=1" 1603
        Assert (@(Select-String 'ShortcutCreate\(.*Selkies (server|password)' $log).Count -ge 2) 'it broke off after both links were made'
    }
    try {
        Assert-Broken "/i `"$breaks`""
        if (-not (Select-String -Quiet -SimpleMatch 'Step UndoLinks: removed ' $log)) { Write-Host '::warning::this Windows left no links, so the step that takes them had nothing to do' }
        Assert-Gone
        Invoke-Installer "/i `"$breaks`""
        foreach ($words in "/i `"$breaks`" REINSTALL=ALL REINSTALLMODE=ecmus", "/i `"$later`"") {
            Assert-Broken $words
            foreach ($shortcut in $shortcuts) { Assert (Test-Path $shortcut) "$shortcut of the one before is there" }
            Assert-Fields "$folder\selkies.exe"
        }
    } finally { foreach ($msi in $breaks, $later) { Start-Process msiexec.exe "/x `"$msi`" /qn" -Wait } }
    Assert-Gone
}

# A second download, as a browser names it, with the first one gone
Invoke-Part {
    $again = Join-Path ([IO.Path]::GetTempPath()) 'selkies-again'
    New-Item -ItemType Directory -Force $again | Out-Null
    $name = Split-Path -Leaf $first
    $other = Join-Path $again ($name -replace '\.msi$', ' (1).msi')
    Copy-Item $first $again
    $run = $next = $null
    try {
        Invoke-Installer "/i `"$again\$name`""
        Rename-Item "$again\$name" (Split-Path -Leaf $other)
        foreach ($words in "/i `"$other`" ADDLOCAL=Camera", "/i `"$other`" REINSTALL=ALL REINSTALLMODE=ecmus") {
            Invoke-Installer $words 1603
            Assert (@(Select-String -SimpleMatch 'Give the one that was opened this name' $log | Where-Object Line -Like "*$name*").Count -gt 0) 'one under another name says which it has to have'
        }
        Assert (-not (Test-Path $camera) -and (Test-Path "$folder\selkies.exe")) 'and changes nothing'
        # This way Windows opens the product and not the file, and so goes to the installer that is kept
        Remove-Item "$folder\LICENSE.txt"
        Invoke-Installer "/fecmus `"$other`""
        Assert (Test-Path "$folder\LICENSE.txt") 'a repair asked for by /f brings a file back'
        Assert ((Get-FileHash "$folder\selkies.exe").Hash -eq (Get-FileHash (Get-Item "$Media/*.exe")).Hash) 'and the program is the one it was'

        $code = (Get-ItemProperty HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object DisplayName -eq 'Selkies').PSChildName
        $run = Start-Process msiexec.exe "/i `"$other`" /l*v `"$log`"" -PassThru
        $ended = $run.WaitForExit(60000)
        if (-not $ended) { Get-Content $log | Select-Object -Last 100 | Write-Host }
        Assert $ended 'with dialogs it hands on and ends'
        $until = [DateTime]::Now.AddSeconds(30)
        do {
            Start-Sleep 1
            $next = Get-CimInstance Win32_Process -Filter "Name='msiexec.exe'" | Where-Object CommandLine -Like "*/i*$code*" | Select-Object -First 1
            $title = if ($next) { (Get-Process -Id $next.ProcessId -ErrorAction Ignore).MainWindowTitle }
        } until ($title -eq 'Selkies Setup' -or [DateTime]::Now -gt $until)
        if (-not $next) { Get-CimInstance Win32_Process -Filter "Name='msiexec.exe'" | ForEach-Object CommandLine | Write-Host }
        Assert ($null -ne $next) "to the product, as Windows' settings open it: $($next.CommandLine)"
        if ($title -ne 'Selkies Setup') { Write-Host "::warning::no dialog of it was seen, but '$title'" }
        Stop-Process -Force -Id $next.ProcessId
        $next = $null

        Rename-Item $other $name
        Invoke-Installer "/i `"$again\$name`" ADDLOCAL=Camera"
        Assert (Test-Path $camera) 'and under its first name it adds a choice'
    } finally {
        if ($run -and -not $run.HasExited) { Stop-Process -Force -Id $run.Id }
        if ($next) { Stop-Process -Force -Id $next.ProcessId -ErrorAction Ignore }
        Start-Process msiexec.exe "/x `"$first`" /qn" -Wait
        Remove-Item -Recurse $again -ErrorAction Ignore
    }
    Assert-Gone
}

# From what people have: the newest pre-release with an installer, and the oldest that is still there
Invoke-Part {
    $mine = [version]($expected -replace '^(\d+\.\d+\.\d+).*', '$1')
    # Once this commit's own pre-release is out it has this very installer, which is no earlier one
    $own = (Get-FileHash $first).Hash
    try {
        $all = Invoke-RestMethod 'https://api.github.com/repos/selkies-project/selkies/releases?per_page=100'
        $have = @($all | Where-Object { -not $_.draft } | Sort-Object created_at -Descending | ForEach-Object {
            # One of a higher version is not replaced
            $file = $_.assets | Where-Object { $_.name -match '^selkies-(\d+\.\d+\.\d+)[^-]*-x86_64\.msi$' -and [version]$Matches[1] -le $mine }
            if ($file -and ($file.digest -replace '^sha256:') -ne $own) { [pscustomobject]@{ Tag = $_.tag_name; Name = $file.name; Url = $file.browser_download_url; Sum = $file.digest -replace '^sha256:' } }
        })
    } catch { Write-Host "::warning::GitHub does not list the releases, so no upgrade from one was tried: $_"; return }
    if (-not $have) { Write-Host '::warning::no release has an installer to upgrade from'; return }
    $folders = Join-Path ([IO.Path]::GetTempPath()) 'selkies-earlier'
    foreach ($one in @($have[0], $have[-1]) | Sort-Object Tag -Unique) {
        # Under its own name: it may be the very one that is checked here, which Windows wants by that
        $earlier = Join-Path (New-Item -ItemType Directory -Force (Join-Path $folders $one.Tag)) $one.Name
        Invoke-WebRequest $one.Url -OutFile $earlier
        Assert ((Get-FileHash $earlier).Hash -eq $one.Sum) "the installer of $($one.Tag) is the one GitHub has"
        try {
            Invoke-Installer "/i `"$earlier`" ADDLOCAL=ALL"
            Get-NetFirewallRule -DisplayName Selkies | Set-NetFirewallRule -RemoteAddress 192.0.2.9
            $path, $count = (Get-Installed).PathName, (Get-Rules).Count
            Invoke-Installer "/i `"$first`""
            $after = Get-Installed
            Assert ($after.State -eq 'Running' -and $after.PathName -eq $path) "from $($one.Tag) the service runs on with its arguments: $path"
            Assert ((Get-Rules).Count -eq $count -and '192.0.2.9' -in (Get-Rules | Get-NetFirewallAddressFilter).RemoteAddress) "the $count rules are as they were"
            Assert-Fields "$folder\selkies.exe"
            Assert ((Get-FileHash "$folder\selkies.exe").Hash -eq (Get-FileHash (Get-Item "$Media/*.exe")).Hash) 'the program is the new one'
            $from = Get-Source
            Assert ($from.StartsWith("$setup\") -and (Test-Path $from)) "and Windows has the new installer at $from"
            Invoke-Installer "/x `"$first`""
            Assert-Gone
        } finally { foreach ($msi in $earlier, $first) { Start-Process msiexec.exe "/x `"$msi`" /qn" -Wait } }
    }
    Remove-Item -Recurse $folders
}

# The one line, in the PowerShell that every Windows has and in the newer one
$env:SELKIES_SILENT = '1'
function Invoke-Line([string]$shell, [int]$expected, [string]$features, [string[]]$more = @(), [string]$from = $first) {
    $env:SELKIES_FEATURES = $features
    $said = & $shell -NoProfile -ExecutionPolicy Bypass -File "$PSScriptRoot\install-from-folder.ps1" $from @more 2>&1 | Out-String
    Assert ($LASTEXITCODE -eq $expected) "$shell runs the line, which ends with ${LASTEXITCODE}:`n$said"
    # A long message is broken by the width of the window, in the middle of a word too
    $script:said = $said -replace '\s'
}
Invoke-Part {
    try {
        foreach ($what in 'installer', 'steps') {
            # In quotes: a bare one would be a parameter of Invoke-Line, which has none of that name
            Invoke-Line powershell.exe 1 '' '-Exchange', $what
            Assert ($said -match '([0-9A-F]{64})isnow([0-9A-F]{64})' -and $Matches[1] -ne $Matches[2]) "the $what became another file after it was checked"
            Assert ($said.Contains('afilechangedafteritwaschecked')) 'which is refused'
            Assert (-not (Test-Path "$env:PUBLIC\selkies-exchanged.txt")) 'and did not run'
            Assert-Gone
        }
        $env:SELKIES_VERSION = '../../../../someone/else/releases/download/v1'
        Invoke-Line powershell.exe 1 ''
        Remove-Item Env:SELKIES_VERSION
        Assert ($said.Contains('isnotthetagofarelease')) 'and a version that is the path of another repository'
        Assert-Gone
        # One that would end the string it stands in, and one that leads out of the folder
        foreach ($listed in "selkies-1'-x86_64.msi", 'selkies-1/../../selkies-x86_64.msi') {
            Invoke-Line powershell.exe 1 '' '-ListAs', $listed
            Assert ($said.Contains('hasnoinstallerofSelkies')) "and an installer that is listed as $listed"
            Assert-Gone
        }

        Invoke-Line powershell.exe 0 'Service, Firewall'
        Assert ((Get-Installed).State -eq 'Running' -and (Get-Rules).Count -eq 4) 'the service and the rules are there'
        Assert (-not (Test-Path $camera)) 'and the camera nobody asked for is not'
        $left = @(Get-ChildItem "$env:windir\Temp\selkies-*", "$([IO.Path]::GetTempPath())selkies-*" -Directory | Where-Object Name -Match '^selkies-[0-9a-f]{8}-')
        Assert ($left.Count -eq 0) "nothing of the download is left: $left"

        $from = Get-Source
        Assert ($from.StartsWith("$setup\") -and (Test-Path $from)) "Windows has the installer at $from"
        Assert ((Get-FileHash $from).Hash -eq (Get-FileHash $first).Hash) 'which is the one that was checked'
        $owner = (Get-Acl $setup).GetOwner([Security.Principal.SecurityIdentifier]).Value
        Assert ($owner -eq 'S-1-5-32-544') "its folder is the administrators': $owner"
        $done = Get-Done $from
        Assert ($done -eq 'read') "an account without rights reads it, and that is all: $done"

        $code = (Get-ItemProperty HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object DisplayName -eq 'Selkies').PSChildName
        Remove-Item (Join-Path $folder 'LICENSE.txt')
        Invoke-Installer "/fomus $code"
        Assert (Test-Path (Join-Path $folder 'LICENSE.txt')) 'a repair brings a file back, with the download gone'
        Invoke-Installer "/i $code ADDLOCAL=Camera"
        Assert (Test-Path $camera) "and Windows' settings add a choice"

        $env:SELKIES_OPTIONAL_DRIVERS = 'vdd'
        Invoke-Line pwsh.exe 0 ''
        Remove-Item Env:SELKIES_OPTIONAL_DRIVERS
        Assert ($said.Contains('withSELKIES_SILENTnobodyanswers')) 'a driver Windows asks about is left out where nobody answers'
        Assert ((Get-Installed).State -eq 'Running') 'the line in the newer PowerShell leaves the service that is there'
        Assert ((Get-Source) -eq $from) 'and the installer where it was'
        Assert ((Get-Rules).Count -eq 4 -and (Test-Path $camera)) 'and every choice, where it names none'
        Invoke-Line pwsh.exe 0 'Service'
        Assert-Refused
        Assert (-not (Test-Path $camera)) 'the line takes back what is there and not named'
        Invoke-Line pwsh.exe 0 '' @() $candidate
        $new = Get-Source
        Assert ($new -ne $from -and (Test-Path $new) -and @(Get-ChildItem $setup).Count -eq 1) "an upgrade keeps its own installer, and that one alone: $new"
        Assert-Refused
        Invoke-Line pwsh.exe 0 'Camera' @() $second
        Assert ((Test-Path $camera) -and $null -eq (Get-Installed) -and (Get-Rules).Count -eq 0) 'and one that is told its choices takes back the others'
        Invoke-Installer "/x `"$second`""
        Assert-Gone

        # One that was opened by hand, and is gone since
        $before = New-Item -ItemType Directory -Force "$env:windir\Temp\selkies-before"
        # Under its own name, by which Windows Installer looks for it in the next folder
        Copy-Item $first $before
        Invoke-Installer "/i `"$before\$(Split-Path -Leaf $first)`""
        Remove-Item -Recurse $before
        Invoke-Line powershell.exe 0 ''
        $from = Get-Source
        Assert ($from.StartsWith("$setup\") -and (Test-Path $from) -and @(Get-ChildItem $setup).Count -eq 1) "the line leaves the installer that Windows knows: $from"
    } finally {
        foreach ($msi in $first, $candidate, $second) { Start-Process msiexec.exe "/x `"$msi`" /qn" -Wait }
    }
    Assert-Gone
}
if ($failed) { throw "$($failed.Count) parts failed: $($failed -join '; ')" }
