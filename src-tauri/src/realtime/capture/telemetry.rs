use crate::realtime::buffer::{AudioRingProducer, BufferMetrics};
use crate::realtime::capture::errors::CaptureError;
use crate::realtime::capture::format_conversion::{
    convert_packet_to_f32, PacketConversionStats, SampleLayout,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// Estado formal del motor de captura WASAPI (sin renderizado).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureState {
    Idle,
    Starting,
    Capturing,
    Stopping,
    Stopped,
    Disconnected,
    Faulted,
}

impl CaptureState {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Starting => 1,
            Self::Capturing => 2,
            Self::Stopping => 3,
            Self::Stopped => 4,
            Self::Disconnected => 5,
            Self::Faulted => 6,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Idle,
            1 => Self::Starting,
            2 => Self::Capturing,
            3 => Self::Stopping,
            4 => Self::Stopped,
            5 => Self::Disconnected,
            _ => Self::Faulted,
        }
    }
}

/// Instantanea serializable de metricas de captura (consultable sin bloquear el hilo RT).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTelemetrySnapshot {
    pub frames_captured: u64,
    pub packets_received: u64,
    pub silent_packets: u64,
    pub discontinuities: u64,
    pub errors: u64,
    pub underruns: u64,
    pub overruns: u64,
    pub timeouts: u64,
    pub non_finite_sanitized: u64,
    pub sample_rate: u32,
    pub channels: usize,
    pub capture_state: CaptureState,
    pub last_error: Option<String>,
}

/// Contadores atomicos lock-free actualizados desde el hilo de captura.
///
/// `last_error` solo se escribe fuera del camino de paquetes (en arranque o parada/fallo).
pub struct AtomicCaptureTelemetry {
    frames_captured: AtomicU64,
    packets_received: AtomicU64,
    silent_packets: AtomicU64,
    discontinuities: AtomicU64,
    errors: AtomicU64,
    timeouts: AtomicU64,
    non_finite_sanitized: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicUsize,
    state: AtomicU8,
    last_error: RwLock<Option<String>>,
}

impl AtomicCaptureTelemetry {
    pub fn new() -> Self {
        Self {
            frames_captured: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            silent_packets: AtomicU64::new(0),
            discontinuities: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            non_finite_sanitized: AtomicU64::new(0),
            sample_rate: AtomicU32::new(0),
            channels: AtomicUsize::new(0),
            state: AtomicU8::new(CaptureState::Idle.as_u8()),
            last_error: RwLock::new(None),
        }
    }

    pub fn set_state(&self, state: CaptureState) {
        self.state.store(state.as_u8(), Ordering::Release);
    }

