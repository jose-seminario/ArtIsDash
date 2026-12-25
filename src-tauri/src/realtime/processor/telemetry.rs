#![forbid(unsafe_code)]
//! Telemetria atomica lock-free para el futuro `ProcessingPipeline` (6D-2 / Paso 2).
//!
//! # Propiedad exclusiva (escritor unico garantizado por tipos)
//!
//! La construccion se realiza exclusivamente mediante [`processor_telemetry_channel()`],
//! que devuelve el par:
//! - [`ProcessorTelemetryWriter`]: **no implementa `Clone`** y exige `&mut self` en todos
//!   sus mutadores. Debe moverse al unico hilo realtime propietario del pipeline.
//!   El sistema de tipos impide compartir acceso mutable entre hilos sin un lock externo,
//!   y el supervisor solo recibe [`ProcessorTelemetryReader`].
//! - [`ProcessorTelemetryReader`]: implementa `Clone`, `Send` y `Sync`, y expone
//!   unicamente lecturas e instantaneas de diagnostico fuera del hilo realtime.
//!
//! Al existir un unico escritor por construccion, los contadores acumulativos usan
//! `load(Relaxed)` + `saturating_add` + `store(Relaxed)` (sin bucles CAS, sin `Mutex`,
//! sin `RwLock`, sin asignaciones por bloque y sin wrap-around).
//!
//! # Ordenes de memoria (protocolo real)
//!
//! - **Solo `state` y `last_error_code` usan `Ordering::Release` / `Ordering::Acquire`:**
//!   1. `record_error(code)` incrementa `errors` (y `asrc_errors` si `code == Asrc`) con
//!      `Relaxed` y publica **al final** `last_error_code` con `Release`. Asi, todo lector
//!      que observe un codigo via `last_error_code.load(Acquire)` y lea despues los
//!      contadores vera los incrementos correspondientes.
//!   2. Toda transicion a `PipelineState::Faulted` (encapsulada en
//!      `transition_to_faulted()`) publica **primero** `last_error_code` y **despues**
//!      `state = Faulted` con `Release`. El lector debe adquirir `state` con `Acquire`
//!      **antes** de leer e interpretar `last_error_code`.
//! - **Escalares sin payload (`bypassed`, `lookahead_change_pending`, `output_epoch`),
//!   contadores, ratios, niveles y tiempos usan `Ordering::Relaxed`:** no protegen ninguna
//!   estructura auxiliar; atribuirles `Release`/`Acquire` seria engañoso.
//! - **Instantanea no transaccional:** `snapshot()` es una lectura de **mejor esfuerzo**.
//!   No existe lock ni numero de version global; campos distintos pueden reflejar bloques
//!   adyacentes (por ejemplo, `last_block_time_us > max_block_time_us` transitorio,
//!   `asrc_errors > errors` si se intercalan lecturas con un error nuevo, o `avg_block_time_us`
//!   mezclando suma y conteo de bloques consecutivos). El consumidor no debe tratar
//!   `ProcessorTelemetrySnapshot` como una transaccion atomica.
//!
//! # Cero duplicacion y cero syscalls
//!
//! - No replica metricas de `AtomicCaptureTelemetry` ni `BufferMetrics`.
//! - No invoca `Instant::now()`, logging, I/O ni IPC; la medicion de `elapsed_us`
//!   corresponde al llamador (Paso 3 / Paso 7).

use atomic_float::AtomicF64;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

/// Piso en dBFS para conversiones `linear -> dB` realizadas en `snapshot()` (fuera de RT).
const MIN_DB_FLOOR: f64 = -120.0;
const MIN_LINEAR_FLOOR: f64 = 1e-6;

/// Estado operativo del pipeline `SPSC_in -> ASRC -> PI -> DSP -> SPSC_out`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PipelineState {
    Prefilling = 0,
    Running = 1,
    Rebuffering = 2,
    DiscontinuityPending = 3,
    Faulted = 4,
}

impl PipelineState {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Prefilling,
            1 => Self::Running,
            2 => Self::Rebuffering,
            3 => Self::DiscontinuityPending,
            _ => Self::Faulted,
        }
    }
}

/// Codigo numerico lock-free del ultimo error del pipeline (sin `String` en RT).
///
/// El campo atomico interno es privado y solo se escribe mediante [`Self::as_u8`].
/// Ante un valor numerico desconocido en deserializacion o invocacion directa de
/// [`Self::from_u8`], se devuelve `InputMarkerInconsistent` como respaldo defensivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PipelineErrorCode {
    None = 0,
    InputMarkerOverrun = 1,
    Asrc = 2,
    Drift = 3,
    Dsp = 4,
    OutputChunkMismatch = 5,
    IncompleteOutputWrite = 6,
    MarkerQueueFull = 7,
    IndexOverflow = 8,
    /// Violacion interna de invariante SPSC en `SPSC_in_markers` (p. ej. `peek() == Some`
    /// seguido de `pop() == None`), distinta de un overrun del productor de captura.
    InputMarkerInconsistent = 9,
    /// Transicion de estado rechazada por la maquina de estados de telemetria.
    InvalidStateTransition = 10,
    /// Fallo al descartar frames antiguos de `SPSC_in` previos a una frontera.
    InputDiscardFailed = 11,
    /// Epoca regresiva recibida en `SPSC_in_markers` (`new_epoch < current_input_epoch`).
    InputEpochRegression = 12,
}

impl PipelineErrorCode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::None,
            1 => Self::InputMarkerOverrun,
            2 => Self::Asrc,
            3 => Self::Drift,
            4 => Self::Dsp,
            5 => Self::OutputChunkMismatch,
            6 => Self::IncompleteOutputWrite,
            7 => Self::MarkerQueueFull,
            8 => Self::IndexOverflow,
            9 => Self::InputMarkerInconsistent,
            10 => Self::InvalidStateTransition,
            11 => Self::InputDiscardFailed,
            12 => Self::InputEpochRegression,
            _ => Self::InputMarkerInconsistent,
        }
    }
}

