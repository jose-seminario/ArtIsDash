# Estado del Proyecto (ArtIsDash)

Última actualización: **Etapa 3 — Motor DSP offline y suite de pruebas escritas (pendiente de ejecución remota en Etapa 4)**

Este documento separa con transparencia qué está implementado, qué está probado realmente en CI, qué es experimental y qué sigue pendiente.

## 1. Implementado y probado automáticamente (CI)
* **Ninguno todavía.** La primera ejecución de GitHub Actions (`ci.yml`) sobre el código de Etapa 3 se realizará en la **Etapa 4**. No se declara ninguna prueba como superada hasta ejecutarla y verificarla en el runner remoto.

## 2. Implementado en código (pendiente de verificación en Etapa 4)
* **Workspace y workflows GitHub Actions:**
  * `Cargo.toml`, `.github/workflows/ci.yml`, `.github/workflows/build-windows.yml`, `.github/workflows/release.yml`.
  * `README.md`, `docs/ARCHITECTURE.md`, `docs/BUILD.md`, `docs/STATUS.md`, `LICENSE` (MIT).
* **Motor DSP independiente (`crates/artisdash-dsp`, `#![forbid(unsafe_code)]`):**
  * `biquad.rs`: Filtros biquad RBJ (`Peak`, `LowShelf`, `HighShelf`, `LowPass`, `HighPass`) en doble precisión (`f64`), función analítica `magnitude_db()`, protección anti-denormales y suavizado por frame (incluyendo rampa on/off).
  * `limiter.rs`: Limitador de **sample peak** vinculado entre canales (conserva balance estéreo) con lookahead preasignado opcional y reporte real de Gain Reduction (`last`/`max` en dB). *(Se documenta explícitamente que sin lookahead y con `attack_ms > 0` existe sobreimpulso transitorio medible).*
  * `meters.rs`: Medición real de **Sample Peak**, **True Peak estimado** (sobre-muestreo FIR polifase 4× de 12 taps/fase — no certificado ITU-R BS.1770-4), **RMS**, conteo exacto de **clipping** (`|x| >= 1.0`) y detección de `NaN`/`Inf`.
  * `pipeline.rs`: `DspEngine` (`Input Gain → EQ 3 bandas → Limiter → Output Gain`) con **Bypass A/B bit-exact** y suavizado de ganancias.
  * `params.rs`: Estructuras serializables (`serde`) y `AtomicDspParams` lock-free con `atomic_float`.
  * `signals.rs`: Generadores deterministas (`Silence`, `Sine`, `InterSamplePeakSine`, `LogSweep`, `Impulse`, `PinkNoise`).
  * `wav_io.rs`: Lectura/escritura/procesamiento offline WAV (`PCM16`, `PCM24`, `Float32`) vía `hound`, **sin normalización automática** (la normalización solo ocurre si se solicita explícitamente y no está en bypass).
  * `tests/dsp_verification.rs`: 8 pruebas automatizadas cubriendo bypass bit-exact, respuesta analítica vs. medida del EQ, limitador (niveles, balance estéreo, lookahead vs. sin lookahead), true peak vs. sample peak, suavizado de parámetros, estabilidad numérica, conteo de clipping, WAV PCM16/24/Float32 y `AtomicDspParams`.

## 3. Implementado pero NO verificado en hardware real
* Ninguno todavía.

## 4. Funcionalidades experimentales (planificadas)
* `Process Loopback` por PID (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) — previsto en Etapa 5. No garantiza captura sin doble audio en todos los juegos/drivers.

## 5. Funcionalidades pendientes
* **Etapa 4:** Push a GitHub y ejecución real de `.github/workflows/ci.yml` (`rustfmt`, `clippy`, `cargo test`, build release).
* **Etapa 5:** Trait `AudioBackend` e integración WASAPI (`IAudioClient3`, enumeración de dispositivos, anti-feedback, `Process Loopback` experimental).
* **Etapa 6:** Interfaz MVP única (Tauri 2 + React + TypeScript + Tailwind, estética oscura/grafito/rojo).
* **Fases posteriores:** Las 12 secciones de navegación, perfiles por juego/auriculares, EQ completo, compresor, módulo táctico, análisis FFT, benchmark, y evaluación de APO oficial opcional.

## 6. Limitación importante de GitHub Actions
Los runners `windows-2022` de GitHub Actions permiten compilar Rust MSVC/Tauri 2 y ejecutar pruebas DSP/WAV deterministas, pero **no disponen de dispositivos de audio físicos reales ni reemplazan pruebas reales en Windows 11**.
