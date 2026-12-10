# Compila y empaqueta Emite para Windows con la versión de Cargo.toml:
#
#   dist\Emite-X.Y.Z-windows-x64.zip            la app portable
#   dist\Emite-X.Y.Z-windows-x64-setup.exe      el instalador (si está Inno Setup 6)
#   y el .sha256 de cada uno
#
# En local:  powershell -ExecutionPolicy Bypass -File scripts\package.ps1
# Ni el .exe ni el instalador van firmados: SmartScreen avisa la primera vez.
# Adaptado del port a Windows de jonathanmanchego
# (https://github.com/jonathanmanchego/midulive, scripts/package.ps1).
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "Emite-$version-windows-x64"
$stage = 'dist\windows\Emite'

# Sin Client ID de Twitch la app no podría iniciar sesión en Twitch: sólo se avisa.
$envLocal = (Test-Path .env.local) -and (Select-String -Path .env.local -Pattern '^MIDULIVE_TWITCH_CLIENT_ID=.+' -Quiet)
if (-not $env:MIDULIVE_TWITCH_CLIENT_ID -and -not $envLocal) {
    Write-Warning 'Sin MIDULIVE_TWITCH_CLIENT_ID (en el entorno o en .env.local): el inicio de sesión de Twitch no funcionará.'
}

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw 'cargo build --release falló' }

Remove-Item -Recurse -Force dist\windows -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item target\release\midulive.exe "$stage\Emite.exe"
Copy-Item LICENSE, NOTICE.md, TRADEMARKS.md, THIRD_PARTY_LICENSES.md $stage

# Mismo formato que `shasum -a 256`: «suma  nombre».
function Write-Sum([string]$file) {
    $path = (Resolve-Path $file).Path
    $hash = (Get-FileHash -Algorithm SHA256 $path).Hash.ToLower()
    [IO.File]::WriteAllText("$path.sha256", "$hash  $(Split-Path -Leaf $path)`n")
}

$zip = "dist\$name.zip"
Remove-Item $zip, "$zip.sha256" -ErrorAction SilentlyContinue
Compress-Archive -Path $stage -DestinationPath $zip
Write-Sum $zip
Write-Host "Paquete: $zip"

$iscc = (Get-Command iscc.exe -ErrorAction SilentlyContinue).Source
foreach ($candidate in "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe") {
    if (-not $iscc -and (Test-Path $candidate)) { $iscc = $candidate }
}
if ($iscc) {
    & $iscc /Q "/DVersion=$version" "/DSource=$((Resolve-Path $stage).Path)" "/O$((Resolve-Path dist).Path)" scripts\emite.iss
    if ($LASTEXITCODE -ne 0) { throw 'Inno Setup no pudo generar el instalador' }
    Write-Sum "dist\$name-setup.exe"
    Write-Host "Instalador: dist\$name-setup.exe"
} else {
    Write-Warning 'Sin Inno Setup 6 (https://jrsoftware.org/isinfo.php) no hay instalador, sólo el zip.'
}
