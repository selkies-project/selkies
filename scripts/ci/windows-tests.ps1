# Run the unit tests of the server, pixelflux, pelorus, the camera, and the installer's steps on a
# Windows that has none of the tools they are built with (windows.yaml):
#   windows-tests.ps1 <directory with the *-tests.exe>
#
# infra/windows/build.sh makes the programs with SELKIES_TESTS set. Their tests run one at a time, so
# that no two take the one desktop, clipboard, or log at once, and the test that is running is the
# one last named. A test that takes its program down or stands still is a failure like any other: the
# program runs again without it, so one run shows all that fails. A test that skips itself is shown
# with its reason, which a test that passes otherwise keeps to itself.
#
# A test that fails runs once more by itself. Many of them keep time, and a machine that stood still
# under one says nothing of the code: the one that passes then is a warning, with its name, and the
# one that fails again is the failure.
#
# What needs a GPU, a sound device, a driver, or a desktop to itself is ignored at the test, which
# says so. Those that ask for no more than the desktop run after the others, on the one this machine has.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Programs,
    # How long one test may take
    [int]$Seconds = 180
)

$ErrorActionPreference = 'Stop'

# What the machine is, where a failure is the machine's and not the test's
"{0}, {1} processors" -f [Environment]::OSVersion.VersionString, [Environment]::ProcessorCount
"session {0}, interactive: {1}" -f (Get-Process -Id $PID).SessionId, [Environment]::UserInteractive
if ($IsWindows) {
    Get-CimInstance Win32_VideoController |
        ForEach-Object { "{0}, {1}x{2}" -f $_.Name, $_.CurrentHorizontalResolution, $_.CurrentVerticalResolution }
}
"Media Foundation: $(Test-Path "$env:SystemRoot/System32/mfplat.dll")"
"files go to $([IO.Path]::GetTempPath())"

# How an ignored test says that it wants the desktop and no more
$Desktop = 'requires an interactive Windows desktop|takes the clipboard of the desktop|presses Caps Lock on the desktop'

# Run $Program but for the tests named in $Without, or the ignored ones in $Only alone, or the one
# test $Again, ignored where $Only says so, and give back all it wrote
function Invoke-Tests([string]$Program, [string[]]$Without, [string[]]$Only, [string]$Again) {
    $start = [Diagnostics.ProcessStartInfo]::new($Program)
    $start.RedirectStandardOutput = $true
    '--exact', '--test-threads', '1', '--show-output' | ForEach-Object { $start.ArgumentList.Add($_) }
    $Without | ForEach-Object { '--skip', $_ } | ForEach-Object { $start.ArgumentList.Add($_) }
    if ($Again) { @(if ($Only) { '--ignored' }) + $Again | ForEach-Object { $start.ArgumentList.Add($_) } }
    elseif ($Only) { @('--ignored') + $Only | ForEach-Object { $start.ArgumentList.Add($_) } }
    $process = [Diagnostics.Process]::Start($start)
    $wrote = [Text.StringBuilder]::new()
    $buffer = [char[]]::new(4096)
    $shown = 0
    while ($true) {
        # In pieces and not by line: the name of a running test is a line without its end
        $read = $process.StandardOutput.ReadAsync($buffer, 0, $buffer.Length)
        if (-not $read.Wait($Seconds * 1000)) {
            $process.Kill($true)
            break
        }
        if ($read.Result -eq 0) { break }
        [void]$wrote.Append($buffer, 0, $read.Result)
        # What the tests that passed have printed comes after the last of them, and stays out
        $all = $wrote.ToString()
        $end = $all.IndexOf("`nsuccesses:", [StringComparison]::Ordinal)
        if ($end -lt 0) { $end = $all.Length }
        if ($end -gt $shown) { Write-Host -NoNewline $all.Substring($shown, $end - $shown); $shown = $end }
    }
    $rest = $wrote.ToString().Substring($shown)
    [regex]::Matches($rest, '(?m)^---- (\S+) stdout ----\r?\n(?:(?!---- ).*\r?\n)*?(skipped[:,] .*)') |
        ForEach-Object { Write-Host "$($_.Groups[1].Value) $($_.Groups[2].Value.Trim())" }
    $end = $rest.IndexOf("`nfailures:", [StringComparison]::Ordinal)
    if ($end -lt 0) { $end = $rest.IndexOf("`ntest result:", [StringComparison]::Ordinal) }
    if ($end -ge 0) { Write-Host -NoNewline $rest.Substring($end) }
    $process.WaitForExit()
    $script:Code = $process.ExitCode
    Write-Host "`nended with $Code"
    $wrote.ToString()
}

$found = @(Get-ChildItem $Programs -Filter '*-tests.exe')
if (-not $found) { throw "no *-tests.exe in $Programs" }
$runs = [Collections.Generic.Queue[object]]::new()
$found | ForEach-Object { $runs.Enqueue(@{ Program = $_; Only = @() }) }
$failures = @(while ($runs.Count) {
    $run = $runs.Dequeue()
    $program, $only = $run.Program, $run.Only
    $without = @()
    do {
        Write-Host "`n=== $($program.Name)$(if ($only) { ', what wants the desktop' })"
        $wrote = Invoke-Tests $program.FullName $without $only
        $ended = $wrote -match '(?m)^test result: .* (\d+) passed' -and ($only -or [int]$Matches[1] -gt 0)
        if (-not $ended) {
            $last = [regex]::Matches($wrote, '(?m)^test (\S+)( - should panic)? \.\.\. ') | Select-Object -Last 1
            if (-not $last) { "$($program.Name) ran no test"; break }
            $without += $last.Groups[1].Value
            "$($program.Name) $($last.Groups[1].Value) took the program down or stood still"
        }
    } until ($ended)
    # Out of the list at the end: what a codec prints may stand between a test's name and its result
    $list = [regex]::Match($wrote, '(?m)^failures:\r?\n((?:    \S+\r?\n)+)').Groups[1].Value
    $names = @([regex]::Matches($list, '\S+') | ForEach-Object Value)
    $first = $Code
    foreach ($name in $names) {
        Write-Host "`n=== $($program.Name), $name once more"
        $second = Invoke-Tests $program.FullName @() $only $name
        if ($Code -eq 0 -and $second -match '(?m)^test result: ok\. 1 passed') {
            Write-Host "::warning::$($program.Name) $name failed and then passed by itself"
        } else { "$($program.Name) $name" }
    }
    if ($ended -and -not $names -and $first -ne 0) { "$($program.Name) ended with $first" }
    if (-not $only) {
        $wants = @([regex]::Matches($wrote, "(?m)^test (\S+) \.\.\. ignored, (?:$Desktop)") | ForEach-Object { $_.Groups[1].Value })
        if ($wants) { $runs.Enqueue(@{ Program = $program; Only = $wants }) }
    }
})

if ($failures) {
    Write-Host ''
    $failures | ForEach-Object { Write-Host "::error::$_" }
    throw "$($failures.Count) tests failed"
}
