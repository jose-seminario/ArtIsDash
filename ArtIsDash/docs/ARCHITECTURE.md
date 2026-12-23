# Arquitectura de ArtIsDash

ArtIsDash mantiene separados los planos de **interfaz**, **aplicación/E/S** y **motor DSP**, sin duplicar algoritmos.

## 1. Diagrama actual (Etapa 5 — Offline WAV + Reproducción CPAL)

```mermaid
flowchart LR
    subgraph UI["Frontend MVP — React + TypeScript + Tailwind"]
        A[Controles DSP, Curva EQ, Medidores Reales, A/B]
    end
    subgraph IPC["Tauri 2 IPC (comandos validados)"]
        B[commands/mod.rs]
    end
    subgraph App["Backend Rust — src-tauri"]
        C["AppState (loaded / processed / AtomicDspParams)"]
        D["spawn_blocking (WAV load, process, export)"]
        E["CpalWorkerHandle (hilo dedicado CPAL 0.15.3)"]
        F["PlaybackShared + PlaybackRenderer (5ms crossfade)"]
    end
    subgraph DSP["crates/artisdash-dsp (#![forbid(unsafe_code)])"]
        G["Biquad EQ 3 bandas, PeakLimiter, Meters, Signals, WAV I/O"]
    end
    A <--> B
    B --> C
    C --> D --> G
    C --> E --> F
```

## 2. Separación de responsabilidades

1. **`crates/artisdash-dsp` (sin cambios en Etapa 5, validado en commit `309cfcf`):**
   * Único responsable de filtros biquad (`f64`), limitador de sample peak con lookahead, estimador True Peak 4× FIR, RMS, conteo de clipping/`NaN`/`Inf`, bypass bit-exact, señales deterministas y lectura/escritura WAV (`PCM16`, `PCM24`, `Float32`) sin normalización automática.
2. **`src-tauri/src/playback/` (CPAL `0.15.3`):**
   * **`engine.rs` (`PlaybackShared` + `PlaybackRenderer`):** núcleo puro de reproducción desacoplado de CPAL. No asigna memoria ni bloquea en `render_interleaved` (usa `try_read()` sobre el snapshot de buffers y contabiliza cualquier contención en `contention_silences`).
   * **A/B sin clics:** crossfade lineal de **5 ms** al alternar entre `Original` y `Processed`.
   * **Conservación y conversiones explícitas (`ConversionInfo`):** intenta abrir el dispositivo CPAL con el mismo `sample_rate` y `channels` del WAV. Si el dispositivo no lo soporta, cae al formato nativo del dispositivo e informa explícitamente en la UI (`resampling_active` con interpolación lineal y `channel_mode`: `exact`, `mono_to_Xch`, `stereo_to_Xch_padded`, `downmix_Xch_to_stereo`, `downmix_Xch_to_mono`).
   * **`cpal_output.rs`:** `cpal::Stream` vive en un hilo dedicado (`artisdash-cpal-output`) controlado por `mpsc`. Soporta `F32`, `I16` y `U16` (sin normalización oculta).
3. **`src-tauri/src/commands/mod.rs`:**
   * Comandos reales: `get_engine_status`, `list_output_devices`, `load_wav`, `load_demo_signal`, `update_dsp_params`, `set_bypass`, `compute_eq_curve`, `process_loaded_wav`, `export_processed_wav`, `set_playback_source`, `playback_control`, `get_playback_status`.
   * Las operaciones de E/S y procesamiento WAV corren en `tauri::async_runtime::spawn_blocking` para no bloquear la UI.
4. **`src/` (React + TypeScript + Vite + Tailwind):**
   * Una sola pantalla MVP funcional. La curva del EQ se solicita directamente a Rust (`compute_eq_curve`), usando `BiquadCoeffs::magnitude_db()` de `artisdash-dsp`.

## 3. Dependencias nuevas añadidas en Etapa 5

| Dependencia | Tipo | Licencia | Justificación |
| :--- | :--- | :--- | :--- |
| `tauri` (`2`) / `tauri-build` (`2`) | Rust | MIT OR Apache-2.0 | Shell nativo de escritorio sobre WebView2 (sin Electron). |
| `tauri-plugin-dialog` (`2`) | Rust / npm | MIT OR Apache-2.0 | Diálogos nativos de Windows para abrir/guardar archivos WAV. |
| `cpal` (`0.15.3`) | Rust | Apache-2.0 | Salida de audio de bajo nivel en Windows (WASAPI Shared Mode) para reproducir WAV Original/Processed sin depender de HTML5 `<audio>`. Se fija en `0.15.3` por estabilidad de API frente a cambios de `0.16+`/`0.18`. |
| `react`, `react-dom` (`18.3.1`) | npm | MIT | Interfaz reactiva MVP. |
| `vite`, `typescript`, `tailwindcss`, `postcss`, `autoprefixer` | npm (dev) | MIT | Empaquetado y tipado estricto del frontend. |

## 4. Qué NO está incluido todavía (Etapa 6+)

* Captura WASAPI en tiempo real (`IAudioClient3`, loopback entre endpoints distintos).
* `Process Loopback` por PID (experimental).
* Drivers virtuales o APO oficial de Windows.
* Integración con videojuegos.

## 5. Seguridad y anticheat

* Sin permisos de red ni ejecución de shell en `capabilities/default.json`.
* Prohibidos de forma permanente: lectura de memoria, inyección de procesos, hooks, modificación de archivos de juegos, drivers ocultos y binarios remotos.
