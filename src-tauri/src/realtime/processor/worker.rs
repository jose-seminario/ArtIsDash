#![deny(unsafe_code)]
//! Worker dedicado en tiempo real para [`ProcessingPipeline`] (6D-2 / Paso 7).
//!
//! # Arquitectura y propiedad
//!
//! - [`RealtimeProcessorEngine`] mueve la propiedad exclusiva de [`ProcessingPipeline`]
//!   al hilo `artisdash-rt-processor`. Ningun otro hilo puede acceder al pipeline mientras
//!   el worker esta vivo.
//! - Espera impulsada por eventos del kernel Win32 (`WaitForMultipleObjects` sobre
//!   `[stop_event, data_ready]`), con prioridad absoluta de `stop_event` (indice 0).
//! - Drenado acotado por despertar (`max_blocks_per_wake`) con continuacion inmediata
//!   cuando hubo progreso, evitando tanto starvation de `stop_event` como bloques
//!   procesables dormidos tras eventos `auto-reset` coalescidos.
//! - Politica fail-closed para `DiscontinuityPending`:
//!   - `WaitingForInput` (Causa A) con captura en estado terminal (`Stopped`,
//!     `Disconnected`, `Faulted`) es **irrecuperable**: el worker sale de inmediato sin
//!     esperar frames inexistentes, sin padding y sin descartar fronteras, marcando
//!     `truncated_discontinuity_at_exit = true`.
//!   - `WaitingForOutputSpace` (Causa B) y `WaitingForOutputMarkerSlot` (Causa C) son
//!     **recuperables** incluso con captura terminal: el worker espera con timeout
//!     acotado (sin busy-spin) para permitir que el consumidor de salida libere espacio.
//!   - `WaitingForInput` con captura activa tambien espera de forma acotada hasta que
//!     lleguen los frames previos a la frontera, se solicite parada o la captura termine.
//!
//! # Limitacion explicita al cerrar (drop del pipeline)
//!
//! Al salir del hilo worker se destruye `ProcessingPipeline`. En consecuencia, los
//! siguientes recursos **se abandonan** (no se preservan ni se hace flush artificial):
//!
//! - Los frames retenidos en `tail_buf` (`tail_len_at_exit`).
//! - El estado interno de `AdaptiveResampler` (no observable mediante la API publica de
//!   `rubato 0.15.0`; no se presenta como metrica exacta).
//! - El estado interno de `DspEngine`.
//! - Los frames/fronteras no leidos que permanecen en `SPSC_in` (`in_available_frames_at_exit`).
//!
//! Los frames y fronteras ya publicados en `SPSC_out` / `SPSC_out_markers` permanecen
//! disponibles mientras el llamador conserve los consumidores de salida.
//!
//! # Separacion de metricas
//!
//! - `output_full_events` pertenece a [`AtomicProcessorTelemetry`](super::telemetry) y
//!   cuenta toda falta de espacio de audio en `SPSC_out`: tanto `OutputFull` como
//!   `DiscontinuityPending(WaitingForOutputSpace)`.
//! - `output_full_waits_total` pertenece a [`WorkerExitSummary`] y cuenta exclusivamente
//!   ciclos de espera del worker provocados por `ProcessBlockOutcome::OutputFull`.
//! - `discontinuity_pending_waits_total` pertenece a [`WorkerExitSummary`] y cuenta
//!   exclusivamente ciclos de espera recuperables por `DiscontinuityPending(_)`.
//!
//! # Seguridad y tiempo real
//!
//! Este modulo aplica `#![deny(unsafe_code)]`. El unico bloque `unsafe` reside en el
//! submodulo privado `win_wait` (habilitado localmente con `#[allow(unsafe_code)]`), que
//! envuelve `WaitForSingleObject` y `WaitForMultipleObjects` de Win32. El camino de
//! ejecucion del worker no usa `Mutex`, `RwLock`, logging, I/O ni asignaciones dinamicas.

use crate::realtime::capture::AtomicCaptureTelemetry;
use crate::realtime::capture::CaptureState;
use crate::realtime::processor::pipeline::{
    DiscontinuityWaitReason, ProcessBlockOutcome, ProcessingPipeline,
};
use crate::realtime::processor::telemetry::{PipelineErrorCode, PipelineState};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use thiserror::Error;

/// Timeout por defecto de espera en `WaitForMultipleObjects` (ms).
pub const DEFAULT_WORKER_WAIT_TIMEOUT_MS: u32 = 20;

/// Limite por defecto de bloques procesados consecutivamente antes de reevaluar parada.
pub const DEFAULT_MAX_BLOCKS_PER_WAKE: usize = 16;

