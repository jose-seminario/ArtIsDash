#![forbid(unsafe_code)]
//! Coordinador de sesion realtime de extremo a extremo (6D-2 / Paso 8):
//! `WASAPI Capture -> SPSC_in -> SegmentBoundaries -> ASRC -> PI -> DSP -> tail_buf -> SPSC_out`.
//!
//! # Arquitectura y propiedad
//!
//! - Reutiliza sin duplicar [`CaptureEngine`], [`ProcessingPipeline`],
//!   [`RealtimeProcessorEngine`], [`AdaptiveResampler`], [`ClockDriftController`] y
//!   [`DspEngine`].
//! - Crea **un unico** `Arc<EventHandle>` (`auto-reset`) y lo comparte entre
//!   `RealtimeProcessorEngine::start_with_event()` y `CaptureEngine::start_realtime()`.
//! - Arranca primero el worker procesador y despues el hilo de captura; si la captura
//!   falla al iniciar, detiene el worker limpiamente antes de devolver el error.
//! - Entrega un [`RealtimeOutputHandle`] independiente para que el consumidor drene
//!   `SPSC_out` y `SPSC_out_markers` sin compartir locks con captura ni procesador.
//! - **Sin WASAPI Render, sin reproduccion y sin escritura a disco.**
//!
//! # Cierre seguro e idempotente
//!
//! `stop(&mut self)` detiene y hace `join` primero de `CaptureEngine` (que publica
//! `CaptureState::Stopped` y senaliza `data_ready`), espera de forma acotada
//! (`worker_drain_timeout`) a que el worker drene y termine naturalmente, y por ultimo
//! invoca `worker.stop()` (idempotente, garantizando terminacion sin deadlock incluso
//! si `SPSC_out` permanecio lleno). `Drop` invoca `stop()`.

