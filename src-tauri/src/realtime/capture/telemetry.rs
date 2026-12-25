use crate::realtime::buffer::{AudioRingProducer, BufferMetrics};
use crate::realtime::capture::errors::CaptureError;
use crate::realtime::capture::format_conversion::{
    convert_packet_to_f32, PacketConversionStats, SampleLayout,
};
use crate::realtime::segment::{BoundaryFlags, SegmentBoundary, SegmentBoundaryProducer};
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
    /// Discontinuidades fisicas detectadas en paquetes validados (se incrementa incluso
    /// si falla la publicacion de la frontera en `SPSC_in_markers` por overrun).
    pub discontinuities: u64,
    /// Fronteras `SegmentBoundary` publicadas con exito en `SPSC_in_markers`.
    pub boundaries_published: u64,
    /// Fallos al publicar una frontera exclusivamente por falta de capacidad en `SPSC_in_markers`.
    pub marker_overruns: u64,
    /// Desbordamientos aritmeticos de indices acumulativos (`input_epoch`, `frames_pushed_total`
    /// o conversion `usize -> u64`). Independiente de `marker_overruns`.
    pub index_overflows: u64,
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
    /// Discontinuidades fisicas detectadas (independiente de si la frontera pudo publicarse).
    discontinuities: AtomicU64,
    /// Fronteras `SegmentBoundary` efectivamente aceptadas por `SPSC_in_markers`.
    boundaries_published: AtomicU64,
    /// Fallos al publicar una frontera exclusivamente por falta de capacidad en `SPSC_in_markers`.
    marker_overruns: AtomicU64,
    /// Desbordamientos aritmeticos de indices (`input_epoch`, `frames_pushed_total` o `usize -> u64`).
    index_overflows: AtomicU64,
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
            boundaries_published: AtomicU64::new(0),
            marker_overruns: AtomicU64::new(0),
            index_overflows: AtomicU64::new(0),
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
        // (y tambien en discontinuidades sin frames o cuando falla `push` de la frontera).
        self.discontinuities.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn record_boundary_published(&self) {
        self.boundaries_published.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn record_marker_overrun(&self) {
        // `Release` antes de cualquier fallo/cierre del hilo de captura.
        self.marker_overruns.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn record_index_overflow(&self) {
        // `Release` antes de activar el latch irreversible de overflow de indices.
        self.index_overflows.fetch_add(1, Ordering::Release);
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

    /// Numero de fronteras `SegmentBoundary` publicadas con exito en `SPSC_in_markers`.
    #[inline]
    pub fn boundaries_published(&self) -> u64 {
        self.boundaries_published.load(Ordering::Acquire)
    }

    /// Fallos al publicar una frontera en `SPSC_in_markers` (`Ordering::Acquire`).
    ///
    /// Si es distinto de cero, el canal de marcas perdio al menos una frontera y la
    /// instancia de captura deja de publicar frames (fail-closed) hasta reconstruir
    /// los canales fuera del hilo realtime.
    #[inline]
    pub fn marker_overruns(&self) -> u64 {
        self.marker_overruns.load(Ordering::Acquire)
    }

    /// Desbordamientos aritmeticos de indices (`input_epoch`, `frames_pushed_total` o
    /// conversion `usize -> u64`) (`Ordering::Acquire`).
    ///
    /// Nunca se mezcla con `marker_overruns`.
    #[inline]
    pub fn index_overflows(&self) -> u64 {
        self.index_overflows.load(Ordering::Acquire)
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
        let discontinuities = self.discontinuities.load(Ordering::Acquire);
        let boundaries_published = self.boundaries_published.load(Ordering::Acquire);
        let marker_overruns = self.marker_overruns.load(Ordering::Acquire);
        let index_overflows = self.index_overflows.load(Ordering::Acquire);
        let errors = self.errors.load(Ordering::Relaxed);
        let timeouts = self.timeouts.load(Ordering::Relaxed);
        let non_finite_sanitized = self.non_finite_sanitized.load(Ordering::Relaxed);
        let sample_rate = self.sample_rate.load(Ordering::Acquire);
        let channels = self.channels.load(Ordering::Acquire);
        let capture_state = self.state();
        CaptureTelemetrySnapshot {
            frames_captured,
            packets_received,
            silent_packets,
            discontinuities,
            boundaries_published,
            marker_overruns,
            index_overflows,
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
///
/// - Para rutas de produccion **6D-2**, usar obligatoriamente `new_with_boundaries()`,
///   que exige un `SegmentBoundaryProducer` (`SPSC_in_markers`) y activa fail-closed
///   irreversible ante `marker_overrun` u overflow de `frames_pushed_total`.
/// - `new()` se conserva unicamente para compatibilidad con consumidores/tests heredados
///   de **6D-1** standalone sin fronteras.
pub struct CapturePacketProcessor {
    layout: SampleLayout,
    scratch: Vec<f32>,
    producer: AudioRingProducer,
    boundary_producer: Option<SegmentBoundaryProducer>,
    telemetry: Arc<AtomicCaptureTelemetry>,
    frames_pushed_total: u64,
    input_epoch: u64,
    pending_overrun_boundary: bool,
    marker_overrun_latched: bool,
    index_overflow_latched: bool,
}

impl CapturePacketProcessor {
    /// Constructor heredado de 6D-1 (sin canal de fronteras `SPSC_in_markers`).
    ///
    /// No debe usarse para alimentar el `ProcessingPipeline` de 6D-2.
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
            boundary_producer: None,
            telemetry,
            frames_pushed_total: 0,
            input_epoch: 0,
            pending_overrun_boundary: false,
            marker_overrun_latched: false,
            index_overflow_latched: false,
        })
    }

    /// Constructor de produccion para 6D-2: exige un `SegmentBoundaryProducer` obligatorio.
    ///
    /// Garantiza el orden `P1 (SegmentBoundary) -> P2 (frames en SPSC_in)`, marca
    /// `pending_overrun_boundary` tras cualquier push parcial para evitar mezclar segmentos
    /// discontinuos y activa latches irreversibles independientes ante `marker_overrun` o
    /// desbordamiento de indices (`index_overflows`).
    pub fn new_with_boundaries(
        layout: SampleLayout,
        max_packet_frames: usize,
        producer: AudioRingProducer,
        boundary_producer: SegmentBoundaryProducer,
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
            boundary_producer: Some(boundary_producer),
            telemetry,
            frames_pushed_total: 0,
            input_epoch: 0,
            pending_overrun_boundary: false,
            marker_overrun_latched: false,
            index_overflow_latched: false,
        })
    }

    pub fn layout(&self) -> SampleLayout {
        self.layout
    }

    pub fn max_packet_frames(&self) -> usize {
        self.scratch.len() / self.layout.channels
    }

    /// Indica si existe una frontera pendiente por un push parcial previo en `SPSC_in`.
    #[inline]
    pub fn has_pending_overrun_boundary(&self) -> bool {
        self.pending_overrun_boundary
    }

    /// Indica si esta instancia quedo bloqueada de forma irreversible por `marker_overrun`.
    #[inline]
    pub fn is_marker_overrun_latched(&self) -> bool {
        self.marker_overrun_latched
    }

    /// Indica si esta instancia quedo bloqueada de forma irreversible por `index_overflow`.
    #[inline]
    pub fn is_index_overflow_latched(&self) -> bool {
        self.index_overflow_latched
    }

    /// Total exacto de frames aceptados por `SPSC_in` desde la creacion de esta instancia.
    #[inline]
    pub fn frames_pushed_total(&self) -> u64 {
        self.frames_pushed_total
    }

    /// Epoca de entrada actual publicada en `SPSC_in_markers`.
    #[inline]
    pub fn input_epoch(&self) -> u64 {
        self.input_epoch
    }

    /// Registra una discontinuidad fisica (si procede) y, si hay canal de fronteras,
    /// publica una unica `SegmentBoundary` **antes** de empujar cualquier frame posterior.
    ///
    /// Si `is_physical_discontinuity` es `false` (frontera originada solo por
    /// `pending_overrun_boundary`), no incrementa `discontinuities`.
    fn publish_discontinuity_boundary(
        &mut self,
        is_physical_discontinuity: bool,
    ) -> Result<(), CaptureError> {
        // Contabilizar siempre la discontinuidad fisica detectada, incluso si despues
        // falla la publicacion de la frontera en `SPSC_in_markers` o hay overflow.
        if is_physical_discontinuity {
            self.telemetry.record_discontinuity();
        }

        if let Some(bp) = self.boundary_producer.as_mut() {
            let next_epoch = match self.input_epoch.checked_add(1) {
                Some(ep) => ep,
                None => {
                    return Err(self.latch_index_overflow_op(
                        "CapturePacketProcessor::publish_discontinuity_boundary",
                        "overflow en contador input_epoch",
                    ));
                }
            };
            let boundary = SegmentBoundary::new(
                self.frames_pushed_total,
                next_epoch,
                BoundaryFlags::DISCONTINUITY,
            );
            if bp.push(boundary).is_err() {
                self.telemetry.record_marker_overrun();
                self.telemetry.record_error_count();
                self.marker_overrun_latched = true;
                return Err(CaptureError::new(
                    crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                    "CapturePacketProcessor::publish_discontinuity_boundary",
                    None,
                    "SPSC_in_markers lleno al publicar frontera de discontinuidad",
                ));
            }
            self.input_epoch = next_epoch;
            self.pending_overrun_boundary = false;
            self.telemetry.record_boundary_published();
        } else {
            self.pending_overrun_boundary = false;
        }

        Ok(())
    }

    fn latch_index_overflow(&mut self, message: &'static str) -> CaptureError {
        self.latch_index_overflow_op("CapturePacketProcessor::process_packet", message)
    }

    fn latch_index_overflow_op(
        &mut self,
        operation: &'static str,
        message: &'static str,
    ) -> CaptureError {
        self.index_overflow_latched = true;
        self.telemetry.record_index_overflow();
        self.telemetry.record_error_count();
        CaptureError::new(
            crate::realtime::capture::errors::CaptureErrorKind::BufferError,
            operation,
            None,
            message,
        )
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
        // Guarda irreversible: tras marker overrun u overflow de indice no se publica
        // ningun frame adicional hasta reconstruir los canales fuera del hilo realtime.
        if self.marker_overrun_latched {
            self.telemetry.record_error_count();
            return Err(CaptureError::new(
                crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                "CapturePacketProcessor::process_packet",
                None,
                "SPSC_in_markers desbordado: requiere reconstruccion coordinada de canales",
            ));
        }
        if self.index_overflow_latched {
            self.telemetry.record_error_count();
            return Err(CaptureError::new(
                crate::realtime::capture::errors::CaptureErrorKind::BufferError,
                "CapturePacketProcessor::process_packet",
                None,
                "indice de captura desbordado: requiere reconstruccion coordinada de canales",
            ));
        }

        let max_chunk_frames = self.max_packet_frames();
        if max_chunk_frames == 0 {
            return Ok(0);
        }
        if frames == 0 {
            // Paquetes vacios respetan las reglas existentes: solo publican frontera si
            // WASAPI reporto discontinuidad (coalesciendo `pending_overrun_boundary` si existia).
            if is_discontinuity {
                self.publish_discontinuity_boundary(true)?;
            }
            self.telemetry.record_packet_counters(0, is_silent, 0);
            return Ok(0);
        }

        // Pre-validar el paquete completo antes de incrementar discontinuidades,
        // publicar fronteras o empujar frames, evitando pushes parciales y falsas
        // discontinuidades si un paquete multi-bloque viene truncado o provoca overflow.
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

        // Validar que el avance maximo posible del paquete cabe en `u64` antes de
        // publicar cualquier frontera o frame.
        let frames_u64 =
            u64::try_from(frames).map_err(|_| self.latch_index_overflow("frames excede u64"))?;
        if self.frames_pushed_total.checked_add(frames_u64).is_none() {
            return Err(self.latch_index_overflow("overflow en frames_pushed_total"));
        }

        // Si solo existe una frontera pendiente por overrun previo (sin nueva discontinuidad
        // fisica) y `SPSC_in` sigue completamente lleno, omitir la publicacion para no
        // agotar `SPSC_in_markers` con marcas redundantes en el mismo `frame_index`.
        // El consumidor solo puede liberar espacio, nunca reducir `free_frames()`.
        // Nota: `BufferMetrics::overruns` es privado en `buffer.rs` y ya registro el
        // overrun que activo `pending_overrun_boundary`; aqui contabilizamos el paquete.
        if !is_discontinuity
            && self.pending_overrun_boundary
            && self.boundary_producer.is_some()
            && self.producer.free_frames() == 0
        {
            self.telemetry.record_packet_counters(0, is_silent, 0);
            return Ok(0);
        }

        // P1: Publicar frontera UNA sola vez por paquete y ANTES de `push_frames()` (P2)
        // si hay discontinuidad WASAPI o una frontera pendiente por push parcial previo.
        if is_discontinuity || self.pending_overrun_boundary {
            self.publish_discontinuity_boundary(is_discontinuity)?;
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

            // P2: `push_frames()` devuelve exactamente los frames aceptados por `SPSC_in`
            // (los rechazados por overrun no se suman a `frames_pushed_total`).
            let pushed = self
                .producer
                .push_frames(&self.scratch[..stats.samples_written]);
            let pushed_u64 = u64::try_from(pushed)
                .map_err(|_| self.latch_index_overflow("pushed excede u64"))?;
            self.frames_pushed_total = self
                .frames_pushed_total
                .checked_add(pushed_u64)
                .ok_or_else(|| {
                    self.latch_index_overflow("overflow acumulando frames_pushed_total")
                })?;
            total_pushed += pushed;
            total_non_finite += stats.non_finite_sanitized;
            if pushed < chunk_frames && self.boundary_producer.is_some() {
                // Hubo perdida parcial/total de frames: marcar frontera pendiente y cortar
                // el bucle para no publicar subbloques posteriores tras el hueco temporal.
                self.pending_overrun_boundary = true;
                break;
            }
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

#[cfg(test)]
mod tests {
    use super::{AtomicCaptureTelemetry, CapturePacketProcessor};
    use crate::realtime::buffer::audio_ring_buffer;
    use crate::realtime::capture::format_conversion::SampleLayout;
    use crate::realtime::segment::segment_boundary_channel;
    use crate::realtime::AudioSampleFormat;
    use std::sync::Arc;

    #[test]
    fn frames_pushed_total_overflow_latches_without_wrapping_or_pushing() {
        let layout = SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
        let (prod, cons, metrics) = audio_ring_buffer(16, 2).unwrap();
        let (b_prod, b_cons) = segment_boundary_channel(4).unwrap();
        let telemetry = Arc::new(AtomicCaptureTelemetry::new());
        let mut proc = CapturePacketProcessor::new_with_boundaries(
            layout,
            8,
            prod,
            b_prod,
            Arc::clone(&telemetry),
        )
        .unwrap();

        proc.frames_pushed_total = u64::MAX - 1;
        let raw = [0_u8; 2 * 8];
        // 2 frames caben en u64::MAX - 1? No: (u64::MAX - 1) + 2 overflowea u64.
        assert!(proc.process_packet(&raw, 2, false, true).is_err());
        assert!(proc.is_index_overflow_latched());
        assert!(!proc.is_marker_overrun_latched());
        assert_eq!(proc.frames_pushed_total(), u64::MAX - 1);
        assert_eq!(cons.available_frames(), 0);
        assert_eq!(metrics.frames_written(), 0);
        assert!(b_cons.is_empty());
        assert_eq!(telemetry.discontinuities(), 0);
        assert_eq!(telemetry.boundaries_published(), 0);
        assert_eq!(telemetry.marker_overruns(), 0);
        assert_eq!(telemetry.index_overflows(), 1);

        // Llamadas posteriores (normal, silenciosa, vacia) siguen bloqueadas.
        let follow_err = proc
            .process_packet(&[0_u8; 8], 1, false, false)
            .unwrap_err();
        assert_eq!(
            follow_err.message,
            "indice de captura desbordado: requiere reconstruccion coordinada de canales"
        );
        assert!(proc.process_packet(&[], 1, true, false).is_err());
        assert!(proc.process_packet(&[], 0, false, true).is_err());
        assert_eq!(cons.available_frames(), 0);
        assert_eq!(proc.frames_pushed_total(), u64::MAX - 1);
        assert_eq!(telemetry.marker_overruns(), 0);
        assert_eq!(telemetry.index_overflows(), 1);
    }

    #[test]
    fn input_epoch_overflow_increments_only_index_overflows_and_latches() {
        let layout = SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
        let (prod, cons, metrics) = audio_ring_buffer(16, 2).unwrap();
        let (b_prod, b_cons) = segment_boundary_channel(4).unwrap();
        let telemetry = Arc::new(AtomicCaptureTelemetry::new());
        let mut proc = CapturePacketProcessor::new_with_boundaries(
            layout,
            8,
            prod,
            b_prod,
            Arc::clone(&telemetry),
        )
        .unwrap();

        proc.input_epoch = u64::MAX;
        let raw = [0_u8; 2 * 8];
        assert!(proc.process_packet(&raw, 2, false, true).is_err());
        assert!(proc.is_index_overflow_latched());
        assert!(!proc.is_marker_overrun_latched());
        assert_eq!(telemetry.discontinuities(), 1);
        assert_eq!(telemetry.boundaries_published(), 0);
        assert_eq!(telemetry.marker_overruns(), 0);
        assert_eq!(telemetry.index_overflows(), 1);
        assert_eq!(cons.available_frames(), 0);
        assert_eq!(metrics.frames_written(), 0);
        assert!(b_cons.is_empty());

        // Llamadas posteriores siguen bloqueadas (normal, silenciosa, vacia) con mensaje preciso.
        let follow_err = proc.process_packet(&raw, 2, false, false).unwrap_err();
        assert_eq!(
            follow_err.message,
            "indice de captura desbordado: requiere reconstruccion coordinada de canales"
        );
        assert!(proc.process_packet(&[], 2, true, false).is_err());
        assert!(proc.process_packet(&[], 0, false, true).is_err());
        assert_eq!(cons.available_frames(), 0);
        assert_eq!(telemetry.marker_overruns(), 0);
        assert_eq!(telemetry.index_overflows(), 1);
    }
}
