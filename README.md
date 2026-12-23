# ArtIsDash

**Competitive Audio Optimization Engine for Windows 11**

ArtIsDash es un proyecto gratuito, independiente y de código abierto (`MIT`) enfocado en procesamiento de audio competitivo real, construido con **Rust + Tauri 2 + React + TypeScript**.

> **Alcance actual (Etapa 5 — Offline WAV MVP):** ArtIsDash actualmente permite cargar archivos WAV (`PCM16`, `PCM24`, `Float32`) o generar señales deterministas, procesarlos con nuestro motor DSP propio (`artisdash-dsp`), inspeccionar métricas reales, escuchar Original vs. Procesado mediante **CPAL** con cambio A/B y exportar el resultado. **Todavía NO realiza captura WASAPI en vivo ni procesa audio de videojuegos** (previsto para la Etapa 6).
>
> **Modalidades de distribución Windows x64:**
> * **`ArtIsDash-Setup-windows-x64`** — instaladores NSIS/MSI (`%LOCALAPPDATA%\ArtIsDash\`).
> * **`ArtIsDash-Portable-windows-x64`** — `ArtIsDash-Portable-windows-x64.zip` ejecutable directamente sin instalador (`Data/`, `Profiles/`, `Data/EBWebView/` junto al `.exe`).

## Principios

* **Motor DSP propio en Rust** (`crates/artisdash-dsp`), validado en GitHub Actions (commit `309cfcf`).
* **Sin dependencias obligatorias externas:** no requiere Electron, Equalizer APO, HeSuVi ni VoiceMeeter.
* **Compilación remota en GitHub Actions:** no es necesario instalar Rust, Visual Studio Build Tools, Windows SDK ni Node.js en la PC local.
* **Seguridad y anticheat:** 100% externo y en modo usuario. Prohibida la inyección, lectura de memoria, hooks o modificación de archivos de juegos.
* **Transparencia:** sin controles decorativos, datos ficticios ni normalización automática oculta.

## Documentación

* [Arquitectura](docs/ARCHITECTURE.md)
* [Estado del proyecto](docs/STATUS.md)
* [Compilación remota con GitHub Actions](docs/BUILD.md)
* [Licencia MIT](LICENSE)

## Estructura

```text
ArtIsDash/
├── .github/workflows/       # CI, Build Windows y Release en GitHub Actions
├── crates/
│   └── artisdash-dsp/       # Motor DSP independiente (validado en CI commit 309cfcf)
├── src-tauri/               # App Tauri 2, comandos IPC, estado y salida CPAL 0.15.3
│   ├── capabilities/        # Permisos mínimos (core:default, dialog:allow-open/save)
│   ├── src/playback/        # PlaybackShared, PlaybackRenderer y worker CPAL
│   └── tests/               # Pruebas de integración backend sin hardware
├── src/                     # Interfaz MVP única (React + TypeScript + Tailwind)
├── scripts/                 # Generador de iconos minimalistas para runners CI
├── docs/                    # Arquitectura, estado y guía de compilación remota
└── assets/                  # Recursos propios
```