use crate::realtime::asrc::{AdaptiveResampler, AsrcConfig, AsrcError};
use crate::realtime::buffer::{
    audio_ring_buffer, AudioRingConsumer, AudioRingProducer, BufferMetrics, ExactPopError,
};
use crate::realtime::capture::{
    AtomicCaptureTelemetry, CaptureConfig, CaptureEngine, CaptureError, CaptureState,
    CaptureTelemetrySnapshot,
};
use crate::realtime::devices::NotificationSignal;
use crate::realtime::drift::{ClockDriftController, DriftControllerConfig};
use crate::realtime::processor::{
    dsp_param_triple_buffer, processor_telemetry_channel, ParamWriter, PipelineBuildError,
    ProcessingPipeline, ProcessingPipelineConfig, ProcessorTelemetryReader,
    ProcessorTelemetrySnapshot, ProcessorWorkerConfig, ProcessorWorkerError, ProcessorWorkerState,
    RealtimeProcessorEngine, WorkerExitSummary, DEFAULT_DISCARD_CHUNK_FRAMES,
    DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
use crate::realtime::segment::{
    segment_boundary_channel, SegmentBoundary, SegmentBoundaryConsumer, SegmentBoundaryProducer,
    DEFAULT_BOUNDARY_CAPACITY,
};
use artisdash_dsp::{DspEngine, DspParams};
use serde::Serialize;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Capacidad por defecto de los ring buffers SPSC de entrada y salida (en frames).
pub const DEFAULT_SESSION_RING_FRAMES: usize = 16_384;

/// Tamano de bloque de salida DSP por defecto (256 frames = 5.33 ms @ 48 kHz).
pub const DEFAULT_SESSION_CHUNK_FRAMES: usize = 256;

/// Prefill inicial por defecto en `SPSC_in` (2 048 frames = 42.67 ms @ 48 kHz).
pub const DEFAULT_SESSION_PREFILL_FRAMES: usize = 2_048;

/// Espera maxima para que el worker drene naturalmente tras `capture.stop()`.
pub const DEFAULT_WORKER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Errores de construccion y arranque de [`RealtimeCapturePipelineSession`].
#[derive(Debug, Error)]
pub enum RealtimeSessionError {
    #[error("configuracion invalida de sesion realtime: {0}")]
    InvalidConfig(String),

    #[error("no se pudo crear ring buffer SPSC: {0}")]
    BufferCreation(String),

    #[error("no se pudo crear cola de fronteras SPSC: {0}")]
    BoundaryQueue(String),

    #[error("no se pudo crear evento Win32 compartido: {0}")]
    EventCreation(String),

    #[error("error inicializando ASRC: {0}")]
    Asrc(#[from] AsrcError),

    #[error("error inicializando DSP: {0}")]
    Dsp(String),

    #[error("error construyendo ProcessingPipeline: {0}")]
    Pipeline(#[from] PipelineBuildError),

    #[error("error iniciando RealtimeProcessorEngine: {0}")]
    Worker(#[from] ProcessorWorkerError),

    #[error("error iniciando CaptureEngine: {0}")]
    Capture(#[from] CaptureError),
}

/// Configuracion completa para una sesion de captura + procesamiento hasta `SPSC_out`.
#[derive(Debug, Clone)]
pub struct RealtimeSessionConfig {
    pub capture: CaptureConfig,
    pub sample_rate_in: u32,
    pub sample_rate_out: u32,
    pub channels: usize,
    pub input_ring_frames: usize,
    pub output_ring_frames: usize,
    pub input_marker_capacity: usize,
    pub output_marker_capacity: usize,
    pub output_chunk_frames: usize,
    pub prefill_frames: usize,
    pub fade_frames: usize,
    pub discard_chunk_frames: usize,
    pub block_budget_us: u64,
    pub drift: DriftControllerConfig,
    pub worker: ProcessorWorkerConfig,
    pub initial_dsp_params: DspParams,
    pub worker_drain_timeout: Duration,
}

impl RealtimeSessionConfig {
    /// Crea una configuracion equilibrada para `sample_rate_in` / `channels` del endpoint.
    pub fn balanced(
        capture: CaptureConfig,
        sample_rate_in: u32,
        sample_rate_out: u32,
        channels: usize,
        initial_dsp_params: DspParams,
    ) -> Self {
        let output_chunk_frames = DEFAULT_SESSION_CHUNK_FRAMES;
        let block_budget_us = if sample_rate_out > 0 {
            ((output_chunk_frames as u64) * 1_000_000) / u64::from(sample_rate_out)
        } else {
            0
        };
        Self {
            capture,
            sample_rate_in,
            sample_rate_out,
            channels,
            input_ring_frames: DEFAULT_SESSION_RING_FRAMES,
            output_ring_frames: DEFAULT_SESSION_RING_FRAMES,
            input_marker_capacity: DEFAULT_BOUNDARY_CAPACITY,
            output_marker_capacity: DEFAULT_BOUNDARY_CAPACITY,
            output_chunk_frames,
            prefill_frames: DEFAULT_SESSION_PREFILL_FRAMES,
            fade_frames: DEFAULT_DISCONTINUITY_FADE_FRAMES,
            discard_chunk_frames: DEFAULT_DISCARD_CHUNK_FRAMES,
            block_budget_us,
            drift: DriftControllerConfig::default(),
            worker: ProcessorWorkerConfig::default(),
            initial_dsp_params,
            worker_drain_timeout: DEFAULT_WORKER_DRAIN_TIMEOUT,
        }
    }

    pub fn validate(&self) -> Result<(), RealtimeSessionError> {
        self.capture.validate()?;
        self.worker.validate()?;
        if !(8_000..=384_000).contains(&self.sample_rate_in)
            || !(8_000..=384_000).contains(&self.sample_rate_out)
        {
            return Err(RealtimeSessionError::InvalidConfig(format!(
                "sample rate fuera de rango: in={}, out={}",
                self.sample_rate_in, self.sample_rate_out
            )));
        }
        if self.channels == 0 || self.channels > crate::realtime::asrc::MAX_ASRC_CHANNELS {
            return Err(RealtimeSessionError::InvalidConfig(format!(
                "canales invalidos: {}",
                self.channels
            )));
        }
        if self.input_ring_frames == 0 || self.output_ring_frames == 0 {
            return Err(RealtimeSessionError::InvalidConfig(
                "la capacidad de los ring buffers SPSC debe ser > 0".to_string(),
            ));
        }
        if self.output_chunk_frames == 0 {
            return Err(RealtimeSessionError::InvalidConfig(
                "output_chunk_frames debe ser > 0".to_string(),
            ));
        }
        if self.prefill_frames == 0 || self.prefill_frames > self.input_ring_frames {
            return Err(RealtimeSessionError::InvalidConfig(format!(
                "prefill_frames ({}) debe estar en 1..={}",
                self.prefill_frames, self.input_ring_frames
            )));
        }
        Ok(())
    }
}

/// Extremo consumidor independiente de `SPSC_out` y `SPSC_out_markers`.
///
/// Puede moverse a un hilo consumidor dedicado para drenar continuamente la salida sin
/// locks compartidos con captura ni con el worker procesador.
pub struct RealtimeOutputHandle {
    consumer: AudioRingConsumer,
    markers: SegmentBoundaryConsumer,
    metrics: Arc<BufferMetrics>,
}

impl RealtimeOutputHandle {
    #[inline]
    pub fn available_frames(&self) -> usize {
        self.consumer.available_frames()
    }

    #[inline]
    pub fn channels(&self) -> usize {
        self.metrics.channels()
    }

    /// Lee exactamente `out_interleaved.len() / channels` frames sin rellenar con ceros.
    #[inline]
    pub fn pop_frames_exact(
        &mut self,
        out_interleaved: &mut [f32],
    ) -> Result<usize, ExactPopError> {
        self.consumer.pop_frames_exact(out_interleaved)
    }

    /// Retira la proxima frontera de salida en orden FIFO, si existe.
    #[inline]
    pub fn pop_boundary(&mut self) -> Option<SegmentBoundary> {
        self.markers.pop()
    }

    #[inline]
    pub fn metrics(&self) -> &Arc<BufferMetrics> {
        &self.metrics
    }
}

/// Informe final de la sesion, separando metricas **medidas** y **estimaciones** de latencia.
#[derive(Debug, Clone, Serialize)]
pub struct RealtimeSessionReport {
    pub session_elapsed_ms: u64,
    pub capture: CaptureTelemetrySnapshot,
    pub processor: ProcessorTelemetrySnapshot,
    pub worker_exit: Option<WorkerExitSummary>,
    pub input_capacity_frames: usize,
    pub input_frames_written: u64,
    pub input_frames_read: u64,
    pub input_overruns: u64,
    pub input_underruns: u64,
    pub output_capacity_frames: usize,
    pub output_frames_written: u64,
    pub output_frames_read: u64,
    pub output_overruns: u64,
    pub output_underruns: u64,
    /// Latencia **estimada** de prefill de `SPSC_in` (`prefill_frames / sample_rate_in`).
    pub estimated_prefill_latency_ms: f64,
    /// Latencia **estimada** por bloque de salida DSP (`output_chunk_frames / sample_rate_out`).
    pub estimated_chunk_latency_ms: f64,
    /// Latencia **estimada** fija del buffer de cola (`fade_frames / sample_rate_out`).
    pub estimated_fade_latency_ms: f64,
    /// Latencia **estimada** del lookahead del limitador DSP (`lookahead_frames / sample_rate_out`).
    pub estimated_dsp_lookahead_latency_ms: f64,
}

/// Sesion integrada `CaptureEngine` + `RealtimeProcessorEngine` con evento compartido.
pub struct RealtimeCapturePipelineSession {
    capture: CaptureEngine,
    worker: RealtimeProcessorEngine,
    param_writer: ParamWriter,
    telemetry_reader: ProcessorTelemetryReader,
    capture_telemetry: Arc<AtomicCaptureTelemetry>,
    in_metrics: Arc<BufferMetrics>,
    out_metrics: Arc<BufferMetrics>,
    worker_drain_timeout: Duration,
    started_at: Instant,
    estimated_prefill_latency_ms: f64,
    estimated_chunk_latency_ms: f64,
    estimated_fade_latency_ms: f64,
    estimated_dsp_lookahead_latency_ms: f64,
    cached_report: Option<RealtimeSessionReport>,
}

struct PreparedComponents {
    in_prod: AudioRingProducer,
    in_b_prod: SegmentBoundaryProducer,
    pipeline: ProcessingPipeline,
    output: RealtimeOutputHandle,
    param_writer: ParamWriter,
    telemetry_reader: ProcessorTelemetryReader,
    capture_telemetry: Arc<AtomicCaptureTelemetry>,
    in_metrics: Arc<BufferMetrics>,
    out_metrics: Arc<BufferMetrics>,
    estimated_prefill_latency_ms: f64,
    estimated_chunk_latency_ms: f64,
    estimated_fade_latency_ms: f64,
    estimated_dsp_lookahead_latency_ms: f64,
}

fn prepare_components(
    config: &RealtimeSessionConfig,
) -> Result<PreparedComponents, RealtimeSessionError> {
    config.validate()?;

    let (in_prod, in_cons, in_metrics) =
        audio_ring_buffer(config.input_ring_frames, config.channels).ok_or_else(|| {
            RealtimeSessionError::BufferCreation(format!(
                "parametros invalidos para SPSC_in: frames={}, channels={}",
                config.input_ring_frames, config.channels
            ))
        })?;
    let (out_prod, out_cons, out_metrics) =
        audio_ring_buffer(config.output_ring_frames, config.channels).ok_or_else(|| {
            RealtimeSessionError::BufferCreation(format!(
                "parametros invalidos para SPSC_out: frames={}, channels={}",
                config.output_ring_frames, config.channels
            ))
        })?;
    let (in_b_prod, in_b_cons) = segment_boundary_channel(config.input_marker_capacity)
        .ok_or_else(|| {
            RealtimeSessionError::BoundaryQueue(format!(
                "capacidad invalida para SPSC_in_markers: {}",
                config.input_marker_capacity
            ))
        })?;
    let (out_b_prod, out_b_cons) = segment_boundary_channel(config.output_marker_capacity)
        .ok_or_else(|| {
            RealtimeSessionError::BoundaryQueue(format!(
                "capacidad invalida para SPSC_out_markers: {}",
                config.output_marker_capacity
            ))
        })?;

    let capture_telemetry = Arc::new(AtomicCaptureTelemetry::new());
    let asrc = AdaptiveResampler::new(AsrcConfig::balanced(
        config.sample_rate_in,
        config.sample_rate_out,
        config.channels,
        config.output_chunk_frames,
    ))?;
    let drift = ClockDriftController::new(config.drift);
    let dsp = DspEngine::new_realtime(
        config.sample_rate_out,
        config.channels,
        config.initial_dsp_params,
    )
    .map_err(|e| RealtimeSessionError::Dsp(e.to_string()))?;
    let lookahead_frames = dsp.fixed_lookahead_frames();
    let (param_writer, param_reader) = dsp_param_triple_buffer(config.initial_dsp_params);
    let (tel_writer, telemetry_reader) = processor_telemetry_channel();

    let pipeline_cfg = ProcessingPipelineConfig {
        sample_rate_in: config.sample_rate_in,
        sample_rate_out: config.sample_rate_out,
        channels: config.channels,
        output_chunk_frames: config.output_chunk_frames,
        prefill_frames: config.prefill_frames,
        fade_frames: config.fade_frames,
        discard_chunk_frames: config.discard_chunk_frames,
        block_budget_us: config.block_budget_us,
    };

    let pipeline = ProcessingPipeline::new(
        pipeline_cfg,
        in_cons,
        in_b_cons,
        Arc::clone(&capture_telemetry),
        asrc,
        drift,
        dsp,
        param_reader,
        out_prod,
        out_b_prod,
        tel_writer,
    )?;

    let sr_in = f64::from(config.sample_rate_in);
    let sr_out = f64::from(config.sample_rate_out);

    Ok(PreparedComponents {
        in_prod,
        in_b_prod,
        pipeline,
        output: RealtimeOutputHandle {
            consumer: out_cons,
            markers: out_b_cons,
            metrics: Arc::clone(&out_metrics),
        },
        param_writer,
        telemetry_reader,
        capture_telemetry,
        in_metrics,
        out_metrics,
        estimated_prefill_latency_ms: (config.prefill_frames as f64) * 1_000.0 / sr_in,
        estimated_chunk_latency_ms: (config.output_chunk_frames as f64) * 1_000.0 / sr_out,
        estimated_fade_latency_ms: (config.fade_frames as f64) * 1_000.0 / sr_out,
        estimated_dsp_lookahead_latency_ms: (lookahead_frames as f64) * 1_000.0 / sr_out,
    })
}

impl RealtimeCapturePipelineSession {
    /// Construye toda la cadena `WASAPI Capture -> SPSC_in -> ASRC -> PI -> DSP -> SPSC_out`
    /// compartiendo un unico `EventHandle` (`auto-reset`) entre captura y worker.
    #[cfg(windows)]
    pub fn start(
        config: RealtimeSessionConfig,
        supervisor_signal: Option<Arc<NotificationSignal>>,
    ) -> Result<(Self, RealtimeOutputHandle), RealtimeSessionError> {
        use crate::realtime::capture::capture_thread::win_sync::EventHandle;

        let parts = prepare_components(&config)?;
        let shared_event = Arc::new(
            EventHandle::new_auto_reset()
                .map_err(|e| RealtimeSessionError::EventCreation(e.to_string()))?,
        );

        let started_at = Instant::now();
        // Arrancar primero el worker para que este listo desde el primer paquete de captura.
        let mut worker = RealtimeProcessorEngine::start_with_event(
            config.worker,
            parts.pipeline,
            Arc::clone(&shared_event),
        )?;

        let capture = match CaptureEngine::start_realtime_with_telemetry(
            config.capture,
            parts.in_prod,
            parts.in_b_prod,
            Arc::clone(&parts.capture_telemetry),
            shared_event,
            supervisor_signal,
        ) {
            Ok(cap) => cap,
            Err(err) => {
                worker.stop();
                return Err(RealtimeSessionError::Capture(err));
            }
        };

        Ok((
            Self {
                capture,
                worker,
                param_writer: parts.param_writer,
                telemetry_reader: parts.telemetry_reader,
                capture_telemetry: parts.capture_telemetry,
                in_metrics: parts.in_metrics,
                out_metrics: parts.out_metrics,
                worker_drain_timeout: config.worker_drain_timeout,
                started_at,
                estimated_prefill_latency_ms: parts.estimated_prefill_latency_ms,
                estimated_chunk_latency_ms: parts.estimated_chunk_latency_ms,
                estimated_fade_latency_ms: parts.estimated_fade_latency_ms,
                estimated_dsp_lookahead_latency_ms: parts.estimated_dsp_lookahead_latency_ms,
                cached_report: None,
            },
            parts.output,
        ))
    }

    #[cfg(not(windows))]
    pub fn start(
        config: RealtimeSessionConfig,
        _supervisor_signal: Option<Arc<NotificationSignal>>,
    ) -> Result<(Self, RealtimeOutputHandle), RealtimeSessionError> {
        config.validate()?;
        Err(RealtimeSessionError::Worker(
            ProcessorWorkerError::UnsupportedPlatform,
        ))
    }

    #[inline]
    pub fn capture_state(&self) -> CaptureState {
        self.capture.state()
    }

    #[inline]
    pub fn worker_state(&self) -> ProcessorWorkerState {
        self.worker.state()
    }

    #[inline]
    pub fn is_running(&self) -> bool {
        self.capture.is_running() || self.worker.is_running()
    }

    pub fn capture_telemetry(&self) -> CaptureTelemetrySnapshot {
        self.capture.telemetry()
    }

    pub fn processor_telemetry(&self) -> ProcessorTelemetrySnapshot {
        self.telemetry_reader.snapshot()
    }

    pub fn capture_telemetry_handle(&self) -> Arc<AtomicCaptureTelemetry> {
        Arc::clone(&self.capture_telemetry)
    }

    pub fn input_metrics(&self) -> &Arc<BufferMetrics> {
        &self.in_metrics
    }

    pub fn output_metrics(&self) -> &Arc<BufferMetrics> {
        &self.out_metrics
    }

    pub fn param_writer(&mut self) -> &mut ParamWriter {
        &mut self.param_writer
    }

    pub fn worker_exit_summary(&self) -> Option<WorkerExitSummary> {
        self.worker.exit_summary()
    }

    /// Solicita parada limpia (idempotente): primero captura, espera acotada de drenado
    /// del worker y finalmente `worker.stop()` garantizado sin deadlock.
    pub fn stop(&mut self) -> RealtimeSessionReport {
        if let Some(report) = &self.cached_report {
            return report.clone();
        }

        self.capture.stop();

        let deadline = Instant::now() + self.worker_drain_timeout;
        while self.worker.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }

        self.worker.stop();

        let report = RealtimeSessionReport {
            session_elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis())
                .unwrap_or(u64::MAX),
            capture: self.capture.telemetry(),
            processor: self.telemetry_reader.snapshot(),
            worker_exit: self.worker.exit_summary(),
            input_capacity_frames: self.in_metrics.capacity_frames(),
            input_frames_written: self.in_metrics.frames_written(),
            input_frames_read: self.in_metrics.frames_read(),
            input_overruns: self.in_metrics.overruns(),
            input_underruns: self.in_metrics.underruns(),
            output_capacity_frames: self.out_metrics.capacity_frames(),
            output_frames_written: self.out_metrics.frames_written(),
            output_frames_read: self.out_metrics.frames_read(),
            output_overruns: self.out_metrics.overruns(),
            output_underruns: self.out_metrics.underruns(),
            estimated_prefill_latency_ms: self.estimated_prefill_latency_ms,
            estimated_chunk_latency_ms: self.estimated_chunk_latency_ms,
            estimated_fade_latency_ms: self.estimated_fade_latency_ms,
            estimated_dsp_lookahead_latency_ms: self.estimated_dsp_lookahead_latency_ms,
        };
        self.cached_report = Some(report.clone());
        report
    }
}

impl Drop for RealtimeCapturePipelineSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{prepare_components, RealtimeSessionConfig};
    use crate::realtime::capture::capture_thread::win_sync::EventHandle;
    use crate::realtime::capture::telemetry::CapturePacketProcessor;
    use crate::realtime::capture::{CaptureConfig, CaptureState, SampleLayout};
    use crate::realtime::processor::{ProcessorWorkerState, RealtimeProcessorEngine};
    use artisdash_dsp::{DspParams, LimiterParams};
    use std::f64::consts::PI;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn test_config() -> RealtimeSessionConfig {
        let dsp = DspParams {
            bypass: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            limiter: LimiterParams {
                enabled: false,
                lookahead_ms: 0.0,
                ..LimiterParams::default()
            },
            ..DspParams::default()
        };
        let mut cfg = RealtimeSessionConfig::balanced(
            CaptureConfig::loopback("{artisdash-session-unit-test}"),
            48_000,
            48_000,
            2,
            dsp,
        );
        cfg.prefill_frames = 512;
        cfg.output_chunk_frames = 256;
        cfg.input_ring_frames = 16_384;
        cfg.output_ring_frames = 16_384;
        cfg.worker.wait_timeout_ms = 2_000;
        cfg
    }

    fn make_f32_sine_bytes(frames: usize, start_frame: usize, freq_hz: f64, amp: f32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(frames * 2 * 4);
        for i in 0..frames {
            let s =
                ((2.0 * PI * freq_hz * ((start_frame + i) as f64) / 48_000.0).sin() as f32) * amp;
            bytes.extend_from_slice(&s.to_le_bytes());
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn shared_event_flows_audio_and_discontinuity_to_output_and_stops_cleanly() {
        let cfg = test_config();
        let mut parts = prepare_components(&cfg).unwrap();
        let shared_event = Arc::new(EventHandle::new_auto_reset().unwrap());
        let cap_tel = Arc::clone(&parts.capture_telemetry);
        cap_tel.set_state(CaptureState::Capturing);

        let mut worker = RealtimeProcessorEngine::start_with_event(
            cfg.worker,
            parts.pipeline,
            Arc::clone(&shared_event),
        )
        .unwrap();

        let prod_event = Arc::clone(&shared_event);
        let prod_tel = Arc::clone(&cap_tel);
        let prod_handle = thread::spawn(move || {
            let layout =
                SampleLayout::new(crate::realtime::AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
            let mut proc_pkt = CapturePacketProcessor::new_with_boundaries(
                layout,
                480,
                parts.in_prod,
                parts.in_b_prod,
                prod_tel.clone(),
            )
            .unwrap();

            // 1. Epoca 0: 8 paquetes de 480 frames (3 840 frames).
            for i in 0..8 {
                let raw = make_f32_sine_bytes(480, i * 480, 440.0, 0.3);
                assert_eq!(proc_pkt.process_packet(&raw, 480, false, false), Ok(480));
                assert!(prod_event.signal());
            }
            // 2. Discontinuidad real de captura + nueva epoca 1 (4 paquetes).
            let raw_disc = make_f32_sine_bytes(480, 0, 880.0, 0.25);
            assert_eq!(
                proc_pkt.process_packet(&raw_disc, 480, false, true),
                Ok(480)
            );
            assert!(prod_event.signal());
            for i in 1..4 {
                let raw = make_f32_sine_bytes(480, i * 480, 880.0, 0.25);
                assert_eq!(proc_pkt.process_packet(&raw, 480, false, false), Ok(480));
                assert!(prod_event.signal());
            }
            // 3. Parada normal publicando Stopped antes de senalizar el mismo evento.
            prod_tel.set_state(CaptureState::Stopped);
            assert!(prod_event.signal());
        });

        // Consumidor activo de SPSC_out y SPSC_out_markers.
        let mut scratch = vec![0.0_f32; 512 * 2];
        let mut total_consumed = 0usize;
        let mut boundaries = 0usize;
        let deadline = Instant::now() + Duration::from_secs(3);
        while (worker.is_running() || parts.output.available_frames() > 0)
            && Instant::now() < deadline
        {
            while parts.output.pop_boundary().is_some() {
                boundaries += 1;
            }
            let avail = parts.output.available_frames().min(512);
            if avail > 0 {
                let n = parts
                    .output
                    .pop_frames_exact(&mut scratch[..avail * 2])
                    .unwrap();
                total_consumed += n;
            } else {
                thread::yield_now();
            }
        }
        while parts.output.pop_boundary().is_some() {
            boundaries += 1;
        }

        prod_handle.join().unwrap();
        worker.stop();

        let summary = worker.exit_summary().unwrap();
        assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
        assert_eq!(summary.capture_state_at_exit, CaptureState::Stopped);
        assert!(summary.blocks_processed_total > 0);
        assert!(summary.discontinuities_handled_total >= 1);
        assert!(summary.output_epoch >= 1);
        assert_eq!(boundaries, summary.output_epoch as usize);
        assert_eq!(total_consumed as u64, summary.frames_written_out_total);
        assert_eq!(summary.capture_marker_overruns_at_exit, 0);
        assert_eq!(summary.capture_index_overflows_at_exit, 0);
        assert_eq!(summary.wait_timeouts_total, 0);
    }
}
