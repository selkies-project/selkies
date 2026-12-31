# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the server on a desktop of Windows, with two people at one machine: the
# one signed in at its screen, whose desktop is streamed, and an ordinary user in
# a session of their own over Remote Desktop, so that each has a pointer, a
# keyboard, and a clipboard. What carries copies over Remote Desktop itself is ended.
#
#   - The ordinary user starts the downloaded program from Explorer, types a
#     password, and has the page until they close the window.
#   - The one line of the docs, in Windows PowerShell, opens the installer, and asks
#     for the password in its own window once that is closed.
#   - The installer's service serves the desktop over HTTPS, and the program
#     started from Explorer beside it says so and starts nothing.
#   - The ordinary user installs the native client from its installer and
#     connects: four fields of color stand in its picture, a click and keys
#     arrive, also where one or both have a German keyboard, and a copy comes and
#     goes. While the desktop stands still, the client leaves the processor alone.
#   - A page sends a webcam, which a browser makes up, and another browser finds it
#     as a camera of this computer, with the picture that was sent.
#   - The server says in its log when Windows' firewall keeps other computers out,
#     and when it does no longer.
#   - The one line brings a virtual monitor. Windows asks about its publisher, and
#     is told no first. Of VB-CABLE the download alone is tried.
#
# Each part runs whatever became of the one before, where it can, and one that
# fails fails the script at its end. Where Windows gives the second user no
# session, or no installer of the client is there, that is a warning, and what
# needs it is left out.
#
# Usage: verify-windows-session.ps1 <folder of the program and the installer>
#            <folder of windows_desk.exe, with the client's installer in its folder `client`>
#            <new folder for pictures and logs>
param([Parameter(Mandatory)][string]$Media, [Parameter(Mandatory)][string]$Tools, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)

$friend = 'friend'
$secret = 'Aa1!' + [guid]::NewGuid().ToString('N').Substring(0, 8)
$word = 'word ' + [guid]::NewGuid().ToString('N').Substring(0, 8)
# Where the two sessions meet
$room = Join-Path $env:PUBLIC 'selkies-check'
$desk = "$room\windows_desk.exe"
$program = (Get-Item "$Media/*.exe").FullName
$installer = (Get-Item "$Media/*.msi").FullName
$client = Get-Item "$Tools/client/*.msi" -ErrorAction Ignore
$failed = @()
$asked = 0
New-Item -ItemType Directory -Force $room, $Out | Out-Null
$Out = (Get-Item $Out).FullName

# What both sessions use, in the words of the PowerShell that every Windows has
Set-Content "$room\both.ps1" -Encoding utf8BOM @'
function Assert([bool]$holds, [string]$what) {
    if (-not $holds) { throw "not so: $what" }
    "ok: $what"
}
function Wait-For([string]$what, [int]$seconds, [scriptblock]$found) {
    $until = (Get-Date).AddSeconds($seconds)
    while ($true) {
        $got = & $found
        if ($got) { return $got }
        if ((Get-Date) -gt $until) { throw "not within $seconds s: $what" }
        Start-Sleep -Milliseconds 250
    }
}
function Invoke-Desk {
    $said = & $desk @args
    if ($LASTEXITCODE -ne 0) { throw "windows_desk $args ended with $LASTEXITCODE" }
    $said
}
# What Windows says to whoever signs in of a paging file it had to make lies over the client's window
function Close-Notices {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $element = [Windows.Automation.AutomationElement]
    $notice = [Windows.Automation.PropertyCondition]::new($element::NameProperty, 'System Properties')
    $ok = [Windows.Automation.PropertyCondition]::new($element::NameProperty, 'OK')
    # The button answers before its window has gone
    foreach ($try in 1..20) {
        $windows = $element::RootElement.FindAll('Children', $notice)
        if ($windows.Count -eq 0) { break }
        foreach ($window in $windows) {
            # It may go meanwhile
            try { $window.FindFirst('Descendants', $ok).GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke() } catch { }
        }
        Start-Sleep -Milliseconds 100
    }
}
# Start a program as a double click does, and give back its process
function Open-FromExplorer([string]$program) {
    $session = (Get-Process -Id $PID).SessionId
    & "$env:windir\explorer.exe" $program
    $name = [IO.Path]::GetFileNameWithoutExtension($program)
    $process = Wait-For "Explorer starts $program" 30 {
        Get-Process $name -ErrorAction Ignore | Where-Object SessionId -eq $session | Select-Object -First 1
    }
    # Taken while it runs, or its end is not to be had afterwards
    $null = $process.Handle
    $process
}
# What the console of a process reads, once $text is in it. Where a line breaks is the window's
function Wait-Console([Diagnostics.Process]$process, [string]$text, [int]$seconds) {
    $script:screen = ''
    try {
        Wait-For "'$text'" $seconds {
            if ($process.HasExited) { throw "the program ended with $($process.ExitCode) before '$text'" }
            $script:screen = & $desk read $process.Id | Out-String
            if (($screen -replace '\s').Contains(($text -replace '\s'))) { $screen }
        }
    } catch { throw "$_; its window reads:`n$screen" }
}
'@
. "$room\both.ps1"

