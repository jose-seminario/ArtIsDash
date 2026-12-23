use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// Metricas lock-free compartidas entre productor (captura), consumidor (render/ASRC) y control.
pub struct BufferMetrics {
    capacity_frames: usize,
    channels: usize,
    underruns: AtomicU64,
    overruns: AtomicU64,
    frames_written: AtomicU64,
    frames_read: AtomicU64,
    last_occupancy_frames: AtomicUsize,
}

impl BufferMetrics {
    fn new(capacity_frames: usize, channels: usize) -> Self {
        Self {
            capacity_frames,
            channels,
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            frames_written: AtomicU64::new(0),
            frames_read: AtomicU64::new(0),
            last_occupancy_frames: AtomicUsize::new(0),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        self.capacity_frames
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    pub fn frames_written(&self) -> u64 {
        self.frames_written.load(Ordering::Relaxed)
    }

    pub fn frames_read(&self) -> u64 {
        self.frames_read.load(Ordering::Relaxed)
    }

    pub fn last_occupancy_frames(&self) -> usize {
        self.last_occupancy_frames.load(Ordering::Relaxed)
    }

    pub fn last_occupancy_ratio(&self) -> f64 {
        if self.capacity_frames == 0 {
            0.0
        } else {
            (self.last_occupancy_frames() as f64) / (self.capacity_frames as f64)
        }
    }
}

/// Extremo productor (uso exclusivo del hilo de captura o simulador de entrada).
///
/// Nunca sobrescribe muestras que el consumidor aun no ha leido: si no hay espacio
/// suficiente para todos los frames del bloque, escribe solo los frames completos
/// que caben e incrementa el contador `overruns`.
pub struct AudioRingProducer {
    producer: Producer<f32>,
    channels: usize,
    capacity_frames: usize,
    metrics: Arc<BufferMetrics>,
}

impl AudioRingProducer {
    /// Escribe frames interleaved `f32` sin asignar memoria ni bloquear.
    ///
    /// Devuelve la cantidad de frames completos escritos.
    pub fn push_frames(&mut self, interleaved: &[f32]) -> usize {
        let ch = self.channels;
        if ch == 0 || interleaved.is_empty() {
            return 0;
        }
        let requested_frames = interleaved.len() / ch;
        let free_frames = self.producer.slots() / ch;
        let to_write_frames = requested_frames.min(free_frames);

        if to_write_frames < requested_frames {
            self.metrics.overruns.fetch_add(1, Ordering::Relaxed);
        }

        if to_write_frames > 0 {
            let n_samples = to_write_frames * ch;
            let wrote = match self.producer.write_chunk(n_samples) {
                Ok(mut chunk) => {
                    let (first, second) = chunk.as_mut_slices();
                    let split = first.len();
                    first.copy_from_slice(&interleaved[..split]);
                    if !second.is_empty() {
                        second.copy_from_slice(&interleaved[split..n_samples]);
                    }
                    chunk.commit_all();
                    true
                }
                Err(_) => false,
            };
            if wrote {
                self.metrics
                    .frames_written
                    .fetch_add(to_write_frames as u64, Ordering::Relaxed);
                let free_after = self.producer.slots() / ch;
                let occ = self.capacity_frames.saturating_sub(free_after);
                self.metrics
                    .last_occupancy_frames
                    .store(occ, Ordering::Relaxed);
                return to_write_frames;
            }
            self.metrics.overruns.fetch_add(1, Ordering::Relaxed);
            return 0;
        }

        let free_after = self.producer.slots() / ch;
        let occ = self.capacity_frames.saturating_sub(free_after);
        self.metrics
            .last_occupancy_frames
            .store(occ, Ordering::Relaxed);
        0
    }

    pub fn free_frames(&self) -> usize {
        self.producer.slots() / self.channels
    }

    pub fn is_full(&self) -> bool {
        self.free_frames() == 0
    }

    pub fn metrics(&self) -> &Arc<BufferMetrics> {
        &self.metrics
    }
}

/// Extremo consumidor (uso exclusivo del hilo de renderizado / ASRC).
///
/// Lee siempre frames completos para preservar la alineacion de canales.
/// Si no hay suficientes datos, rellena la cola del bloque con silencio (`0.0`)
/// e incrementa `underruns`.
pub struct AudioRingConsumer {
    consumer: Consumer<f32>,
    channels: usize,
    metrics: Arc<BufferMetrics>,
}

impl AudioRingConsumer {
    /// Lee frames interleaved `f32` sin asignar memoria ni bloquear.
    ///
    /// Devuelve la cantidad de frames reales leidos antes de rellenar con silencio.
    pub fn pop_frames(&mut self, out_interleaved: &mut [f32]) -> usize {
        let ch = self.channels;
        if ch == 0 || out_interleaved.is_empty() {
            return 0;
        }
        let requested_frames = out_interleaved.len() / ch;
        let available_frames = self.consumer.slots() / ch;
        let to_read_frames = requested_frames.min(available_frames);

        if to_read_frames < requested_frames {
            self.metrics.underruns.fetch_add(1, Ordering::Relaxed);
        }

        if to_read_frames > 0 {
            let n_samples = to_read_frames * ch;
            let read_ok = match self.consumer.read_chunk(n_samples) {
                Ok(chunk) => {
                    let (first, second) = chunk.as_slices();
                    let split = first.len();
                    out_interleaved[..split].copy_from_slice(first);
                    if !second.is_empty() {
                        out_interleaved[split..n_samples].copy_from_slice(second);
                    }
                    chunk.commit_all();
                    true
                }
                Err(_) => false,
            };
            if read_ok {
                self.metrics
                    .frames_read
                    .fetch_add(to_read_frames as u64, Ordering::Relaxed);
                if n_samples < out_interleaved.len() {
                    out_interleaved[n_samples..].fill(0.0);
                }
                let occ = self.consumer.slots() / ch;
                self.metrics
                    .last_occupancy_frames
                    .store(occ, Ordering::Relaxed);
                return to_read_frames;
            }
        }

        out_interleaved.fill(0.0);
        let occ = self.consumer.slots() / ch;
        self.metrics
            .last_occupancy_frames
            .store(occ, Ordering::Relaxed);
        0
    }

    pub fn available_frames(&self) -> usize {
        self.consumer.slots() / self.channels
    }

    pub fn capacity_frames(&self) -> usize {
        self.metrics.capacity_frames
    }

    pub fn occupancy_ratio(&self) -> f64 {
        if self.metrics.capacity_frames == 0 {
            0.0
        } else {
            (self.available_frames() as f64) / (self.metrics.capacity_frames as f64)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.available_frames() == 0
    }

    pub fn metrics(&self) -> &Arc<BufferMetrics> {
        &self.metrics
    }
}

/// Crea un par SPSC lock-free `(productor, consumidor, metricas)` preasignado.
///
/// - **Productor (`AudioRingProducer`)**: propiedad del hilo de captura.
/// - **Consumidor (`AudioRingConsumer`)**: propiedad del hilo de render/ASRC.
/// - **`Arc<BufferMetrics>`**: lectura atomica desde el hilo de control/telemetria.
pub fn audio_ring_buffer(
    capacity_frames: usize,
    channels: usize,
) -> Option<(AudioRingProducer, AudioRingConsumer, Arc<BufferMetrics>)> {
    if capacity_frames == 0 || channels == 0 {
        return None;
    }
    let total_samples = capacity_frames.checked_mul(channels)?;
    let (producer, consumer) = RingBuffer::<f32>::new(total_samples);
    let metrics = Arc::new(BufferMetrics::new(capacity_frames, channels));

    Some((
        AudioRingProducer {
            producer,
            channels,
            capacity_frames,
            metrics: Arc::clone(&metrics),
        },
        AudioRingConsumer {
            consumer,
            channels,
            metrics: Arc::clone(&metrics),
        },
        metrics,
    ))
}