/// Datos de un bloque completado entregados por el futuro `ProcessingPipeline` (cero allocs).
///
/// Los campos de reduccion de ganancia coinciden en signo con `PeakLimiter` y `BlockReport`:
/// magnitudes **no negativas (`>= 0.0` dB)**.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessorBlockSample {
    /// Frames consumidos de `SPSC_in` en este bloque.
    pub frames_consumed: u64,
    /// Frames publicados en `SPSC_out` en este bloque.
    pub frames_produced: u64,
    /// Ocupacion de `SPSC_in` normalizada en `[0.0, 1.0]`.
    pub in_occupancy_ratio: f64,
    /// Ocupacion de `SPSC_out` normalizada en `[0.0, 1.0]`.
    pub out_occupancy_ratio: f64,
    /// Correccion suavizada del controlador PI en ppm (`+150.0` = `+150 ppm`).
    pub pi_correction_ppm: f64,
    /// Pico lineal de entrada (`[0.0, inf)`).
    pub in_sample_peak_lin: f64,
    /// RMS lineal de entrada (`[0.0, inf)`).
    pub in_rms_lin: f64,
    /// Pico lineal de salida (`[0.0, inf)`).
    pub out_sample_peak_lin: f64,
    /// Pico inter-muestra estimado (FIR 4x lineal, no certificacion ITU-R BS.1770-4).
    pub out_true_peak_lin: f64,
    /// RMS lineal de salida (`[0.0, inf)`).
    pub out_rms_lin: f64,
    /// Magnitud de reduccion de ganancia del limitador al final del bloque (`>= 0.0` dB).
    pub last_gain_reduction_db: f64,
    /// Magnitud maxima de reduccion de ganancia en este bloque (`>= 0.0` dB).
    pub last_block_max_gain_reduction_db: f64,
    /// Muestras con `|x| >= 1.0` detectadas en la salida DSP del bloque.
    pub clipping_samples: u64,
    /// Muestras no finitas (`NaN`/`Inf`) detectadas por los medidores DSP del bloque.
    pub non_finite_samples: u64,
}

/// Instantanea serializable de telemetria del procesador (lectura de mejor esfuerzo fuera de RT).
///
/// No constituye una transaccion atomica entre campos. Para interpretar `last_error_code`
/// en un fallo, comprobar primero `state == PipelineState::Faulted`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ProcessorTelemetrySnapshot {
    pub state: PipelineState,
    pub bypassed: bool,
    pub last_error_code: PipelineErrorCode,
    pub lookahead_change_pending: bool,
    pub blocks_processed: u64,
    pub frames_consumed: u64,
    pub frames_produced: u64,
    pub frames_discarded_on_discontinuity: u64,
    pub discontinuity_events: u64,
    pub discontinuity_resets: u64,
    pub recoveries: u64,
    pub output_epoch: u64,
    pub errors: u64,
    pub asrc_errors: u64,
    pub rebuffering_events: u64,
    pub insufficient_input_events: u64,
    pub output_full_events: u64,
    pub in_occupancy_ratio: f64,
    pub out_occupancy_ratio: f64,
    pub pi_correction_ppm: f64,
    pub in_sample_peak_lin: f64,
    pub in_sample_peak_db: f64,
    pub in_rms_lin: f64,
    pub in_rms_db: f64,
    pub out_sample_peak_lin: f64,
    pub out_sample_peak_db: f64,
    pub out_true_peak_lin: f64,
    pub out_true_peak_db: f64,
    pub out_rms_lin: f64,
    pub out_rms_db: f64,
    /// Magnitud de reduccion de ganancia del limitador al final del ultimo bloque (`>= 0.0` dB).
    pub last_gain_reduction_db: f64,
    /// Magnitud maxima de reduccion de ganancia del **ultimo bloque procesado** (`>= 0.0` dB).
    ///
    /// No representa un maximo historico de la sesion (a diferencia de `max_block_time_us`).
    pub last_block_max_gain_reduction_db: f64,
    pub clipping_samples: u64,
    pub non_finite_samples: u64,
    /// Duracion del ultimo bloque medido en microsegundos.
    pub last_block_time_us: u64,
    /// Duracion maxima **historica de la sesion** medida en microsegundos.
    pub max_block_time_us: u64,
    pub total_block_time_us: u64,
    pub blocks_timed: u64,
    pub avg_block_time_us: f64,
    pub over_budget_blocks: u64,
}

/// Estado atomico compartido internamente entre el unico escritor y los lectores.
struct SharedProcessorTelemetry {
    // Senales de control con contrato Release/Acquire.
    state: AtomicU8,
    last_error_code: AtomicU8,
    // Escalares independientes de diagnostico (Relaxed, sin payload asociado).
    bypassed: AtomicBool,
    lookahead_change_pending: AtomicBool,
    output_epoch: AtomicU64,
    // Contadores operativos (escritor unico, saturating_add, Relaxed).
    blocks_processed: AtomicU64,
    frames_consumed: AtomicU64,
    frames_produced: AtomicU64,
    frames_discarded_on_discontinuity: AtomicU64,
    discontinuity_events: AtomicU64,
    discontinuity_resets: AtomicU64,
    recoveries: AtomicU64,
    errors: AtomicU64,
    asrc_errors: AtomicU64,
    rebuffering_events: AtomicU64,
    insufficient_input_events: AtomicU64,
    output_full_events: AtomicU64,
    // Buffers y sincronizacion PI.
    in_occupancy_ratio: AtomicF64,
    out_occupancy_ratio: AtomicF64,
    pi_correction_ppm: AtomicF64,
    // Nivel y dinamica DSP (lineal en RT; dB calculado solo en `snapshot()`).
    in_sample_peak_lin: AtomicF64,
    in_rms_lin: AtomicF64,
    out_sample_peak_lin: AtomicF64,
    out_true_peak_lin: AtomicF64,
    out_rms_lin: AtomicF64,
    /// Magnitud al final del ultimo bloque (`>= 0.0` dB).
    last_gain_reduction_db: AtomicF64,
    /// Magnitud maxima del ultimo bloque procesado (`>= 0.0` dB); no es historica.
    last_block_max_gain_reduction_db: AtomicF64,
    clipping_samples: AtomicU64,
    non_finite_samples: AtomicU64,
    // Rendimiento por bloque en microsegundos (sin syscalls internos).
    last_block_time_us: AtomicU64,
    /// Maximo historico de la sesion en microsegundos.
    max_block_time_us: AtomicU64,
    total_block_time_us: AtomicU64,
    blocks_timed: AtomicU64,
    over_budget_blocks: AtomicU64,
}