# What the second session runs: one script after another out of the room, each answered there
Set-Content "$room\seat.ps1" -Encoding utf8BOM @'
param([string]$room)
$ErrorActionPreference = 'Stop'
$utf8 = New-Object Text.UTF8Encoding $false
[Console]::OutputEncoding = $utf8
$desk = "$room\windows_desk.exe"
. "$room\both.ps1"
$session = (Get-Process -Id $PID).SessionId
Wait-For 'a desktop' 120 { & $desk shell; $LASTEXITCODE -eq 0 } | Out-Null
Set-Content "$room\ready" "$env:USERNAME in session $session"
while ($true) {
    $ask = Get-ChildItem $room | Where-Object Name -Match '^\d{3}\.ps1$' | Sort-Object Name | Select-Object -First 1
    if (-not $ask) { Start-Sleep -Milliseconds 100; continue }
    $name = "$room\$($ask.BaseName)"
    try { $said = & $ask.FullName | Out-String; $end = 'ok' } catch { $said = "$_"; $end = 'failed' }
    [IO.File]::WriteAllText("$name.said", $said, $utf8)
    Remove-Item $ask.FullName
    [IO.File]::WriteAllText("$name.part", $end, $utf8)
    Move-Item "$name.part" "$name.done"
}
'@

function Invoke-Seat([string]$script, [int]$seconds = 60) {
    $script:asked++
    $name = "$room\{0:d3}" -f $asked
    Set-Content "$name.part" -Encoding utf8BOM $script
    Move-Item "$name.part" "$name.ps1"
    Wait-For "an answer of the second session to: $script" $seconds { Test-Path "$name.done" } | Out-Null
    $said = "$(Get-Content -Raw "$name.said")".TrimEnd()
    if ((Get-Content "$name.done") -ne 'ok') { throw "in the second session: $said" }
    if ($said) { $said }
}

function Save-Picture([string]$bitmap, [string]$name) {
    Add-Type -AssemblyName System.Drawing
    $picture = [Drawing.Image]::FromFile($bitmap)
    $picture.Save("$Out\$name.png", [Drawing.Imaging.ImageFormat]::Png)
    $picture.Dispose()
}
function Save-Screen([string]$name) {
    Invoke-Desk look "$Out\screen.bmp" | Out-Null
    Save-Picture "$Out\screen.bmp" $name
    Remove-Item "$Out\screen.bmp"
}
# The second session's screen: where the fields are in it, each by its name
function Get-Seen([string]$name) {
    $lines = Invoke-Seat 'Close-Notices; Invoke-Desk look "$room\screen.bmp"'
    Save-Picture "$room\screen.bmp" $name
    $fields = @{}
    foreach ($line in $lines -split '\r?\n' | Where-Object { $_ }) {
        $field, $left, $top, $right, $bottom = $line -split ' '
        $fields[$field] = [pscustomobject]@{ Left = [int]$left; Top = [int]$top; Right = [int]$right; Bottom = [int]$bottom; Line = $line }
    }
    $fields
}

# A button of a window at the screen that can be pressed, each by what it says
function Find-Button([string]$window, [string]$button, [int]$seconds) {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $buttons = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Button)
    Wait-For "a button '$button' in a window '$window'" $seconds {
        [Windows.Automation.AutomationElement]::RootElement.FindAll('Children', [Windows.Automation.Condition]::TrueCondition) |
            Where-Object { $_.Current.Name -match $window } | ForEach-Object { $_.FindAll('Descendants', $buttons) } |
            Where-Object { $_.Current.Name -match $button -and $_.Current.IsEnabled } | Select-Object -First 1
    }
}

function Press-Button([string]$window, [string]$button, [int]$seconds) {
    $found = Find-Button $window $button $seconds
    $found.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}

function Invoke-Part([string]$name, [scriptblock]$part) {
    Write-Host "--- $name"
    $watch = [Diagnostics.Stopwatch]::StartNew()
    try { & $part | Out-Host }
    catch {
        $script:failed += $name
        Write-Host "::error::${name}: $("$_" -replace '\r?\n', '%0A')"
        Write-Host $_.ScriptStackTrace
        try { Save-Screen "failed-$($failed.Count)" } catch { Write-Host "no picture of the screen: $_" }
        if ($seat) { try { Get-Seen "failed-$($failed.Count)-second" | Out-Null } catch { Write-Host "none of the second: $_" } }
    }
    Write-Host ('({0:n0} s)' -f $watch.Elapsed.TotalSeconds)
}

# --- the second session ---

