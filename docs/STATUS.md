# Estado del Proyecto (ArtIsDash)

Última actualización: **Etapa 5 — App de escritorio Tauri 2 + CPAL + UI MVP escrita (pendiente de push y CI remoto)**

Este documento distingue con rigor qué está verificado en CI, qué solo está escrito, qué no ha sido probado en hardware y qué sigue pendiente.

## 1. Implementado y probado en GitHub Actions (CI en verde)
* **`crates/artisdash-dsp`** (commit `309cfcf`, [CI Run #3](https://github.com/jose-seminario/ArtIsDash/actions/runs/51448073011)) y **Etapa 5 Tauri 2 + CPAL + UI MVP** (commit `5c33b06`, [CI Run #8](https://github.com/jose-seminario/ArtIsDash/actions/runs/51454675838), [Build Windows #8](https://github.com/jose-seminario/ArtIsDash/actions/runs/51454675800)):
  * `TypeScript typecheck`, `vite build`, `rustfmt`, `clippy -D warnings`, `cargo test --workspace`, build release DSP y bundle Windows x64 (`ArtIsDash-windows-x64`, `7.72 MB`).
  * *(Nota: sin iniciar sesión en GitHub solo es visible el estado Passed de cada paso; el desglose stdout individual requiere login).*

## 2. Implementado en código — Modalidad Portable + Diagnóstico (pendiente de push y CI remoto)
* **Modo Portable + Instalado desde el mismo binario:**
  * `src-tauri/src/portable.rs` — detección automática por `portable.flag` o carpeta `Data/` junto al `.exe` (`Portable` → `<exe>/Data`, `<exe>/Profiles`, `<exe>/Data/EBWebView`; `Installed` → `%LOCALAPPDATA%\ArtIsDash\{Data,Profiles,Data\EBWebView}`).
  * `src-tauri/src/lib.rs` + `tauri.conf.json` (`"create": false`) — ventana principal creada con `WebviewWindowBuilder::data_directory(...)` para confinar la caché de WebView2 dentro de `Data/EBWebView`.
  * `src-tauri/src/diagnostics.rs` + comando `get_system_diagnostics` + panel desplegable en `src/App.tsx` — verifica plataforma Windows x64, versión de WebView2, dispositivos de salida CPAL y escritura en `Data/`/`Profiles/`, con botón **Volver a comprobar** y enlaces oficiales de Microsoft (sin descargas automáticas).
  * `scripts/package-portable.ps1` + workflows `build-windows.yml` y `release.yml` — generan **dos artefactos separados**: `ArtIsDash-Setup-windows-x64` (NSIS/MSI intactos) y `ArtIsDash-Portable-windows-x64` (`ArtIsDash-Portable-windows-x64.zip`).
  * Nuevos tests en `src-tauri/tests/app_integration.rs` (`portable_and_installed_storage_paths_resolve_correctly`, `diagnostics_report_marks_missing_components_with_official_urls`).

## 3. Implementado pero NO verificado en hardware real
* **Reproducción física con CPAL en Windows 11:** GitHub Actions (`windows-2022`) puede compilar Tauri 2 y probar `PlaybackRenderer` y `AppState`, pero **no dispone de altavoces/auriculares reales**. La calidad auditiva, la latencia percibida, el comportamiento con distintos dispositivos USB/Bluetooth y la ausencia de clics en hardware deben probarse manualmente descargando el ejecutable en Windows 11.
* **Diálogos nativos de archivo** (`tauri-plugin-dialog`) y ventana WebView2 en Windows 11 real.

## 4. Funcionalidades experimentales (no implementadas aún)
* `Process Loopback` por PID (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) — previsto para evaluación en Etapa 6.

## 5. Funcionalidades pendientes (Etapa 6 y posteriores)
* **Push y ejecución de CI/Build Windows de la Etapa 5** (en espera de revisión del usuario).
* **Etapa 6:** Captura y reproducción **WASAPI** en vivo (`IAudioClient3`, anti-feedback `A != B`, evaluación experimental de `Process Loopback`).
* **Fases posteriores:** Las 12 secciones de navegación, perfiles por juego/auriculares, EQ completo, compresor, módulo táctico, análisis FFT en tiempo real, benchmark, iconos definitivos en `assets/` y firma digital de instaladores.
* **Mantenimiento menor:** Actualizar `actions/checkout@v4` cuando se requiera eliminar la advertencia de deprecación de Node.js 20 reportada por GitHub Actions.