/// Configuracion inmutable de [`RealtimeProcessorEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessorWorkerConfig {
    /// Timeout de espera en milisegundos para `WaitForMultipleObjects`.
    ///
    /// Debe ser `>= 1` y `< u32::MAX` (`INFINITE`): `0` provocaria busy-spin e
    /// `INFINITE` impediria reevaluar Causas B/C (al no existir un evento
    /// `output_space_ready`) o transiciones de estado de captura.
    pub wait_timeout_ms: u32,
    /// Numero maximo de iteraciones `process_block()` seguidas antes de ceder al bucle
    /// externo y reevaluar `stop_event` (debe ser `>= 1`).
    pub max_blocks_per_wake: usize,
    /// Maximo de observaciones consecutivas de `ProcessBlockOutcome::OutputFull`.
    ///
    /// `0` indica esperar hasta resolver, recibir `stop()`, o error de pipeline/captura.
    /// Si es `> 0`, cuenta iteraciones que disparan la rama de backpressure (incluida la
    /// observacion que alcanza el limite y sale con `OutputBackpressureTimeout` sin
    /// ejecutar esa ultima espera). No es una duracion de reloj.
    pub max_output_full_waits: u32,
    /// Maximo de observaciones consecutivas de `DiscontinuityPending` recuperable.
    ///
    /// `0` indica esperar hasta resolver, recibir `stop()`, o Causa A con captura terminal.
    /// Si es `> 0`, cuenta iteraciones que disparan la rama de espera (incluida la
    /// observacion que alcanza el limite y sale con `DiscontinuityPendingTimeout` sin
    /// ejecutar esa ultima espera). Despertadores rapidos de `data_ready` avanzan este
    /// contador antes de agotar `wait_timeout_ms`.
    pub max_discontinuity_pending_waits: u32,
    /// Si es `true`, mide `Instant::now()` alrededor de `process_block()` y registra
    /// el tiempo en `ProcessingPipeline::record_block_timing_us()` solo en
    /// `Processed` y `DiscontinuityHandled`.
    pub measure_block_timing: bool,
}

impl Default for ProcessorWorkerConfig {
    fn default() -> Self {
        Self {
            wait_timeout_ms: DEFAULT_WORKER_WAIT_TIMEOUT_MS,
            max_blocks_per_wake: DEFAULT_MAX_BLOCKS_PER_WAKE,
            max_output_full_waits: 0,
            max_discontinuity_pending_waits: 0,
            measure_block_timing: true,
        }
    }
}

impl ProcessorWorkerConfig {
    /// Valida los parametros del worker antes de crear eventos o hilos.
    pub fn validate(&self) -> Result<(), ProcessorWorkerError> {
        if self.wait_timeout_ms == 0 || self.wait_timeout_ms == u32::MAX {
            return Err(ProcessorWorkerError::InvalidWaitTimeoutMs(
                self.wait_timeout_ms,
            ));
        }
        if self.max_blocks_per_wake == 0 {
            return Err(ProcessorWorkerError::InvalidMaxBlocksPerWake(
                self.max_blocks_per_wake,
            ));
        }
        Ok(())
    }
}

/// Estado observable del ciclo de vida del worker del procesador.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ProcessorWorkerState {
    Starting = 0,
    Running = 1,
    Stopped = 2,
    CaptureStopped = 3,
    CaptureDisconnected = 4,
    CaptureFaulted = 5,
    PipelineFaulted = 6,
    OutputBackpressureTimeout = 7,
    DiscontinuityPendingTimeout = 8,
    WaitFailed = 9,
}

impl ProcessorWorkerState {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Starting,
            1 => Self::Running,
            2 => Self::Stopped,
            3 => Self::CaptureStopped,
            4 => Self::CaptureDisconnected,
            5 => Self::CaptureFaulted,
            6 => Self::PipelineFaulted,
            7 => Self::OutputBackpressureTimeout,
            8 => Self::DiscontinuityPendingTimeout,
            _ => Self::WaitFailed,
        }
    }

    #[inline]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Starting | Self::Running)
    }
}

/// Errores de construccion y arranque de [`RealtimeProcessorEngine`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProcessorWorkerError {
    #[error("wait_timeout_ms invalido: {0} (debe estar en 1..=u32::MAX-1)")]
    InvalidWaitTimeoutMs(u32),

    #[error("max_blocks_per_wake invalido: {0} (debe ser >= 1)")]
    InvalidMaxBlocksPerWake(usize),

    #[error("no se pudo crear el evento Win32: {0}")]
    EventCreationFailed(String),

    #[error("no se pudo iniciar el hilo del procesador: {0}")]
    ThreadSpawnFailed(String),

    #[error("RealtimeProcessorEngine solo esta disponible en Windows")]
    UnsupportedPlatform,
}

