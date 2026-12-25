use crate::biquad::{one_pole_coeff, BiquadBand};
use crate::error::DspError;
use crate::limiter::PeakLimiter;
use crate::meters::{AudioMetrics, MeterAccumulator};
use crate::params::{db_to_linear_f64, sanitize_finite, DspParams, EQ_BAND_COUNT};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// Duracion fija del crossfade de bypass alineado en tiempo en modo RT (5.0 ms).
pub const BYPASS_CROSSFADE_MS: f64 = 5.0;

/// Suavizado minimo obligatorio en modo RT (5.0 ms) para impedir resets abruptos
/// de `FilterKind` o saltos de coeficientes por `smoothing_ms == 0.0`.
pub const RT_MIN_SMOOTHING_MS: f32 = 5.0;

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
/// `Input Gain (suavizado) -> EQ parametrico 3 bandas -> Output Gain (suavizado) -> Limiter`
///
/// Modos de bypass:
/// - **Offline (`process_interleaved`):** copia **bit-exact** (`f32`) inmediata sin retardo.
/// - **Tiempo real (`new_realtime` + `process_interleaved_rt`):** fija `fixed_lookahead_frames`
///   durante toda la sesion, retrasa la ruta `dry` exactamente esos mismos frames mediante
///   `bypass_delay_buf` y realiza un crossfade coseno alzado de `5.0 ms` entre `dry` y `wet`
///   sin alterar la latencia ni reiniciar el estado del DSP.
///
/// Todas las asignaciones de memoria (`bands`, `limiter`, `bypass_delay_buf`, buffers de frame
/// y medidores) se realizan exclusivamente en `new()` / `new_realtime()`.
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
    // Estado preasignado para bypass alineado en tiempo (modo RT).
    fixed_lookahead_frames: usize,
    bypass_delay_buf: Vec<f64>,
    bypass_write_pos: usize,
    dry_frame: Vec<f64>,
    bypass_progress: f64,
    bypass_xfade_step: f64,
    lookahead_change_pending: bool,
}

