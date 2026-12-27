# Selkies installer - Windows x64.
#
#   irm https://docs.selkies.io/install.ps1 | iex
#
# Downloads the selkies-<version>-x86_64.msi from a Selkies GitHub release,
# verifies its SHA-256 against the release's SHA256SUMS, and runs Windows
# Installer elevated. The installer shows its dialog unless SELKIES_SILENT=1
# is set.
#
# Environment overrides:
#   SELKIES_VERSION       release tag to install (default: latest with Windows files)
#   SELKIES_CHANNEL       auto | stable | prerelease (default: auto)
#   SELKIES_GITHUB_REPO   GitHub repository (default: selkies-project/selkies)
#   SELKIES_OPTIONAL_DRIVERS  optional third-party drivers to install: vdd, audio, gamepad
#                         (default: none; installs only Selkies; comma-separated)
#   SELKIES_SILENT        set to 1 to run Windows Installer silently (/qn)
#   SELKIES_FEATURES      MSI features for ADDLOCAL= (e.g. Selkies,Service,Firewall,Camera)
#   SELKIES_LOG           path for the Windows Installer log (/l*v)
#   SELKIES_EXTRA_ARGS    additional msiexec arguments
$ErrorActionPreference = "Stop"

$ScriptUrl = "https://docs.selkies.io/install.ps1"

if (-not $IsWindows -and $env:OS -ne "Windows_NT") {
    throw "This installer supports Windows only."
}
if ($env:PROCESSOR_ARCHITECTURE -ne "AMD64") {
    throw "Selkies for Windows requires 64-bit x64 Windows."
}

$Repo = if ($env:SELKIES_GITHUB_REPO) { $env:SELKIES_GITHUB_REPO } else { "selkies-project/selkies" }
$Channel = if ($env:SELKIES_CHANNEL) { $env:SELKIES_CHANNEL.ToLowerInvariant() } else { "auto" }
if ($Channel -notin @("auto", "stable", "prerelease")) {
    throw "SELKIES_CHANNEL must be auto, stable, or prerelease."
}
$Version = $env:SELKIES_VERSION
$Headers = @{
    "User-Agent" = "selkies-installer"
    "Accept" = "application/vnd.github+json"
}
if ($env:GITHUB_TOKEN) {
    $Headers["Authorization"] = "Bearer $($env:GITHUB_TOKEN)"
}
$Api = "https://api.github.com/repos/$Repo"

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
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

function Get-ReleaseList {
    try {
        return Invoke-RestMethod -Uri "$Api/releases?per_page=30" -Headers $Headers
    } catch {
        throw "Could not list Selkies releases from GitHub: $($_.Exception.Message)"
    }
}

function Get-ReleaseByTag([string]$Tag) {
    try {
        return Invoke-RestMethod -Uri "$Api/releases/tags/$([Uri]::EscapeDataString($Tag))" -Headers $Headers
    } catch {
        return $null
    }
}

function Get-InstallerAsset($Release) {
    return (@($Release.assets) | Where-Object {
        $_.name -like "selkies-*-x86_64.msi" -and $_.name -notlike "selkies-client-*"
    } | Select-Object -First 1)
}

function Get-ChecksumAsset($Release) {
    return (@($Release.assets) | Where-Object { $_.name -eq "SHA256SUMS" } | Select-Object -First 1)
}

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

