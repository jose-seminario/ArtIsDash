# ArtIsDash

**Competitive Audio Optimization Engine for Windows 11**

ArtIsDash es un proyecto gratuito, independiente y de código abierto (MIT) enfocado en procesamiento de audio competitivo real, escrito principalmente en **Rust** con interfaz de escritorio **Tauri 2 + React + TypeScript**.

## Principios

* **Motor DSP propio en Rust** (`crates/artisdash-dsp`), desacoplado de la interfaz y del sistema de E/S (`AudioBackend`).
* **Sin dependencias obligatorias externas:** no requiere Electron, Equalizer APO, HeSuVi ni VoiceMeeter.
* **Compilación remota en GitHub Actions:** no es necesario instalar Rust, Visual Studio Build Tools ni Node.js en la PC del desarrollador.
* **Seguridad y anticheat:** 100% externo y en modo usuario (solo APIs públicas de Windows). Prohibida la inyección de procesos, lectura de memoria, hooks o modificación de archivos de juegos.
* **Transparencia:** no se simulan controles, mediciones ni pruebas no ejecutadas.

## Estado actual

Consulta [docs/STATUS.md](docs/STATUS.md) para ver la matriz exacta entre funcionalidades implementadas/probadas, no verificadas en hardware, experimentales y pendientes.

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
│   └── artisdash-dsp/       # Motor DSP independiente (puro Rust, sin UI/WASAPI)
├── src-tauri/               # Backend Tauri 2 + integración WASAPI (Etapa 5)
├── src/                     # Interfaz MVP React + TypeScript (Etapa 6)
├── tests/                   # Pruebas de integración y verificación offline
├── docs/                    # Arquitectura, estado y guía de compilación remota
└── assets/                  # Recursos propios
```
