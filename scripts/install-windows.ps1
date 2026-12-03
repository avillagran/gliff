$ErrorActionPreference = "Stop"

$Repo = if ($env:GLIFF_REPO) { $env:GLIFF_REPO } else { "avillagran/gliff" }
$Url = if ($env:GLIFF_DOWNLOAD_URL) {
    $env:GLIFF_DOWNLOAD_URL
} else {
    "https://github.com/$Repo/releases/latest/download/gliff-windows-x86_64.zip"
}
$Dir = if ($env:GLIFF_INSTALL_DIR) {
    $env:GLIFF_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA "Programs\Gliff"
}

$Stage = Join-Path $env:TEMP ("gliff-install-" + [guid]::NewGuid().ToString("N"))
$Zip = Join-Path $Stage "gliff-windows-x86_64.zip"
$Extract = Join-Path $Stage "extract"

New-Item -ItemType Directory -Force $Stage | Out-Null
try {
    Get-Process gliff -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 300

    Write-Host "Downloading Gliff from $Url..."
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        curl.exe -fL --retry 3 $Url -o $Zip
        if ($LASTEXITCODE -ne 0) { throw "Download failed with exit code $LASTEXITCODE" }
    } else {
        Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $Zip
    }

    Expand-Archive -Force $Zip $Extract
    $Source = Join-Path $Extract "gliff-windows-x86_64"
    if (-not (Test-Path (Join-Path $Source "gliff.exe"))) {
        throw "Downloaded archive does not contain gliff-windows-x86_64\gliff.exe"
    }

    if (Test-Path $Dir) { Remove-Item -Recurse -Force $Dir }
    New-Item -ItemType Directory -Force (Split-Path $Dir) | Out-Null
    Move-Item $Source $Dir

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $UserPath) { $UserPath = "" }
    $Parts = $UserPath -split ';' | Where-Object { $_ -ne "" }
    if ($Parts -notcontains $Dir) {
        $NewPath = (($Parts + $Dir) -join ';')
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path += ";$Dir"
    }

    $StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
    if (Test-Path $StartMenu) {
        $Ws = New-Object -ComObject WScript.Shell
        $Sc = $Ws.CreateShortcut((Join-Path $StartMenu "Gliff.lnk"))
        $Sc.TargetPath = Join-Path $Dir "gliff.exe"
        $Sc.WorkingDirectory = $Dir
        $IconPath = Join-Path $Dir "gliff.ico"
        if (Test-Path $IconPath) {
            $Sc.IconLocation = "$IconPath,0"
        } else {
            $Sc.IconLocation = "$(Join-Path $Dir 'gliff.exe'),0"
        }
        $Sc.Save()
    }

    Write-Host "Gliff installed in $Dir"
    if (-not $env:GLIFF_NO_LAUNCH) {
        Start-Process (Join-Path $Dir "gliff.exe")
    }
} finally {
    if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
}
