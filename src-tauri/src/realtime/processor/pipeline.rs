#![forbid(unsafe_code)]
//! Pipeline de procesamiento en tiempo real (6D-2 / Fase 2 / Paso 3):
//! `SPSC_in -> ASRC -> PI -> DSP -> tail_buf -> SPSC_out`.
//!
//! # Invariantes de seguridad y calidad de audio
//!
//! - **Cero `unsafe`, cero locks, cero asignaciones en estado estacionario:** todos los
//!   buffers (`asrc_out_buf`, `dsp_out_buf`, `discard_scratch`, `tail_buf`, `emit_buf`,
//!   `fade_out_lut`, `fade_in_lut`) se preasignan exclusivamente en [`ProcessingPipeline::new`].
//! - **Fade-out con muestras reales (`tail_buf`):** se retienen `fade_frames` frames reales
//!   y consecutivos post-DSP antes de publicarlos en `SPSC_out` (latencia adicional fija
//!   exactamente igual a `fade_frames`). Ante una discontinuidad en una epoca que ya emitio
//!   audio, se atenua ese segmento real mediante `fade_out_lut` (terminando exactamente en
//!   `0.0`). Nunca se repite una muestra anterior ni se modifica audio ya publicado en `SPSC_out`.
//! - **Reserva estricta antes de consumir o descartar:** en `Running` se verifica
//!   `free_frames >= to_emit`; en `DiscontinuityPending` con audio emitido se verifica
//!   `free_frames >= tail_len && free_slots >= 1` y `c1_available >= delta` antes de
//!   descartar `SPSC_in`, publicar fade-out o retirar marcas de `SPSC_in_markers`.
//! - **Conteo individual de fronteras:** el helper privado `collapse_boundaries_up_to()`
//!   retira marcas en orden FIFO mediante `peek()` + `pop()`, combinando flags con OR,
//!   conservando el ultimo `epoch` y contando cada marcador individual con
//!   `BOUNDARY_DISCONTINUITY` (sin confundirlo con eventos fisicos originales de WASAPI).
//!   Si `peek()` devuelve `Some` y `pop()` devuelve `None`, se corta el bucle sin girar
//!   indefinidamente y se transiciona a `Faulted(PipelineErrorCode::InputMarkerInconsistent)`.
//! - **Aritmetica comprobada:** los contadores de invariante (frames, epocas, discontinuidades
//!   y resets) usan `checked_add` / `u64::try_from`. Cualquier overflow transiciona a
//!   `Faulted(PipelineErrorCode::IndexOverflow)`.
//! - **`Faulted` terminal:** una vez en `Faulted`, esta instancia no vuelve a procesar ni
//!   publicar audio ni intenta salir de `Faulted`. La recuperacion exige detener, hacer
//!   `join` y reconstruir coordinadamente fuera del hilo realtime.

use crate::realtime::asrc::{AdaptiveResampler, AsrcProcessStatus, MAX_ASRC_CHANNELS};
use crate::realtime::buffer::{AudioRingConsumer, AudioRingProducer, ExactPopError};
use crate::realtime::capture::AtomicCaptureTelemetry;
use crate::realtime::drift::ClockDriftController;
use crate::realtime::processor::params_sync::ParamReader;
use crate::realtime::processor::telemetry::{
    PipelineErrorCode, PipelineState, ProcessorBlockSample, ProcessorTelemetryWriter,
};
use crate::realtime::segment::{BoundaryFlags, SegmentBoundary, SegmentBoundaryConsumer};
use artisdash_dsp::DspEngine;
use std::f64::consts::PI;
use std::sync::Arc;
use thiserror::Error;

/// Duracion por defecto del fade-out / fade-in de discontinuidad (96 frames = 2.0 ms @ 48 kHz).
pub const DEFAULT_DISCONTINUITY_FADE_FRAMES: usize = 96;

/// Tamano por defecto del scratch de descarte de frames previos a una frontera.
pub const DEFAULT_DISCARD_CHUNK_FRAMES: usize = 256;

/// Error de construccion y validacion previa de [`ProcessingPipeline`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PipelineBuildError {
    #[error("frecuencia de muestreo invalida: entrada={input_hz} Hz, salida={output_hz} Hz")]
    InvalidSampleRate { input_hz: u32, output_hz: u32 },

    #[error("numero de canales invalido: {0} (rango 1..={MAX_ASRC_CHANNELS})")]
    InvalidChannels(usize),

    #[error("desajuste de canales en {component}: esperado={expected}, recibido={actual}")]
    ChannelMismatch {
        component: &'static str,
        expected: usize,
        actual: usize,
    },

    #[error("desajuste de sample rate en {component}: esperado={expected}, recibido={actual}")]
    SampleRateMismatch {
        component: &'static str,
        expected: u32,
        actual: u32,
    },

    #[error("output_chunk_frames invalido: config={config}, asrc={asrc}")]
    InvalidOutputChunkFrames { config: usize, asrc: usize },

    #[error("prefill_frames invalido: {prefill} (debe ser > 0 y <= capacidad SPSC_in={in_cap})")]
    InvalidPrefillFrames { prefill: usize, in_cap: usize },

    #[error("capacidad insuficiente en SPSC_in: actual={actual}, minima={min_required}")]
    InputBufferTooSmall { actual: usize, min_required: usize },

    #[error("capacidad insuficiente en SPSC_out: actual={actual}, minima={min_required}")]
    OutputBufferTooSmall { actual: usize, min_required: usize },

    #[error("capacidad insuficiente en SPSC_out_markers: actual={actual}, minima=1")]
    OutputMarkerQueueTooSmall { actual: usize },

    #[error("discard_chunk_frames no puede ser 0")]
    InvalidDiscardChunkFrames,

    #[error("overflow calculando dimensiones de buffers preasignados")]
    BufferSizeOverflow,
}

/// Configuracion inmutable del pipeline realtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessingPipelineConfig {
    pub sample_rate_in: u32,
    pub sample_rate_out: u32,
    pub channels: usize,
    pub output_chunk_frames: usize,
    pub prefill_frames: usize,
    /// Frames reales retenidos en `tail_buf` para fade-out (latencia adicional fija).
    /// `0` desactiva fade-out/fade-in (corte duro intencional).
    pub fade_frames: usize,
    /// Tamano acotado del scratch de descarte de muestras antiguas en `SPSC_in`.
    pub discard_chunk_frames: usize,
    /// Presupuesto opcional por bloque en microsegundos para telemetria externa.
    pub block_budget_us: u64,
}

