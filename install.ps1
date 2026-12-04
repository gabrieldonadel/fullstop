# Installs the latest fullstop release and runs `fullstop install`. No admin rights, no Rust.
#   irm https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

$repo = 'gabrieldonadel/fullstop'
$asset = 'fullstop-windows-x86_64.exe'
$dir = if ($env:FULLSTOP_INSTALL_DIR) { $env:FULLSTOP_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'fullstop' }
$exe = Join-Path $dir 'fullstop.exe'

New-Item -ItemType Directory -Force $dir | Out-Null
# A daemon that runs keeps the old file locked.
cmd /c 'schtasks /End /TN fullstop >nul 2>&1'

try {
    Invoke-WebRequest "https://github.com/$repo/releases/latest/download/$asset" -OutFile $exe -UseBasicParsing
} catch {
    # A private repository needs an authenticated download.
    gh release download --repo $repo --pattern $asset --output $exe --clobber
    if ($LASTEXITCODE -ne 0) { throw "fullstop: cannot download $asset from github.com/$repo" }
}

Write-Host "fullstop: installed $exe"
& $exe install
