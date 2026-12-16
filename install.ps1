# Seamlock Windows installer
# Usage: irm https://raw.githubusercontent.com/lucas-rus/seamlock/main/install.ps1 | iex
$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Repo = "lucas-rus/seamlock"
$Target = "x86_64-pc-windows-msvc"
$InstallDir = if ($env:SEAMLOCK_INSTALL_DIR) { $env:SEAMLOCK_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "seamlock\bin" }

$Release = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest"
$Tag = $Release.tag_name
$Archive = "seamlock-$Tag-$Target.zip"
$Url = "https://github.com/$Repo/releases/download/$Tag/$Archive"

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("seamlock-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
try {
    $ZipPath = Join-Path $TmpDir $Archive
    $ShaPath = "$ZipPath.sha256"
    Write-Host "Downloading Seamlock $Tag ($Target)..."
    Invoke-WebRequest -Uri $Url -OutFile $ZipPath
    Invoke-WebRequest -Uri "$Url.sha256" -OutFile $ShaPath
    $Expected = ((Get-Content $ShaPath -Raw).Trim() -split "\s+")[0].ToLower()
    $Actual = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLower()
    if (-not $Expected -or $Actual -ne $Expected) {
        throw "SHA-256 checksum mismatch for $Archive (expected $Expected, got $Actual)"
    }
    Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force

    $SrcBin = Join-Path $TmpDir "seamlock-$Tag-$Target\seamlock.exe"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -Path $SrcBin -Destination (Join-Path $InstallDir "seamlock.exe") -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($UserPath -notlike "*$InstallDir*") {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        Write-Host "Added $InstallDir to your user PATH (restart your terminal to pick it up)."
    }

    Write-Host "Installed seamlock.exe to $InstallDir"
    Write-Host "Run 'seamlock setup' to connect Claude Code, OpenCode, Cursor, or Antigravity."
} finally {
    Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
}