impl ProcessingPipelineConfig {
    pub fn balanced(
        sample_rate_in: u32,
        sample_rate_out: u32,
        channels: usize,
        output_chunk_frames: usize,
        prefill_frames: usize,
    ) -> Self {
        Self {
            sample_rate_in,
            sample_rate_out,
            channels,
            output_chunk_frames,
            prefill_frames,
            fade_frames: DEFAULT_DISCONTINUITY_FADE_FRAMES,
            discard_chunk_frames: DEFAULT_DISCARD_CHUNK_FRAMES,
            block_budget_us: 0,
        }
    }
}

/// Causa exacta por la que [`ProcessingPipeline::process_block`] devolvio
/// [`ProcessBlockOutcome::DiscontinuityPending`].
///
/// Permite que el worker distinga entre una espera irrecuperable cuando la captura ya
/// termino (`WaitingForInput`) y esperas recuperables al drenar la salida
/// (`WaitingForOutputSpace` y `WaitingForOutputMarkerSlot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscontinuityWaitReason {
    /// Causa A: `SPSC_in` aun no contiene `delta` frames hasta la frontera pendiente.
    ///
    /// Si la captura ya esta en estado terminal (`Stopped`, `Disconnected` o `Faulted`),
    /// no llegaran mas frames de entrada y la espera es irrecuperable.
    WaitingForInput,
    /// Causa B: `SPSC_out` no tiene espacio suficiente para el fade-out (`tail_len`).
    ///
    /// En esta ruta tambien se incrementa `output_full_events` en la telemetria del pipeline.
    WaitingForOutputSpace,
    /// Causa C: `SPSC_out_markers` no tiene un slot libre para la frontera de salida.
    WaitingForOutputMarkerSlot,
}

