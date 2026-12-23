# Empaqueta la version PORTABLE de ArtIsDash para Windows x64 sin reemplazar los instaladores.
# Produce: dist-portable/ArtIsDash-Portable-windows-x64.zip
$ErrorActionPreference = "Stop"

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$candidates = @(
    (Join-Path $repoRoot "target\x86_64-pc-windows-msvc\release\artisdash-app.exe"),
    (Join-Path $repoRoot "src-tauri\target\x86_64-pc-windows-msvc\release\artisdash-app.exe"),
    (Join-Path $repoRoot "target\release\artisdash-app.exe"),
    (Join-Path $repoRoot "src-tauri\target\release\artisdash-app.exe")
)

$exePath = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $exePath) {
    throw "No se encontro artisdash-app.exe compilado en release."
}

$outRoot = Join-Path $repoRoot "dist-portable"
$stageDir = Join-Path $outRoot "ArtIsDash-Portable"
$zipPath = Join-Path $outRoot "ArtIsDash-Portable-windows-x64.zip"

if (Test-Path $outRoot) {
    Remove-Item -Path $outRoot -Recurse -Force
}

New-Item -ItemType Directory -Path (Join-Path $stageDir "Data") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $stageDir "Profiles") -Force | Out-Null
Set-Content -Path (Join-Path $stageDir "Data\README.txt") -Value "Carpeta de datos locales y cache WebView2 (EBWebView) del modo portable." -Encoding UTF8
Set-Content -Path (Join-Path $stageDir "Profiles\README.txt") -Value "Carpeta reservada para perfiles locales del usuario en modo portable." -Encoding UTF8

# Copiar el mismo ejecutable compilado para Setup con nombre claro de usuario.
Copy-Item -Path $exePath -Destination (Join-Path $stageDir "ArtIsDash.exe") -Force

# Marcador portable que activa almacenamiento local en Data/ y Profiles/.
Set-Content -Path (Join-Path $stageDir "portable.flag") -Value "ArtIsDash Portable Mode" -Encoding UTF8

$readme = @"
ArtIsDash Portable — Windows x64
================================

Esta es la edicion PORTABLE de ArtIsDash. No requiere instalador ni permisos de administrador.

Como usar:
1. Extrae TODO el contenido de esta carpeta en una ubicacion con permisos de escritura
   (por ejemplo: Documentos\ArtIsDash-Portable o una unidad USB).
2. Ejecuta ArtIsDash.exe directamente.

Estructura de carpetas:
- ArtIsDash.exe        Ejecutable principal (mismo codigo fuente y motor DSP que Setup).
- portable.flag        Indica a ArtIsDash que use modo portable.
- Data\                Datos locales y cache de WebView2 (Data\EBWebView).
- Profiles\            Carpeta reservada para perfiles locales de usuario.
- README-PORTABLE.txt  Este archivo.

Almacenamiento y registro:
- En modo portable, ArtIsDash guarda sus datos en Data\ y Profiles\ junto al ejecutable.
- No instala drivers, no modifica archivos de videojuegos y no escribe claves en el registro.

Requisitos del sistema:
- Windows 10/11 de 64 bits (x64).
- Microsoft Edge WebView2 Runtime (incluido por defecto en Windows 11).
  Si falta WebView2 en tu equipo, la ventana de la app no podra abrirse.
  Descarga oficial de Microsoft:
  https://developer.microsoft.com/en-us/microsoft-edge/webview2/
  ArtIsDash nunca descarga ni ejecuta instaladores silenciosamente.

Nota de seguridad / SmartScreen:
- Esta compilacion de desarrollo no tiene firma digital comercial.
  Windows SmartScreen puede mostrar advertencia al ejecutar ArtIsDash.exe.

Alcance actual (Etapa 5 — Offline WAV MVP):
- Carga, analisis, procesamiento DSP, reproduccion CPAL (Original vs. Processed A/B)
  y exportacion de archivos WAV (PCM16, PCM24 y Float32).
- No incluye todavia captura WASAPI en vivo ni procesamiento global de juegos (Etapa 6).

Codigo fuente y licencia (MIT):
https://github.com/jose-seminario/ArtIsDash
"@
Set-Content -Path (Join-Path $stageDir "README-PORTABLE.txt") -Value $readme -Encoding UTF8

# Comprimir usando .NET ZipFile preservando la carpeta raiz ArtIsDash-Portable/.
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $stageDir,
    $zipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $true
)

# Verificar contenido del ZIP (falla CI si falta cualquier elemento obligatorio).
$archive = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
try {
    $entries = $archive.Entries | ForEach-Object { $_.FullName -replace '\\', '/' }
    Write-Host "Contenido de ${zipPath}:"
    $entries | ForEach-Object { Write-Host "  $_" }

    $required = @(
        "ArtIsDash-Portable/ArtIsDash.exe",
        "ArtIsDash-Portable/portable.flag",
        "ArtIsDash-Portable/README-PORTABLE.txt"
    )
    foreach ($req in $required) {
        if ($entries -notcontains $req) {
            throw "Falta elemento obligatorio dentro del ZIP portable: $req"
        }
    }
    if (-not ($entries | Where-Object { $_ -like "ArtIsDash-Portable/Data*" })) {
        throw "Falta la carpeta Data/ dentro del ZIP portable."
    }
    if (-not ($entries | Where-Object { $_ -like "ArtIsDash-Portable/Profiles*" })) {
        throw "Falta la carpeta Profiles/ dentro del ZIP portable."
    }
} finally {
    $archive.Dispose()
}

$hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$sizeMb = [Math]::Round((Get-Item $zipPath).Length / 1MB, 2)
Write-Host "PORTABLE ZIP OK: $zipPath ($sizeMb MB) SHA256=$hash"