/// Resumen observable al salir del hilo worker, publicado mediante atomicos con
/// sincronizacion `Release`/`Acquire` (sin `Mutex` ni asignaciones).
///
/// **Importante (ciclo de vida y alcance de las metricas):**
/// - Al terminar el worker se destruye `ProcessingPipeline`. Los frames pendientes en
///   `tail_buf` (`tail_len_at_exit`), el estado interno de ASRC/DSP y las muestras no
///   leidas en `SPSC_in` (`in_available_frames_at_exit`) **se abandonan**.
/// - El estado residual interno de `AdaptiveResampler` no es observable mediante la API
///   publica de `rubato 0.15.0`, por lo que no se expone como metrica exacta.
/// - Los campos `capture_*_at_exit` e `in_available_frames_at_exit` son **lecturas
///   puntuales independientes** justo antes de destruir el pipeline; no forman una
///   instantanea transaccional si la captura continua activa en paralelo.
/// - Los contadores `*_waits_total` cuentan **observaciones que activan la rama de
///   espera**, incluida la observacion que alcanza el limite configurado y provoca la
///   salida por timeout (sin ejecutar esa ultima espera).
/// - Los frames ya publicados en `SPSC_out` permanecen legibles mientras el llamador
///   conserve los consumidores de salida.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerExitSummary {
    pub exit_state: ProcessorWorkerState,
    /// `true` cuando el worker salio por Causa A (`WaitingForInput`) con la captura ya
    /// en estado terminal, sin esperar frames inexistentes ni alterar fronteras.
    pub truncated_discontinuity_at_exit: bool,
    pub pipeline_state_at_exit: PipelineState,
    pub pipeline_error_at_exit: PipelineErrorCode,
    /// Lectura puntual de `AtomicCaptureTelemetry::state()` al salir (no transaccional
    /// respecto a los demas campos `capture_*_at_exit` si la captura sigue viva).
    pub capture_state_at_exit: CaptureState,
    /// Lectura puntual de `AtomicCaptureTelemetry::frames_captured()` al salir.
    pub capture_frames_captured_at_exit: u64,
    /// Lectura puntual de `AtomicCaptureTelemetry::discontinuities()` al salir.
    pub capture_discontinuities_at_exit: u64,
    /// Lectura puntual de `AtomicCaptureTelemetry::marker_overruns()` al salir.
    pub capture_marker_overruns_at_exit: u64,
    /// Lectura puntual de `AtomicCaptureTelemetry::index_overflows()` al salir.
    pub capture_index_overflows_at_exit: u64,
    /// Lectura puntual de frames no leidos en `SPSC_in` justo antes de destruir el pipeline.
    pub in_available_frames_at_exit: usize,
    /// Frames retenidos en `tail_buf` que se abandonan al destruir el pipeline.
    pub tail_len_at_exit: usize,
    pub frames_consumed_total: u64,
    pub asrc_consumed_total: u64,
    pub frames_discarded_total: u64,
    pub frames_written_out_total: u64,
    pub dsp_emitted_frames_total: u64,
    pub fade_out_frames_total: u64,
    pub discontinuity_events_total: u64,
    pub discontinuity_resets_total: u64,
    pub markers_collapsed_total: u64,
    pub input_epoch: u64,
    pub output_epoch: u64,
    // Metricas exclusivas del worker (separadas de `AtomicProcessorTelemetry`).
    pub wakeups_total: u64,
    pub wait_timeouts_total: u64,
    pub blocks_processed_total: u64,
    pub discontinuities_handled_total: u64,
    pub blocks_timed_total: u64,
    /// Observaciones que activaron la rama de espera por `ProcessBlockOutcome::OutputFull`
    /// (incluida la que alcanza `max_output_full_waits` y sale por timeout).
    pub output_full_waits_total: u64,
    /// Observaciones que activaron la rama de espera recuperable por
    /// `DiscontinuityPending(_)` (incluida la que alcanza `max_discontinuity_pending_waits`
    /// y sale por timeout).
    pub discontinuity_pending_waits_total: u64,
    pub discontinuity_input_waits_total: u64,
    pub discontinuity_output_space_waits_total: u64,
    pub discontinuity_marker_waits_total: u64,
}

/// Estado atomico compartido entre el unico hilo worker (escritor) y el plano de control.
///
/// Protocolo de memoria:
/// - Todos los campos `sum_*` se escriben una unica vez por el worker con `Relaxed`.
/// - Despues se publica `summary_ready.store(true, Release)`.
/// - Finalmente se publica `state.store(exit_state.as_u8(), Release)`.
/// - `exit_summary()` lee `summary_ready.load(Acquire)` antes de leer los campos `sum_*`.
struct SharedWorkerState {
    stop_requested: AtomicBool,
    state: AtomicU8,
    summary_ready: AtomicBool,
    sum_exit_state: AtomicU8,
    sum_truncated_discontinuity: AtomicBool,
    sum_pipeline_state: AtomicU8,
    sum_pipeline_error: AtomicU8,
    sum_capture_state: AtomicU8,
    sum_capture_frames_captured: AtomicU64,
    sum_capture_discontinuities: AtomicU64,
    sum_capture_marker_overruns: AtomicU64,
    sum_capture_index_overflows: AtomicU64,
    sum_in_available_frames: AtomicUsize,
    sum_tail_len: AtomicUsize,
    sum_frames_consumed: AtomicU64,
    sum_asrc_consumed: AtomicU64,
    sum_frames_discarded: AtomicU64,
    sum_frames_written_out: AtomicU64,
    sum_dsp_emitted_frames: AtomicU64,
    sum_fade_out_frames: AtomicU64,
    sum_discontinuity_events: AtomicU64,
    sum_discontinuity_resets: AtomicU64,
    sum_markers_collapsed: AtomicU64,
    sum_input_epoch: AtomicU64,
    sum_output_epoch: AtomicU64,
    sum_wakeups: AtomicU64,
    sum_wait_timeouts: AtomicU64,
    sum_blocks_processed: AtomicU64,
    sum_discontinuities_handled: AtomicU64,
    sum_blocks_timed: AtomicU64,
    sum_output_full_waits: AtomicU64,
    sum_discontinuity_pending_waits: AtomicU64,
    sum_discontinuity_input_waits: AtomicU64,
    sum_discontinuity_output_space_waits: AtomicU64,
    sum_discontinuity_marker_waits: AtomicU64,
}