impl SharedProcessorTelemetry {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(PipelineState::Prefilling.as_u8()),
            last_error_code: AtomicU8::new(PipelineErrorCode::None.as_u8()),
            bypassed: AtomicBool::new(false),
            lookahead_change_pending: AtomicBool::new(false),
            output_epoch: AtomicU64::new(0),
            blocks_processed: AtomicU64::new(0),
            frames_consumed: AtomicU64::new(0),
            frames_produced: AtomicU64::new(0),
            frames_discarded_on_discontinuity: AtomicU64::new(0),
            discontinuity_events: AtomicU64::new(0),
            discontinuity_resets: AtomicU64::new(0),
            recoveries: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            asrc_errors: AtomicU64::new(0),
            rebuffering_events: AtomicU64::new(0),
            insufficient_input_events: AtomicU64::new(0),
            output_full_events: AtomicU64::new(0),
            in_occupancy_ratio: AtomicF64::new(0.0),
            out_occupancy_ratio: AtomicF64::new(0.0),
            pi_correction_ppm: AtomicF64::new(0.0),
            in_sample_peak_lin: AtomicF64::new(0.0),
            in_rms_lin: AtomicF64::new(0.0),
            out_sample_peak_lin: AtomicF64::new(0.0),
            out_true_peak_lin: AtomicF64::new(0.0),
            out_rms_lin: AtomicF64::new(0.0),
            last_gain_reduction_db: AtomicF64::new(0.0),
            last_block_max_gain_reduction_db: AtomicF64::new(0.0),
            clipping_samples: AtomicU64::new(0),
            non_finite_samples: AtomicU64::new(0),
            last_block_time_us: AtomicU64::new(0),
            max_block_time_us: AtomicU64::new(0),
            total_block_time_us: AtomicU64::new(0),
            blocks_timed: AtomicU64::new(0),
            over_budget_blocks: AtomicU64::new(0),
        }
    }
}

/// Crea el par escritor exclusivo / lector compartible de telemetria del procesador.
///
/// La unica asignacion de `Arc` ocurre aqui, fuera del camino por bloque realtime.
pub fn processor_telemetry_channel() -> (ProcessorTelemetryWriter, ProcessorTelemetryReader) {
    let shared = Arc::new(SharedProcessorTelemetry::new());
    (
        ProcessorTelemetryWriter {
            shared: Arc::clone(&shared),
        },
        ProcessorTelemetryReader { shared },
    )
}

/// Extremo escritor exclusivo de telemetria (hilo realtime).
///
/// **No implementa `Clone`** y exige `&mut self` en cada mutador: el compilador
/// impide que el supervisor u otro hilo escriban los mismos contadores concurrentemente.
/// No usa `Mutex`, `RwLock`, CAS, asignaciones ni syscalls.
pub struct ProcessorTelemetryWriter {
    shared: Arc<SharedProcessorTelemetry>,
}

impl ProcessorTelemetryWriter {
    /// Publica un estado operativo no terminal (`Ordering::Release`).
    ///
    /// Devuelve `false` sin modificar el estado si:
    /// - `state == PipelineState::Faulted` (debe usarse [`Self::transition_to_faulted`]), o
    /// - el estado actual ya es `PipelineState::Faulted` (`Faulted` es terminal para esta
    ///   instancia; recuperar exige detener, hacer `join` y reconstruir los canales).
    ///
    /// Al existir un unico escritor por construccion, la lectura del estado actual usa
    /// `Ordering::Relaxed` (sin CAS ni bloqueos).
    #[must_use]
    #[inline]
    pub fn set_state(&mut self, state: PipelineState) -> bool {
        if state == PipelineState::Faulted {
            return false;
        }
        let current = PipelineState::from_u8(self.shared.state.load(Ordering::Relaxed));
        if current == PipelineState::Faulted {
            return false;
        }
        self.shared.state.store(state.as_u8(), Ordering::Release);
        true
    }

    /// Publica el codigo de error (`Ordering::Release`).
    ///
    /// Privado para impedir restablecer el codigo a `None` o publicarlo sin
    /// incrementar previamente `errors`/`asrc_errors`.
    #[inline]
    fn set_last_error_code(&mut self, code: PipelineErrorCode) {
        self.shared
            .last_error_code
            .store(code.as_u8(), Ordering::Release);
    }

    /// Registra un error garantizando que `errors` (y `asrc_errors` si aplica) se
    /// incrementen antes de publicar `last_error_code` con `Ordering::Release`.
    ///
    /// Devuelve `false` sin modificar contadores ni `last_error_code` si `code` es
    /// `PipelineErrorCode::None` (tanto en debug como en release).
    #[must_use]
    #[inline]
    pub fn record_error(&mut self, code: PipelineErrorCode) -> bool {
        if code == PipelineErrorCode::None {
            return false;
        }
        saturating_add_u64(&self.shared.errors, 1);
        if code == PipelineErrorCode::Asrc {
            saturating_add_u64(&self.shared.asrc_errors, 1);
        }
        self.set_last_error_code(code);
        true
    }

    /// Ejecuta el protocolo completo de transicion a fallo:
    /// 1. Valida que `code != PipelineErrorCode::None` (en debug y release).
    /// 2. `errors` (y `asrc_errors` si aplica) incrementados con `Relaxed`.
    /// 3. `last_error_code` publicado con `Release`.
    /// 4. `state = Faulted` publicado con `Release`.
    ///
    /// Devuelve `false` sin modificar contadores, codigo ni estado si `code` es `None`.
    #[must_use]
    #[inline]
    pub fn transition_to_faulted(&mut self, code: PipelineErrorCode) -> bool {
        if !self.record_error(code) {
            return false;
        }
        self.shared
            .state
            .store(PipelineState::Faulted.as_u8(), Ordering::Release);
        true
    }

    /// Actualiza el indicador de bypass (escalar de diagnostico, `Ordering::Relaxed`).
    #[inline]
    pub fn set_bypassed(&mut self, bypassed: bool) {
        self.shared.bypassed.store(bypassed, Ordering::Relaxed);
    }

    /// Actualiza el indicador de cambio de lookahead pendiente (`Ordering::Relaxed`).
    #[inline]
    pub fn set_lookahead_change_pending(&mut self, pending: bool) {
        self.shared
            .lookahead_change_pending
            .store(pending, Ordering::Relaxed);
    }

    /// Actualiza la epoca de salida reportada (`Ordering::Relaxed`).
    ///
    /// La sincronizacion real de epocas entre hilos ocurre en `SPSC_out_markers`.
    #[inline]
    pub fn set_output_epoch(&mut self, epoch: u64) {
        self.shared.output_epoch.store(epoch, Ordering::Relaxed);
    }

