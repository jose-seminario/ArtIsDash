use crate::realtime::buffer::{AudioRingConsumer, ExactPopError};
use crate::realtime::drift::corrected_ratio_from;
use rubato::{
    Resampler, SincFixedOut, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use thiserror::Error;

/// Limite maximo de canales soportado por el adaptador de slices sin asignacion en heap.
pub const MAX_ASRC_CHANNELS: usize = 16;

/// Margen relativo maximo permitido alrededor de la relacion nominal (±4 %, es decir ±40,000 ppm).
const MAX_RELATIVE_RATIO_HEADROOM: f64 = 1.04;

/// Errores del modulo de remuestreo adaptativo (ASRC).
#[derive(Debug, Error)]
pub enum AsrcError {
    #[error("frecuencia de muestreo invalida: entrada={input_hz} Hz, salida={output_hz} Hz")]
    InvalidSampleRate { input_hz: u32, output_hz: u32 },

    #[error("numero de canales no soportado: {0} (rango 1..={MAX_ASRC_CHANNELS})")]
    InvalidChannels(usize),

    #[error("tamano de bloque de salida invalido: {0}")]
    InvalidChunkSize(usize),

    #[error("buffer de salida insuficiente: requerido={required}, recibido={actual}")]
    OutputBufferTooSmall { required: usize, actual: usize },

    #[error("canales incompatibles con el ring buffer: esperado={expected}, recibido={actual}")]
    ChannelMismatch { expected: usize, actual: usize },

    #[error("insuficientes frames en ring buffer: requeridos={needed}, disponibles={available}")]
    InsufficientInput { needed: usize, available: usize },

    #[error("frames requeridos fuera de limite preasignado: requeridos={needed}, maximo={max}")]
    InputFramesOutOfBounds { needed: usize, max: usize },

    #[error("lectura incompleta desde ring buffer SPSC: esperados={expected}, leidos={actual}")]
    IncompleteRead { expected: usize, actual: usize },

    #[error("salida inesperada de rubato: esperados={expected}, escritos={actual}")]
    IncompleteOutput { expected: usize, actual: usize },

    #[error("error interno de rubato: {0}")]
    Resampler(String),
}

/// Resultado explicito al intentar procesar un bloque ASRC desde el ring buffer SPSC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsrcProcessStatus {
    /// Se consumieron `consumed` frames y se escribieron `written` frames en la salida.
    Processed { consumed: usize, written: usize },
    /// No habia suficientes frames disponibles; no se consumio ni se altero el resampler.
    InsufficientInput { needed: usize, available: usize },
}

/// Configuracion de calidad del remuestreador sinc asincrono (`rubato::SincFixedOut`).
#[derive(Debug, Clone, Copy)]
pub struct AsrcConfig {
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    pub channels: usize,
    pub output_chunk_frames: usize,
    /// Longitud del filtro sinc (ej. 64 baja latencia/bajo CPU, 128/256 mayor atenuacion alias).
    pub sinc_len: usize,
    pub oversampling_factor: usize,
    pub f_cutoff: f32,
}

impl AsrcConfig {
    pub fn balanced(
        input_sr: u32,
        output_sr: u32,
        channels: usize,
        output_chunk_frames: usize,
    ) -> Self {
        Self {
            input_sample_rate: input_sr,
            output_sample_rate: output_sr,
            channels,
            output_chunk_frames,
            sinc_len: 64,
            oversampling_factor: 128,
            f_cutoff: 0.92,
        }
    }
}

/// Remuestreador adaptativo preasignado sobre `rubato::SincFixedOut<f32>`.
///
/// Separa de forma explicita:
/// - `nominal_ratio = output_sample_rate / input_sample_rate`
/// - `current_correction_rel` (correccion pequena procedente del controlador PI)
///
/// Todo el almacenamiento de trabajo (`scratch_interleaved`, `input_deinterleaved`,
/// `output_deinterleaved`) se preasigna en `new()` para evitar asignaciones en cada bloque.
pub struct AdaptiveResampler {
    resampler: SincFixedOut<f32>,
    channels: usize,
    output_chunk_frames: usize,
    max_input_frames: usize,
    nominal_ratio: f64,
    current_correction_rel: f64,
    current_ratio: f64,
    scratch_interleaved: Vec<f32>,
    input_deinterleaved: Vec<Vec<f32>>,
    output_deinterleaved: Vec<Vec<f32>>,
}