function Open-Seat {
    function Set-Number([string]$key, [string]$name, [int]$value) {
        if (-not (Test-Path $key)) { New-Item -Force $key | Out-Null }
        Set-ItemProperty $key $name $value -Type DWord
    }
    & net.exe user $friend $secret /add | Out-Null
    & net.exe localgroup 'Remote Desktop Users' $friend /add | Out-Null
    & icacls.exe $room /grant "${friend}:(OI)(CI)M" | Out-Null
    # A sign-in without questions
    Set-Number 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OOBE' DisablePrivacyExperience 1
    Set-Number 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' EnableFirstLogonAnimation 0
    Set-Number 'HKCU:\Software\Microsoft\Terminal Server Client' AuthenticationLevelOverride 0
    # A Windows for servers lets nobody but administrators install anything; Windows 11 does
    Set-Number 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Installer' DisableMSI 0
    Set-Number 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' fDenyTSConnections 0

    $user = "$env:COMPUTERNAME\$friend"
    $run = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$room\seat.ps1`" `"$room`""
    $task = @{
        TaskName  = 'selkies-check'
        Action    = New-ScheduledTaskAction -Execute powershell.exe -Argument $run
        Trigger   = New-ScheduledTaskTrigger -AtLogOn -User $user
        Principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive
    }
    Register-ScheduledTask @task | Out-Null
    & cmdkey.exe '/generic:TERMSRV/127.0.0.2' "/user:$user" "/pass:$secret" | Out-Null
    Wait-For 'Remote Desktop answers' 30 { Get-NetTCPConnection -LocalPort 3389 -State Listen -ErrorAction Ignore } | Out-Null
    Start-Process mstsc.exe '/v:127.0.0.2 /w:1024 /h:768'
    Wait-For 'the second user has a desktop' 150 { Test-Path "$room\ready" } | Out-Null
    Get-Content "$room\ready"
}

Copy-Item "$Tools/windows_desk.exe", $program $room
if ($client) { Copy-Item $client "$room\client.msi" }
$seat = $false
$watch = [Diagnostics.Stopwatch]::StartNew()
try {
    Write-Host '--- A second user signs in'
    Open-Seat | Out-Host
    $seat = $true
} catch {
    Write-Host "::warning::no second session, so neither the double click of an ordinary user nor the native client was tried: $_"
    Save-Screen 'no-second-session'
}
& query.exe session | Out-Host
Write-Host ('({0:n0} s)' -f $watch.Elapsed.TotalSeconds)

# --- an ordinary user, and the program alone ---

if ($seat) {
    Invoke-Part 'An ordinary user double-clicks the program' {
        Invoke-Seat ("`$word = '$word'" + @'

$program = (Copy-Item "$room\selkies-*.exe" "$HOME\Downloads" -PassThru).FullName
$rights = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
Assert (-not $rights.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) "$env:USERNAME is no administrator"
$server = Open-FromExplorer $program
Wait-Console $server "A password for this user's Selkies server:" 60 | Out-Null
Invoke-Desk type $server.Id $word
Wait-Console $server 'Again:' 10 | Out-Null
Invoke-Desk type $server.Id $word
$text = Wait-Console $server "Open http://localhost:8080 in a browser on this computer and sign in as $env:USERNAME." 20
Assert (-not $text.Contains($word)) 'a password is asked for, and does not show as it is typed'
Invoke-Desk look "$room\screen.bmp" | Out-Null
function Get-Page([string]$password) {
    $pair = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes("${env:USERNAME}:$password"))
    try {
        # A page asked for at localhost is sent on to this address, and the header is left behind
        $page = Invoke-WebRequest -UseBasicParsing http://127.0.0.1:8080/ -Headers @{ Authorization = "Basic $pair" }
        "$([int]$page.StatusCode) $($page.Content -match '<title>Selkies</title>')"
    } catch { if ($_.Exception.Response) { "$([int]$_.Exception.Response.StatusCode)" } }
}
$got = Wait-For 'the page answers' 30 { Get-Page $word }
Assert ($got -eq '200 True') "the page opens with the password: $got"
$got = Get-Page 'another'
Assert ($got -eq '401') "and with no other: $got"
Invoke-Desk close $server.Id
Wait-For 'closing the window ends the server' 20 { $server.HasExited } | Out-Null
Assert (Test-Path "$env:LOCALAPPDATA\Selkies\password.txt") 'closing the window ends the server, and the password is kept'
'@) 180
        Save-Picture "$room\screen.bmp" 'double-click'
    }
}

# --- the one line of the docs ---