    /// Registra las metricas de un bloque completado sin divisiones, logs ni asignaciones.
    ///
    /// `last_gain_reduction_db` y `last_block_max_gain_reduction_db` se sanitizan como
    /// magnitudes no negativas (`>= 0.0` dB), coherentes con `PeakLimiter` y `BlockReport`.
    #[inline]
    pub fn record_block(&mut self, sample: &ProcessorBlockSample) {
        saturating_add_u64(&self.shared.blocks_processed, 1);
        saturating_add_u64(&self.shared.frames_consumed, sample.frames_consumed);
        saturating_add_u64(&self.shared.frames_produced, sample.frames_produced);
        self.shared
            .in_occupancy_ratio
            .store(clamp_unit(sample.in_occupancy_ratio), Ordering::Relaxed);
        self.shared
            .out_occupancy_ratio
            .store(clamp_unit(sample.out_occupancy_ratio), Ordering::Relaxed);
        self.shared
            .pi_correction_ppm
            .store(finite_or_zero(sample.pi_correction_ppm), Ordering::Relaxed);
        self.shared
            .in_sample_peak_lin
            .store(non_neg_finite(sample.in_sample_peak_lin), Ordering::Relaxed);
        self.shared
            .in_rms_lin
            .store(non_neg_finite(sample.in_rms_lin), Ordering::Relaxed);
        self.shared.out_sample_peak_lin.store(
            non_neg_finite(sample.out_sample_peak_lin),
            Ordering::Relaxed,
        );
        self.shared
            .out_true_peak_lin
            .store(non_neg_finite(sample.out_true_peak_lin), Ordering::Relaxed);
        self.shared
            .out_rms_lin
            .store(non_neg_finite(sample.out_rms_lin), Ordering::Relaxed);
        self.shared.last_gain_reduction_db.store(
            non_neg_finite(sample.last_gain_reduction_db),
            Ordering::Relaxed,
        );
        self.shared.last_block_max_gain_reduction_db.store(
            non_neg_finite(sample.last_block_max_gain_reduction_db),
            Ordering::Relaxed,
        );
        saturating_add_u64(&self.shared.clipping_samples, sample.clipping_samples);
        saturating_add_u64(&self.shared.non_finite_samples, sample.non_finite_samples);
    }

    /// Registra la duracion medida externamente de un bloque en microsegundos.
    ///
    /// Si `budget_us > 0` y `elapsed_us > budget_us`, incrementa `over_budget_blocks`.
    #[inline]
    pub fn record_timing_us(&mut self, elapsed_us: u64, budget_us: u64) {
        let max_cur = self.shared.max_block_time_us.load(Ordering::Relaxed);
        if elapsed_us > max_cur {
            self.shared
                .max_block_time_us
                .store(elapsed_us, Ordering::Relaxed);
        }
        self.shared
            .last_block_time_us
            .store(elapsed_us, Ordering::Relaxed);
        saturating_add_u64(&self.shared.total_block_time_us, elapsed_us);
        saturating_add_u64(&self.shared.blocks_timed, 1);
        if budget_us > 0 && elapsed_us > budget_us {
            saturating_add_u64(&self.shared.over_budget_blocks, 1);
        }
    }

    #[inline]
    pub fn record_frames_discarded_on_discontinuity(&mut self, frames: u64) {
        saturating_add_u64(&self.shared.frames_discarded_on_discontinuity, frames);
    }

    #[inline]
    pub fn record_discontinuity_event(&mut self) {
        saturating_add_u64(&self.shared.discontinuity_events, 1);
    }

    #[inline]
    pub fn record_discontinuity_reset(&mut self) {
        saturating_add_u64(&self.shared.discontinuity_resets, 1);
    }

    #[inline]
    pub fn record_recovery(&mut self) {
        saturating_add_u64(&self.shared.recoveries, 1);
    }

    #[inline]
    pub fn record_rebuffering_event(&mut self) {
        saturating_add_u64(&self.shared.rebuffering_events, 1);
    }

    #[inline]
    pub fn record_insufficient_input(&mut self) {
        saturating_add_u64(&self.shared.insufficient_input_events, 1);
    }

    #[inline]
    pub fn record_output_full(&mut self) {
        saturating_add_u64(&self.shared.output_full_events, 1);
    }
}

/// Extremo lector compartible de telemetria (supervisor / plano de control / UI).
///
/// Puede clonarse libremente fuera del hilo realtime y no puede modificar contadores.
#[derive(Clone)]
pub struct ProcessorTelemetryReader {
    shared: Arc<SharedProcessorTelemetry>,
}

impl ProcessorTelemetryReader {
    /// Adquiere el estado operativo (`Ordering::Acquire`).
    ///
    /// Debe llamarse **antes** de interpretar `last_error_code()` tras un fallo.
    #[inline]
    pub fn state(&self) -> PipelineState {
        PipelineState::from_u8(self.shared.state.load(Ordering::Acquire))
    }

    /// Adquiere el ultimo codigo de error (`Ordering::Acquire`).
    ///
    /// Sincroniza con los incrementos previos de `errors` y `asrc_errors` hechos en
    /// [`ProcessorTelemetryWriter::record_error`].
    #[inline]
    pub fn last_error_code(&self) -> PipelineErrorCode {
        PipelineErrorCode::from_u8(self.shared.last_error_code.load(Ordering::Acquire))
    }