function New-InstallerTemp {
    $root = Join-Path $env:ProgramFiles "SelkiesInstaller"
    New-Item -ItemType Directory -Force -Path $root | Out-Null
    $dir = Join-Path $root ([Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $dir | Out-Null
    return $dir
}

function Install-Selkies {
    $Release = $null
    if ($Version) {
        $clean = $Version -replace "^v", ""
        foreach ($tag in @($Version, $clean, "v$clean") | Select-Object -Unique) {
            $candidate = Get-ReleaseByTag $tag
            if ($candidate) {
                $Release = $candidate
                break
            }
        }
        if (-not $Release) {
            throw "Release '$Version' was not found in $Repo."
        }
        if (-not (Get-InstallerAsset $Release)) {
            throw "Release '$($Release.tag_name)' has no Windows x64 installer."
        }
    } else {
        $all = Get-ReleaseList
        $releases = @($all | Where-Object {
            -not $_.draft -and (Get-InstallerAsset $_)
        })
        if ($Channel -eq "stable") {
            $Release = $releases | Where-Object { -not $_.prerelease } | Select-Object -First 1
        } elseif ($Channel -eq "prerelease") {
            $Release = $releases | Where-Object { $_.prerelease } | Select-Object -First 1
        } else {
            $Release = $releases | Where-Object { -not $_.prerelease } | Select-Object -First 1
            if (-not $Release) {
                $Release = $releases | Where-Object { $_.prerelease } | Select-Object -First 1
            }
        }
        if (-not $Release) {
            throw "No Selkies release with a Windows x64 installer was found."
        }
    }

    $Asset = Get-InstallerAsset $Release
    $Checksum = Get-ChecksumAsset $Release
    if (-not $Checksum) {
        throw "Release '$($Release.tag_name)' has no SHA256SUMS asset."
    }

    $tmp = New-InstallerTemp
    try {
        $msiPath = Join-Path $tmp $Asset.name
        $sumsPath = Join-Path $tmp $Checksum.name
        $label = if ($Release.prerelease) { "pre-release " } else { "" }
        Write-Host "Downloading Selkies $label$($Release.name) ($($Release.tag_name))..."
        Invoke-WebRequest -Uri $Asset.browser_download_url -OutFile $msiPath -UseBasicParsing
        Invoke-WebRequest -Uri $Checksum.browser_download_url -OutFile $sumsPath -UseBasicParsing

        $line = Get-Content -LiteralPath $sumsPath |
            Where-Object {
                $entry = ($_ -split "\s+", 2)[1]
                $entry -and (($entry -replace "^\*", "") -eq $Asset.name)
            } |
            Select-Object -First 1
        if (-not $line) {
            throw "SHA256SUMS does not list $($Asset.name)."
        }
        $expected = (($line -split "\s+")[0]).ToLowerInvariant()
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $msiPath).Hash.ToLowerInvariant()
        if ($expected -ne $actual) {
            throw "Checksum mismatch for $($Asset.name)."
        }
        Write-Host "Checksum verified."

        $msiArgs = @("/i", "`"$msiPath`"")
        $silent = $env:SELKIES_SILENT -in @("1", "true", "yes")
        if ($env:SELKIES_FEATURES) {
            $msiArgs += "ADDLOCAL=$($env:SELKIES_FEATURES)"
        } elseif ($silent) {
            $msiArgs += "ADDLOCAL=Selkies"
        }
        if ($silent) {
            $msiArgs += "/qn"
        }
        if ($env:SELKIES_LOG) {
            $msiArgs += "/l*v"
            $msiArgs += "`"$($env:SELKIES_LOG)`""
        }
        if ($env:SELKIES_EXTRA_ARGS) {
            $msiArgs += $env:SELKIES_EXTRA_ARGS
        }

        Write-Host "Starting Windows Installer..."
        $msiArgLine = $msiArgs -join " "
        $proc = Start-Process -FilePath "msiexec.exe" -ArgumentList $msiArgLine -Wait -PassThru
        if ($proc.ExitCode -eq 3010) {
            Write-Host "Selkies installed. Windows needs a restart to finish."
        } elseif ($proc.ExitCode -eq 1602) {
            throw "Windows Installer was canceled."
        } elseif ($proc.ExitCode -ne 0) {
            throw "Windows Installer exited with $($proc.ExitCode)."
        } else {
            Write-Host "Selkies installed."
        }

        if ($Drivers.Count -gt 0) {
            foreach ($driverName in $Drivers) {
                switch ($driverName) {
                    "vdd" { Install-VirtualDisplayDriver $tmp }
                    "audio" { Install-VbCable $tmp }
                    "gamepad" { Install-ViGEmBus $tmp }
                }
            }
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        $tmpRoot = Split-Path -Parent $tmp
        if ((Test-Path -LiteralPath $tmpRoot) -and -not (Get-ChildItem -LiteralPath $tmpRoot -Force)) {
            Remove-Item -LiteralPath $tmpRoot -Force -ErrorAction SilentlyContinue
        }
    }

    Write-Host "Set the server password from the Start menu's Selkies password shortcut, or with:"
    Write-Host "  `"C:\Program Files\Selkies\selkies.exe`" service password"
    Write-Host "Then open http://localhost:8080, or https://localhost:8080 when private networks reach it, and sign in as your Windows account."
}

if (-not (Test-Administrator)) {
    Write-Host "Administrator rights are needed to install Selkies. Approve the Windows prompt..."
    $envSetup = @()
    foreach ($name in @(
        "SELKIES_VERSION", "SELKIES_CHANNEL", "SELKIES_GITHUB_REPO", "SELKIES_OPTIONAL_DRIVERS",
        "SELKIES_SILENT", "SELKIES_FEATURES", "SELKIES_LOG", "SELKIES_EXTRA_ARGS"
    )) {
        $value = [Environment]::GetEnvironmentVariable($name)
        if ($value -ne $null) {
            $envSetup += "`$env:$name = '$($value.Replace("'", "''"))'"
        }
    }
    if ($PSCommandPath) {
        $elevatedCommand = "& '$($PSCommandPath.Replace("'", "''"))'"
    } else {
        $elevatedCommand = "irm '$ScriptUrl' | iex"
    }
    $body = (@($envSetup) + @($elevatedCommand)) -join "; "
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($body))
    try {
        $proc = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile", "-ExecutionPolicy", "Bypass", "-EncodedCommand", $encoded) -Verb RunAs -Wait -PassThru
    } catch {
        throw "Installing Selkies needs administrator rights: $($_.Exception.Message)"
    }
    if ($proc.ExitCode -ne 0) {
        throw "Selkies installation failed with exit code $($proc.ExitCode)."
    }
} else {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Install-Selkies
}
