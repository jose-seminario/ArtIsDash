use crate::realtime::buffer::AudioRingConsumer;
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
    /// - Si `available_frames() < input_frames_next()`, no consume nada, no incrementa
    ///   `underruns` en `BufferMetrics`, no altera `out_interleaved` y no corrompe el estado
    ///   interno de `rubato`.
    /// - Valida canales, tamano de salida y cota `max_input_frames` antes de indexar buffers.
    pub fn try_process_from_ring(
        &mut self,
        consumer: &mut AudioRingConsumer,
        out_interleaved: &mut [f32],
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

        let available = consumer.available_frames();
        if available < needed_in {
            return Ok(AsrcProcessStatus::InsufficientInput {
                needed: needed_in,
                available,
            });
        }

        let in_samples = needed_in.checked_mul(self.channels).ok_or_else(|| {
            AsrcError::Resampler("overflow calculando muestras de entrada".into())
        })?;
        let read = consumer.pop_frames(&mut self.scratch_interleaved[..in_samples]);
        if read != needed_in {
            return Err(AsrcError::IncompleteRead {
                expected: needed_in,
                actual: read,
            });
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
    use super::{AdaptiveResampler, AsrcConfig, AsrcError};
    use crate::realtime::buffer::audio_ring_buffer;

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
