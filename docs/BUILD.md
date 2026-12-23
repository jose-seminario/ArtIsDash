# Compilación Remota con GitHub Actions

ArtIsDash se compila y prueba **exclusivamente en runners `windows-2022` de GitHub Actions**, sin instalar Rust, Visual Studio Build Tools, Windows SDK ni Node.js en la PC local.

## Workflows disponibles

| Archivo | Disparador | Qué ejecuta |
| :--- | :--- | :--- |
| `.github/workflows/ci.yml` | `push` / `pull_request` a `main`, o manual | 1) Instala dependencias npm (`npm ci` si existe `package-lock.json`, si no `npm install`), ejecuta `tsc --noEmit` y `vite build`. 2) Genera iconos minimalistas si faltan (`scripts/ensure-icons.ps1`). 3) Ejecuta `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (DSP + backend Tauri) y `cargo build -p artisdash-dsp --release`. |
| `.github/workflows/build-windows.yml` | Manual o cambios en `src/`, `src-tauri/`, `crates/`, `scripts/`, manifiestos | Compila la app **Tauri 2 Windows x64** (`npx tauri build --target x86_64-pc-windows-msvc`) y sube el artefacto `ArtIsDash-windows-x64` (`.exe`, NSIS, MSI; retención 14 días). |
| `.github/workflows/release.yml` | Push de tag `v*.*.*` | Genera instaladores Windows y crea un **borrador de Release** en GitHub sin certificados privados. |

## Pruebas que ejecuta CI vs. pruebas que requieren hardware real

* **Verificables en GitHub Actions (`windows-2022`):**
  * Tipado TypeScript y build Vite del frontend.
  * Formato (`rustfmt`), lint (`clippy -D warnings`) y compilación Tauri 2 x64.
  * Todos los tests de `artisdash-dsp` (EQ, limitador, true peak, clipping, estabilidad, suavizado, bypass bit-exact, WAV PCM16/24/Float32).
  * Tests de integración de `src-tauri` (`PlaybackRenderer`, crossfade A/B, resampling lineal, mapeo multicanal, flujo WAV, sanitización y curva EQ).
* **Requieren hardware de audio real (tu Windows 11):**
  * Enumeración real de auriculares/DACs por CPAL.
  * Reproducción audible de Original vs. Processed y cambio A/B.
  * Comprobación subjetiva de ausencia de clics/dropouts en hardware físico.
  * Diálogos nativos de abrir/guardar y renderizado en WebView2.

## Nota sobre iconos y firmas

* Si `src-tauri/icons/icon.ico` no existe en el repositorio, `scripts/ensure-icons.ps1` genera iconos minimalistas negro/grafito/rojo **dentro del runner efímero** usando `System.Drawing` (sin herramientas externas).
* Los artefactos iniciales **no están firmados comercialmente** (Windows SmartScreen puede mostrar advertencia).