impl SharedWorkerState {
    fn new() -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            state: AtomicU8::new(ProcessorWorkerState::Starting.as_u8()),
            summary_ready: AtomicBool::new(false),
            sum_exit_state: AtomicU8::new(ProcessorWorkerState::Starting.as_u8()),
            sum_truncated_discontinuity: AtomicBool::new(false),
            sum_pipeline_state: AtomicU8::new(PipelineState::Prefilling.as_u8()),
            sum_pipeline_error: AtomicU8::new(PipelineErrorCode::None.as_u8()),
            sum_capture_state: AtomicU8::new(CaptureState::Idle.as_u8()),
            sum_capture_frames_captured: AtomicU64::new(0),
            sum_capture_discontinuities: AtomicU64::new(0),
            sum_capture_marker_overruns: AtomicU64::new(0),
            sum_capture_index_overflows: AtomicU64::new(0),
            sum_in_available_frames: AtomicUsize::new(0),
            sum_tail_len: AtomicUsize::new(0),
            sum_frames_consumed: AtomicU64::new(0),
            sum_asrc_consumed: AtomicU64::new(0),
            sum_frames_discarded: AtomicU64::new(0),
            sum_frames_written_out: AtomicU64::new(0),
            sum_dsp_emitted_frames: AtomicU64::new(0),
            sum_fade_out_frames: AtomicU64::new(0),
            sum_discontinuity_events: AtomicU64::new(0),
            sum_discontinuity_resets: AtomicU64::new(0),
            sum_markers_collapsed: AtomicU64::new(0),
            sum_input_epoch: AtomicU64::new(0),
            sum_output_epoch: AtomicU64::new(0),
            sum_wakeups: AtomicU64::new(0),
            sum_wait_timeouts: AtomicU64::new(0),
            sum_blocks_processed: AtomicU64::new(0),
            sum_discontinuities_handled: AtomicU64::new(0),
            sum_blocks_timed: AtomicU64::new(0),
            sum_output_full_waits: AtomicU64::new(0),
            sum_discontinuity_pending_waits: AtomicU64::new(0),
            sum_discontinuity_input_waits: AtomicU64::new(0),
            sum_discontinuity_output_space_waits: AtomicU64::new(0),
            sum_discontinuity_marker_waits: AtomicU64::new(0),
        }
    }

    fn publish_exit(&self, summary: &WorkerExitSummary) {
        self.sum_exit_state
            .store(summary.exit_state.as_u8(), Ordering::Relaxed);
        self.sum_truncated_discontinuity
            .store(summary.truncated_discontinuity_at_exit, Ordering::Relaxed);
        self.sum_pipeline_state
            .store(summary.pipeline_state_at_exit.as_u8(), Ordering::Relaxed);
        self.sum_pipeline_error
            .store(summary.pipeline_error_at_exit.as_u8(), Ordering::Relaxed);
        self.sum_capture_state
            .store(summary.capture_state_at_exit.as_u8(), Ordering::Relaxed);
        self.sum_capture_frames_captured
            .store(summary.capture_frames_captured_at_exit, Ordering::Relaxed);
        self.sum_capture_discontinuities
            .store(summary.capture_discontinuities_at_exit, Ordering::Relaxed);
        self.sum_capture_marker_overruns
            .store(summary.capture_marker_overruns_at_exit, Ordering::Relaxed);
        self.sum_capture_index_overflows
            .store(summary.capture_index_overflows_at_exit, Ordering::Relaxed);
        self.sum_in_available_frames
            .store(summary.in_available_frames_at_exit, Ordering::Relaxed);
        self.sum_tail_len
            .store(summary.tail_len_at_exit, Ordering::Relaxed);
        self.sum_frames_consumed
            .store(summary.frames_consumed_total, Ordering::Relaxed);
        self.sum_asrc_consumed
            .store(summary.asrc_consumed_total, Ordering::Relaxed);
        self.sum_frames_discarded
            .store(summary.frames_discarded_total, Ordering::Relaxed);
        self.sum_frames_written_out
            .store(summary.frames_written_out_total, Ordering::Relaxed);
        self.sum_dsp_emitted_frames
            .store(summary.dsp_emitted_frames_total, Ordering::Relaxed);
        self.sum_fade_out_frames
            .store(summary.fade_out_frames_total, Ordering::Relaxed);
        self.sum_discontinuity_events
            .store(summary.discontinuity_events_total, Ordering::Relaxed);
        self.sum_discontinuity_resets
            .store(summary.discontinuity_resets_total, Ordering::Relaxed);
        self.sum_markers_collapsed
            .store(summary.markers_collapsed_total, Ordering::Relaxed);
        self.sum_input_epoch
            .store(summary.input_epoch, Ordering::Relaxed);
        self.sum_output_epoch
            .store(summary.output_epoch, Ordering::Relaxed);
        self.sum_wakeups
            .store(summary.wakeups_total, Ordering::Relaxed);
        self.sum_wait_timeouts
            .store(summary.wait_timeouts_total, Ordering::Relaxed);
        self.sum_blocks_processed
            .store(summary.blocks_processed_total, Ordering::Relaxed);
        self.sum_discontinuities_handled
            .store(summary.discontinuities_handled_total, Ordering::Relaxed);
        self.sum_blocks_timed
            .store(summary.blocks_timed_total, Ordering::Relaxed);
        self.sum_output_full_waits
            .store(summary.output_full_waits_total, Ordering::Relaxed);
        self.sum_discontinuity_pending_waits
            .store(summary.discontinuity_pending_waits_total, Ordering::Relaxed);
        self.sum_discontinuity_input_waits
            .store(summary.discontinuity_input_waits_total, Ordering::Relaxed);
        self.sum_discontinuity_output_space_waits.store(
            summary.discontinuity_output_space_waits_total,
            Ordering::Relaxed,
        );
        self.sum_discontinuity_marker_waits
            .store(summary.discontinuity_marker_waits_total, Ordering::Relaxed);

        // Publicar resumen completo antes de exponer el estado terminal.
        self.summary_ready.store(true, Ordering::Release);
        self.state
            .store(summary.exit_state.as_u8(), Ordering::Release);
    }

    fn read_summary(&self) -> Option<WorkerExitSummary> {
        if !self.summary_ready.load(Ordering::Acquire) {
            return None;
        }
        Some(WorkerExitSummary {
            exit_state: ProcessorWorkerState::from_u8(self.sum_exit_state.load(Ordering::Relaxed)),
            truncated_discontinuity_at_exit: self
                .sum_truncated_discontinuity
                .load(Ordering::Relaxed),
            pipeline_state_at_exit: PipelineState::from_u8(
                self.sum_pipeline_state.load(Ordering::Relaxed),
            ),
            pipeline_error_at_exit: PipelineErrorCode::from_u8(
                self.sum_pipeline_error.load(Ordering::Relaxed),
            ),
            capture_state_at_exit: CaptureState::from_u8(
                self.sum_capture_state.load(Ordering::Relaxed),
            ),
            capture_frames_captured_at_exit: self
                .sum_capture_frames_captured
                .load(Ordering::Relaxed),
            capture_discontinuities_at_exit: self
                .sum_capture_discontinuities
                .load(Ordering::Relaxed),
            capture_marker_overruns_at_exit: self
                .sum_capture_marker_overruns
                .load(Ordering::Relaxed),
            capture_index_overflows_at_exit: self
                .sum_capture_index_overflows
                .load(Ordering::Relaxed),
            in_available_frames_at_exit: self.sum_in_available_frames.load(Ordering::Relaxed),
            tail_len_at_exit: self.sum_tail_len.load(Ordering::Relaxed),
            frames_consumed_total: self.sum_frames_consumed.load(Ordering::Relaxed),
            asrc_consumed_total: self.sum_asrc_consumed.load(Ordering::Relaxed),
            frames_discarded_total: self.sum_frames_discarded.load(Ordering::Relaxed),
            frames_written_out_total: self.sum_frames_written_out.load(Ordering::Relaxed),
            dsp_emitted_frames_total: self.sum_dsp_emitted_frames.load(Ordering::Relaxed),
            fade_out_frames_total: self.sum_fade_out_frames.load(Ordering::Relaxed),
            discontinuity_events_total: self.sum_discontinuity_events.load(Ordering::Relaxed),
            discontinuity_resets_total: self.sum_discontinuity_resets.load(Ordering::Relaxed),
            markers_collapsed_total: self.sum_markers_collapsed.load(Ordering::Relaxed),
            input_epoch: self.sum_input_epoch.load(Ordering::Relaxed),
            output_epoch: self.sum_output_epoch.load(Ordering::Relaxed),
            wakeups_total: self.sum_wakeups.load(Ordering::Relaxed),
            wait_timeouts_total: self.sum_wait_timeouts.load(Ordering::Relaxed),
            blocks_processed_total: self.sum_blocks_processed.load(Ordering::Relaxed),
            discontinuities_handled_total: self.sum_discontinuities_handled.load(Ordering::Relaxed),
            blocks_timed_total: self.sum_blocks_timed.load(Ordering::Relaxed),
            output_full_waits_total: self.sum_output_full_waits.load(Ordering::Relaxed),
            discontinuity_pending_waits_total: self
                .sum_discontinuity_pending_waits
                .load(Ordering::Relaxed),
            discontinuity_input_waits_total: self
                .sum_discontinuity_input_waits
                .load(Ordering::Relaxed),
            discontinuity_output_space_waits_total: self
                .sum_discontinuity_output_space_waits
                .load(Ordering::Relaxed),
            discontinuity_marker_waits_total: self
                .sum_discontinuity_marker_waits
                .load(Ordering::Relaxed),
        })
    }
}