    pub fn state(&self) -> CaptureState {
        CaptureState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_stream_format(&self, sample_rate: u32, channels: usize) {
        self.sample_rate.store(sample_rate, Ordering::Release);
        self.channels.store(channels, Ordering::Release);
    }

    #[inline]
    pub fn record_discontinuity(&self) {
        // `Release` para publicar la discontinuidad antes de los frames empujados en `rtrb`
        // (y tambien en discontinuidades sin frames). Ver contrato en `discontinuities()`.
        self.discontinuities.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn record_packet(
        &self,
        frames_pushed: usize,
        is_silent: bool,
        is_discontinuity: bool,
        non_finite_sanitized: u64,
    ) {
        if is_discontinuity {
            self.record_discontinuity();
        }
        self.record_packet_counters(frames_pushed, is_silent, non_finite_sanitized);
    }

    #[inline]
    fn record_packet_counters(
        &self,
        frames_pushed: usize,
        is_silent: bool,
        non_finite_sanitized: u64,
    ) {
        self.packets_received.fetch_add(1, Ordering::Relaxed);
        self.frames_captured
            .fetch_add(frames_pushed as u64, Ordering::Relaxed);
        if is_silent {
            self.silent_packets.fetch_add(1, Ordering::Relaxed);
        }
        if non_finite_sanitized > 0 {
            self.non_finite_sanitized
                .fetch_add(non_finite_sanitized, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn frames_captured(&self) -> u64 {
        self.frames_captured.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn packets_received(&self) -> u64 {
        self.packets_received.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn silent_packets(&self) -> u64 {
        self.silent_packets.load(Ordering::Relaxed)
    }

    /// Contador atomico lock-free de discontinuidades (`Ordering::Acquire`).
    ///
    /// Contrato obligatorio para el consumidor de `SPSC_in`:
    /// 1. Primero adquirir/comprobar frames en `rtrb` (`available_frames()` / `pop_frames()`,
    ///    que ejecuta `tail.load(Acquire)` sincronizandose con `commit_all()` `Release`).
    /// 2. Despues leer `discontinuities()` (`Acquire`).
    ///
    /// Como `CapturePacketProcessor` ejecuta `discontinuities.fetch_add(1, Release)` antes
    /// de `producer.push_frames(...)`, por transitividad es imposible leer frames de un
    /// paquete discontinuo sin observar ya el incremento de este contador.
    #[inline]
    pub fn discontinuities(&self) -> u64 {
        self.discontinuities.load(Ordering::Acquire)
    }

    #[inline]
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn timeouts(&self) -> u64 {
        self.timeouts.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn non_finite_sanitized(&self) -> u64 {
        self.non_finite_sanitized.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire)
    }

    #[inline]
    pub fn channels(&self) -> usize {
        self.channels.load(Ordering::Acquire)
    }

    #[inline]
    pub fn record_timeout(&self) {
        self.timeouts.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_error_count(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Registra un error descriptivo fuera del camino de procesamiento de paquetes.
    pub fn set_last_error(&self, message: Option<String>) {
        if let Ok(mut guard) = self.last_error.write() {
            *guard = message;
        }
    }

    pub fn snapshot(&self, buffer_metrics: Option<&BufferMetrics>) -> CaptureTelemetrySnapshot {
        let (underruns, overruns) = match buffer_metrics {
            Some(m) => (m.underruns(), m.overruns()),
            None => (0, 0),
        };
        let last_error = self.last_error.read().map(|g| g.clone()).unwrap_or(None);
        let frames_captured = self.frames_captured.load(Ordering::Relaxed);
        let packets_received = self.packets_received.load(Ordering::Relaxed);
        let silent_packets = self.silent_packets.load(Ordering::Relaxed);
        let discontinuities = self.discontinuities.load(Ordering::Relaxed);
        let errors = self.errors.load(Ordering::Relaxed);
        let timeouts = self.timeouts.load(Ordering::Relaxed);
        let non_finite_sanitized = self.non_finite_sanitized.load(Ordering::Relaxed);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed);
        let channels = self.channels.load(Ordering::Relaxed);
        let capture_state = self.state();
        CaptureTelemetrySnapshot {
            frames_captured,
            packets_received,
            silent_packets,
            discontinuities,
            errors,
            underruns,
            overruns,
            timeouts,
            non_finite_sanitized,
            sample_rate,
            channels,
            capture_state,
            last_error,
        }
    }
}

impl Default for AtomicCaptureTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Procesador de paquetes sin asignaciones por bloque, testeable sin hardware WASAPI.
///
/// Convierte paquetes raw (`SILENT` / `DATA_DISCONTINUITY` incluidos) en un buffer
/// preasignado `scratch` y publica frames completos al productor SPSC de la Subetapa 6B.
pub struct CapturePacketProcessor {
    layout: SampleLayout,
    scratch: Vec<f32>,
    producer: AudioRingProducer,
    telemetry: Arc<AtomicCaptureTelemetry>,
}

impl CapturePacketProcessor {
    pub fn new(
        layout: SampleLayout,
        max_packet_frames: usize,
        producer: AudioRingProducer,
        telemetry: Arc<AtomicCaptureTelemetry>,
    ) -> Option<Self> {
        let scratch_len = max_packet_frames.checked_mul(layout.channels)?;
        if scratch_len == 0 {
            return None;
        }
        Some(Self {
            layout,
            scratch: vec![0.0_f32; scratch_len],
            producer,
            telemetry,
        })
    }

    pub fn layout(&self) -> SampleLayout {
        self.layout
    }

    pub fn max_packet_frames(&self) -> usize {
        self.scratch.len() / self.layout.channels
    }

    /// Procesa un paquete ya obtenido desde WASAPI (o simulado en pruebas) y lo deposita
    /// en el ring buffer SPSC de 6B sin asignar memoria.
    ///
    /// Si el paquete tiene mas frames que `scratch`, lo divide en sub-bloques alineados
    /// por frame preservando el orden exacto de muestras y canales.
    pub fn process_packet(
        &mut self,
        raw_bytes: &[u8],
        frames: usize,
        is_silent: bool,
        is_discontinuity: bool,
    ) -> Result<usize, CaptureError> {
        let max_chunk_frames = self.max_packet_frames();
        if max_chunk_frames == 0 {
            return Ok(0);
        }
        if frames == 0 {
            if is_discontinuity {
                self.telemetry.record_discontinuity();
            }
            self.telemetry.record_packet_counters(0, is_silent, 0);
            return Ok(0);
        }

        // Pre-validar el paquete completo antes de incrementar discontinuidades o
        // empujar frames, evitando pushes parciales y falsas discontinuidades si un
        // paquete multi-bloque viene truncado o provoca overflow.
        if !is_silent {
            let total_bytes = frames.checked_mul(self.layout.block_align).ok_or_else(|| {
                self.telemetry.record_error_count();
                CaptureError::new(
                    crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                    "CapturePacketProcessor::process_packet",
                    None,
                    "overflow calculando tamano total del paquete",
                )
            })?;
            if raw_bytes.len() < total_bytes {
                self.telemetry.record_error_count();
                return Err(CaptureError::new(
                    crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                    "CapturePacketProcessor::process_packet",
                    None,
                    format!(
                        "paquete truncado: requerido={total_bytes} bytes, recibido={} bytes",
                        raw_bytes.len()
                    ),
                ));
            }
        }

        // Publicar discontinuidad UNA sola vez por paquete y ANTES de `push_frames()`
        // para establecer la relacion happens-before `P1 -> P2 -> C1 -> C2` con `rtrb`.
        if is_discontinuity {
            self.telemetry.record_discontinuity();
        }

        let mut remaining = frames;
        let mut byte_offset = 0_usize;
        let mut total_pushed = 0_usize;
        let mut total_non_finite = 0_u64;

        while remaining > 0 {
            let chunk_frames = remaining.min(max_chunk_frames);
            let chunk_bytes = if is_silent {
                &[]
            } else {
                let chunk_bytes_len = chunk_frames
                    .checked_mul(self.layout.block_align)
                    .ok_or_else(|| {
                        self.telemetry.record_error_count();
                        CaptureError::new(
                            crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                            "CapturePacketProcessor::process_packet",
                            None,
                            "overflow calculando tamano de sub-bloque",
                        )
                    })?;
                let end = byte_offset.checked_add(chunk_bytes_len).ok_or_else(|| {
                    self.telemetry.record_error_count();
                    CaptureError::new(
                        crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                        "CapturePacketProcessor::process_packet",
                        None,
                        "overflow calculando offset final de sub-bloque",
                    )
                })?;
                &raw_bytes[byte_offset..end]
            };

            let stats: PacketConversionStats = match convert_packet_to_f32(
                &self.layout,
                chunk_bytes,
                chunk_frames,
                is_silent,
                &mut self.scratch,
            ) {
                Ok(s) => s,
                Err(e) => {
                    self.telemetry.record_error_count();
                    return Err(e);
                }
            };

            let pushed = self
                .producer
                .push_frames(&self.scratch[..stats.samples_written]);
            total_pushed += pushed;
            total_non_finite += stats.non_finite_sanitized;
            remaining -= chunk_frames;
            if !is_silent {
                byte_offset += chunk_frames * self.layout.block_align;
            }
        }

        self.telemetry
            .record_packet_counters(total_pushed, is_silent, total_non_finite);
        Ok(total_pushed)
    }

    /// Acceso de solo lectura a las metricas compartidas del ring buffer 6B.
    pub fn buffer_metrics(&self) -> &Arc<BufferMetrics> {
        self.producer.metrics()
    }
}
