use crate::biquad::{one_pole_coeff, BiquadBand};
use crate::error::DspError;
use crate::limiter::PeakLimiter;
use crate::meters::{AudioMetrics, MeterAccumulator};
use crate::params::{db_to_linear_f64, sanitize_finite, DspParams, EQ_BAND_COUNT};
use serde::{Deserialize, Serialize};

/// Resultado medido al procesar un bloque de audio.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BlockReport {
    pub bypassed: bool,
    pub input: AudioMetrics,
    pub output: AudioMetrics,
    pub last_gain_reduction_db: f64,
    pub max_gain_reduction_db: f64,
    pub lookahead_frames: usize,
}

/// Motor DSP principal de ArtIsDash.
///
/// Cadena de procesamiento en modo `Processed`:
/// `Input Gain (suavizado) -> EQ parametrico 3 bandas -> Limiter -> Output Gain (suavizado)`
///
/// En modo `bypass = true` (`Original`), realiza una copia **bit-exact** (`f32`)
/// de la entrada hacia la salida sin aplicar filtros, ganancia ni retardo.
pub struct DspEngine {
    sample_rate: u32,
    channels: usize,
    bypass: bool,
    input_gain_cur: f64,
    input_gain_target: f64,
    output_gain_cur: f64,
    output_gain_target: f64,
    gain_smooth_coeff: f64,
    bands: [BiquadBand; EQ_BAND_COUNT],
    limiter: PeakLimiter,
    in_meter: MeterAccumulator,
    out_meter: MeterAccumulator,
    scratch_frame: Vec<f64>,
}

