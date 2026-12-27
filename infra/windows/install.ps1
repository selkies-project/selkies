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
        "SELKIES_VERSION", "SELKIES_CHANNEL", "SELKIES_GITHUB_REPO",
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