    #[inline]
    pub fn is_bypassed(&self) -> bool {
        self.shared.bypassed.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn lookahead_change_pending(&self) -> bool {
        self.shared.lookahead_change_pending.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn output_epoch(&self) -> u64 {
        self.shared.output_epoch.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn blocks_processed(&self) -> u64 {
        self.shared.blocks_processed.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn frames_produced(&self) -> u64 {
        self.shared.frames_produced.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn asrc_errors(&self) -> u64 {
        self.shared.asrc_errors.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn output_full_events(&self) -> u64 {
        self.shared.output_full_events.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn over_budget_blocks(&self) -> u64 {
        self.shared.over_budget_blocks.load(Ordering::Relaxed)
    }

    /// Toma una instantanea serializable de **mejor esfuerzo** (fuera del hilo realtime).
    ///
    /// Orden de lectura:
    /// 1. `state` (`Acquire`) antes de `last_error_code` (`Acquire`).
    /// 2. `errors` y `asrc_errors` (`Relaxed`) despues de `last_error_code` (`Acquire`).
    ///
    /// No garantiza atomicidad conjunta entre campos de bloques consecutivos.
    /// Calcula `*_db` y `avg_block_time_us` aqui para no anadir `log10` ni divisiones al hilo RT.
    pub fn snapshot(&self) -> ProcessorTelemetrySnapshot {
        let state = self.state();
        let last_error_code = self.last_error_code();
        let errors = self.shared.errors.load(Ordering::Relaxed);
        let asrc_errors = self.shared.asrc_errors.load(Ordering::Relaxed);
        let bypassed = self.is_bypassed();
        let lookahead_change_pending = self.lookahead_change_pending();
        let output_epoch = self.output_epoch();
        let in_sample_peak_lin = self.shared.in_sample_peak_lin.load(Ordering::Relaxed);
        let in_rms_lin = self.shared.in_rms_lin.load(Ordering::Relaxed);
        let out_sample_peak_lin = self.shared.out_sample_peak_lin.load(Ordering::Relaxed);
        let out_true_peak_lin = self.shared.out_true_peak_lin.load(Ordering::Relaxed);
        let out_rms_lin = self.shared.out_rms_lin.load(Ordering::Relaxed);
        let last_block_time_us = self.shared.last_block_time_us.load(Ordering::Relaxed);
        let max_block_time_us = self.shared.max_block_time_us.load(Ordering::Relaxed);
        let total_block_time_us = self.shared.total_block_time_us.load(Ordering::Relaxed);
        let blocks_timed = self.shared.blocks_timed.load(Ordering::Relaxed);
        let avg_block_time_us = if blocks_timed > 0 {
            (total_block_time_us as f64) / (blocks_timed as f64)
        } else {
            0.0
        };

        ProcessorTelemetrySnapshot {
            state,
            bypassed,
            last_error_code,
            lookahead_change_pending,
            blocks_processed: self.shared.blocks_processed.load(Ordering::Relaxed),
            frames_consumed: self.shared.frames_consumed.load(Ordering::Relaxed),
            frames_produced: self.shared.frames_produced.load(Ordering::Relaxed),
            frames_discarded_on_discontinuity: self
                .shared
                .frames_discarded_on_discontinuity
                .load(Ordering::Relaxed),
            discontinuity_events: self.shared.discontinuity_events.load(Ordering::Relaxed),
            discontinuity_resets: self.shared.discontinuity_resets.load(Ordering::Relaxed),
            recoveries: self.shared.recoveries.load(Ordering::Relaxed),
            output_epoch,
            errors,
            asrc_errors,
            rebuffering_events: self.shared.rebuffering_events.load(Ordering::Relaxed),
            insufficient_input_events: self
                .shared
                .insufficient_input_events
                .load(Ordering::Relaxed),
            output_full_events: self.shared.output_full_events.load(Ordering::Relaxed),
            in_occupancy_ratio: self.shared.in_occupancy_ratio.load(Ordering::Relaxed),
            out_occupancy_ratio: self.shared.out_occupancy_ratio.load(Ordering::Relaxed),
            pi_correction_ppm: self.shared.pi_correction_ppm.load(Ordering::Relaxed),
            in_sample_peak_lin,
            in_sample_peak_db: linear_to_db(in_sample_peak_lin),
            in_rms_lin,
            in_rms_db: linear_to_db(in_rms_lin),
            out_sample_peak_lin,
            out_sample_peak_db: linear_to_db(out_sample_peak_lin),
            out_true_peak_lin,
            out_true_peak_db: linear_to_db(out_true_peak_lin),
            out_rms_lin,
            out_rms_db: linear_to_db(out_rms_lin),
            last_gain_reduction_db: self.shared.last_gain_reduction_db.load(Ordering::Relaxed),
            last_block_max_gain_reduction_db: self
                .shared
                .last_block_max_gain_reduction_db
                .load(Ordering::Relaxed),
            clipping_samples: self.shared.clipping_samples.load(Ordering::Relaxed),
            non_finite_samples: self.shared.non_finite_samples.load(Ordering::Relaxed),
            last_block_time_us,
            max_block_time_us,
            total_block_time_us,
            blocks_timed,
            avg_block_time_us,
            over_budget_blocks: self.shared.over_budget_blocks.load(Ordering::Relaxed),
        }
    }
}

#[inline]
fn saturating_add_u64(counter: &AtomicU64, delta: u64) {
    let cur = counter.load(Ordering::Relaxed);
    counter.store(cur.saturating_add(delta), Ordering::Relaxed);
}

#[inline]
fn finite_or_zero(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[inline]
fn non_neg_finite(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

#[inline]
fn clamp_unit(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn linear_to_db(linear: f64) -> f64 {
    if !linear.is_finite() || linear <= MIN_LINEAR_FLOOR {
        MIN_DB_FLOOR
    } else {
        (20.0 * linear.log10()).max(MIN_DB_FLOOR)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        processor_telemetry_channel, PipelineErrorCode, PipelineState, ProcessorBlockSample,
        ProcessorTelemetryReader, ProcessorTelemetryWriter, MIN_DB_FLOOR,
    };
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread;

    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    fn assert_clone<T: Clone>() {}

    #[test]
    fn handle_traits_enforce_single_writer_and_shared_reader_contract() {
        assert_send::<ProcessorTelemetryWriter>();
        assert_send::<ProcessorTelemetryReader>();
        assert_sync::<ProcessorTelemetryReader>();
        assert_clone::<ProcessorTelemetryReader>();

        let (mut writer, reader) = processor_telemetry_channel();
        let reader_a = reader.clone();
        let reader_b = reader.clone();
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);

        let handle = thread::spawn(move || {
            assert!(writer.set_state(PipelineState::Running));
            writer.record_block(&ProcessorBlockSample {
                frames_consumed: 128,
                frames_produced: 128,
                in_occupancy_ratio: 0.5,
                out_occupancy_ratio: 0.5,
                pi_correction_ppm: 0.0,
                in_sample_peak_lin: 0.5,
                in_rms_lin: 0.25,
                out_sample_peak_lin: 0.5,
                out_true_peak_lin: 0.5,
                out_rms_lin: 0.25,
                last_gain_reduction_db: 0.5,
                last_block_max_gain_reduction_db: 1.25,
                clipping_samples: 0,
                non_finite_samples: 0,
            });
            done_tx.send(()).unwrap();
        });

        done_rx.recv().unwrap();
        handle.join().unwrap();

        assert_eq!(reader_a.blocks_processed(), 1);
        assert_eq!(reader_b.frames_produced(), 128);
        assert_eq!(reader_a.state(), PipelineState::Running);
    }

    #[test]
    fn initializes_all_fields_cleanly() {
        let (_writer, reader) = processor_telemetry_channel();
        let snap = reader.snapshot();

        assert_eq!(snap.state, PipelineState::Prefilling);
        assert!(!snap.bypassed);
        assert_eq!(snap.last_error_code, PipelineErrorCode::None);
        assert!(!snap.lookahead_change_pending);
        assert_eq!(snap.blocks_processed, 0);
        assert_eq!(snap.frames_consumed, 0);
        assert_eq!(snap.frames_produced, 0);
        assert_eq!(snap.frames_discarded_on_discontinuity, 0);
        assert_eq!(snap.discontinuity_events, 0);
        assert_eq!(snap.discontinuity_resets, 0);
        assert_eq!(snap.recoveries, 0);
        assert_eq!(snap.output_epoch, 0);
        assert_eq!(snap.errors, 0);
        assert_eq!(snap.asrc_errors, 0);
        assert_eq!(snap.rebuffering_events, 0);
        assert_eq!(snap.insufficient_input_events, 0);
        assert_eq!(snap.output_full_events, 0);
        assert_eq!(snap.in_occupancy_ratio, 0.0);
        assert_eq!(snap.out_occupancy_ratio, 0.0);
        assert_eq!(snap.pi_correction_ppm, 0.0);
        assert_eq!(snap.in_sample_peak_db, MIN_DB_FLOOR);
        assert_eq!(snap.out_sample_peak_db, MIN_DB_FLOOR);
        assert_eq!(snap.out_true_peak_db, MIN_DB_FLOOR);
        assert_eq!(snap.in_rms_db, MIN_DB_FLOOR);
        assert_eq!(snap.out_rms_db, MIN_DB_FLOOR);
        assert_eq!(snap.last_gain_reduction_db, 0.0);
        assert_eq!(snap.last_block_max_gain_reduction_db, 0.0);
        assert_eq!(snap.last_block_time_us, 0);
        assert_eq!(snap.max_block_time_us, 0);
        assert_eq!(snap.total_block_time_us, 0);
        assert_eq!(snap.blocks_timed, 0);
        assert_eq!(snap.avg_block_time_us, 0.0);
        assert_eq!(snap.over_budget_blocks, 0);
    }

    #[test]
    fn records_all_metrics_positive_gr_last_block_semantics_and_db_conversions() {
        let (mut writer, reader) = processor_telemetry_channel();
        assert!(writer.set_state(PipelineState::Running));
        writer.set_bypassed(true);
        writer.set_lookahead_change_pending(true);
        writer.set_output_epoch(3);
        writer.record_block(&ProcessorBlockSample {
            frames_consumed: 256,
            frames_produced: 256,
            in_occupancy_ratio: 0.52,
            out_occupancy_ratio: 0.25,
            pi_correction_ppm: -42.5,
            in_sample_peak_lin: 0.5,
            in_rms_lin: 0.25,
            out_sample_peak_lin: 1.0,
            out_true_peak_lin: 1.0,
            out_rms_lin: 0.5,
            last_gain_reduction_db: 1.5,
            last_block_max_gain_reduction_db: 3.2,
            clipping_samples: 4,
            non_finite_samples: 2,
        });
        // Segundo bloque con menor GR y menor tiempo:
        // - `last_block_max_gain_reduction_db` se sobrescribe (no es historico).
        // - `max_block_time_us` conserva el maximo historico de la sesion.
        writer.record_timing_us(650, 500);
        writer.record_timing_us(120, 500);
        writer.record_block(&ProcessorBlockSample {
            frames_consumed: 256,
            frames_produced: 256,
            in_occupancy_ratio: 0.50,
            out_occupancy_ratio: 0.30,
            pi_correction_ppm: -40.0,
            in_sample_peak_lin: 0.5,
            in_rms_lin: 0.25,
            out_sample_peak_lin: 1.0,
            out_true_peak_lin: 1.0,
            out_rms_lin: 0.5,
            last_gain_reduction_db: 0.25,
            last_block_max_gain_reduction_db: 0.75,
            clipping_samples: 1,
            non_finite_samples: 0,
        });
        writer.record_frames_discarded_on_discontinuity(19);
        writer.record_discontinuity_event();
        writer.record_discontinuity_reset();
        writer.record_recovery();
        assert!(writer.record_error(PipelineErrorCode::Asrc));
        assert!(writer.record_error(PipelineErrorCode::Dsp));
        writer.record_rebuffering_event();
        writer.record_insufficient_input();
        writer.record_output_full();

        let snap = reader.snapshot();
        assert_eq!(snap.state, PipelineState::Running);
        assert!(snap.bypassed);
        assert!(snap.lookahead_change_pending);
        assert_eq!(snap.output_epoch, 3);
        assert_eq!(snap.blocks_processed, 2);
        assert_eq!(snap.frames_consumed, 512);
        assert_eq!(snap.frames_produced, 512);
        assert_eq!(snap.frames_discarded_on_discontinuity, 19);
        assert_eq!(snap.discontinuity_events, 1);
        assert_eq!(snap.discontinuity_resets, 1);
        assert_eq!(snap.recoveries, 1);
        assert_eq!(snap.errors, 2);
        assert_eq!(snap.asrc_errors, 1);
        assert_eq!(snap.last_error_code, PipelineErrorCode::Dsp);
        assert_eq!(snap.rebuffering_events, 1);
        assert_eq!(snap.insufficient_input_events, 1);
        assert_eq!(snap.output_full_events, 1);
        assert_eq!(snap.in_occupancy_ratio, 0.50);
        assert_eq!(snap.out_occupancy_ratio, 0.30);
        assert_eq!(snap.pi_correction_ppm, -40.0);
        assert!((snap.in_sample_peak_db - (-6.0205999)).abs() < 1e-4);
        assert!((snap.out_sample_peak_db - 0.0).abs() < 1e-6);
        assert!((snap.out_true_peak_db - 0.0).abs() < 1e-6);
        assert!((snap.in_rms_db - (-12.0411998)).abs() < 1e-4);
        assert!((snap.out_rms_db - (-6.0205999)).abs() < 1e-4);
        assert_eq!(snap.last_gain_reduction_db, 0.25);
        assert_eq!(snap.last_block_max_gain_reduction_db, 0.75);
        assert_eq!(snap.clipping_samples, 5);
        assert_eq!(snap.non_finite_samples, 2);
        assert_eq!(snap.last_block_time_us, 120);
        assert_eq!(snap.max_block_time_us, 650);
        assert_eq!(snap.total_block_time_us, 770);
        assert_eq!(snap.blocks_timed, 2);
        assert!((snap.avg_block_time_us - 385.0).abs() < 1e-9);
        assert_eq!(snap.over_budget_blocks, 1);

        // Verificar enumeraciones defensivas ante valores fuera de rango.
        assert_eq!(PipelineState::from_u8(250), PipelineState::Faulted);
        assert_eq!(
            PipelineErrorCode::from_u8(9),
            PipelineErrorCode::InputMarkerInconsistent
        );
        assert_eq!(
            PipelineErrorCode::from_u8(10),
            PipelineErrorCode::InvalidStateTransition
        );
        assert_eq!(
            PipelineErrorCode::from_u8(11),
            PipelineErrorCode::InputDiscardFailed
        );
        assert_eq!(
            PipelineErrorCode::from_u8(12),
            PipelineErrorCode::InputEpochRegression
        );
        assert_eq!(
            PipelineErrorCode::from_u8(250),
            PipelineErrorCode::InputMarkerInconsistent
        );
    }

    #[test]
    fn sanitizes_extremes_to_exact_values_and_saturates_counters() {
        let (mut writer, reader) = processor_telemetry_channel();

        // Caso 1: NaN, +Inf, -Inf, negativos y ratios fuera de rango.
        writer.record_block(&ProcessorBlockSample {
            frames_consumed: 1,
            frames_produced: 1,
            in_occupancy_ratio: 4.5,
            out_occupancy_ratio: -2.0,
            pi_correction_ppm: f64::NAN,
            in_sample_peak_lin: f64::INFINITY,
            in_rms_lin: -0.5,
            out_sample_peak_lin: f64::NEG_INFINITY,
            out_true_peak_lin: f64::NAN,
            out_rms_lin: f64::INFINITY,
            last_gain_reduction_db: -1.5,
            last_block_max_gain_reduction_db: f64::NEG_INFINITY,
            clipping_samples: 0,
            non_finite_samples: 0,
        });

        let snap1 = reader.snapshot();
        assert_eq!(snap1.in_occupancy_ratio, 1.0);
        assert_eq!(snap1.out_occupancy_ratio, 0.0);
        assert_eq!(snap1.pi_correction_ppm, 0.0);
        assert_eq!(snap1.in_sample_peak_lin, 0.0);
        assert_eq!(snap1.in_sample_peak_db, MIN_DB_FLOOR);
        assert_eq!(snap1.in_rms_lin, 0.0);
        assert_eq!(snap1.in_rms_db, MIN_DB_FLOOR);
        assert_eq!(snap1.out_sample_peak_lin, 0.0);
        assert_eq!(snap1.out_true_peak_lin, 0.0);
        assert_eq!(snap1.out_rms_lin, 0.0);
        assert_eq!(snap1.last_gain_reduction_db, 0.0);
        assert_eq!(snap1.last_block_max_gain_reduction_db, 0.0);

        // Caso 2: +Inf en GR, NaN en ratio y -Inf en PI.
        writer.record_block(&ProcessorBlockSample {
            frames_consumed: 1,
            frames_produced: 1,
            in_occupancy_ratio: f64::NAN,
            out_occupancy_ratio: f64::INFINITY,
            pi_correction_ppm: f64::NEG_INFINITY,
            in_sample_peak_lin: -1.0,
            in_rms_lin: f64::NAN,
            out_sample_peak_lin: 2.0,
            out_true_peak_lin: 2.0,
            out_rms_lin: 0.0,
            last_gain_reduction_db: f64::INFINITY,
            last_block_max_gain_reduction_db: f64::NAN,
            clipping_samples: 0,
            non_finite_samples: 0,
        });

        let snap2 = reader.snapshot();
        assert_eq!(snap2.in_occupancy_ratio, 0.0);
        assert_eq!(snap2.out_occupancy_ratio, 0.0);
        assert_eq!(snap2.pi_correction_ppm, 0.0);
        assert_eq!(snap2.in_sample_peak_lin, 0.0);
        assert_eq!(snap2.in_rms_lin, 0.0);
        assert!((snap2.out_sample_peak_db - 6.0205999).abs() < 1e-4);
        assert_eq!(snap2.last_gain_reduction_db, 0.0);
        assert_eq!(snap2.last_block_max_gain_reduction_db, 0.0);

        // Saturacion sin wrap-around en contadores u64.
        writer
            .shared
            .blocks_processed
            .store(u64::MAX - 1, Ordering::Relaxed);
        writer
            .shared
            .total_block_time_us
            .store(u64::MAX - 10, Ordering::Relaxed);
        let zero_block = ProcessorBlockSample {
            frames_consumed: 1,
            frames_produced: 1,
            in_occupancy_ratio: 0.5,
            out_occupancy_ratio: 0.5,
            pi_correction_ppm: 0.0,
            in_sample_peak_lin: 0.0,
            in_rms_lin: 0.0,
            out_sample_peak_lin: 0.0,
            out_true_peak_lin: 0.0,
            out_rms_lin: 0.0,
            last_gain_reduction_db: 0.0,
            last_block_max_gain_reduction_db: 0.0,
            clipping_samples: 0,
            non_finite_samples: 0,
        };
        writer.record_block(&zero_block);
        writer.record_block(&zero_block);
        writer.record_timing_us(50, 0);

        let snap3 = reader.snapshot();
        assert_eq!(snap3.blocks_processed, u64::MAX);
        assert_eq!(snap3.total_block_time_us, u64::MAX);
        assert_eq!(snap3.over_budget_blocks, 0);
    }

    #[test]
    fn concurrent_error_recording_and_fault_transition_preserve_release_acquire_order() {
        let (mut writer, reader) = processor_telemetry_channel();
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
        let total_blocks = 2_000_u64;

        let handle = thread::spawn(move || {
            assert!(writer.set_state(PipelineState::Running));
            for i in 1..=total_blocks {
                writer.record_block(&ProcessorBlockSample {
                    frames_consumed: 256,
                    frames_produced: 256,
                    in_occupancy_ratio: 0.5,
                    out_occupancy_ratio: 0.5,
                    pi_correction_ppm: 12.0,
                    in_sample_peak_lin: 0.5,
                    in_rms_lin: 0.25,
                    out_sample_peak_lin: 0.5,
                    out_true_peak_lin: 0.5,
                    out_rms_lin: 0.25,
                    last_gain_reduction_db: 0.5,
                    last_block_max_gain_reduction_db: 1.0,
                    clipping_samples: 0,
                    non_finite_samples: 0,
                });
                writer.record_timing_us(i % 100 + 1, 80);
                if i == 1 {
                    assert!(writer.record_error(PipelineErrorCode::Asrc));
                } else if i % 50 == 0 {
                    assert!(writer.record_error(PipelineErrorCode::Dsp));
                }
            }
            writer.set_output_epoch(7);
            assert!(writer.transition_to_faulted(PipelineErrorCode::InputMarkerOverrun));
            done_tx.send(()).unwrap();
        });

        let mut prev_blocks = 0_u64;
        let mut saw_faulted = false;
        loop {
            let snap = reader.snapshot();
            assert!(snap.blocks_processed >= prev_blocks);
            prev_blocks = snap.blocks_processed;
            assert!(snap.avg_block_time_us.is_finite());

            // Si se observa un codigo de error via Acquire, los incrementos previos
            // de `errors` (y `asrc_errors` para Asrc) deben ser visibles.
            if snap.last_error_code == PipelineErrorCode::Asrc {
                assert!(snap.errors >= 1);
                assert!(snap.asrc_errors >= 1);
            } else if snap.last_error_code != PipelineErrorCode::None {
                assert!(snap.errors >= 1);
            }

            // Si se observa Faulted (despues de leer state con Acquire),
            // `last_error_code` ya debe ser `InputMarkerOverrun`.
            if snap.state == PipelineState::Faulted {
                saw_faulted = true;
                assert_eq!(snap.last_error_code, PipelineErrorCode::InputMarkerOverrun);
                assert!(snap.errors >= 2);
            }

            if done_rx.try_recv().is_ok() {
                break;
            }
            thread::yield_now();
        }
        handle.join().unwrap();

        let final_snap = reader.snapshot();
        assert_eq!(final_snap.state, PipelineState::Faulted);
        assert_eq!(
            final_snap.last_error_code,
            PipelineErrorCode::InputMarkerOverrun
        );
        assert_eq!(final_snap.output_epoch, 7);
        assert_eq!(final_snap.blocks_processed, total_blocks);
        assert_eq!(final_snap.frames_consumed, total_blocks * 256);
        assert_eq!(final_snap.frames_produced, total_blocks * 256);
        assert_eq!(final_snap.blocks_timed, total_blocks);
        assert_eq!(final_snap.max_block_time_us, 100);
        // 1 Asrc + 40 Dsp + 1 InputMarkerOverrun
        assert_eq!(final_snap.errors, 42);
        assert_eq!(final_snap.asrc_errors, 1);
        let _ = saw_faulted;
    }

    #[test]
    fn fault_transition_protocol_publishes_code_and_counters_before_state_with_rendezvous() {
        let (mut writer, reader) = processor_telemetry_channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(0);
        let (go_tx, go_rx) = mpsc::sync_channel::<()>(0);

        let handle = thread::spawn(move || {
            assert!(writer.set_state(PipelineState::Running));
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            assert!(writer.transition_to_faulted(PipelineErrorCode::Asrc));
        });

        ready_rx.recv().unwrap();
        assert_eq!(reader.state(), PipelineState::Running);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::None);
        go_tx.send(()).unwrap();

        while reader.state() != PipelineState::Faulted {
            thread::yield_now();
        }
        // Una vez observado Faulted (Acquire), el codigo y los contadores ya son visibles.
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Asrc);
        assert_eq!(reader.errors(), 1);
        assert_eq!(reader.asrc_errors(), 1);
        handle.join().unwrap();
    }

    #[test]
    fn rejects_invalid_state_and_none_error_transitions_without_mutating_telemetry() {
        let (mut writer, reader) = processor_telemetry_channel();

        // Transiciones normales permitidas.
        for state in [
            PipelineState::Prefilling,
            PipelineState::Running,
            PipelineState::Rebuffering,
            PipelineState::DiscontinuityPending,
            PipelineState::Running,
        ] {
            assert!(writer.set_state(state));
            assert_eq!(reader.state(), state);
        }

        // `set_state(Faulted)` no debe publicar el estado.
        assert!(!writer.set_state(PipelineState::Faulted));
        assert_eq!(reader.state(), PipelineState::Running);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::None);
        assert_eq!(reader.errors(), 0);
        assert_eq!(reader.asrc_errors(), 0);

        // `record_error(None)` no incrementa contadores ni altera el codigo.
        assert!(!writer.record_error(PipelineErrorCode::None));
        assert_eq!(reader.last_error_code(), PipelineErrorCode::None);
        assert_eq!(reader.errors(), 0);
        assert_eq!(reader.asrc_errors(), 0);

        // `transition_to_faulted(None)` no publica Faulted ni incrementa contadores.
        assert!(!writer.transition_to_faulted(PipelineErrorCode::None));
        assert_eq!(reader.state(), PipelineState::Running);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::None);
        assert_eq!(reader.errors(), 0);
        assert_eq!(reader.asrc_errors(), 0);

        // Un error valido si incrementa contadores y publica codigo; `None` posterior no lo borra.
        assert!(writer.record_error(PipelineErrorCode::Dsp));
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Dsp);
        assert_eq!(reader.errors(), 1);
        assert_eq!(reader.asrc_errors(), 0);
        assert!(!writer.record_error(PipelineErrorCode::None));
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Dsp);
        assert_eq!(reader.errors(), 1);
        assert_eq!(reader.asrc_errors(), 0);
        assert!(!writer.transition_to_faulted(PipelineErrorCode::None));
        assert_eq!(reader.state(), PipelineState::Running);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Dsp);
        assert_eq!(reader.errors(), 1);

        // Transicion valida a Faulted con codigo distinto de None.
        assert!(writer.transition_to_faulted(PipelineErrorCode::Asrc));
        assert_eq!(reader.state(), PipelineState::Faulted);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Asrc);
        assert_eq!(reader.errors(), 2);
        assert_eq!(reader.asrc_errors(), 1);
    }

    #[test]
    fn faulted_state_is_terminal_and_cannot_be_left_via_set_state() {
        let (mut writer, reader) = processor_telemetry_channel();

        assert!(writer.transition_to_faulted(PipelineErrorCode::Asrc));
        assert_eq!(reader.state(), PipelineState::Faulted);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Asrc);
        assert_eq!(reader.errors(), 1);
        assert_eq!(reader.asrc_errors(), 1);

        assert!(!writer.set_state(PipelineState::Running));
        assert!(!writer.set_state(PipelineState::Prefilling));
        assert!(!writer.set_state(PipelineState::Rebuffering));
        assert!(!writer.set_state(PipelineState::Faulted));

        assert_eq!(reader.state(), PipelineState::Faulted);
        assert_eq!(reader.last_error_code(), PipelineErrorCode::Asrc);
        assert_eq!(reader.errors(), 1);
        assert_eq!(reader.asrc_errors(), 1);
    }
}