/// Handle seguro y clonable para senalizar `data_ready` al worker sin exponer `HANDLE`.
#[cfg(windows)]
#[derive(Clone)]
pub struct DataReadyNotifier(Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>);

#[cfg(windows)]
impl DataReadyNotifier {
    /// Senaliza el evento auto-reset `data_ready` sin bloquear.
    #[inline]
    pub fn signal(&self) -> bool {
        self.0.signal()
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_wait {
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum WaitResult {
        Stop,
        DataReady,
        Timeout,
        Failed,
    }

    #[inline]
    pub(super) fn stop_signaled(stop_handle: HANDLE) -> bool {
        // SAFETY: `stop_handle` pertenece a un `Arc<EventHandle>` vivo durante todo el hilo.
        let res = unsafe { WaitForSingleObject(stop_handle, 0) };
        res.0 == WAIT_OBJECT_0.0
    }

    #[inline]
    pub(super) fn wait_stop_or_data(
        stop_handle: HANDLE,
        data_ready_handle: HANDLE,
        timeout_ms: u32,
    ) -> WaitResult {
        let handles = [stop_handle, data_ready_handle];
        // SAFETY: ambos handles pertenecen a `Arc<EventHandle>` vivos durante todo el bucle.
        // `stop_handle` ocupa el indice 0 para garantizar prioridad ante senalizacion simultanea.
        let res = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        if res.0 == WAIT_OBJECT_0.0 {
            WaitResult::Stop
        } else if res.0 == WAIT_OBJECT_0.0 + 1 {
            WaitResult::DataReady
        } else if res.0 == WAIT_TIMEOUT.0 {
            WaitResult::Timeout
        } else {
            WaitResult::Failed
        }
    }
}

/// Motor worker que ejecuta [`ProcessingPipeline`] en su propio hilo de tiempo real.
pub struct RealtimeProcessorEngine {
    shared: Arc<SharedWorkerState>,
    #[cfg(windows)]
    stop_event: Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>,
    #[cfg(windows)]
    data_ready: Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>,
    handle: Option<JoinHandle<()>>,
}

impl RealtimeProcessorEngine {
    /// Crea un evento auto-reset `data_ready` interno y arranca el hilo procesador.
    ///
    /// El worker ejecuta un primer paso antes de entrar en `WaitForMultipleObjects`, por
    /// lo que es seguro precargar `SPSC_in` antes de invocar `start()`.
    #[cfg(windows)]
    pub fn start(
        config: ProcessorWorkerConfig,
        pipeline: ProcessingPipeline,
    ) -> Result<Self, ProcessorWorkerError> {
        use crate::realtime::capture::capture_thread::win_sync::EventHandle;

        config.validate()?;
        let data_ready = Arc::new(
            EventHandle::new_auto_reset()
                .map_err(|e| ProcessorWorkerError::EventCreationFailed(e.to_string()))?,
        );
        Self::start_with_event(config, pipeline, data_ready)
    }

    #[cfg(not(windows))]
    pub fn start(
        config: ProcessorWorkerConfig,
        _pipeline: ProcessingPipeline,
    ) -> Result<Self, ProcessorWorkerError> {
        config.validate()?;
        Err(ProcessorWorkerError::UnsupportedPlatform)
    }

    /// Arranca el worker reutilizando un `EventHandle` compartido con
    /// `CaptureEngine::start_realtime()`.
    #[cfg(windows)]
    pub(crate) fn start_with_event(
        config: ProcessorWorkerConfig,
        pipeline: ProcessingPipeline,
        data_ready: Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>,
    ) -> Result<Self, ProcessorWorkerError> {
        use crate::realtime::capture::capture_thread::win_sync::EventHandle;

        config.validate()?;
        let stop_event = Arc::new(
            EventHandle::new_manual_reset(false)
                .map_err(|e| ProcessorWorkerError::EventCreationFailed(e.to_string()))?,
        );
        let shared = Arc::new(SharedWorkerState::new());

        let worker_shared = Arc::clone(&shared);
        let worker_stop_event = Arc::clone(&stop_event);
        let worker_data_ready = Arc::clone(&data_ready);

        let handle = thread::Builder::new()
            .name("artisdash-rt-processor".to_string())
            .spawn(move || {
                run_processor_windows(
                    config,
                    pipeline,
                    worker_shared,
                    worker_stop_event,
                    worker_data_ready,
                );
            })
            .map_err(|e| ProcessorWorkerError::ThreadSpawnFailed(e.to_string()))?;

        Ok(Self {
            shared,
            stop_event,
            data_ready,
            handle: Some(handle),
        })
    }

    /// Senaliza `data_ready` sin bloquear (util para productores de prueba o supervision).
    #[cfg(windows)]
    #[inline]
    pub fn notify_data_ready(&self) -> bool {
        self.data_ready.signal()
    }

    /// Devuelve un handle seguro y clonable para senalizar `data_ready` desde otro hilo.
    #[cfg(windows)]
    pub fn data_ready_notifier(&self) -> DataReadyNotifier {
        DataReadyNotifier(Arc::clone(&self.data_ready))
    }

    /// Devuelve el `Arc<EventHandle>` interno para integrarlo con `CaptureEngine::start_realtime()`.
    #[cfg(windows)]
    #[expect(
        dead_code,
        reason = "API interna preparada para conectar con CaptureEngine::start_realtime() en Paso 8"
    )]
    pub(crate) fn data_ready_event(
        &self,
    ) -> Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle> {
        Arc::clone(&self.data_ready)
    }

