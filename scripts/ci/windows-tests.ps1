# Run the unit tests of the server, pixelflux, pelorus, and the camera on a Windows that has none of
# the tools they are built with (windows.yaml):
#   windows-tests.ps1 <directory with the *-tests.exe>
#
# infra/windows/build.sh makes the programs with SELKIES_TESTS set. Their tests run one at a time, so
# that no two take the one desktop, clipboard, or log at once, and the test that is running is the
# one last named. A test that takes its program down or stands still is a failure like any other: the
# program runs again without it, so one run shows all that fails.
#
# What needs a GPU, a sound device, or a desktop to draw on is ignored at the test, which says so.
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

# Run $Program but for the tests named in $Without, and give back all it wrote
function Invoke-Tests([string]$Program, [string[]]$Without) {
    $start = [Diagnostics.ProcessStartInfo]::new($Program)
    $start.RedirectStandardOutput = $true
    '--exact', '--test-threads', '1' | ForEach-Object { $start.ArgumentList.Add($_) }
    $Without | ForEach-Object { '--skip', $_ } | ForEach-Object { $start.ArgumentList.Add($_) }
    $process = [Diagnostics.Process]::Start($start)
    $wrote = [Text.StringBuilder]::new()
    $buffer = [char[]]::new(4096)
    while ($true) {
        # In pieces and not by line: the name of a running test is a line without its end
        $read = $process.StandardOutput.ReadAsync($buffer, 0, $buffer.Length)
        if (-not $read.Wait($Seconds * 1000)) {
            $process.Kill($true)
            break
        }
        if ($read.Result -eq 0) { break }
        $text = [string]::new($buffer, 0, $read.Result)
        Write-Host -NoNewline $text
        [void]$wrote.Append($text)
    }
    $process.WaitForExit()
    $script:Code = $process.ExitCode
    Write-Host "`nended with $Code"
    $wrote.ToString()
}

$found = @(Get-ChildItem $Programs -Filter '*-tests.exe')
if (-not $found) { throw "no *-tests.exe in $Programs" }
$failures = @(foreach ($program in $found) {
    $without = @()
    do {
        Write-Host "`n=== $($program.Name)"
        $wrote = Invoke-Tests $program.FullName $without
        $ended = $wrote -match '(?m)^test result: .* (\d+) passed' -and [int]$Matches[1] -gt 0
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
    $names | ForEach-Object { "$($program.Name) $_" }
    if ($ended -and -not $names -and $Code -ne 0) { "$($program.Name) ended with $Code" }
})

if ($failures) {
    Write-Host ''
    $failures | ForEach-Object { Write-Host "::error::$_" }
    throw "$($failures.Count) tests failed"
}