/// Resultado explicito de una invocacion a [`ProcessingPipeline::process_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessBlockOutcome {
    /// Se proceso un bloque `Running`. `emitted_frames` puede ser `< output_chunk_frames`
    /// durante el llenado inicial de `tail_buf` (si `fade_frames > output_chunk_frames`).
    Processed {
        consumed_frames: usize,
        emitted_frames: usize,
    },
    /// En `Prefilling` o `Rebuffering`, esperando `target_frames` continuos en `SPSC_in`.
    Prefilling {
        available_frames: usize,
        target_frames: usize,
    },
    /// Sin suficientes frames para ejecutar `rubato::SincFixedOut`; no se consumio nada.
    InsufficientInput {
        needed_frames: usize,
        available_frames: usize,
    },
    /// `SPSC_out` sin espacio para `needed_frames`; no se consumio entrada ni se altero estado.
    OutputFull {
        needed_frames: usize,
        free_frames: usize,
    },
    /// Discontinuidad pendiente esperando entrada hasta la frontera o reserva en salida.
    DiscontinuityPending(DiscontinuityWaitReason),
    /// Discontinuidad procesada limpiamente.
    DiscontinuityHandled {
        discarded_frames: u64,
        new_input_epoch: u64,
        new_output_epoch: u64,
        emitted_fade_frames: usize,
        published_output_boundary: bool,
    },
    /// Estado terminal `Faulted`; no se procesa mas audio en esta instancia.
    Faulted(PipelineErrorCode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingDiscontinuity {
    boundary_frame_index: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollapsedBoundaries {
    last_epoch: u64,
    merged_flags: BoundaryFlags,
    discontinuity_count: u64,
    total_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollapseError {
    /// `peek()` devolvio `Some`, pero `pop()` devolvio `None` en un consumidor exclusivo.
    InconsistentQueue,
    /// Desbordamiento aritmetico contando marcadores retirados.
    CounterOverflow,
}

/// Retira en orden FIFO todas las marcas con `b.frame_index <= frame_index`.
///
/// - Cuenta cada marcador `SegmentBoundary` individual con `BOUNDARY_DISCONTINUITY`.
/// - No consume marcas futuras (`b.frame_index > frame_index`).
/// - Conserva el OR de todos los flags y el ultimo `epoch`.
/// - Usa `checked_add` en contadores.
/// - Corta inmediatamente sin bucle infinito si `peek()` es `Some` y `pop()` es `None`.
fn collapse_boundaries_up_to(
    consumer: &mut SegmentBoundaryConsumer,
    frame_index: u64,
) -> Result<Option<CollapsedBoundaries>, CollapseError> {
    let mut last_epoch = None;
    let mut merged_flags = BoundaryFlags::NONE;
    let mut discontinuity_count = 0_u64;
    let mut total_count = 0_u64;

    while let Some(b) = consumer.peek() {
        if b.frame_index <= frame_index {
            let Some(popped) = consumer.pop() else {
                return Err(CollapseError::InconsistentQueue);
            };
            last_epoch = Some(popped.epoch);
            merged_flags.merge(popped.flags);
            total_count = total_count
                .checked_add(1)
                .ok_or(CollapseError::CounterOverflow)?;
            if popped.flags.contains(BoundaryFlags::DISCONTINUITY) {
                discontinuity_count = discontinuity_count
                    .checked_add(1)
                    .ok_or(CollapseError::CounterOverflow)?;
            }
        } else {
            break;
        }
    }

    Ok(last_epoch.map(|epoch| CollapsedBoundaries {
        last_epoch: epoch,
        merged_flags,
        discontinuity_count,
        total_count,
    }))
}

/// Pipeline lock-free de procesamiento de audio en tiempo real.
pub struct ProcessingPipeline {
    config: ProcessingPipelineConfig,
    in_consumer: AudioRingConsumer,
    in_marker_consumer: SegmentBoundaryConsumer,
    capture_telemetry: Arc<AtomicCaptureTelemetry>,
    asrc: AdaptiveResampler,
    drift: ClockDriftController,
    dsp: DspEngine,
    param_reader: ParamReader,
    out_producer: AudioRingProducer,
    out_marker_producer: crate::realtime::segment::SegmentBoundaryProducer,
    telemetry: ProcessorTelemetryWriter,
    // Buffers preasignados (cero allocs en estado estacionario).
    asrc_out_buf: Vec<f32>,
    dsp_out_buf: Vec<f32>,
    discard_scratch: Vec<f32>,
    tail_buf: Vec<f32>,
    tail_head: usize,
    tail_len: usize,
    emit_buf: Vec<f32>,
    fade_out_lut: Vec<f32>,
    fade_in_lut: Vec<f32>,
    // Estado y contadores con aritmetica comprobada.
    state: PipelineState,
    last_error: PipelineErrorCode,
    frames_consumed_total: u64,
    asrc_consumed_total: u64,
    frames_discarded_total: u64,
    frames_written_out_total: u64,
    dsp_emitted_frames_total: u64,
    fade_out_frames_total: u64,
    discontinuity_events_total: u64,
    discontinuity_resets_total: u64,
    markers_collapsed_total: u64,
    input_epoch: u64,
    output_epoch: u64,
    has_emitted_audio_in_current_epoch: bool,
    pending_discontinuity: Option<PendingDiscontinuity>,
    pending_fade_in: bool,
    fade_in_cursor: usize,
}

impl ProcessingPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ProcessingPipelineConfig,
        in_consumer: AudioRingConsumer,
        in_marker_consumer: SegmentBoundaryConsumer,
        capture_telemetry: Arc<AtomicCaptureTelemetry>,
        asrc: AdaptiveResampler,
        drift: ClockDriftController,
        dsp: DspEngine,
        param_reader: ParamReader,
        out_producer: AudioRingProducer,
        out_marker_producer: crate::realtime::segment::SegmentBoundaryProducer,
        telemetry: ProcessorTelemetryWriter,
    ) -> Result<Self, PipelineBuildError> {
        if !(8_000..=384_000).contains(&config.sample_rate_in)
            || !(8_000..=384_000).contains(&config.sample_rate_out)
        {
            return Err(PipelineBuildError::InvalidSampleRate {
                input_hz: config.sample_rate_in,
                output_hz: config.sample_rate_out,
            });
        }
        let ch = config.channels;
        if ch == 0 || ch > MAX_ASRC_CHANNELS {
            return Err(PipelineBuildError::InvalidChannels(ch));
        }
        if in_consumer.metrics().channels() != ch {
            return Err(PipelineBuildError::ChannelMismatch {
                component: "in_consumer",
                expected: ch,
                actual: in_consumer.metrics().channels(),
            });
        }
        if asrc.channels() != ch {
            return Err(PipelineBuildError::ChannelMismatch {
                component: "asrc",
                expected: ch,
                actual: asrc.channels(),
            });
        }
        if dsp.channels() != ch {
            return Err(PipelineBuildError::ChannelMismatch {
                component: "dsp",
                expected: ch,
                actual: dsp.channels(),
            });
        }
        if out_producer.metrics().channels() != ch {
            return Err(PipelineBuildError::ChannelMismatch {
                component: "out_producer",
                expected: ch,
                actual: out_producer.metrics().channels(),
            });
        }
        if dsp.sample_rate() != config.sample_rate_out {
            return Err(PipelineBuildError::SampleRateMismatch {
                component: "dsp",
                expected: config.sample_rate_out,
                actual: dsp.sample_rate(),
            });
        }
        if config.output_chunk_frames == 0
            || asrc.output_chunk_frames() != config.output_chunk_frames
        {
            return Err(PipelineBuildError::InvalidOutputChunkFrames {
                config: config.output_chunk_frames,
                asrc: asrc.output_chunk_frames(),
            });
        }
        let in_cap = in_consumer.capacity_frames();
        if config.prefill_frames == 0 || config.prefill_frames > in_cap {
            return Err(PipelineBuildError::InvalidPrefillFrames {
                prefill: config.prefill_frames,
                in_cap,
            });
        }
        let min_in_cap = config.prefill_frames.max(asrc.input_frames_max());
        if in_cap < min_in_cap {
            return Err(PipelineBuildError::InputBufferTooSmall {
                actual: in_cap,
                min_required: min_in_cap,
            });
        }
        let out_cap = out_producer.metrics().capacity_frames();
        let min_out_cap = config.output_chunk_frames.max(config.fade_frames);
        if out_cap < min_out_cap {
            return Err(PipelineBuildError::OutputBufferTooSmall {
                actual: out_cap,
                min_required: min_out_cap,
            });
        }
        if out_marker_producer.capacity() == 0 {
            return Err(PipelineBuildError::OutputMarkerQueueTooSmall { actual: 0 });
        }
        if config.discard_chunk_frames == 0 {
            return Err(PipelineBuildError::InvalidDiscardChunkFrames);
        }

        let chunk_samples = config
            .output_chunk_frames
            .checked_mul(ch)
            .ok_or(PipelineBuildError::BufferSizeOverflow)?;
        let discard_samples = config
            .discard_chunk_frames
            .checked_mul(ch)
            .ok_or(PipelineBuildError::BufferSizeOverflow)?;
        let tail_samples = config
            .fade_frames
            .checked_mul(ch)
            .ok_or(PipelineBuildError::BufferSizeOverflow)?;
        let emit_samples = min_out_cap
            .checked_mul(ch)
            .ok_or(PipelineBuildError::BufferSizeOverflow)?;

        let (fade_out_lut, fade_in_lut) = build_fade_luts(config.fade_frames);

        Ok(Self {
            config,
            in_consumer,
            in_marker_consumer,
            capture_telemetry,
            asrc,
            drift,
            dsp,
            param_reader,
            out_producer,
            out_marker_producer,
            telemetry,
            asrc_out_buf: vec![0.0_f32; chunk_samples],
            dsp_out_buf: vec![0.0_f32; chunk_samples],
            discard_scratch: vec![0.0_f32; discard_samples],
            tail_buf: vec![0.0_f32; tail_samples],
            tail_head: 0,
            tail_len: 0,
            emit_buf: vec![0.0_f32; emit_samples],
            fade_out_lut,
            fade_in_lut,
            state: PipelineState::Prefilling,
            last_error: PipelineErrorCode::None,
            frames_consumed_total: 0,
            asrc_consumed_total: 0,
            frames_discarded_total: 0,
            frames_written_out_total: 0,
            dsp_emitted_frames_total: 0,
            fade_out_frames_total: 0,
            discontinuity_events_total: 0,
            discontinuity_resets_total: 0,
            markers_collapsed_total: 0,
            input_epoch: 0,
            output_epoch: 0,
            has_emitted_audio_in_current_epoch: false,
            pending_discontinuity: None,
            pending_fade_in: false,
            fade_in_cursor: 0,
        })
    }

    pub fn config(&self) -> ProcessingPipelineConfig {
        self.config
    }

    pub fn state(&self) -> PipelineState {
        self.state
    }

    pub fn last_error(&self) -> PipelineErrorCode {
        self.last_error
    }

    pub fn frames_consumed_total(&self) -> u64 {
        self.frames_consumed_total
    }

    pub fn asrc_consumed_total(&self) -> u64 {
        self.asrc_consumed_total
    }

    pub fn frames_discarded_total(&self) -> u64 {
        self.frames_discarded_total
    }

    pub fn frames_written_out_total(&self) -> u64 {
        self.frames_written_out_total
    }

    pub fn dsp_emitted_frames_total(&self) -> u64 {
        self.dsp_emitted_frames_total
    }

    pub fn fade_out_frames_total(&self) -> u64 {
        self.fade_out_frames_total
    }

    pub fn discontinuity_events_total(&self) -> u64 {
        self.discontinuity_events_total
    }

    pub fn discontinuity_resets_total(&self) -> u64 {
        self.discontinuity_resets_total
    }

    pub fn markers_collapsed_total(&self) -> u64 {
        self.markers_collapsed_total
    }

    pub fn input_epoch(&self) -> u64 {
        self.input_epoch
    }

    pub fn output_epoch(&self) -> u64 {
        self.output_epoch
    }

    pub fn tail_len(&self) -> usize {
        self.tail_len
    }

    /// Snapshot puntual de frames disponibles en `SPSC_in` (util para diagnostico de cierre).
    #[inline]
    pub fn in_available_frames(&self) -> usize {
        self.in_consumer.available_frames()
    }

    /// Referencia compartida al `AtomicCaptureTelemetry` asociado a este pipeline.
    #[inline]
    pub fn capture_telemetry(&self) -> &Arc<AtomicCaptureTelemetry> {
        &self.capture_telemetry
    }

    pub fn fixed_lookahead_frames(&self) -> usize {
        self.dsp.fixed_lookahead_frames()
    }

    pub fn added_fade_latency_frames(&self) -> usize {
        self.config.fade_frames
    }

    pub fn is_bypassed(&self) -> bool {
        self.dsp.is_bypassed()
    }

    pub fn active_band_kind(&self, index: usize) -> Option<artisdash_dsp::FilterKind> {
        self.dsp.band(index).map(|b| b.active_kind())
    }

    pub fn record_block_timing_us(&mut self, elapsed_us: u64) {
        self.telemetry
            .record_timing_us(elapsed_us, self.config.block_budget_us);
    }

    /// Ejecuta un paso no bloqueante y libre de asignaciones en estado estacionario.
    pub fn process_block(&mut self) -> ProcessBlockOutcome {
        if self.state == PipelineState::Faulted {
            return ProcessBlockOutcome::Faulted(self.last_error);
        }

        // 1. Fotografia C1 de entrada (Acquire) y comprobaciones fail-closed C2.
        let c1_available = self.in_consumer.available_frames();
        if self.capture_telemetry.marker_overruns() > 0 {
            return self.fault(PipelineErrorCode::InputMarkerOverrun);
        }
        if self.capture_telemetry.index_overflows() > 0 {
            return self.fault(PipelineErrorCode::IndexOverflow);
        }

        // 2. Si ya hay una discontinuidad pendiente, priorizar su cierre.
        if let Some(pending) = self.pending_discontinuity {
            return self.finish_pending_discontinuity(pending.boundary_frame_index, c1_available);
        }

        // 3. Consultar proxima frontera sin retirarla (`peek`).
        let next_marker = self.in_marker_consumer.peek();

        // 4. Fronteras ya alcanzadas o anteriores (`frame_index <= frames_consumed_total`).
        if let Some(b) = next_marker {
            if b.frame_index <= self.frames_consumed_total {
                if self.has_emitted_audio_in_current_epoch {
                    self.pending_discontinuity = Some(PendingDiscontinuity {
                        boundary_frame_index: b.frame_index,
                    });
                    if !self.set_state(PipelineState::DiscontinuityPending) {
                        return ProcessBlockOutcome::Faulted(self.last_error);
                    }
                    return self.finish_pending_discontinuity(b.frame_index, c1_available);
                }
                return self.handle_empty_epoch_discontinuity(b.frame_index, c1_available);
            }
        }

        // 5. Recortar estrictamente la disponibilidad a la proxima frontera futura.
        let (effective_limit, future_delta) = match next_marker {
            Some(b) => {
                let delta = b.frame_index.saturating_sub(self.frames_consumed_total);
                let delta_usize = usize::try_from(delta).unwrap_or(usize::MAX);
                (c1_available.min(delta_usize), Some((b.frame_index, delta)))
            }
            None => (c1_available, None),
        };

        // 6. Prefilling / Rebuffering.
        if self.state == PipelineState::Prefilling || self.state == PipelineState::Rebuffering {
            if let Some((boundary_idx, delta)) = future_delta {
                let prefill_u64 = u64::try_from(self.config.prefill_frames).unwrap_or(u64::MAX);
                if delta < prefill_u64 {
                    if self.has_emitted_audio_in_current_epoch {
                        self.pending_discontinuity = Some(PendingDiscontinuity {
                            boundary_frame_index: boundary_idx,
                        });
                        if !self.set_state(PipelineState::DiscontinuityPending) {
                            return ProcessBlockOutcome::Faulted(self.last_error);
                        }
                        return self.finish_pending_discontinuity(boundary_idx, c1_available);
                    }
                    return self.handle_empty_epoch_discontinuity(boundary_idx, c1_available);
                }
            }

            if effective_limit < self.config.prefill_frames {
                return ProcessBlockOutcome::Prefilling {
                    available_frames: effective_limit,
                    target_frames: self.config.prefill_frames,
                };
            }

            if !self.set_state(PipelineState::Running) {
                return ProcessBlockOutcome::Faulted(self.last_error);
            }
        }

        // 6b. Si una frontera futura deja menos frames que `input_frames_next()`, no es posible
        // ejecutar otro bloque `Running`: entrar en discontinuidad antes de exigir `to_emit`.
        if let Some((boundary_idx, delta)) = future_delta {
            let needed_u64 = u64::try_from(self.asrc.input_frames_next()).unwrap_or(u64::MAX);
            if delta < needed_u64 {
                if self.has_emitted_audio_in_current_epoch {
                    self.pending_discontinuity = Some(PendingDiscontinuity {
                        boundary_frame_index: boundary_idx,
                    });
                    if !self.set_state(PipelineState::DiscontinuityPending) {
                        return ProcessBlockOutcome::Faulted(self.last_error);
                    }
                    return self.finish_pending_discontinuity(boundary_idx, c1_available);
                }
                return self.handle_empty_epoch_discontinuity(boundary_idx, c1_available);
            }
        }

        // 7. Reserva de espacio en SPSC_out ANTES de consumir entrada.
        let total_staged = match self.tail_len.checked_add(self.config.output_chunk_frames) {
            Some(v) => v,
            None => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        let to_emit = total_staged.saturating_sub(self.config.fade_frames);
        let out_free = self.out_producer.free_frames();
        if out_free < to_emit {
            self.telemetry.record_output_full();
            return ProcessBlockOutcome::OutputFull {
                needed_frames: to_emit,
                free_frames: out_free,
            };
        }

        // 8. Leer parametros DSP desde Triple Buffer (sin modificar ASRC).
        if let Some(params) = self.param_reader.try_read() {
            let lookahead_changed = self.dsp.set_params_rt(params);
            self.telemetry.set_bypassed(self.dsp.is_bypassed());
            if lookahead_changed {
                self.telemetry.set_lookahead_change_pending(true);
            }
        }

        // 9. ASRC acotado estrictamente a `effective_limit`.
        let consumed = match self.asrc.try_process_from_ring_bounded(
            &mut self.in_consumer,
            &mut self.asrc_out_buf,
            effective_limit,
        ) {
            Ok(AsrcProcessStatus::Processed { consumed, written }) => {
                if written != self.config.output_chunk_frames {
                    return self.fault(PipelineErrorCode::OutputChunkMismatch);
                }
                consumed
            }
            Ok(AsrcProcessStatus::InsufficientInput { needed, available }) => {
                if let Some((boundary_idx, delta)) = future_delta {
                    let needed_u64 = u64::try_from(needed).unwrap_or(u64::MAX);
                    if delta < needed_u64 {
                        if self.has_emitted_audio_in_current_epoch {
                            self.pending_discontinuity = Some(PendingDiscontinuity {
                                boundary_frame_index: boundary_idx,
                            });
                            if !self.set_state(PipelineState::DiscontinuityPending) {
                                return ProcessBlockOutcome::Faulted(self.last_error);
                            }
                            return self.finish_pending_discontinuity(boundary_idx, c1_available);
                        }
                        return self.handle_empty_epoch_discontinuity(boundary_idx, c1_available);
                    }
                }
                self.telemetry.record_insufficient_input();
                return ProcessBlockOutcome::InsufficientInput {
                    needed_frames: needed,
                    available_frames: available,
                };
            }
            Err(_) => return self.fault(PipelineErrorCode::Asrc),
        };

        let consumed_u64 = match u64::try_from(consumed) {
            Ok(v) => v,
            Err(_) => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        let next_consumed = match self.frames_consumed_total.checked_add(consumed_u64) {
            Some(v) => v,
            None => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        let next_asrc_consumed = match self.asrc_consumed_total.checked_add(consumed_u64) {
            Some(v) => v,
            None => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        self.frames_consumed_total = next_consumed;
        self.asrc_consumed_total = next_asrc_consumed;

        // 10. Controlador PI post-consumo (se aplica al bloque siguiente).
        let occ_in_after = self.in_consumer.available_frames();
        let cap_in = self.in_consumer.capacity_frames();
        let dt_s =
            (self.config.output_chunk_frames as f64) / f64::from(self.config.sample_rate_out);
        let drift_step = self.drift.update(
            occ_in_after,
            cap_in,
            f64::from(self.config.sample_rate_in),
            self.asrc.nominal_ratio(),
            dt_s,
        );
        if self
            .asrc
            .set_drift_correction(drift_step.correction_rel)
            .is_err()
        {
            return self.fault(PipelineErrorCode::Drift);
        }

        // 11. DSP realtime + fade-in si inicia una nueva epoca.
        let report = match self
            .dsp
            .process_interleaved_rt(&self.asrc_out_buf, &mut self.dsp_out_buf)
        {
            Ok(r) => r,
            Err(_) => return self.fault(PipelineErrorCode::Dsp),
        };
        if self.pending_fade_in {
            self.apply_fade_in_to_dsp_out();
        }

        // 12. Retener `fade_frames` reales en `tail_buf` y emitir solo `to_emit` frames.
        let emitted = match self.stage_and_emit(to_emit) {
            Ok(n) => n,
            Err(code) => return self.fault(code),
        };
        if emitted > 0 {
            self.has_emitted_audio_in_current_epoch = true;
        }

        // 13. Telemetria del bloque (contadores separados sin doble conteo).
        //
        // Semantica explicita cuando `tail_buf` esta activo (`fade_frames > 0`):
        // - Las metricas de nivel/dinamica (`report`: picos, RMS, GR, clipping, no finitos)
        //   corresponden al bloque DSP recien procesado en `dsp_out_buf` (`output_chunk_frames`
        //   frames, medidos ANTES de `apply_fade_in_to_dsp_out()`), lo que incluye los
        //   `fade_frames` que quedan retenidos internamente en `tail_buf`.
        // - `frames_produced` reporta `emitted_u64` (los `to_emit` frames efectivamente
        //   publicados en `SPSC_out` durante este bloque `Running`, que pueden ser menores que
        //   `output_chunk_frames` durante el llenado inicial de `tail_buf`).
        // - Los `tail_len` frames retenidos en `tail_buf` aun no figuran en `frames_produced`
        //   ni en `frames_written_out_total` hasta que se emiten en bloques posteriores o como
        //   fade-out al cerrar una discontinuidad.
        let emitted_u64 = match u64::try_from(emitted) {
            Ok(v) => v,
            Err(_) => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        let in_occ_ratio = if cap_in > 0 {
            (occ_in_after as f64) / (cap_in as f64)
        } else {
            0.0
        };
        let out_cap = self.out_producer.metrics().capacity_frames();
        let out_free_after = self.out_producer.free_frames();
        let out_occ_ratio = if out_cap > 0 {
            (out_cap.saturating_sub(out_free_after) as f64) / (out_cap as f64)
        } else {
            0.0
        };
        self.telemetry.record_block(&ProcessorBlockSample {
            frames_consumed: consumed_u64,
            frames_produced: emitted_u64,
            in_occupancy_ratio: in_occ_ratio,
            out_occupancy_ratio: out_occ_ratio,
            pi_correction_ppm: drift_step.correction_ppm,
            in_sample_peak_lin: report.input.sample_peak_lin,
            in_rms_lin: report.input.rms_lin,
            out_sample_peak_lin: report.output.sample_peak_lin,
            out_true_peak_lin: report.output.true_peak_lin,
            out_rms_lin: report.output.rms_lin,
            last_gain_reduction_db: report.last_gain_reduction_db,
            last_block_max_gain_reduction_db: report.max_gain_reduction_db,
            clipping_samples: report.output.clipping_samples,
            non_finite_samples: report
                .input
                .non_finite_samples
                .saturating_add(report.output.non_finite_samples),
        });

        ProcessBlockOutcome::Processed {
            consumed_frames: consumed,
            emitted_frames: emitted,
        }
    }

    fn handle_empty_epoch_discontinuity(
        &mut self,
        boundary_frame_index: u64,
        c1_available: usize,
    ) -> ProcessBlockOutcome {
        let delta = boundary_frame_index.saturating_sub(self.frames_consumed_total);
        let delta_usize = match usize::try_from(delta) {
            Ok(v) => v,
            Err(_) => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        if c1_available < delta_usize {
            // Mantener coherencia entre retorno, estado interno y telemetria sin retirar
            // marcadores, sin descartar frames y sin incrementar contadores.
            self.pending_discontinuity = Some(PendingDiscontinuity {
                boundary_frame_index,
            });
            if self.state != PipelineState::DiscontinuityPending
                && !self.set_state(PipelineState::DiscontinuityPending)
            {
                return ProcessBlockOutcome::Faulted(self.last_error);
            }
            return ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForInput,
            );
        }

        let discarded = match self.discard_input_frames(delta_usize) {
            Ok(n) => n,
            Err(code) => return self.fault(code),
        };

        let collapsed = match collapse_boundaries_up_to(
            &mut self.in_marker_consumer,
            self.frames_consumed_total,
        ) {
            Ok(Some(c)) => c,
            Ok(None) => {
                // No deberia ocurrir porque `peek()` devolvio `Some` antes de descartar.
                return self.fault(PipelineErrorCode::InputMarkerInconsistent);
            }
            Err(CollapseError::InconsistentQueue) => {
                return self.fault(PipelineErrorCode::InputMarkerInconsistent);
            }
            Err(CollapseError::CounterOverflow) => {
                return self.fault(PipelineErrorCode::IndexOverflow);
            }
        };

        if let Err(code) = self.record_collapsed_markers(&collapsed) {
            return self.fault(code);
        }

        // Si se habia retenido una cola parcial en `tail_buf` sin llegar a emitir nada,
        // descartarla en memoria sin publicar fade-out ni frontera de salida vacia.
        // Si ASRC/DSP ya habian procesado bloques hacia `tail_buf`, ejecutar reset efectivo
        // para no contaminar la nueva epoca con estado residual.
        let had_staged_audio = self.tail_len > 0;
        self.tail_head = 0;
        self.tail_len = 0;
        self.pending_discontinuity = None;
        if had_staged_audio {
            self.asrc.reset();
            self.drift.reset();
            self.dsp.reset();
            self.discontinuity_resets_total = match self.discontinuity_resets_total.checked_add(1) {
                Some(v) => v,
                None => return self.fault(PipelineErrorCode::IndexOverflow),
            };
            self.telemetry.record_discontinuity_reset();
            self.pending_fade_in = self.config.fade_frames > 0;
            self.fade_in_cursor = 0;
            if !self.set_state(PipelineState::Rebuffering) {
                return ProcessBlockOutcome::Faulted(self.last_error);
            }
        } else if self.state == PipelineState::DiscontinuityPending {
            let return_state = if self.output_epoch == 0 && self.discontinuity_resets_total == 0 {
                PipelineState::Prefilling
            } else {
                PipelineState::Rebuffering
            };
            if !self.set_state(return_state) {
                return ProcessBlockOutcome::Faulted(self.last_error);
            }
        }

        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames: discarded,
            new_input_epoch: self.input_epoch,
            new_output_epoch: self.output_epoch,
            emitted_fade_frames: 0,
            published_output_boundary: false,
        }
    }

    fn finish_pending_discontinuity(
        &mut self,
        boundary_frame_index: u64,
        c1_available: usize,
    ) -> ProcessBlockOutcome {
        let delta = boundary_frame_index.saturating_sub(self.frames_consumed_total);
        let delta_usize = match usize::try_from(delta) {
            Ok(v) => v,
            Err(_) => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        if c1_available < delta_usize {
            // Mantener coherencia entre retorno, estado interno y telemetria sin retirar
            // marcadores, sin descartar frames y sin incrementar contadores.
            self.pending_discontinuity = Some(PendingDiscontinuity {
                boundary_frame_index,
            });
            if self.state != PipelineState::DiscontinuityPending
                && !self.set_state(PipelineState::DiscontinuityPending)
            {
                return ProcessBlockOutcome::Faulted(self.last_error);
            }
            return ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForInput,
            );
        }

        if !self.has_emitted_audio_in_current_epoch {
            return self.handle_empty_epoch_discontinuity(boundary_frame_index, c1_available);
        }

        let required_out_frames = self.tail_len;
        let out_free = self.out_producer.free_frames();
        if out_free < required_out_frames {
            self.telemetry.record_output_full();
            return ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForOutputSpace,
            );
        }
        if self.out_marker_producer.free_slots() < 1 {
            return ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForOutputMarkerSlot,
            );
        }

        // Todas las reservas estan garantizadas antes de descartar SPSC_in o retirar marcas.
        let discarded = match self.discard_input_frames(delta_usize) {
            Ok(n) => n,
            Err(code) => return self.fault(code),
        };

        let collapsed = match collapse_boundaries_up_to(
            &mut self.in_marker_consumer,
            self.frames_consumed_total,
        ) {
            Ok(Some(c)) => c,
            Ok(None) => return self.fault(PipelineErrorCode::InputMarkerInconsistent),
            Err(CollapseError::InconsistentQueue) => {
                return self.fault(PipelineErrorCode::InputMarkerInconsistent);
            }
            Err(CollapseError::CounterOverflow) => {
                return self.fault(PipelineErrorCode::IndexOverflow);
            }
        };

        if let Err(code) = self.record_collapsed_markers(&collapsed) {
            return self.fault(code);
        }

        // Fade-out con las muestras reales y consecutivas retenidas en `tail_buf`.
        let emitted_fade_frames = match self.emit_real_tail_fade_out() {
            Ok(n) => n,
            Err(code) => return self.fault(code),
        };

        // Publicar frontera de salida (`P1` antes de cualquier audio `P2` de la nueva epoca).
        let next_out_epoch = match self.output_epoch.checked_add(1) {
            Some(v) => v,
            None => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        let out_boundary = SegmentBoundary::new(
            self.frames_written_out_total,
            next_out_epoch,
            collapsed.merged_flags,
        );
        if self.out_marker_producer.push(out_boundary).is_err() {
            return self.fault(PipelineErrorCode::MarkerQueueFull);
        }
        self.output_epoch = next_out_epoch;
        self.telemetry.set_output_epoch(next_out_epoch);

        // Reinicio efectivo de ASRC, PI y DSP (sin resets redundantes).
        self.asrc.reset();
        self.drift.reset();
        self.dsp.reset();
        self.discontinuity_resets_total = match self.discontinuity_resets_total.checked_add(1) {
            Some(v) => v,
            None => return self.fault(PipelineErrorCode::IndexOverflow),
        };
        self.telemetry.record_discontinuity_reset();

        self.has_emitted_audio_in_current_epoch = false;
        self.pending_discontinuity = None;
        self.pending_fade_in = self.config.fade_frames > 0;
        self.fade_in_cursor = 0;

        if !self.set_state(PipelineState::Rebuffering) {
            return ProcessBlockOutcome::Faulted(self.last_error);
        }

        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames: discarded,
            new_input_epoch: self.input_epoch,
            new_output_epoch: self.output_epoch,
            emitted_fade_frames,
            published_output_boundary: true,
        }
    }

    fn record_collapsed_markers(
        &mut self,
        collapsed: &CollapsedBoundaries,
    ) -> Result<(), PipelineErrorCode> {
        if collapsed.last_epoch < self.input_epoch {
            return Err(PipelineErrorCode::InputEpochRegression);
        }
        let next_markers = self
            .markers_collapsed_total
            .checked_add(collapsed.total_count)
            .ok_or(PipelineErrorCode::IndexOverflow)?;
        let next_discontinuities = self
            .discontinuity_events_total
            .checked_add(collapsed.discontinuity_count)
            .ok_or(PipelineErrorCode::IndexOverflow)?;

        self.input_epoch = collapsed.last_epoch;
        self.markers_collapsed_total = next_markers;
        self.discontinuity_events_total = next_discontinuities;
        for _ in 0..collapsed.discontinuity_count {
            self.telemetry.record_discontinuity_event();
        }
        Ok(())
    }

    fn discard_input_frames(&mut self, mut remaining: usize) -> Result<u64, PipelineErrorCode> {
        let ch = self.config.channels;
        let max_chunk = self.config.discard_chunk_frames;
        let mut discarded_total = 0_u64;

        while remaining > 0 {
            let step = remaining.min(max_chunk);
            let samples = step
                .checked_mul(ch)
                .ok_or(PipelineErrorCode::IndexOverflow)?;
            match self
                .in_consumer
                .pop_frames_exact(&mut self.discard_scratch[..samples])
            {
                Ok(read) if read == step => {
                    let read_u64 =
                        u64::try_from(read).map_err(|_| PipelineErrorCode::IndexOverflow)?;
                    let next_consumed = self
                        .frames_consumed_total
                        .checked_add(read_u64)
                        .ok_or(PipelineErrorCode::IndexOverflow)?;
                    let next_discarded_global = self
                        .frames_discarded_total
                        .checked_add(read_u64)
                        .ok_or(PipelineErrorCode::IndexOverflow)?;
                    discarded_total = discarded_total
                        .checked_add(read_u64)
                        .ok_or(PipelineErrorCode::IndexOverflow)?;
                    self.frames_consumed_total = next_consumed;
                    self.frames_discarded_total = next_discarded_global;
                    self.telemetry
                        .record_frames_discarded_on_discontinuity(read_u64);
                    remaining -= read;
                }
                Ok(_) | Err(ExactPopError::InsufficientFrames { .. }) => {
                    return Err(PipelineErrorCode::InputDiscardFailed);
                }
                Err(ExactPopError::InvalidLayout { .. }) => {
                    return Err(PipelineErrorCode::InputDiscardFailed);
                }
            }
        }
        Ok(discarded_total)
    }

    fn apply_fade_in_to_dsp_out(&mut self) {
        let ch = self.config.channels;
        let fade_len = self.fade_in_lut.len();
        let frames = self.config.output_chunk_frames;
        for f in 0..frames {
            if self.fade_in_cursor >= fade_len {
                self.pending_fade_in = false;
                break;
            }
            let g = self.fade_in_lut[self.fade_in_cursor];
            let base = f * ch;
            for c in 0..ch {
                self.dsp_out_buf[base + c] *= g;
            }
            self.fade_in_cursor += 1;
        }
        if self.fade_in_cursor >= fade_len {
            self.pending_fade_in = false;
        }
    }

    fn stage_and_emit(&mut self, to_emit: usize) -> Result<usize, PipelineErrorCode> {
        let ch = self.config.channels;
        let fade_cap = self.config.fade_frames;
        let dsp_frames = self.config.output_chunk_frames;

        let emit_from_tail = to_emit.min(self.tail_len);
        let emit_from_dsp = to_emit - emit_from_tail;

        // 1. Mover frames mas antiguos de `tail_buf` hacia `emit_buf`.
        if emit_from_tail > 0 {
            for i in 0..emit_from_tail {
                let src_frame = (self.tail_head + i) % fade_cap;
                let src_base = src_frame * ch;
                let dst_base = i * ch;
                self.emit_buf[dst_base..dst_base + ch]
                    .copy_from_slice(&self.tail_buf[src_base..src_base + ch]);
            }
            self.tail_head = (self.tail_head + emit_from_tail) % fade_cap;
            self.tail_len -= emit_from_tail;
        }

        // 2. Completar `emit_buf` con el prefijo de `dsp_out_buf`.
        if emit_from_dsp > 0 {
            let dst_start = emit_from_tail * ch;
            let src_len = emit_from_dsp * ch;
            self.emit_buf[dst_start..dst_start + src_len]
                .copy_from_slice(&self.dsp_out_buf[..src_len]);
        }

        // 3. Publicar en `SPSC_out` (todo o fallo).
        if to_emit > 0 {
            let n_samples = to_emit
                .checked_mul(ch)
                .ok_or(PipelineErrorCode::IndexOverflow)?;
            let pushed = self.out_producer.push_frames(&self.emit_buf[..n_samples]);
            if pushed != to_emit {
                return Err(PipelineErrorCode::IncompleteOutputWrite);
            }
            let pushed_u64 = u64::try_from(pushed).map_err(|_| PipelineErrorCode::IndexOverflow)?;
            let next_written = self
                .frames_written_out_total
                .checked_add(pushed_u64)
                .ok_or(PipelineErrorCode::IndexOverflow)?;
            let next_dsp_emitted = self
                .dsp_emitted_frames_total
                .checked_add(pushed_u64)
                .ok_or(PipelineErrorCode::IndexOverflow)?;
            self.frames_written_out_total = next_written;
            self.dsp_emitted_frames_total = next_dsp_emitted;
        }

        // 4. Anexar los frames restantes de `dsp_out_buf` a `tail_buf`.
        if fade_cap > 0 {
            let keep_from_dsp = dsp_frames - emit_from_dsp;
            for i in 0..keep_from_dsp {
                let dst_frame = (self.tail_head + self.tail_len) % fade_cap;
                let dst_base = dst_frame * ch;
                let src_base = (emit_from_dsp + i) * ch;
                self.tail_buf[dst_base..dst_base + ch]
                    .copy_from_slice(&self.dsp_out_buf[src_base..src_base + ch]);
                self.tail_len += 1;
            }
        }

        Ok(to_emit)
    }

    fn emit_real_tail_fade_out(&mut self) -> Result<usize, PipelineErrorCode> {
        let count = self.tail_len;
        if count == 0 {
            return Ok(0);
        }
        let ch = self.config.channels;
        let fade_cap = self.config.fade_frames;
        let lut_len = self.fade_out_lut.len();
        if count > lut_len || fade_cap == 0 {
            return Err(PipelineErrorCode::OutputChunkMismatch);
        }

        for i in 0..count {
            let src_frame = (self.tail_head + i) % fade_cap;
            let src_base = src_frame * ch;
            let dst_base = i * ch;
            let g = self.fade_out_lut[i];
            for c in 0..ch {
                self.emit_buf[dst_base + c] = self.tail_buf[src_base + c] * g;
            }
        }

        let n_samples = count
            .checked_mul(ch)
            .ok_or(PipelineErrorCode::IndexOverflow)?;
        let pushed = self.out_producer.push_frames(&self.emit_buf[..n_samples]);
        if pushed != count {
            return Err(PipelineErrorCode::IncompleteOutputWrite);
        }

        let pushed_u64 = u64::try_from(pushed).map_err(|_| PipelineErrorCode::IndexOverflow)?;
        let next_written = self
            .frames_written_out_total
            .checked_add(pushed_u64)
            .ok_or(PipelineErrorCode::IndexOverflow)?;
        let next_fade = self
            .fade_out_frames_total
            .checked_add(pushed_u64)
            .ok_or(PipelineErrorCode::IndexOverflow)?;
        self.frames_written_out_total = next_written;
        self.fade_out_frames_total = next_fade;
        self.tail_head = 0;
        self.tail_len = 0;
        Ok(pushed)
    }

    fn set_state(&mut self, next: PipelineState) -> bool {
        if self.telemetry.set_state(next) {
            self.state = next;
            true
        } else {
            let _ = self.fault(PipelineErrorCode::InvalidStateTransition);
            false
        }
    }

    fn fault(&mut self, code: PipelineErrorCode) -> ProcessBlockOutcome {
        let safe_code = if code == PipelineErrorCode::None {
            PipelineErrorCode::InvalidStateTransition
        } else {
            code
        };
        if self.state != PipelineState::Faulted {
            let _ = self.telemetry.transition_to_faulted(safe_code);
            self.state = PipelineState::Faulted;
            self.last_error = safe_code;
        }
        ProcessBlockOutcome::Faulted(self.last_error)
    }
}

fn build_fade_luts(fade_frames: usize) -> (Vec<f32>, Vec<f32>) {
    if fade_frames == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut fade_out = vec![0.0_f32; fade_frames];
    let mut fade_in = vec![0.0_f32; fade_frames];
    let n = fade_frames as f64;
    for i in 0..fade_frames {
        let t = ((i + 1) as f64) / n;
        fade_out[i] = (0.5 * (1.0 + (PI * t).cos())) as f32;
        fade_in[i] = (0.5 * (1.0 - (PI * t).cos())) as f32;
    }
    // Garantizar extremos exactos sin residuo de coma flotante.
    fade_out[fade_frames - 1] = 0.0;
    fade_in[fade_frames - 1] = 1.0;
    (fade_out, fade_in)
}

#[cfg(test)]
mod tests {
    use super::{build_fade_luts, collapse_boundaries_up_to, DEFAULT_DISCONTINUITY_FADE_FRAMES};
    use crate::realtime::segment::{segment_boundary_channel, BoundaryFlags, SegmentBoundary};

    #[test]
    fn fade_luts_match_exact_endpoints_and_monotonicity() {
        let (fade_out, fade_in) = build_fade_luts(DEFAULT_DISCONTINUITY_FADE_FRAMES);
        assert_eq!(fade_out.len(), DEFAULT_DISCONTINUITY_FADE_FRAMES);
        assert_eq!(fade_in.len(), DEFAULT_DISCONTINUITY_FADE_FRAMES);
        assert_eq!(*fade_out.last().unwrap(), 0.0);
        assert_eq!(*fade_in.last().unwrap(), 1.0);
        assert!(fade_out[0] > 0.99 && fade_out[0] < 1.0);
        assert!(fade_in[0] > 0.0 && fade_in[0] < 0.01);
        for w in fade_out.windows(2) {
            assert!(w[1] <= w[0]);
        }
        for w in fade_in.windows(2) {
            assert!(w[1] >= w[0]);
        }
    }

    #[test]
    fn collapse_counts_individual_discontinuities_and_keeps_future_boundaries() {
        let (mut prod, mut cons) = segment_boundary_channel(8).unwrap();
        let b1 = SegmentBoundary::new(100, 1, BoundaryFlags::DISCONTINUITY);
        let b2 = SegmentBoundary::new(100, 2, BoundaryFlags::RECOVERY);
        let b3 = SegmentBoundary::new(
            100,
            3,
            BoundaryFlags::DISCONTINUITY.union(BoundaryFlags::REBUILD),
        );
        let b4 = SegmentBoundary::new(200, 4, BoundaryFlags::DISCONTINUITY);

        prod.push(b1).unwrap();
        prod.push(b2).unwrap();
        prod.push(b3).unwrap();
        prod.push(b4).unwrap();

        let collapsed = collapse_boundaries_up_to(&mut cons, 100).unwrap().unwrap();
        assert_eq!(collapsed.last_epoch, 3);
        assert_eq!(collapsed.total_count, 3);
        assert_eq!(collapsed.discontinuity_count, 2);
        assert!(collapsed
            .merged_flags
            .contains(BoundaryFlags::DISCONTINUITY));
        assert!(collapsed.merged_flags.contains(BoundaryFlags::RECOVERY));
        assert!(collapsed.merged_flags.contains(BoundaryFlags::REBUILD));
        assert_eq!(cons.peek(), Some(b4));
    }
}