    /// Solicita parada de forma no bloqueante e idempotente.
    pub fn request_stop(&self) {
        self.shared.stop_requested.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            let _ = self.stop_event.signal();
        }
    }

    /// Solicita parada y espera limpiamente al fin del hilo worker (idempotente).
    pub fn stop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Lectura atomica (`Acquire`) del estado actual del worker.
    #[inline]
    pub fn state(&self) -> ProcessorWorkerState {
        ProcessorWorkerState::from_u8(self.shared.state.load(Ordering::Acquire))
    }

    /// Devuelve `true` si el worker sigue vivo en un estado no terminal.
    #[inline]
    pub fn is_running(&self) -> bool {
        !self.state().is_terminal()
    }

    /// Devuelve el resumen final una vez que el worker lo publico con `Release`.
    #[inline]
    pub fn exit_summary(&self) -> Option<WorkerExitSummary> {
        self.shared.read_summary()
    }
}

impl Drop for RealtimeProcessorEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[inline]
fn is_capture_terminal(state: CaptureState) -> bool {
    matches!(
        state,
        CaptureState::Stopped | CaptureState::Disconnected | CaptureState::Faulted
    )
}

#[inline]
fn map_capture_terminal_state(state: CaptureState) -> ProcessorWorkerState {
    match state {
        CaptureState::Stopped => ProcessorWorkerState::CaptureStopped,
        CaptureState::Disconnected => ProcessorWorkerState::CaptureDisconnected,
        CaptureState::Faulted => ProcessorWorkerState::CaptureFaulted,
        _ => ProcessorWorkerState::Stopped,
    }
}

