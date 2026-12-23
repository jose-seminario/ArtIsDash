# Arquitectura de ArtIsDash

ArtIsDash está diseñado en **tres planos desacoplados** para proteger el rendimiento en tiempo real y permitir evolución sin reescribir el motor DSP.

## 1. Diagrama general

```mermaid
flowchart LR
    subgraph UI["Plano de Control — Frontend (React + TS)"]
        A[Interfaz MVP / Controles y Medidores]
    end
    subgraph IPC["Tauri 2 IPC"]
        B[Comandos y Telemetría periódica]
    end
    subgraph Core["Plano de Servicios — Rust (No-RT)"]
        C[Device Manager]
        D[Profile / WAV Offline Processor]
        E[System Monitor]
    end
    subgraph RT["Plano Tiempo Real — Rust (Audio Thread)"]
        F["AudioBackend Trait (WASAPI / futuro APO / virtual)"]
        G["crates/artisdash-dsp (Pipeline f32)"]
    end
    A <--> B
    B <--> Core
    B -.->|"Atomics / Snapshot sin bloqueo"| G
    G -.->|"Telemetría lock-free"| B
    F <--> G
```

## 2. Separación en crates

* **`crates/artisdash-dsp` (puro Rust, `#![forbid(unsafe_code)]`):**
  * Filtros biquad estables (`f64` interno para coeficientes, `f32` para muestras).
  * Limitador configurable con medición real de Gain Reduction.
  * Input Gain, Output Gain, Bypass A/B bit-exact.
  * Medidores Peak, RMS y contador de clipping.
  * Generador determinista de señales de prueba y procesamiento/exportación WAV (`hound`).
  * **No depende de Tauri, React ni Windows APIs.** Esto permite compilarlo y probarlo rápido en CI.
* **`src-tauri/` (Etapa 5 y 6):**
  * Define el trait `AudioBackend` para aislar la entrada/salida de audio del DSP.
  * Implementa `WasapiBackend` (`IAudioClient3` Shared Mode con fallback a `IAudioClient`).
  * Mantiene `Process Loopback` (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) como módulo **experimental**.
  * Deja abierta la extensión futura hacia un **APO oficial de Windows** o un **dispositivo virtual opcional** sin tocar `crates/artisdash-dsp`.

## 3. Reglas del hilo de audio (tiempo real)

* Sin asignaciones dinámicas dentro del callback de audio (objetivo que debe verificarse antes de afirmarlo como garantizado).
* Sin `Mutex` ni `RwLock` bloqueantes en la ruta RT.
* Sin I/O de disco, red, logging ni llamadas IPC desde el hilo de audio.
* Cambios de parámetros suavizados (*parameter smoothing*) para evitar clics y discontinuidades.

## 4. Limitación real de enrutamiento en Windows 11

Sin un **APO registrado en `audiodg.exe`** ni un **dispositivo virtual**, Windows no permite que una app en modo usuario capture el audio del *mismo* endpoint físico y reproduzca el resultado procesado sobre ese mismo endpoint sin provocar **doble audio** o **bucle de feedback**.

Por ello:
* El motor bloquea cualquier configuración `Endpoint Loopback (A) → Render (A)`.
* `Process Loopback` se mantiene etiquetado como **experimental** y no se promete como reemplazo universal para todos los juegos.
* Las pruebas verificables del DSP usan señales deterministas, archivos WAV y rutas `A → B` claramente separadas.

## 5. Seguridad y anticheat

Prohibido de forma permanente:
* Lectura de memoria de videojuegos.
* Inyección de código / DLLs.
* Hooks en juegos o procesos protegidos (`audiodg.exe`, clientes anticheat).
* Modificación de archivos de juegos.
* Drivers ocultos o sin firmar.
* Descarga y ejecución de binarios remotos.
