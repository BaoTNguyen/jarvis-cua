# One-command installer for Jarvis CUA on Windows
$ErrorActionPreference = "Stop"

$RepoDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$BinDir = Join-Path $env:LOCALAPPDATA "JarvisCUA\bin"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

Write-Host "[jarvis-cua] Building release binaries (jarvis-live + jarvis-mcp)..."
Push-Location $RepoDir
cargo build -p jarvis-live -p jarvis-mcp --release
Pop-Location

Copy-Item -Force (Join-Path $RepoDir "target\release\jarvis-live.exe") (Join-Path $BinDir "jarvis-live.exe")
Copy-Item -Force (Join-Path $RepoDir "target\release\jarvis-mcp.exe")  (Join-Path $BinDir "jarvis-mcp.exe")

# Add to User PATH if not already present
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not ($UserPath -split ";" | Where-Object { $_ -eq $BinDir })) {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$BinDir", "User")
    Write-Host "[jarvis-cua] Added $BinDir to User PATH (restart shell to pick up)."
}

# Create Start Menu shortcut
$StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Jarvis CUA.lnk"
$Shell = New-Object -ComObject WScript.Shell
$Shortcut = $Shell.CreateShortcut($StartMenu)
$Shortcut.TargetPath = Join-Path $BinDir "jarvis-live.exe"
$Shortcut.WorkingDirectory = $RepoDir
$Shortcut.Description = "Jarvis CUA Native Control Panel & Flame Graph History"
$Shortcut.Save()

Write-Host "[jarvis-cua] Start Menu shortcut created -> $StartMenu"
& (Join-Path $BinDir "jarvis-live.exe") init
Write-Host "[jarvis-cua] Done! Launch 'Jarvis CUA' from Start Menu or run: jarvis-live"