#[derive(Default)]
struct WorkerCounters {
    wakeups_total: u64,
    wait_timeouts_total: u64,
    blocks_processed_total: u64,
    discontinuities_handled_total: u64,
    blocks_timed_total: u64,
    output_full_waits_total: u64,
    discontinuity_pending_waits_total: u64,
    discontinuity_input_waits_total: u64,
    discontinuity_output_space_waits_total: u64,
    discontinuity_marker_waits_total: u64,
}

fn build_exit_summary(
    exit_state: ProcessorWorkerState,
    truncated_discontinuity_at_exit: bool,
    pipeline: &ProcessingPipeline,
    capture_telemetry: &AtomicCaptureTelemetry,
    counters: &WorkerCounters,
) -> WorkerExitSummary {
    WorkerExitSummary {
        exit_state,
        truncated_discontinuity_at_exit,
        pipeline_state_at_exit: pipeline.state(),
        pipeline_error_at_exit: pipeline.last_error(),
        capture_state_at_exit: capture_telemetry.state(),
        capture_frames_captured_at_exit: capture_telemetry.frames_captured(),
        capture_discontinuities_at_exit: capture_telemetry.discontinuities(),
        capture_marker_overruns_at_exit: capture_telemetry.marker_overruns(),
        capture_index_overflows_at_exit: capture_telemetry.index_overflows(),
        in_available_frames_at_exit: pipeline.in_available_frames(),
        tail_len_at_exit: pipeline.tail_len(),
        frames_consumed_total: pipeline.frames_consumed_total(),
        asrc_consumed_total: pipeline.asrc_consumed_total(),
        frames_discarded_total: pipeline.frames_discarded_total(),
        frames_written_out_total: pipeline.frames_written_out_total(),
        dsp_emitted_frames_total: pipeline.dsp_emitted_frames_total(),
        fade_out_frames_total: pipeline.fade_out_frames_total(),
        discontinuity_events_total: pipeline.discontinuity_events_total(),
        discontinuity_resets_total: pipeline.discontinuity_resets_total(),
        markers_collapsed_total: pipeline.markers_collapsed_total(),
        input_epoch: pipeline.input_epoch(),
        output_epoch: pipeline.output_epoch(),
        wakeups_total: counters.wakeups_total,
        wait_timeouts_total: counters.wait_timeouts_total,
        blocks_processed_total: counters.blocks_processed_total,
        discontinuities_handled_total: counters.discontinuities_handled_total,
        blocks_timed_total: counters.blocks_timed_total,
        output_full_waits_total: counters.output_full_waits_total,
        discontinuity_pending_waits_total: counters.discontinuity_pending_waits_total,
        discontinuity_input_waits_total: counters.discontinuity_input_waits_total,
        discontinuity_output_space_waits_total: counters.discontinuity_output_space_waits_total,
        discontinuity_marker_waits_total: counters.discontinuity_marker_waits_total,
    }
}

