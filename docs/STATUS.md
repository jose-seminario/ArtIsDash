# Estado del Proyecto (ArtIsDash)

Última actualización: **Etapa 5 — App de escritorio Tauri 2 + CPAL + UI MVP escrita (pendiente de push y CI remoto)**

Este documento distingue con rigor qué está verificado en CI, qué solo está escrito, qué no ha sido probado en hardware y qué sigue pendiente.

## 1. Implementado y probado en GitHub Actions (CI en verde)
* **`crates/artisdash-dsp`** (commit `309cfcf`, [CI Run #3](https://github.com/jose-seminario/ArtIsDash/actions/runs/51448073011)):
  * `cargo fmt --all -- --check` — **Passed**
  * `cargo clippy --workspace --all-targets -- -D warnings` — **Passed**
  * `cargo test --workspace` — **Passed**
  * `cargo build -p artisdash-dsp --release --target x86_64-pc-windows-msvc` — **Passed**
  * *(Nota: sin iniciar sesión en GitHub solo es visible el estado Passed de cada paso; el desglose stdout individual requiere login).*

## 2. Implementado en código en Etapa 5 (pendiente de compilación y pruebas en GitHub Actions)
* **Backend Tauri 2 (`src-tauri/`):**
  * `Cargo.toml`, `build.rs`, `tauri.conf.json`, `capabilities/default.json`, `src/main.rs`, `src/lib.rs`, `src/error.rs`, `src/state.rs`, `src/commands/mod.rs`.
  * **Salida de audio CPAL `0.15.3` (`src-tauri/src/playback/`):** `engine.rs` (`PlaybackShared` + `PlaybackRenderer` con crossfade A/B de 5 ms, resampling lineal explícito y mapeo multicanal explícito) y `cpal_output.rs` (hilo dedicado, negociación de formato y soporte `F32`/`I16`/`U16`).
  * **Pruebas de integración backend (`src-tauri/tests/app_integration.rs`):** passthrough exacto, crossfade A/B, estados Play/Pause/Stop/Seek/fin de archivo, resampling y mapeo multicanal, flujo WAV completo (`load -> bypass bit-exact -> process -> export`), manejo de errores/corrupción, sanitización de parámetros y curva EQ exacta.
* **Interfaz MVP única (`src/`):** `App.tsx`, `components/EqCurve.tsx`, `services/api.ts`, `types/audio.ts`, estilos Tailwind en negro/grafito/rojo.
* **Workflows y utilidades:** `scripts/ensure-icons.ps1` (iconos minimalistas generados solo en el runner CI cuando no existen), actualización de `ci.yml`, `build-windows.yml` y `release.yml`.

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