impl DspEngine {
    /// Preasigna todos los estados de canal y buffers internos para evitar
    /// asignaciones dinamicas dentro de `process_interleaved`.
    pub fn new(sample_rate: u32, channels: usize, params: DspParams) -> Result<Self, DspError> {
        if sample_rate < 8000 || sample_rate > 384_000 {
            return Err(DspError::InvalidSampleRate(sample_rate));
        }
        if channels == 0 || channels > 16 {
            return Err(DspError::InvalidChannelCount(channels));
        }

        let sr = f64::from(sample_rate);
        let p = params.sanitized(sr);
        let sm = f64::from(p.smoothing_ms);

        let bands = [
            BiquadBand::new(p.eq_bands[0], sr, channels, sm),
            BiquadBand::new(p.eq_bands[1], sr, channels, sm),
            BiquadBand::new(p.eq_bands[2], sr, channels, sm),
        ];

        let in_g = db_to_linear_f64(f64::from(p.input_gain_db));
        let out_g = db_to_linear_f64(f64::from(p.output_gain_db));

        Ok(Self {
            sample_rate,
            channels,
            bypass: p.bypass,
            input_gain_cur: in_g,
            input_gain_target: in_g,
            output_gain_cur: out_g,
            output_gain_target: out_g,
            gain_smooth_coeff: one_pole_coeff(sm, sr),
            bands,
            limiter: PeakLimiter::new(p.limiter, sr, channels),
            in_meter: MeterAccumulator::new(channels),
            out_meter: MeterAccumulator::new(channels),
            scratch_frame: vec![0.0_f64; channels],
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypass
    }

    pub fn lookahead_frames(&self) -> usize {
        if self.bypass {
            0
        } else {
            self.limiter.lookahead_frames()
        }
    }

    /// Actualiza los parametros usando suavizado (sin clics).
    pub fn set_params(&mut self, params: DspParams) {
        let sr = f64::from(self.sample_rate);
        let p = params.sanitized(sr);
        let sm = f64::from(p.smoothing_ms);

        self.bypass = p.bypass;
        self.input_gain_target = db_to_linear_f64(f64::from(p.input_gain_db));
        self.output_gain_target = db_to_linear_f64(f64::from(p.output_gain_db));
        self.gain_smooth_coeff = one_pole_coeff(sm, sr);

        for (band, bp) in self.bands.iter_mut().zip(p.eq_bands.iter()) {
            band.set_smoothing_ms(sm);
            band.set_target(*bp);
        }
        self.limiter.set_params(p.limiter);
    }

    /// Fija los parametros inmediatamente sin rampa (util para tests de estado estacionario
    /// y arranque inicial de procesamiento offline).
    pub fn snap_params(&mut self, params: DspParams) {
        let sr = f64::from(self.sample_rate);
        let p = params.sanitized(sr);
        let sm = f64::from(p.smoothing_ms);

        self.bypass = p.bypass;
        let in_g = db_to_linear_f64(f64::from(p.input_gain_db));
        let out_g = db_to_linear_f64(f64::from(p.output_gain_db));
        self.input_gain_cur = in_g;
        self.input_gain_target = in_g;
        self.output_gain_cur = out_g;
        self.output_gain_target = out_g;
        self.gain_smooth_coeff = one_pole_coeff(sm, sr);

        for (band, bp) in self.bands.iter_mut().zip(p.eq_bands.iter()) {
            band.set_smoothing_ms(sm);
            band.snap_to(*bp);
        }
        self.limiter.set_params(p.limiter);
    }

    /// Acceso de solo lectura a la banda indicada para verificar su respuesta analitica.
    pub fn band(&self, index: usize) -> Option<&BiquadBand> {
        self.bands.get(index)
    }

    /// Reinicia estados internos de filtros, limitador y medidores.
    pub fn reset(&mut self) {
        for band in &mut self.bands {
            band.reset();
        }
        self.limiter.reset();
        self.in_meter.reset();
        self.out_meter.reset();
    }

    /// Procesa un buffer interleaved `input` hacia `output` sin asignaciones dinamicas.
    pub fn process_interleaved(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<BlockReport, DspError> {
        if input.len() != output.len() {
            return Err(DspError::BufferSizeMismatch {
                input_len: input.len(),
                output_len: output.len(),
            });
        }
        if input.len() % self.channels != 0 {
            return Err(DspError::BufferNotAligned {
                len: input.len(),
                channels: self.channels,
            });
        }

        self.in_meter.reset();
        self.out_meter.reset();
        self.limiter.reset_max_gr();

        if self.bypass {
            // Copia estrictamente bit-exact de cada muestra original.
            for (in_chunk, out_chunk) in input
                .chunks_exact(self.channels)
                .zip(output.chunks_exact_mut(self.channels))
            {
                for (ch, (&x, y)) in in_chunk.iter().zip(out_chunk.iter_mut()).enumerate() {
                    *y = x;
                    self.scratch_frame[ch] = f64::from(x);
                }
                self.in_meter.push_frame(&self.scratch_frame);
                self.out_meter.push_frame(&self.scratch_frame);
            }

            return Ok(BlockReport {
                bypassed: true,
                input: self.in_meter.snapshot(),
                output: self.out_meter.snapshot(),
                last_gain_reduction_db: 0.0,
                max_gain_reduction_db: 0.0,
                lookahead_frames: 0,
            });
        }

        let channels = self.channels;
        for (in_chunk, out_chunk) in input
            .chunks_exact(channels)
            .zip(output.chunks_exact_mut(channels))
        {
            // Medir entrada real (incluye NaN/Inf y clipping original antes de sanitizar).
            for (ch, &x) in in_chunk.iter().enumerate() {
                self.scratch_frame[ch] = f64::from(x);
            }
            self.in_meter.push_frame(&self.scratch_frame);

            // Suavizado por frame de ganancias y bandas EQ.
            self.input_gain_cur = smooth_step(
                self.input_gain_cur,
                self.input_gain_target,
                self.gain_smooth_coeff,
            );
            self.output_gain_cur = smooth_step(
                self.output_gain_cur,
                self.output_gain_target,
                self.gain_smooth_coeff,
            );
            for band in &mut self.bands {
                band.tick_smoothing();
            }

            // Input Gain + EQ 3 bandas por canal (sanitizando NaN/Inf de entrada).
            for (ch, &x) in in_chunk.iter().enumerate() {
                let mut s = f64::from(sanitize_finite(x, 0.0)) * self.input_gain_cur;
                for band in &mut self.bands {
                    s = band.process_sample(ch, s);
                }
                self.scratch_frame[ch] = s;
            }

            // Limitador vinculado entre canales.
            self.limiter.process_frame(&mut self.scratch_frame);

            // Output Gain y salida f32 sanitizada.
            for (ch, y) in out_chunk.iter_mut().enumerate() {
                let out_f64 = self.scratch_frame[ch] * self.output_gain_cur;
                let safe = if out_f64.is_finite() { out_f64 } else { 0.0 };
                self.scratch_frame[ch] = safe;
                *y = safe as f32;
            }
            self.out_meter.push_frame(&self.scratch_frame);
        }

        Ok(BlockReport {
            bypassed: false,
            input: self.in_meter.snapshot(),
            output: self.out_meter.snapshot(),
            last_gain_reduction_db: self.limiter.last_gain_reduction_db(),
            max_gain_reduction_db: self.limiter.max_gain_reduction_db(),
            lookahead_frames: self.limiter.lookahead_frames(),
        })
    }
}

#[inline]
fn smooth_step(current: f64, target: f64, coeff: f64) -> f64 {
    let diff = target - current;
    if diff.abs() <= 1e-6 || coeff <= 0.0 {
        return target;
    }
    let next = current + diff * (1.0 - coeff);
    if (target - next).abs() <= 1e-6 {
        target
    } else {
        next
    }
}