impl DspEngine {
    /// Preasigna todos los estados de canal y buffers internos para evitar
    /// asignaciones dinamicas dentro de `process_interleaved` / `process_interleaved_rt`.
    pub fn new(sample_rate: u32, channels: usize, params: DspParams) -> Result<Self, DspError> {
        if !(8000..=384_000).contains(&sample_rate) {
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
        let limiter = PeakLimiter::new(p.limiter, sr, channels);
        let fixed_lookahead_frames = limiter.lookahead_frames_for_ms(p.limiter.lookahead_ms);
        let bypass_delay_len = (fixed_lookahead_frames + 1) * channels;
        let xfade_frames = ((BYPASS_CROSSFADE_MS * 0.001 * sr).round() as usize).max(1);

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
            limiter,
            in_meter: MeterAccumulator::new(channels),
            out_meter: MeterAccumulator::new(channels),
            scratch_frame: vec![0.0_f64; channels],
            fixed_lookahead_frames,
            bypass_delay_buf: vec![0.0_f64; bypass_delay_len],
            bypass_write_pos: 0,
            dry_frame: vec![0.0_f64; channels],
            bypass_progress: if p.bypass { 1.0 } else { 0.0 },
            bypass_xfade_step: 1.0 / (xfade_frames as f64),
            lookahead_change_pending: false,
        })
    }

    /// Crea una instancia configurada para tiempo real con `lookahead_frames` fijo
    /// durante toda la sesion (no cambia al desactivar el limitador ni al alternar bypass)
    /// y un minimo obligatorio de `RT_MIN_SMOOTHING_MS` (5.0 ms).
    pub fn new_realtime(
        sample_rate: u32,
        channels: usize,
        params: DspParams,
    ) -> Result<Self, DspError> {
        let mut rt_params = params;
        rt_params.smoothing_ms = clamp_rt_smoothing_ms(rt_params.smoothing_ms);
        let mut engine = Self::new(sample_rate, channels, rt_params)?;
        engine.limiter.lock_lookahead_frames();
        Ok(engine)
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

    pub fn fixed_lookahead_frames(&self) -> usize {
        self.fixed_lookahead_frames
    }

    pub fn lookahead_change_pending(&self) -> bool {
        self.lookahead_change_pending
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

    /// Actualiza parametros en modo RT manteniendo `fixed_lookahead_frames` inmutable
    /// y `smoothing_ms >= RT_MIN_SMOOTHING_MS` (5.0 ms) sin alterar el `xfade_len` de una
    /// transicion ya iniciada.
    ///
    /// Devuelve `true` si `params.limiter.lookahead_ms` solicita un retardo distinto
    /// al fijado para la sesion (en cuyo caso se ignora y se marca `lookahead_change_pending`
    /// para que el supervisor reconstruya el pipeline fuera del hilo RT).
    pub fn set_params_rt(&mut self, params: DspParams) -> bool {
        let sr = f64::from(self.sample_rate);
        let mut p = params.sanitized(sr);
        p.smoothing_ms = clamp_rt_smoothing_ms(p.smoothing_ms);
        let requested_la = self.limiter.lookahead_frames_for_ms(p.limiter.lookahead_ms);
        let changed = requested_la != self.fixed_lookahead_frames;
        self.lookahead_change_pending |= changed;

        self.limiter.lock_lookahead_frames();
        self.set_params(p);
        changed
    }

    /// Fija los parametros inmediatamente sin rampa (util para tests de estado estacionario
    /// y arranque inicial de procesamiento offline).
    pub fn snap_params(&mut self, params: DspParams) {
        let sr = f64::from(self.sample_rate);
        let p = params.sanitized(sr);
        let sm = f64::from(p.smoothing_ms);

        self.bypass = p.bypass;
        self.bypass_progress = if p.bypass { 1.0 } else { 0.0 };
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

    /// Reinicia estados internos de filtros, limitador, linea de bypass y medidores.
    pub fn reset(&mut self) {
        for band in &mut self.bands {
            band.reset();
        }
        self.limiter.reset();
        self.bypass_delay_buf.fill(0.0);
        self.bypass_write_pos = 0;
        self.dry_frame.fill(0.0);
        self.in_meter.reset();
        self.out_meter.reset();
    }

    /// Procesa un buffer interleaved `input` hacia `output` sin asignaciones dinamicas
    /// (modo offline: `bypass = true` realiza copia bit-exact inmediata sin retardo).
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

        self.in_meter.reset_stats_keep_history();
        self.out_meter.reset_stats_keep_history();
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

            // Input Gain + EQ 3 bandas por canal (sanitizando NaN/Inf de entrada) + Output Gain.
            for (ch, &x) in in_chunk.iter().enumerate() {
                let mut s = f64::from(sanitize_finite(x, 0.0)) * self.input_gain_cur;
                for band in &mut self.bands {
                    s = band.process_sample(ch, s);
                }
                self.scratch_frame[ch] = s * self.output_gain_cur;
            }

            // Limitador vinculado entre canales (ultima etapa de ganancia).
            self.limiter.process_frame(&mut self.scratch_frame);

            // Salida f32 sanitizada.
            for (ch, y) in out_chunk.iter_mut().enumerate() {
                let out_f64 = self.scratch_frame[ch];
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

    /// Procesa un bloque en modo tiempo real con latencia constante `fixed_lookahead_frames`
    /// y crossfade coseno alzado de `BYPASS_CROSSFADE_MS` entre `dry` alineado y `wet`.
    ///
    /// - Nunca asigna memoria ni usa locks bloqueantes.
    /// - Mantiene vivos los estados del DSP y la linea de retardo aunque `bypass == true`.
    /// - No desactiva ASRC (responsabilidad de capas superiores).
    pub fn process_interleaved_rt(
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

        self.limiter.lock_lookahead_frames();
        self.in_meter.reset_stats_keep_history();
        self.out_meter.reset_stats_keep_history();
        self.limiter.reset_max_gr();

        let channels = self.channels;
        let la_frames = self.fixed_lookahead_frames;
        let bypass_cap = la_frames + 1;

        for (in_chunk, out_chunk) in input
            .chunks_exact(channels)
            .zip(output.chunks_exact_mut(channels))
        {
            // 1. Medir entrada real (incluyendo NaN/Inf y clipping) y alimentar linea dry alineada.
            for (ch, &x) in in_chunk.iter().enumerate() {
                self.scratch_frame[ch] = f64::from(x);
            }
            self.in_meter.push_frame(&self.scratch_frame);

            if la_frames > 0 {
                let read_pos = (self.bypass_write_pos + bypass_cap - la_frames) % bypass_cap;
                let write_offset = self.bypass_write_pos * channels;
                let read_offset = read_pos * channels;
                for (ch, &x) in in_chunk.iter().enumerate() {
                    self.bypass_delay_buf[write_offset + ch] = f64::from(sanitize_finite(x, 0.0));
                    self.dry_frame[ch] = self.bypass_delay_buf[read_offset + ch];
                }
                self.bypass_write_pos = (self.bypass_write_pos + 1) % bypass_cap;
            } else {
                for (ch, &x) in in_chunk.iter().enumerate() {
                    self.dry_frame[ch] = f64::from(sanitize_finite(x, 0.0));
                }
            }

            // 2. Avanzar rampa de bypass (0.0 = wet, 1.0 = dry).
            let target_prog = if self.bypass { 1.0 } else { 0.0 };
            if self.bypass_progress < target_prog {
                self.bypass_progress = (self.bypass_progress + self.bypass_xfade_step).min(1.0);
            } else if self.bypass_progress > target_prog {
                self.bypass_progress = (self.bypass_progress - self.bypass_xfade_step).max(0.0);
            }
            let bypass_mix = 0.5 * (1.0 - (PI * self.bypass_progress).cos());

            // 3. Mantener siempre vivo el camino wet para evitar saltos de estado al reactivar.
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

            for (ch, &x) in in_chunk.iter().enumerate() {
                let mut s = f64::from(sanitize_finite(x, 0.0)) * self.input_gain_cur;
                for band in &mut self.bands {
                    s = band.process_sample(ch, s);
                }
                self.scratch_frame[ch] = s * self.output_gain_cur;
            }

            self.limiter.process_frame(&mut self.scratch_frame);

            // 4. Mezcla alineada temporalmente entre wet y dry_aligned.
            for (ch, y) in out_chunk.iter_mut().enumerate() {
                let wet = self.scratch_frame[ch];
                let dry = self.dry_frame[ch];
                let blended = if bypass_mix <= 0.0 {
                    wet
                } else if bypass_mix >= 1.0 {
                    dry
                } else {
                    wet + (dry - wet) * bypass_mix
                };
                let safe = if blended.is_finite() { blended } else { 0.0 };
                self.scratch_frame[ch] = safe;
                *y = safe as f32;
            }
            self.out_meter.push_frame(&self.scratch_frame);
        }

        Ok(BlockReport {
            bypassed: self.bypass && self.bypass_progress >= 1.0,
            input: self.in_meter.snapshot(),
            output: self.out_meter.snapshot(),
            last_gain_reduction_db: if self.bypass_progress >= 1.0 {
                0.0
            } else {
                self.limiter.last_gain_reduction_db()
            },
            max_gain_reduction_db: if self.bypass_progress >= 1.0 {
                0.0
            } else {
                self.limiter.max_gain_reduction_db()
            },
            lookahead_frames: la_frames,
        })
    }
}

#[inline]
fn clamp_rt_smoothing_ms(smoothing_ms: f32) -> f32 {
    if smoothing_ms.is_finite() {
        smoothing_ms.max(RT_MIN_SMOOTHING_MS)
    } else {
        RT_MIN_SMOOTHING_MS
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
