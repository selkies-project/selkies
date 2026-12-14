# Build the Selkies virtual device drivers on a WDK-equipped host.
# Requires VS 2022 Build Tools (v143), Windows SDK and WDK with matching build numbers.
param(
    [string]$Source = 'C:\selkies-build\drivers',
    [string]$MsBuild = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\msbuild.exe'
)

$ErrorActionPreference = 'Stop'
if (-not (Test-Path $MsBuild)) { throw "MSBuild not found: $MsBuild" }

foreach ($project in @(
        @{ name = 'virtual_pen'; path = (Join-Path $Source 'virtual-pen\virtual_pen.vcxproj') },
        @{ name = 'virtual_usb'; path = (Join-Path $Source 'virtual-usb\virtual_usb.vcxproj') }
    )) {
    if (-not (Test-Path $project.path)) { throw "project missing: $($project.path)" }
    Write-Output "=== building $($project.name) ==="
    & $MsBuild $project.path /p:Configuration=Release /p:Platform=x64 /m /nologo /v:minimal
    if ($LASTEXITCODE -ne 0) { throw "build failed: $($project.name)" }
    $built = Join-Path (Split-Path $project.path -Parent) "x64\Release\$($project.name).dll"
    $driver = Join-Path (Split-Path $project.path -Parent) "x64\Release\$($project.name).sys"
    if (Test-Path $built) { Move-Item $built $driver -Force }
    Write-Output "output: $driver"
}

Write-Output 'drivers built'