#[cfg(windows)]
fn run_processor_windows(
    config: ProcessorWorkerConfig,
    mut pipeline: ProcessingPipeline,
    shared: Arc<SharedWorkerState>,
    stop_event: Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>,
    data_ready: Arc<crate::realtime::capture::capture_thread::win_sync::EventHandle>,
) {
    use win_wait::{stop_signaled, wait_stop_or_data, WaitResult};

    let capture_telemetry = Arc::clone(pipeline.capture_telemetry());
    let mut counters = WorkerCounters::default();
    let mut consecutive_output_full_waits: u32 = 0;
    let mut consecutive_disc_pending_waits: u32 = 0;
    let mut truncated_discontinuity_at_exit = false;
    let exit_state;

    shared
        .state
        .store(ProcessorWorkerState::Running.as_u8(), Ordering::Release);

    'outer: loop {
        if shared.stop_requested.load(Ordering::Acquire) || stop_signaled(stop_event.raw()) {
            exit_state = ProcessorWorkerState::Stopped;
            break 'outer;
        }

        // Si el pipeline ya entro en Faulted, no volver a procesarlo nunca.
        if pipeline.state() == PipelineState::Faulted {
            exit_state = ProcessorWorkerState::PipelineFaulted;
            break 'outer;
        }

        let mut continue_immediately = false;
        let mut need_wait_for_progress = false;

        for _ in 0..config.max_blocks_per_wake {
            if shared.stop_requested.load(Ordering::Acquire) || stop_signaled(stop_event.raw()) {
                exit_state = ProcessorWorkerState::Stopped;
                break 'outer;
            }

            let t0 = config.measure_block_timing.then(Instant::now);
            let outcome = pipeline.process_block();

            match outcome {
                ProcessBlockOutcome::Processed { .. } => {
                    if let Some(start) = t0 {
                        let elapsed_us =
                            u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                        pipeline.record_block_timing_us(elapsed_us);
                        counters.blocks_timed_total = counters.blocks_timed_total.saturating_add(1);
                    }
                    counters.blocks_processed_total =
                        counters.blocks_processed_total.saturating_add(1);
                    consecutive_output_full_waits = 0;
                    consecutive_disc_pending_waits = 0;
                    continue_immediately = true;
                }

                ProcessBlockOutcome::DiscontinuityHandled { .. } => {
                    if let Some(start) = t0 {
                        let elapsed_us =
                            u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                        pipeline.record_block_timing_us(elapsed_us);
                        counters.blocks_timed_total = counters.blocks_timed_total.saturating_add(1);
                    }
                    counters.discontinuities_handled_total =
                        counters.discontinuities_handled_total.saturating_add(1);
                    consecutive_output_full_waits = 0;
                    consecutive_disc_pending_waits = 0;
                    continue_immediately = true;
                }

                ProcessBlockOutcome::Prefilling { .. }
                | ProcessBlockOutcome::InsufficientInput { .. } => {
                    consecutive_output_full_waits = 0;
                    consecutive_disc_pending_waits = 0;
                    let cap_state = capture_telemetry.state();
                    if is_capture_terminal(cap_state) {
                        exit_state = map_capture_terminal_state(cap_state);
                        break 'outer;
                    }
                    need_wait_for_progress = true;
                    break;
                }

                ProcessBlockOutcome::OutputFull { .. } => {
                    consecutive_disc_pending_waits = 0;
                    counters.output_full_waits_total =
                        counters.output_full_waits_total.saturating_add(1);
                    consecutive_output_full_waits = consecutive_output_full_waits.saturating_add(1);
                    if config.max_output_full_waits > 0
                        && consecutive_output_full_waits >= config.max_output_full_waits
                    {
                        exit_state = ProcessorWorkerState::OutputBackpressureTimeout;
                        break 'outer;
                    }
                    need_wait_for_progress = true;
                    break;
                }

                ProcessBlockOutcome::DiscontinuityPending(reason) => {
                    consecutive_output_full_waits = 0;
                    let cap_state = capture_telemetry.state();

                    // Causa A con captura terminal es irrecuperable: salida inmediata.
                    if reason == DiscontinuityWaitReason::WaitingForInput
                        && is_capture_terminal(cap_state)
                    {
                        truncated_discontinuity_at_exit = true;
                        exit_state = map_capture_terminal_state(cap_state);
                        break 'outer;
                    }

                    counters.discontinuity_pending_waits_total =
                        counters.discontinuity_pending_waits_total.saturating_add(1);
                    match reason {
                        DiscontinuityWaitReason::WaitingForInput => {
                            counters.discontinuity_input_waits_total =
                                counters.discontinuity_input_waits_total.saturating_add(1);
                        }
                        DiscontinuityWaitReason::WaitingForOutputSpace => {
                            counters.discontinuity_output_space_waits_total = counters
                                .discontinuity_output_space_waits_total
                                .saturating_add(1);
                        }
                        DiscontinuityWaitReason::WaitingForOutputMarkerSlot => {
                            counters.discontinuity_marker_waits_total =
                                counters.discontinuity_marker_waits_total.saturating_add(1);
                        }
                    }

                    consecutive_disc_pending_waits =
                        consecutive_disc_pending_waits.saturating_add(1);
                    if config.max_discontinuity_pending_waits > 0
                        && consecutive_disc_pending_waits >= config.max_discontinuity_pending_waits
                    {
                        exit_state = ProcessorWorkerState::DiscontinuityPendingTimeout;
                        break 'outer;
                    }
                    need_wait_for_progress = true;
                    break;
                }

                ProcessBlockOutcome::Faulted(_) => {
                    exit_state = ProcessorWorkerState::PipelineFaulted;
                    break 'outer;
                }
            }
        }

        // Si se agoto `max_blocks_per_wake` con progreso continuo, volver al bucle externo
        // sin dormir esperando un `SetEvent` adicional que pudo haberse coalescido.
        if !need_wait_for_progress && continue_immediately {
            continue 'outer;
        }

        match wait_stop_or_data(stop_event.raw(), data_ready.raw(), config.wait_timeout_ms) {
            WaitResult::Stop => {
                exit_state = ProcessorWorkerState::Stopped;
                break 'outer;
            }
            WaitResult::DataReady => {
                counters.wakeups_total = counters.wakeups_total.saturating_add(1);
            }
            WaitResult::Timeout => {
                counters.wait_timeouts_total = counters.wait_timeouts_total.saturating_add(1);
            }
            WaitResult::Failed => {
                exit_state = ProcessorWorkerState::WaitFailed;
                break 'outer;
            }
        }
    }

    let summary = build_exit_summary(
        exit_state,
        truncated_discontinuity_at_exit,
        &pipeline,
        &capture_telemetry,
        &counters,
    );
    shared.publish_exit(&summary);
    // `pipeline` cae aqui: `tail_buf`, estado ASRC/DSP y datos no leidos en `SPSC_in`
    // se abandonan explicitamente.
}

#[cfg(all(test, windows))]
mod tests {
    use super::win_wait::{wait_stop_or_data, WaitResult};
    use crate::realtime::capture::capture_thread::win_sync::EventHandle;

    #[test]
    fn stop_event_wins_when_both_stop_and_data_ready_are_signaled() {
        let stop = EventHandle::new_manual_reset(true).unwrap();
        let data_ready = EventHandle::new_auto_reset().unwrap();

        for _ in 0..50 {
            assert!(data_ready.signal());
            assert_eq!(
                wait_stop_or_data(stop.raw(), data_ready.raw(), 5_000),
                WaitResult::Stop
            );
        }
    }
}