Invoke-Part 'The line for PowerShell opens the installer, and asks for the password' {
    $kept = "$env:LOCALAPPDATA\Selkies\password.txt"
    Assert (-not (Test-Path $kept)) 'this user has no password yet'
    $line = "-NoProfile -ExecutionPolicy Bypass -File `"$PSScriptRoot\install-from-folder.ps1`" `"$installer`""
    $shell = Start-Process powershell.exe $line -PassThru
    $null = $shell.Handle
    try {
        Wait-For 'the installer shows its window' 60 {
            if ($shell.HasExited) { throw "the line ended with $($shell.ExitCode) before it opened the installer; its window read:`n$line_said" }
            $script:line_said = & $desk read $shell.Id | Out-String
            Get-Process msiexec -ErrorAction Ignore | Where-Object MainWindowTitle -eq 'Selkies Setup'
        } | Out-Null
        # The window is there before what is in it
        Start-Sleep 3
        Save-Screen 'one-line'
        Press-Button '^Selkies Setup$' '^Next$' 20
        Press-Button '^Selkies Setup$' '^Install$' 20
        Press-Button '^Selkies Setup$' '^Finish$' 120
        Wait-Console $shell "A password for this user's Selkies server:" 60 | Out-Null
        Save-Screen 'one-line-password'
        Assert (-not (Test-Path $kept)) 'the installer itself set none'
        Invoke-Desk type $shell.Id $word
        Wait-Console $shell 'Again:' 10 | Out-Null
        Invoke-Desk type $shell.Id $word
        Wait-For 'the line ends' 30 { $shell.HasExited } | Out-Null
        Assert ($shell.ExitCode -eq 0 -and (Test-Path $kept)) "the password is this user's, and the line ends with $($shell.ExitCode)"
    } finally {
        if (-not $shell.HasExited) { $shell | Stop-Process -Force }
        Get-Process msiexec -ErrorAction Ignore | Where-Object MainWindowTitle | Stop-Process -Force
        Start-Process msiexec.exe "/x `"$installer`" /qn" -Wait
    }
}

# --- the service ---

$state = "$env:LOCALAPPDATA\Selkies"
# The lines of the server's log with $text; none while it has not begun one
function Get-Said([string]$text) {
    if (Test-Path "$state\server.log") { Select-String -SimpleMatch $text "$state\server.log" }
}
$user = $env:USERNAME
$pin = $null
$pair = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes("${user}:$word"))

Invoke-Part 'The service serves the desktop over HTTPS' {
    $run = Start-Process msiexec.exe "/i `"$installer`" ADDLOCAL=ALL /qn /l*v `"$Out\install.log`"" -Wait -PassThru
    Assert ($run.ExitCode -eq 0) "the installer ends with $($run.ExitCode)"
    $said = $word | & "$env:ProgramFiles\Selkies\selkies.exe" service password | Out-String
    Assert ($LASTEXITCODE -eq 0) "a password is set: $said"
    $page = Wait-For 'the page of the service answers' 90 {
        try { Invoke-WebRequest https://127.0.0.1:8080/ -SkipCertificateCheck -Headers @{ Authorization = "Basic $pair" } } catch { $null }
    }
    Assert ($page.Content -match '<title>Selkies</title>') 'its page opens with the password'
    $server = Get-Process selkies | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId
    Assert ($null -ne $server) 'its server runs in the session of the user at the screen'
    $certificate = [Security.Cryptography.X509Certificates.X509Certificate2]::CreateFromPem((Get-Content -Raw "$state\selkies.pem"))
    $script:pin = 'sha256:' + $certificate.GetCertHashString('SHA256').ToLower()
}

Invoke-Part 'The program is double-clicked beside the service' {
    $second = Open-FromExplorer $program
    $text = Wait-Console $second 'nothing was started: the service on this computer streams this desktop already.' 60
    $wanted = "Sign in as $user to its page at https://localhost:8080. The browser warns"
    Assert (($text -replace '\s').Contains(($wanted -replace '\s'))) "it says where the page is and whose:`n$text"
    Save-Screen 'double-click-beside-the-service'
    Assert (-not $second.HasExited) 'and stays to be read'
    Invoke-Desk type $second.Id ''
    Wait-For 'Enter closes it' 20 { $second.HasExited } | Out-Null
    Assert ($second.ExitCode -eq 0) 'until Enter is pressed'
}

# --- the native client ---

# The fields fill the screen under the layout named; the number of the log is that of the window
$fields = $null
$shown = 0
function Show-Fields([string[]]$layout = @()) {
    if ($fields) { $fields.Kill(); $fields.WaitForExit() }
    $script:shown++
    $script:record = "$room\fields-$shown.log"
    $script:fields = Start-Process $desk (@('show', "`"$record`"") + $layout) -NoNewWindow -PassThru
    Wait-For 'the fields are up' 10 { (Test-Path $record) -and (@(Get-Content $record) -match '^size ') } | Out-Null
}
function Get-Text { -join (Get-Content $record -Encoding utf8 | Where-Object { $_ -match '^text ' } | ForEach-Object { $_.Substring(5) }) }
# Click the middle of a field in the client's picture, and hold what arrives to that place
function Assert-Click($seen, [string]$field) {
    $at = $seen[$field]
    $x, $y = [int](($at.Left + $at.Right) / 2), [int](($at.Top + $at.Bottom) / 2)
    $before = @(@(Get-Content $record) -match '^press ').Count
    Invoke-Seat "Invoke-Desk click $x $y"
    $size = @(@(Get-Content $record) -match '^size ')[-1] -split ' '
    Wait-For "a click at $x $y, in the middle of $field, arrives" 10 { @(@(Get-Content $record) -match '^press ').Count -gt $before } | Out-Null
    # And no second one behind it
    Start-Sleep 1
    $press = @(@(Get-Content $record) -match '^press ') | Select-Object -Skip $before
    $wanted = @(($size[1] / 4), ($size[2] / 4))
    if ($field -in 'green', 'yellow') { $wanted[0] *= 3 }
    if ($field -in 'blue', 'yellow') { $wanted[1] *= 3 }
    $got = @($press)[0] -split ' '
    $near = [Math]::Abs($got[2] - $wanted[0]) -lt $size[1] / 40 -and [Math]::Abs($got[3] - $wanted[1]) -lt $size[2] / 40
    Assert (@($press).Count -eq 1 -and $got[1] -eq '1' -and $near) "a click at $x $y, in the middle of $field, is one click there: $press"
}
function Assert-Typed([string]$keys, [string]$wanted, [string]$what) {
    $before = Get-Text
    Invoke-Seat "Invoke-Desk keys $keys"
    try { Wait-For 'the text' 10 { (Get-Text) -ceq "$before$wanted" } | Out-Null } catch { }
    $got = (Get-Text).Substring($before.Length)
    Assert ($got -ceq $wanted) "${what}: '$wanted' came as '$got'"
}

if ($seat -and -not $client) {
    Write-Host "::warning::no installer of the native client is there, so no session of it was tried"
}
if ($seat -and $client -and $pin) {
    $apart = $false
    Invoke-Part 'The two sessions have a clipboard each, while no client runs' {
        # rdpclip takes copies over Remote Desktop, and nothing starts it again
        Invoke-Seat @'
$session = (Get-Process -Id $PID).SessionId
Get-Process rdpclip -ErrorAction Ignore | Where-Object SessionId -eq $session | Stop-Process -Force -PassThru | ForEach-Object { "ended $($_.Name)" }
'@
        Set-Clipboard 'stays here'
        Start-Sleep 2
        $held = Invoke-Seat 'Get-Clipboard'
        Assert ($held -cne 'stays here') "a copy at the screen does not reach the other session, which holds '$held'"
        $script:apart = $true
    }
    $streams = $false
    Invoke-Part 'An ordinary user installs the native client, and sees the desktop' {
        Invoke-Seat @'
$run = Start-Process msiexec.exe "/i `"$room\client.msi`" /qn /l*v `"$room\client-install.log`"" -Wait -PassThru
Assert ($run.ExitCode -eq 0) "the client's installer ends with $($run.ExitCode) for $env:USERNAME, who is no administrator"
'@ 90
        Show-Fields
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $words = "--connect https://localhost:8080 --username $user --password `"$word`" --fingerprint $pin --data-dir `"$room\client`" --fullscreen"
        # Its log then has a line for each frame it draws
        Invoke-Seat "`$env:SELKIES_LOG = 'debug'; Start-Process `"`$env:LOCALAPPDATA\Programs\Selkies Client\selkies-client.exe`" '$words'"
        # The desktop may take the size of the client's window a moment after its first picture, so
        # the fields are looked at until they stand still, and meet: what lies over the middle would
        # have them clicked beside theirs
        $script:last = ''
        $script:seen = Wait-For "the desktop is in the client's picture" 60 {
            $now = Get-Seen 'client'
            $lines = ($now.Values.Line | Sort-Object) -join '; '
            if ($lines -and -not $script:last) { Write-Host ('its first fields after {0:n1} s: {1}' -f $watch.Elapsed.TotalSeconds, $lines) }
            $still = $lines -eq $script:last
            $script:last = $lines
            if ($still -and $now.Count -eq 4 -and
                [Math]::Abs($now.red.Right - $now.green.Left) -le 16 -and [Math]::Abs($now.blue.Right - $now.yellow.Left) -le 16 -and
                [Math]::Abs($now.red.Bottom - $now.blue.Top) -le 16 -and [Math]::Abs($now.green.Bottom - $now.yellow.Top) -le 16) { $now }
        }
        "ok: the desktop is in the client's picture: $(($seen.Values.Line | Sort-Object) -join '; ')"
        $script:streams = $true
        # The second session is 768 high, and its taskbar is at the bottom. The client opens maximized
        # on a screen this small, above the taskbar, before it goes full screen
        $low = [Math]::Min($seen.blue.Bottom, $seen.yellow.Bottom)
        Assert ($low -ge 752) "full screen, the picture reaches the bottom of the screen: $low of 768"
    }
    if ($streams) {
        Invoke-Part 'A click and keys arrive' {
            Assert-Click $seen green
            Assert-Click $seen blue
            Assert-Typed '48 45 4c 4c 4f 34 32' 'hello42' 'keys'
        }
        Invoke-Part 'The desktop has a German keyboard, the client an American one' {
            Show-Fields 00000407
            Assert-Click $seen yellow
            Assert-Typed '5a 59 10+32' 'zy@' 'z, y, and Shift+2'
        }
        Invoke-Part 'Both have a German keyboard' {
            Invoke-Seat 'Invoke-Desk layout 00000407'
            Assert-Typed 'a5+51 a5+45 c0 5a' "@$([char]0x20ac)$([char]0xf6)z" 'AltGr+Q, AltGr+E, and two letters'
            Get-Seen 'client-after' | Out-Null
        }
        # Without the first part, a copy may have come another way
        if ($apart) { Invoke-Part 'A copy comes and goes' {
            $came = "came $([char]0xfc)ber"
            # The client takes a copy while its window is in front, so nothing here may take its place
            Invoke-Seat @'
$client = (Get-Process selkies-client | Select-Object -First 1).Id
$front = Wait-For 'the client is in front' 10 { Invoke-Desk front | Where-Object { $_ -match "^$client " } }
"in front, before the copy: $front"
'@
            Set-Clipboard $came
            Invoke-Seat ("`$came = '$came'" + @'

try { Wait-For "the desktop's copy" 15 { (Get-Clipboard) -ceq $came } | Out-Null }
catch {
    $log = Get-Content "$room\client\client.log" | Where-Object { $_ -notmatch ' is drawn$' } | Select-Object -Last 10
    throw "$_; the clipboard here holds '$(Get-Clipboard)', in front is $(Invoke-Desk front), and the client says:`n$($log -join "`n")"
}
'@)
            "ok: the desktop's copy comes: $came"
            $went = "went $([char]0xfc)ber"
            Invoke-Seat "Set-Clipboard '$went'"
            Wait-For "the client's copy" 15 { (Get-Clipboard) -ceq $went } | Out-Null
            "ok: the client's copy goes: $went"
        } }
        Invoke-Part 'Both rest while the desktop stands still' {
            $server = Get-Process selkies | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId | Select-Object -First 1
            $watch = [Diagnostics.Stopwatch]::StartNew()
            $before = $server.TotalProcessorTime
            Invoke-Seat @'
$client = Get-Process selkies-client | Select-Object -First 1
function Get-Frames { @(Select-String 'frame \d+ is drawn$' "$room\client\client.log").Count }
Start-Sleep 10
$client.Refresh()
$before, $drawn = $client.TotalProcessorTime, (Get-Frames)
Start-Sleep 20
$client.Refresh()
$busy, $frames = (($client.TotalProcessorTime - $before).TotalSeconds / 20), ((Get-Frames) - $drawn)
$threads = $client.Threads | Sort-Object TotalProcessorTime -Descending | Select-Object -First 3 |
    ForEach-Object { '{0:n1} s' -f $_.TotalProcessorTime.TotalSeconds }
Assert ($busy -lt 0.05) ('the client takes {0:p1} of a processor and draws {1} frames in 20 s; its busiest threads since it started: {2}' -f $busy, $frames, ($threads -join ', '))
'@
            $server.Refresh()
            'the server takes {0:p1} of a processor meanwhile' -f (($server.TotalProcessorTime - $before).TotalSeconds / $watch.Elapsed.TotalSeconds)
        }
    }
    # What follows is to be seen on the screen, and has pages of its own
    if ($fields) { $fields.Kill() }
    try { Invoke-Seat 'Get-Process selkies-client -ErrorAction Ignore | Stop-Process -Force' } catch { Write-Host "the client stays: $_" }
    $sound = @(Get-PnpDevice -Class AudioEndpoint -Status OK -ErrorAction Ignore)
    if ($sound) { Write-Host "::warning::this machine has $($sound.FriendlyName -join ', '), and sound was not tried" }
    else { Write-Host 'This machine has no sound device, so there was no sound to try' }
}

# --- the webcam ---

Invoke-Part 'An application sees the webcam of a page' {
    # Where a user lets applications have the camera; the switch for all users is the first
    foreach ($hive in 'HKLM:', 'HKCU:') {
        foreach ($name in 'webcam', 'webcam\NonPackaged') {
            $key = "$hive\SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\$name"
            $value = if (Test-Path $key) { (Get-Item $key).GetValue('Value') }
            Write-Host "$hive $name is '$value'"
            if ($value -eq 'Allow') { continue }
            if (-not (Test-Path $key)) { New-Item -Force $key | Out-Null }
            Set-ItemProperty $key Value Allow
        }
    }
    & "$env:ProgramFiles\Selkies\selkies.exe" service uninstall
    & "$env:ProgramFiles\Selkies\selkies.exe" service install --public --enable-https --webcam-enabled=true --webcam-on-start=true
    Assert ($LASTEXITCODE -eq 0) 'the service is installed with a webcam'
    Wait-For 'its page answers' 60 {
        try { Invoke-WebRequest https://127.0.0.1:8080/ -SkipCertificateCheck -Headers @{ Authorization = "Basic $pair" } } catch { $null }
    } | Out-Null
    $env:WEBCAM_CHECK_USER, $env:WEBCAM_CHECK_PASSWORD = $user, $word
    $browser = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
    # What Windows' camera service asks of the camera's source, which the source tells a debugger
    $told = "$Out\camera-source.log"
    $listener = Start-Process $desk 'listen', "`"$told`"", 'selkies-camera:' -NoNewWindow -PassThru
    try {
        # The check goes on without
        try { Wait-For 'the camera is listened to' 10 { (Test-Path $told) -and (Get-Item $told).Length } | Out-Null }
        catch { Write-Host "::warning::$_" }
        & node.exe "$PSScriptRoot\windows-webcam.ts" $browser https://localhost:8080 'Selkies Virtual Camera' "$Out\webcam.png"
        $end = $LASTEXITCODE
    } finally { $listener | Stop-Process -Force -ErrorAction Ignore }
    "the camera's source says (UTC, process):", (Get-Content $told -ErrorAction Ignore)
    $said = @(Select-String -SimpleMatch 'webcam' "$state\server.log" -ErrorAction Ignore | ForEach-Object Line)
    "the server says:", $said
    $none = $said -match 'No webcam on this host: a camera for applications takes'
    if ($none) { Write-Host "::warning::this Windows makes no camera, so the webcam was not tried: $($none[0])" }
    else { Assert ($end -eq 0) 'the webcam of a page is a camera of this computer' }
}

# --- others, and the firewall ---

Invoke-Part 'The server says when no other computer reaches it' {
    # Asked anew for each change: one made to an object that has the value already is none
    function Set-Network([string]$kind) {
        Get-NetConnectionProfile | Set-NetConnectionProfile -NetworkCategory $kind
        $now = @(Get-NetConnectionProfile).NetworkCategory
        Assert (-not ($now -ne $kind)) "Windows has the network as $($now -join ', ')"
        "the firewall's kinds of network, 2 private and 4 public: $((New-Object -ComObject HNetCfg.FwPolicy2).CurrentProfileTypes)"
    }
    $networks = @(Get-NetConnectionProfile)
    Assert ($networks.Count -gt 0) "this machine is in a network: $($networks.Name -join ', ')"
    $guards = Get-NetFirewallProfile
    try {
        # The installer's rule is for private networks, and Windows has a new one as public
        Set-Network Public
        Set-NetFirewallProfile -Name Private, Public -Enabled True
        # The server before this one may have said the same
        Stop-Service Selkies
        Wait-For 'the server ends' 30 { -not (Get-Process selkies -ErrorAction Ignore | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId) } | Out-Null
        Remove-Item "$state\server.log"
        Start-Service Selkies
        $said = Wait-For 'the server says why others get no answer' 60 {
            Get-Said 'through the network that Windows has as public: the rule of'
        }
        "ok: $($said[0].Line)"
        Set-Network Private
        $said = Wait-For 'it says that they reach it' 60 {
            Get-Said 'lets other computers reach the server now'
        }
        "ok: $($said[0].Line)"
    } catch {
        "the firewall's kinds of network by now: $((New-Object -ComObject HNetCfg.FwPolicy2).CurrentProfileTypes)" | Write-Host
        Get-NetAdapter -IncludeHidden | Where-Object Status -eq 'Up' | Format-Table Name, InterfaceDescription, ifIndex | Out-String | Write-Host
        if (Test-Path "$state\server.log") { Get-Content "$state\server.log" | Select-String 'server:' | ForEach-Object Line | Write-Host }
        Get-NetFirewallRule -DisplayName '*selkies*' -ErrorAction Ignore | Format-Table DisplayName, Enabled, Profile, Direction, Action | Out-String | Write-Host
        throw
    } finally {
        $guards | ForEach-Object { Set-NetFirewallProfile -Name $_.Name -Enabled $_.Enabled }
    }
}

# --- a monitor ---

# Professional use of VB-CABLE takes a licence, so its setup does not run here: its download is looked at
Invoke-Part 'VB-CABLE is the file that the line knows' {
    $script = Get-Content -Raw "$PSScriptRoot\..\install.ps1"
    Assert ($script -match "'(https://download\.vb-audio\.com/[^']+)',\s+'([0-9a-f]{64})'") 'the line has its address and its sum'
    $from, $sum = $Matches[1], $Matches[2]
    try { Invoke-WebRequest $from -OutFile "$room\cable.zip" }
    catch { Write-Host "::warning::$from was not reached: $_"; return }
    $got = (Get-FileHash "$room\cable.zip").Hash
    Remove-Item "$room\cable.zip"
    Assert ($got -eq $sum) "the sum of $from is ${got}, and the line has $sum"
}

Invoke-Part 'The line brings a monitor, and the server finds it' {
    $env:SELKIES_OPTIONAL_DRIVERS = 'vdd'
    $line = "-NoProfile -ExecutionPolicy Bypass -File `"$PSScriptRoot\install-from-folder.ps1`" `"$installer`""
    $place = 'C:\VirtualDisplayDriver'
    foreach ($answer in 'nothing', 'no', 'yes') {
        if ($answer -eq 'nothing') {
            # Somebody else made the folder of its settings
            New-Item -ItemType Directory $place | Out-Null
            icacls.exe $place /setowner '*S-1-5-32-545' | Out-Null
            Assert ($LASTEXITCODE -eq 0) "$place is there, and not the administrators'"
        }
        $shell = Start-Process powershell.exe $line -PassThru -RedirectStandardOutput "$Out\line.log" -RedirectStandardError "$Out\line-errors.log"
        $null = $shell.Handle
        try {
            # Selkies is there, so its installer is closed, and the driver comes all the same. Its first page has
            # to be up: the one before it, which goes by itself, has a Cancel too, and a press there is lost.
            Find-Button '^Selkies Setup$' '^Next$' 90 | Out-Null
            Press-Button '^Selkies Setup$' '^Cancel$' 20
            Press-Button '^Selkies Setup$|^Selkies$' '^Yes$' 20
            Press-Button '^Selkies Setup$' '^Finish$' 60
            Wait-For 'Windows asks about the publisher, or the line ends' 120 {
                $shell.HasExited -or (Get-Process | Where-Object MainWindowTitle -eq 'Windows Security')
            } | Out-Null
            $asked = -not $shell.HasExited
            if ($asked) {
                Start-Sleep 1
                Save-Screen "driver-question-$answer"
                Press-Button '^Windows Security$' $(if ($answer -eq 'yes') { '^Install$' } else { "^(Do not|Don.t) install$" }) 30
            } elseif ($answer -ne 'nothing') { Write-Host '::warning::Windows did not ask about the publisher of the monitor' }
            Wait-For 'the line ends' 180 { $shell.HasExited } | Out-Null
        } finally {
            "Windows is told $answer, and the line ends with $($shell.ExitCode):"
            Get-Content "$Out\line.log", "$Out\line-errors.log"
            if (-not $shell.HasExited) { $shell | Stop-Process -Force }
        }
        Assert ($shell.ExitCode -eq $(if ($answer -eq 'yes') { 0 } else { 1 })) 'as it has to'
        if ($answer -eq 'nothing') {
            Assert (-not $asked) 'before Windows is asked for the driver'
            Assert ([bool](Select-String -Quiet -SimpleMatch "$place is there already" "$Out\line.log")) 'and says that the folder is not the administrators'''
            Remove-Item -Recurse $place
        } else {
            $owner = (Get-Acl $place).GetOwner([Security.Principal.SecurityIdentifier]).Value
            Assert ($owner -eq 'S-1-5-32-544') "the folder the line makes is the administrators': $owner"
        }
    }
    Remove-Item Env:SELKIES_OPTIONAL_DRIVERS
    $status = & "$env:ProgramFiles\Selkies\selkies-display-agent.exe" status | Out-String
    Assert ($status -match 'MttVDD') "the display agent sees the monitor:`n$status"

    Restart-Service Selkies
    Wait-For 'the page answers' 60 {
        try { Invoke-WebRequest https://127.0.0.1:8080/ -SkipCertificateCheck -Headers @{ Authorization = "Basic $pair" } } catch { $null }
    } | Out-Null
    $page = "https://${user}:$([uri]::EscapeDataString($word))@localhost:8080/"
    $words = "--headless=new --no-first-run --ignore-certificate-errors --user-data-dir=`"$room\page`" $page"
    $browser = Start-Process "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe" $words -PassThru
    try {
        Wait-For 'a page streams' 40 { Get-Said "Capture started for 'primary'" } | Out-Null
        Start-Sleep 5
        Save-Screen 'with-monitor'
        $said = Get-Content "$state\server.log" | Select-String 'display|monitor|\[Windows\]' | ForEach-Object Line
        'the server says:', $said
        $status = & "$env:ProgramFiles\Selkies\selkies-display-agent.exe" status | Out-String
        Assert ($status -match ' PRIMARY \[virtual-display-driver\]') "the page has the virtual monitor for its primary display:`n$status"
    } finally { $browser | Stop-Process -Force -ErrorAction Ignore }
}

Copy-Item "$state\server.log", "$room\client\client.log", "$room\fields-*.log" $Out -ErrorAction Ignore
if ($failed) {
    foreach ($log in "$Out\server.log", "$Out\client.log") {
        Write-Host "${log}:"
        Get-Content $log -Tail 80 -ErrorAction Continue | Write-Host
    }
    Get-WinEvent -LogName Application -MaxEvents 100 | Where-Object ProviderName -eq 'Selkies' | Select-Object -First 10 | ForEach-Object Message | Write-Host
    throw "$($failed.Count) parts failed: $($failed -join '; ')"
}
exit 0