impl AdaptiveResampler {
    pub fn new(cfg: AsrcConfig) -> Result<Self, AsrcError> {
        if !(8_000..=384_000).contains(&cfg.input_sample_rate)
            || !(8_000..=384_000).contains(&cfg.output_sample_rate)
        {
            return Err(AsrcError::InvalidSampleRate {
                input_hz: cfg.input_sample_rate,
                output_hz: cfg.output_sample_rate,
            });
        }
        if cfg.channels == 0 || cfg.channels > MAX_ASRC_CHANNELS {
            return Err(AsrcError::InvalidChannels(cfg.channels));
        }
        if cfg.output_chunk_frames == 0 {
            return Err(AsrcError::InvalidChunkSize(0));
        }

        let nominal_ratio = f64::from(cfg.output_sample_rate) / f64::from(cfg.input_sample_rate);
        let sinc_params = SincInterpolationParameters {
            sinc_len: cfg.sinc_len.max(16),
            f_cutoff: cfg.f_cutoff.clamp(0.5, 0.99),
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: cfg.oversampling_factor.max(32),
            window: WindowFunction::BlackmanHarris2,
        };

        let resampler = SincFixedOut::<f32>::new(
            nominal_ratio,
            MAX_RELATIVE_RATIO_HEADROOM,
            sinc_params,
            cfg.output_chunk_frames,
            cfg.channels,
        )
        .map_err(|e| AsrcError::Resampler(e.to_string()))?;

        let max_in = resampler.input_frames_max().max(cfg.output_chunk_frames);
        let scratch_interleaved = vec![0.0_f32; max_in * cfg.channels];
        let input_deinterleaved = vec![vec![0.0_f32; max_in]; cfg.channels];
        let output_deinterleaved = resampler.output_buffer_allocate(true);

        Ok(Self {
            resampler,
            channels: cfg.channels,
            output_chunk_frames: cfg.output_chunk_frames,
            max_input_frames: max_in,
            nominal_ratio,
            current_correction_rel: 0.0,
            current_ratio: nominal_ratio,
            scratch_interleaved,
            input_deinterleaved,
            output_deinterleaved,
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn nominal_ratio(&self) -> f64 {
        self.nominal_ratio
    }

    pub fn current_correction_rel(&self) -> f64 {
        self.current_correction_rel
    }

    pub fn current_ratio(&self) -> f64 {
        self.current_ratio
    }

    pub fn output_chunk_frames(&self) -> usize {
        self.output_chunk_frames
    }

    pub fn input_frames_next(&self) -> usize {
        self.resampler.input_frames_next()
    }

    pub fn input_frames_max(&self) -> usize {
        self.max_input_frames
    }

    /// Ajusta de forma gradual (`ramp = true`) la correccion relativa de drift.
    pub fn set_drift_correction(&mut self, correction_rel: f64) -> Result<f64, AsrcError> {
        let safe_corr = if correction_rel.is_finite() {
            correction_rel.clamp(-0.02, 0.02)
        } else {
            0.0
        };
        let min_r = self.nominal_ratio / (MAX_RELATIVE_RATIO_HEADROOM - 0.005);
        let max_r = self.nominal_ratio * (MAX_RELATIVE_RATIO_HEADROOM - 0.005);
        let target_ratio = corrected_ratio_from(self.nominal_ratio, safe_corr).clamp(min_r, max_r);

        if (target_ratio - self.current_ratio).abs() > 1e-10 {
            self.resampler
                .set_resample_ratio(target_ratio, true)
                .map_err(|e| AsrcError::Resampler(e.to_string()))?;
            self.current_ratio = target_ratio;
        }
        self.current_correction_rel = safe_corr;
        Ok(self.current_ratio)
    }

    /// Extrae exactamente `input_frames_next()` frames del ring buffer SPSC y escribe
    /// `output_chunk_frames` interleaved sin asignaciones en heap.
    ///
    /// Si no hay suficientes frames disponibles, NO consume del ring, NO introduce ceros
    /// en el historial sinc y devuelve `Err(AsrcError::InsufficientInput { .. })`.
    /// En caminos en tiempo real se recomienda `try_process_from_ring()`.
    pub fn process_from_ring(
        &mut self,
        consumer: &mut AudioRingConsumer,
        out_interleaved: &mut [f32],
    ) -> Result<(usize, usize), AsrcError> {
        match self.try_process_from_ring(consumer, out_interleaved)? {
            AsrcProcessStatus::Processed { consumed, written } => Ok((consumed, written)),
            AsrcProcessStatus::InsufficientInput { needed, available } => {
                Err(AsrcError::InsufficientInput { needed, available })
            }
        }
    }

    /// Intenta extraer `input_frames_next()` frames del ring buffer SPSC y procesar un bloque
    /// de salida fijo sin asignaciones en heap, sin locks y sin `unsafe`.
    ///
    /// Delega en `try_process_from_ring_bounded()` usando la disponibilidad leida en este
    /// instante. Cuando el llamador deba respetar una fotografia `C1` tomada antes de
    /// consultar `SPSC_in_markers`, debe llamar directamente a `try_process_from_ring_bounded()`.
    pub fn try_process_from_ring(
        &mut self,
        consumer: &mut AudioRingConsumer,
        out_interleaved: &mut [f32],
    ) -> Result<AsrcProcessStatus, AsrcError> {
        let available = consumer.available_frames();
        self.try_process_from_ring_bounded(consumer, out_interleaved, available)
    }

    /// Variante acotada de `try_process_from_ring()` que NO vuelve a consultar
    /// `consumer.available_frames()` internamente.
    ///
    /// Garantiza que nunca se consuman mas de `available_frames_snapshot` frames
    /// (por ejemplo, la fotografia `C1` recortada por una frontera `SegmentBoundary`).
    /// - Si `available_frames_snapshot < input_frames_next()`, no consume nada, no rellena
    ///   con ceros, no modifica `out_interleaved` y no altera el estado sinc de `rubato`.
    /// - Conserva todas las validaciones de buffer, canales, `max_input_frames`,
    ///   `IncompleteRead` e `IncompleteOutput`.
    pub fn try_process_from_ring_bounded(
        &mut self,
        consumer: &mut AudioRingConsumer,
        out_interleaved: &mut [f32],
        available_frames_snapshot: usize,
    ) -> Result<AsrcProcessStatus, AsrcError> {
        let required_out = self
            .output_chunk_frames
            .checked_mul(self.channels)
            .ok_or_else(|| AsrcError::Resampler("overflow calculando buffer de salida".into()))?;
        if out_interleaved.len() < required_out {
            return Err(AsrcError::OutputBufferTooSmall {
                required: required_out,
                actual: out_interleaved.len(),
            });
        }
        let consumer_channels = consumer.metrics().channels();
        if consumer_channels != self.channels {
            return Err(AsrcError::ChannelMismatch {
                expected: self.channels,
                actual: consumer_channels,
            });
        }

        let needed_in = self.resampler.input_frames_next();
        if needed_in > self.max_input_frames {
            return Err(AsrcError::InputFramesOutOfBounds {
                needed: needed_in,
                max: self.max_input_frames,
            });
        }

        if available_frames_snapshot < needed_in {
            return Ok(AsrcProcessStatus::InsufficientInput {
                needed: needed_in,
                available: available_frames_snapshot,
            });
        }

        let in_samples = needed_in.checked_mul(self.channels).ok_or_else(|| {
            AsrcError::Resampler("overflow calculando muestras de entrada".into())
        })?;
        match consumer.pop_frames_exact(&mut self.scratch_interleaved[..in_samples]) {
            Ok(read) if read == needed_in => {}
            Ok(read) => {
                return Err(AsrcError::IncompleteRead {
                    expected: needed_in,
                    actual: read,
                });
            }
            Err(ExactPopError::InsufficientFrames { available, .. }) => {
                return Err(AsrcError::IncompleteRead {
                    expected: needed_in,
                    actual: available,
                });
            }
            Err(ExactPopError::InvalidLayout { .. }) => {
                return Err(AsrcError::ChannelMismatch {
                    expected: self.channels,
                    actual: consumer_channels,
                });
            }
        }

        let (consumed, written) = self.process_scratch_into(needed_in, out_interleaved)?;
        Ok(AsrcProcessStatus::Processed { consumed, written })
    }

    fn process_scratch_into(
        &mut self,
        needed_in: usize,
        out_interleaved: &mut [f32],
    ) -> Result<(usize, usize), AsrcError> {
        if needed_in > self.max_input_frames {
            return Err(AsrcError::InputFramesOutOfBounds {
                needed: needed_in,
                max: self.max_input_frames,
            });
        }
        let required_out = self.output_chunk_frames * self.channels;
        if out_interleaved.len() < required_out {
            return Err(AsrcError::OutputBufferTooSmall {
                required: required_out,
                actual: out_interleaved.len(),
            });
        }

        // Deinterleave en buffers preasignados sanitizando NaN/Inf.
        for frame in 0..needed_in {
            let base = frame * self.channels;
            for ch in 0..self.channels {
                let s = self.scratch_interleaved[base + ch];
                self.input_deinterleaved[ch][frame] = if s.is_finite() { s } else { 0.0 };
            }
        }

        // Adaptador de slices en stack (cero asignacion en heap) con longitud exacta `needed_in`.
        let empty: &[f32] = &[];
        let mut in_refs = [empty; MAX_ASRC_CHANNELS];
        for (slot, ch_buf) in in_refs
            .iter_mut()
            .zip(self.input_deinterleaved.iter())
            .take(self.channels)
        {
            *slot = &ch_buf[..needed_in];
        }

        let (consumed, written) = self
            .resampler
            .process_into_buffer(
                &in_refs[..self.channels],
                &mut self.output_deinterleaved,
                None,
            )
            .map_err(|e| AsrcError::Resampler(e.to_string()))?;

        // Contrato verificado en `rubato 0.15.0` (`src/asynchro_sinc.rs:632-789`):
        // tras `validate_buffers(...)`, `SincFixedOut::process_into_buffer()` recorre
        // siempre `0..self.chunk_size` y devuelve `Ok((input_frames_used, self.chunk_size))`.
        // Esta comprobacion defensiva falla explicitamente (sin rellenar con ceros ni
        // modificar `out_interleaved`) si una version futura o anomalia devolviera un
        // conteo distinto a `output_chunk_frames`.
        if written != self.output_chunk_frames {
            return Err(AsrcError::IncompleteOutput {
                expected: self.output_chunk_frames,
                actual: written,
            });
        }

        // Interleave al buffer de salida sanitizando NaN/Inf.
        for frame in 0..self.output_chunk_frames {
            let base = frame * self.channels;
            for ch in 0..self.channels {
                let s = self.output_deinterleaved[ch][frame];
                out_interleaved[base + ch] = if s.is_finite() { s } else { 0.0 };
            }
        }

        Ok((consumed, self.output_chunk_frames))
    }

    /// Restablece el estado interno de `rubato`, los buffers de trabajo y el estado de drift
    /// (`current_correction_rel = 0.0`, `current_ratio = nominal_ratio`).
    ///
    /// En `rubato 0.15.0`, `SincFixedOut::reset()` reinicia tambien `resample_ratio` y
    /// `target_ratio` a `resample_ratio_original` (= `nominal_ratio`) sin asignaciones en heap.
    pub fn reset(&mut self) {
        self.resampler.reset();
        self.current_correction_rel = 0.0;
        self.current_ratio = self.nominal_ratio;
        self.scratch_interleaved.fill(0.0);
        for ch in &mut self.input_deinterleaved {
            ch.fill(0.0);
        }
        for ch in &mut self.output_deinterleaved {
            ch.fill(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AdaptiveResampler, AsrcConfig, AsrcError, AsrcProcessStatus};
    use crate::realtime::buffer::audio_ring_buffer;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn channels_getter_matches_configuration() {
        for ch in [1_usize, 2, 6, 8] {
            let asrc =
                AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, ch, 256)).unwrap();
            assert_eq!(asrc.channels(), ch);
        }
    }

    #[test]
    fn bounded_processes_when_sufficient_and_preserves_output_and_sinc_when_insufficient() {
        let total_frames = 2048_usize;
        let mut signal = vec![0.0_f32; total_frames * 2];
        for f in 0..total_frames {
            let s =
                (0.5 * (2.0 * std::f64::consts::PI * 500.0 * (f as f64) / 44_100.0).sin()) as f32;
            signal[f * 2] = s;
            signal[f * 2 + 1] = -s;
        }

        let mut ref_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
        let mut test_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
        let (mut ref_prod, mut ref_cons, _) = audio_ring_buffer(4096, 2).unwrap();
        let (mut test_prod, mut test_cons, test_metrics) = audio_ring_buffer(4096, 2).unwrap();
        assert_eq!(ref_prod.push_frames(&signal), total_frames);
        assert_eq!(test_prod.push_frames(&signal), total_frames);

        let n1 = test_asrc.input_frames_next();
        let sentinel = 0.31415_f32;
        let mut ref_out = vec![0.0_f32; 256 * 2];
        let mut test_out = vec![sentinel; 256 * 2];

        // Fotografia menor que `n1` aunque el ring si tenga frames: NO debe consumir ni mutar.
        let status = test_asrc
            .try_process_from_ring_bounded(&mut test_cons, &mut test_out, n1 - 1)
            .unwrap();
        assert_eq!(
            status,
            AsrcProcessStatus::InsufficientInput {
                needed: n1,
                available: n1 - 1
            }
        );
        assert_eq!(test_cons.available_frames(), total_frames);
        assert_eq!(test_metrics.frames_read(), 0);
        assert!(test_out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));

        // Con fotografia suficiente, procesa identico bit a bit a la referencia continua.
        let r1 = ref_asrc
            .try_process_from_ring_bounded(&mut ref_cons, &mut ref_out, n1)
            .unwrap();
        let t1 = test_asrc
            .try_process_from_ring_bounded(&mut test_cons, &mut test_out, n1)
            .unwrap();
        assert_eq!(
            r1,
            AsrcProcessStatus::Processed {
                consumed: n1,
                written: 256
            }
        );
        assert_eq!(r1, t1);
        for (&a, &b) in ref_out.iter().zip(test_out.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn bounded_never_consumes_frames_published_after_c1_snapshot() {
        let mut asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
        let needed = asrc.input_frames_next();
        let old_frames = needed - 10;
        let (mut prod, mut cons, metrics) = audio_ring_buffer(4096, 2).unwrap();

        let (step1_tx, step1_rx) = mpsc::sync_channel::<()>(0);
        let (step2_tx, step2_rx) = mpsc::sync_channel::<()>(0);

        // Hilo productor determinista (sin sleeps).
        let prod_handle = thread::spawn(move || {
            let old = vec![0.25_f32; old_frames * 2];
            assert_eq!(prod.push_frames(&old), old_frames);
            step1_tx.send(()).unwrap();

            // Espera a que el consumidor haya tomado C1 antes de publicar frames nuevos.
            step2_rx.recv().unwrap();
            let new_frames = vec![0.75_f32; needed * 2];
            assert_eq!(prod.push_frames(&new_frames), needed);
        });

        step1_rx.recv().unwrap();
        let c1_snapshot = cons.available_frames();
        assert_eq!(c1_snapshot, old_frames);

        // Desbloquear al productor para que publique frames nuevos ANTES de llamar a ASRC.
        step2_tx.send(()).unwrap();
        prod_handle.join().unwrap();

        // El ring ya tiene `old_frames + needed` (> `needed`), pero C1 fue `old_frames`.
        assert_eq!(cons.available_frames(), old_frames + needed);

        let sentinel = -0.625_f32;
        let mut out = vec![sentinel; 256 * 2];
        let res = asrc
            .try_process_from_ring_bounded(&mut cons, &mut out, c1_snapshot)
            .unwrap();
        assert_eq!(
            res,
            AsrcProcessStatus::InsufficientInput {
                needed,
                available: c1_snapshot
            }
        );
        assert_eq!(cons.available_frames(), old_frames + needed);
        assert_eq!(metrics.frames_read(), 0);
        assert_eq!(metrics.underruns(), 0);
        assert!(out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));
    }

    #[test]
    fn bounded_reports_incomplete_read_when_snapshot_exceeds_real_frames() {
        let mut asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
        let needed = asrc.input_frames_next();
        let (mut prod, mut cons, metrics) = audio_ring_buffer(2048, 2).unwrap();
        let partial = needed - 4;
        assert_eq!(prod.push_frames(&vec![0.1_f32; partial * 2]), partial);

        let scratch_sentinel = -0.444_f32;
        asrc.scratch_interleaved.fill(scratch_sentinel);
        let sentinel = 0.5_f32;
        let mut out = vec![sentinel; 256 * 2];
        let err = asrc
            .try_process_from_ring_bounded(&mut cons, &mut out, needed)
            .unwrap_err();
        assert!(matches!(
            err,
            AsrcError::IncompleteRead {
                expected,
                actual
            } if expected == needed && actual == partial
        ));
        // Operacion all-or-nothing: cero frames consumidos, metricas intactas y buffers intactos.
        assert_eq!(cons.available_frames(), partial);
        assert_eq!(metrics.frames_read(), 0);
        assert_eq!(metrics.underruns(), 0);
        assert!(asrc
            .scratch_interleaved
            .iter()
            .all(|&s| s.to_bits() == scratch_sentinel.to_bits()));
        assert!(out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));
    }

    #[test]
    fn bounded_preserves_sinc_and_output_across_incomplete_read_after_first_block() {
        let total_frames = 4096_usize;
        let mut signal = vec![0.0_f32; total_frames * 2];
        for f in 0..total_frames {
            let s =
                (0.45 * (2.0 * std::f64::consts::PI * 750.0 * (f as f64) / 44_100.0).sin()) as f32;
            signal[f * 2] = s;
            signal[f * 2 + 1] = -s;
        }

        let mut ref_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
        let mut test_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
        let (mut ref_prod, mut ref_cons, _) = audio_ring_buffer(8192, 2).unwrap();
        let (mut test_prod, mut test_cons, test_metrics) = audio_ring_buffer(8192, 2).unwrap();
        assert_eq!(ref_prod.push_frames(&signal), total_frames);

        // Procesar primer bloque `n1` para poblar la historia real del filtro sinc.
        let n1 = test_asrc.input_frames_next();
        assert_eq!(test_prod.push_frames(&signal[..n1 * 2]), n1);
        let mut ref_out = vec![0.0_f32; 256 * 2];
        let mut test_out = vec![0.0_f32; 256 * 2];
        assert_eq!(
            ref_asrc
                .try_process_from_ring_bounded(&mut ref_cons, &mut ref_out, n1)
                .unwrap(),
            AsrcProcessStatus::Processed {
                consumed: n1,
                written: 256
            }
        );
        assert_eq!(
            test_asrc
                .try_process_from_ring_bounded(&mut test_cons, &mut test_out, n1)
                .unwrap(),
            AsrcProcessStatus::Processed {
                consumed: n1,
                written: 256
            }
        );

        // Alimentar `n2 - 5` frames y forzar `IncompleteRead` con un snapshot inflado (`n2`).
        let n2 = test_asrc.input_frames_next();
        let partial = n2 - 5;
        assert_eq!(
            test_prod.push_frames(&signal[n1 * 2..(n1 + partial) * 2]),
            partial
        );
        let sentinel = 0.222_f32;
        test_out.fill(sentinel);
        let err = test_asrc
            .try_process_from_ring_bounded(&mut test_cons, &mut test_out, n2)
            .unwrap_err();
        assert!(matches!(
            err,
            AsrcError::IncompleteRead { expected, actual } if expected == n2 && actual == partial
        ));
        assert_eq!(test_cons.available_frames(), partial);
        assert_eq!(test_metrics.frames_read(), n1 as u64);
        assert_eq!(test_metrics.underruns(), 0);
        assert!(test_out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));

        // Completar los frames restantes y comprobar continuidad sinc bit-exacta en n2 y n3.
        let rest_start = n1 + partial;
        assert_eq!(
            test_prod.push_frames(&signal[rest_start * 2..]),
            total_frames - rest_start
        );
        for _ in 0..2 {
            let n = test_asrc.input_frames_next();
            let r = ref_asrc
                .try_process_from_ring_bounded(&mut ref_cons, &mut ref_out, n)
                .unwrap();
            let t = test_asrc
                .try_process_from_ring_bounded(&mut test_cons, &mut test_out, n)
                .unwrap();
            assert_eq!(r, t);
            for (&a, &b) in ref_out.iter().zip(test_out.iter()) {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "continuidad sinc rota tras IncompleteRead"
                );
            }
        }
    }

    #[test]
    fn rejects_needed_in_exceeding_max_input_frames_without_consuming() {
        let mut asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
        let needed = asrc.input_frames_next();
        let (mut prod, mut cons, metrics) = audio_ring_buffer(2048, 2).unwrap();
        let data = vec![0.25_f32; needed * 2];
        assert_eq!(prod.push_frames(&data), needed);

        // Reducir artificialmente el limite interno para comprobar la guarda anti-panic.
        asrc.max_input_frames = needed.saturating_sub(1);
        let mut out = vec![0.0_f32; 256 * 2];
        let err = asrc.try_process_from_ring(&mut cons, &mut out).unwrap_err();
        assert!(matches!(err, AsrcError::InputFramesOutOfBounds { .. }));
        assert_eq!(cons.available_frames(), needed);
        assert_eq!(metrics.frames_read(), 0);
        assert_eq!(metrics.underruns(), 0);
    }
}
