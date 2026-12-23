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

    #[error("error interno de rubato: {0}")]
    Resampler(String),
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

    /// Extrae `input_frames_next()` frames del ring buffer SPSC, ejecuta el remuestreo
    /// sin asignaciones en heap y escribe exactamente `output_chunk_frames` interleaved.
    ///
    /// Devuelve `(input_frames_requested, output_frames_written)`.
    pub fn process_from_ring(
        &mut self,
        consumer: &mut AudioRingConsumer,
        out_interleaved: &mut [f32],
    ) -> Result<(usize, usize), AsrcError> {
        let required_out = self.output_chunk_frames * self.channels;
        if out_interleaved.len() < required_out {
            return Err(AsrcError::OutputBufferTooSmall {
                required: required_out,
                actual: out_interleaved.len(),
            });
        }

        let needed_in = self.resampler.input_frames_next();
        let in_samples = needed_in * self.channels;
        let _read = consumer.pop_frames(&mut self.scratch_interleaved[..in_samples]);

        // Deinterleave en buffers preasignados.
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

        // Interleave al buffer de salida sanitizando NaN/Inf.
        let out_frames = written.min(self.output_chunk_frames);
        for frame in 0..out_frames {
            let base = frame * self.channels;
            for ch in 0..self.channels {
                let s = self.output_deinterleaved[ch][frame];
                out_interleaved[base + ch] = if s.is_finite() { s } else { 0.0 };
            }
        }
        if out_frames < self.output_chunk_frames {
            out_interleaved[out_frames * self.channels..required_out].fill(0.0);
        }

        Ok((consumed, out_frames))
    }

    pub fn reset(&mut self) {
        self.resampler.reset();
        self.scratch_interleaved.fill(0.0);
        for ch in &mut self.input_deinterleaved {
            ch.fill(0.0);
        }
        for ch in &mut self.output_deinterleaved {
            ch.fill(0.0);
        }
    }
}
