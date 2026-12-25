use crate::params::{EqBandParams, FilterKind};
use std::f64::consts::PI;

const DENORMAL_THRESHOLD: f64 = 1e-20;

/// Coeficientes normalizados (a0 = 1.0) de un filtro biquad RBJ en doble precision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl BiquadCoeffs {
    /// Identidad (pasa la senal sin alterarla).
    pub const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    /// Calcula los coeficientes RBJ Audio EQ Cookbook para el filtro solicitado.
    pub fn from_params(params: EqBandParams, sample_rate: f64) -> Self {
        let p = params.sanitized(sample_rate);
        let sr = sample_rate.max(1000.0);
        let freq = f64::from(p.freq_hz).clamp(10.0, sr * 0.45);
        let q = f64::from(p.q).clamp(0.1, 20.0);
        let gain_db = f64::from(p.gain_db).clamp(-24.0, 24.0);

        let omega = 2.0 * PI * freq / sr;
        let sin_w = omega.sin();
        let cos_w = omega.cos();
        let alpha = sin_w / (2.0 * q);
        let a = 10.0_f64.powf(gain_db / 40.0);

        let (b0, b1, b2, a0, a1, a2) = match p.kind {
            FilterKind::Peak => {
                if gain_db.abs() < 1e-6 {
                    return Self::identity();
                }
                (
                    1.0 + alpha * a,
                    -2.0 * cos_w,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    -2.0 * cos_w,
                    1.0 - alpha / a,
                )
            }
            FilterKind::LowShelf => {
                if gain_db.abs() < 1e-6 {
                    return Self::identity();
                }
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w),
                    a * ((a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha),
                    (a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w),
                    (a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha,
                )
            }
            FilterKind::HighShelf => {
                if gain_db.abs() < 1e-6 {
                    return Self::identity();
                }
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w),
                    a * ((a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha),
                    (a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w),
                    (a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha,
                )
            }
            FilterKind::LowPass => (
                (1.0 - cos_w) * 0.5,
                1.0 - cos_w,
                (1.0 - cos_w) * 0.5,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cos_w) * 0.5,
                -(1.0 + cos_w),
                (1.0 + cos_w) * 0.5,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            ),
        };

        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::identity();
        }

        let inv_a0 = 1.0 / a0;
        let out = Self {
            b0: b0 * inv_a0,
            b1: b1 * inv_a0,
            b2: b2 * inv_a0,
            a1: a1 * inv_a0,
            a2: a2 * inv_a0,
        };

        if out.is_finite() {
            out
        } else {
            Self::identity()
        }
    }

    /// Evalua la magnitud analitica |H(e^(jw))| en decibelios a `freq_hz`.
    pub fn magnitude_db(&self, freq_hz: f64, sample_rate: f64) -> f64 {
        let w = 2.0 * PI * freq_hz.clamp(0.0, sample_rate * 0.5) / sample_rate.max(1.0);
        let c1 = w.cos();
        let s1 = -w.sin();
        let c2 = (2.0 * w).cos();
        let s2 = -(2.0 * w).sin();

        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = self.b1 * s1 + self.b2 * s2;
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = self.a1 * s1 + self.a2 * s2;

        let num_mag_sq = num_re * num_re + num_im * num_im;
        let den_mag_sq = (den_re * den_re + den_im * den_im).max(1e-24);
        let mag = (num_mag_sq / den_mag_sq).sqrt();

        if mag <= 1e-6 {
            -120.0
        } else {
            (20.0 * mag.log10()).max(-120.0)
        }
    }

    fn is_finite(&self) -> bool {
        self.b0.is_finite()
            && self.b1.is_finite()
            && self.b2.is_finite()
            && self.a1.is_finite()
            && self.a2.is_finite()
    }
}

/// Estado por canal en forma directa II transpuesta (precision f64).
#[derive(Debug, Clone, Copy, Default)]
struct ChannelState {
    z1: f64,
    z2: f64,
}

impl ChannelState {
    #[inline]
    fn process(&mut self, x: f64, c: &BiquadCoeffs) -> f64 {
        let mut y = c.b0 * x + self.z1;
        let mut z1 = c.b1 * x - c.a1 * y + self.z2;
        let mut z2 = c.b2 * x - c.a2 * y;

        if !y.is_finite() || !z1.is_finite() || !z2.is_finite() {
            self.z1 = 0.0;
            self.z2 = 0.0;
            return 0.0;
        }

        if z1.abs() < DENORMAL_THRESHOLD {
            z1 = 0.0;
        }
        if z2.abs() < DENORMAL_THRESHOLD {
            z2 = 0.0;
        }
        if y.abs() < DENORMAL_THRESHOLD {
            y = 0.0;
        }

        self.z1 = z1;
        self.z2 = z2;
        y
    }
}

/// Banda biquad multicanal con suavizado de parametros (frecuencia, ganancia, Q y mix on/off)
/// y doble estado preasignado para realizar crossfades sin clics al cambiar `FilterKind`.
///
/// Todas las asignaciones de heap (`states`, `alt_states`) ocurren exclusivamente en `new()`.
/// `set_target()`, `tick_smoothing()`, `process_sample()` y `reset()` nunca asignan memoria.
pub struct BiquadBand {
    sample_rate: f64,
    kind: FilterKind,
    current_freq: f64,
    current_gain_db: f64,
    current_q: f64,
    current_mix: f64,
    target_freq: f64,
    target_gain_db: f64,
    target_q: f64,
    target_mix: f64,
    smooth_coeff: f64,
    coeffs: BiquadCoeffs,
    states: Vec<ChannelState>,
    // Segundo slot preasignado para crossfade determinista al cambiar `FilterKind`.
    alt_kind: FilterKind,
    alt_coeffs: BiquadCoeffs,
    alt_states: Vec<ChannelState>,
    xfade_len: usize,
    xfade_pos: usize,
    xfade_gain: f64,
    xfading: bool,
    // Slot unico acotado: si llegan varios cambios durante un crossfade, conserva solo el ultimo.
    pending_kind: Option<FilterKind>,
}

impl BiquadBand {
    pub fn new(params: EqBandParams, sample_rate: f64, channels: usize, smoothing_ms: f64) -> Self {
        let p = params.sanitized(sample_rate);
        let coeffs = BiquadCoeffs::from_params(p, sample_rate);
        let mix = if p.enabled { 1.0 } else { 0.0 };
        Self {
            sample_rate,
            kind: p.kind,
            current_freq: f64::from(p.freq_hz),
            current_gain_db: f64::from(p.gain_db),
            current_q: f64::from(p.q),
            current_mix: mix,
            target_freq: f64::from(p.freq_hz),
            target_gain_db: f64::from(p.gain_db),
            target_q: f64::from(p.q),
            target_mix: mix,
            smooth_coeff: one_pole_coeff(smoothing_ms, sample_rate),
            coeffs,
            states: vec![ChannelState::default(); channels],
            alt_kind: p.kind,
            alt_coeffs: coeffs,
            alt_states: vec![ChannelState::default(); channels],
            xfade_len: xfade_frames_from_ms(smoothing_ms, sample_rate),
            xfade_pos: 0,
            xfade_gain: 0.0,
            xfading: false,
            pending_kind: None,
        }
    }

    pub fn set_smoothing_ms(&mut self, smoothing_ms: f64) {
        self.smooth_coeff = one_pole_coeff(smoothing_ms, self.sample_rate);
        if !self.xfading {
            self.xfade_len = xfade_frames_from_ms(smoothing_ms, self.sample_rate);
        }
    }

    pub fn active_kind(&self) -> FilterKind {
        self.kind
    }

    pub fn is_crossfading(&self) -> bool {
        self.xfading
    }

    pub fn pending_kind(&self) -> Option<FilterKind> {
        self.pending_kind
    }

    /// Actualiza los parametros objetivo.
    ///
    /// Politica determinista ante cambios de `FilterKind`:
    /// - Si `xfade_len > 0` y no hay crossfade activo: conserva `self.states` intacto,
    ///   inicializa `alt_states` en cero con el nuevo filtro y mezcla con coseno alzado.
    /// - Si ya hay un crossfade en curso:
    ///   - Si el nuevo `kind` coincide con `alt_kind`, cancela cualquier `pending_kind`
    ///     y deja terminar el crossfade actual.
    ///   - Si difiere de `alt_kind` (incluido volver a `kind` saliente), guarda solo el
    ///     ultimo `kind` en `pending_kind` (O(1), sin acumulacion) y se inicia al completar
    ///     la rampa actual.
    /// - Si `xfade_len == 0` (`smoothing_ms == 0.0`): cambio inmediato sin rampa.
    pub fn set_target(&mut self, params: EqBandParams) {
        let p = params.sanitized(self.sample_rate);
        self.target_freq = f64::from(p.freq_hz);
        self.target_gain_db = f64::from(p.gain_db);
        self.target_q = f64::from(p.q);
        self.target_mix = if p.enabled { 1.0 } else { 0.0 };

        if self.xfading {
            if p.kind == self.alt_kind {
                self.pending_kind = None;
            } else {
                self.pending_kind = Some(p.kind);
            }
            return;
        }

        if p.kind != self.kind {
            if self.xfade_len == 0 {
                self.kind = p.kind;
                self.recompute_coeffs();
                self.reset_active_states();
            } else {
                self.begin_kind_crossfade(p.kind);
            }
        }
    }

    /// Fija inmediatamente los parametros sin rampa (util para procesamiento offline inicial).
    pub fn snap_to(&mut self, params: EqBandParams) {
        let p = params.sanitized(self.sample_rate);
        self.kind = p.kind;
        self.current_freq = f64::from(p.freq_hz);
        self.current_gain_db = f64::from(p.gain_db);
        self.current_q = f64::from(p.q);
        self.current_mix = if p.enabled { 1.0 } else { 0.0 };
        self.target_freq = self.current_freq;
        self.target_gain_db = self.current_gain_db;
        self.target_q = self.current_q;
        self.target_mix = self.current_mix;
        self.recompute_coeffs();
        self.alt_kind = self.kind;
        self.alt_coeffs = self.coeffs;
        self.xfading = false;
        self.xfade_pos = 0;
        self.xfade_gain = 0.0;
        self.pending_kind = None;
    }

    pub fn reset(&mut self) {
        if let Some(pending) = self.pending_kind.take() {
            self.kind = pending;
            self.recompute_coeffs();
        } else if self.xfading {
            self.kind = self.alt_kind;
            self.coeffs = self.alt_coeffs;
        }
        self.alt_kind = self.kind;
        self.alt_coeffs = self.coeffs;
        self.reset_active_states();
        for state in &mut self.alt_states {
            *state = ChannelState::default();
        }
        self.xfading = false;
        self.xfade_pos = 0;
        self.xfade_gain = 0.0;
        self.pending_kind = None;
    }

    fn reset_active_states(&mut self) {
        for state in &mut self.states {
            *state = ChannelState::default();
        }
    }

    fn begin_kind_crossfade(&mut self, next_kind: FilterKind) {
        self.alt_kind = next_kind;
        let p = EqBandParams {
            enabled: true,
            kind: self.alt_kind,
            freq_hz: self.current_freq as f32,
            gain_db: self.current_gain_db as f32,
            q: self.current_q as f32,
        };
        self.alt_coeffs = BiquadCoeffs::from_params(p, self.sample_rate);
        for state in &mut self.alt_states {
            *state = ChannelState::default();
        }
        self.xfade_pos = 0;
        self.xfade_gain = 0.0;
        self.xfading = true;
    }

    pub fn coeffs(&self) -> &BiquadCoeffs {
        &self.coeffs
    }

    /// Avanza el suavizado y el crossfade un frame (una vez por frame antes de procesar canales).
    #[inline]
    pub fn tick_smoothing(&mut self) {
        let df = self.target_freq - self.current_freq;
        let dg = self.target_gain_db - self.current_gain_db;
        let dq = self.target_q - self.current_q;
        let dm = self.target_mix - self.current_mix;

        let filter_moving = df.abs() > 1e-4 || dg.abs() > 1e-4 || dq.abs() > 1e-5;
        let mix_moving = dm.abs() > 1e-5;

        if filter_moving || mix_moving {
            if self.smooth_coeff <= 0.0 {
                self.current_freq = self.target_freq;
                self.current_gain_db = self.target_gain_db;
                self.current_q = self.target_q;
                self.current_mix = self.target_mix;
                if filter_moving {
                    if self.xfading {
                        self.recompute_alt_coeffs();
                    } else {
                        self.recompute_coeffs();
                    }
                }
            } else {
                if filter_moving {
                    let alpha = 1.0 - self.smooth_coeff;
                    self.current_freq += df * alpha;
                    self.current_gain_db += dg * alpha;
                    self.current_q += dq * alpha;
                    if (self.target_freq - self.current_freq).abs() <= 1e-4 {
                        self.current_freq = self.target_freq;
                    }
                    if (self.target_gain_db - self.current_gain_db).abs() <= 1e-4 {
                        self.current_gain_db = self.target_gain_db;
                    }
                    if (self.target_q - self.current_q).abs() <= 1e-5 {
                        self.current_q = self.target_q;
                    }
                    if self.xfading {
                        self.recompute_alt_coeffs();
                    } else {
                        self.recompute_coeffs();
                    }
                }

                if mix_moving {
                    let alpha = 1.0 - self.smooth_coeff;
                    self.current_mix += dm * alpha;
                    if (self.target_mix - self.current_mix).abs() <= 1e-5 {
                        self.current_mix = self.target_mix;
                    }
                }
            }
        }

        if self.xfading {
            self.xfade_pos += 1;
            if self.xfade_pos >= self.xfade_len {
                // Transicion completada: el slot entrante pasa a ser el unico filtro activo.
                std::mem::swap(&mut self.kind, &mut self.alt_kind);
                std::mem::swap(&mut self.coeffs, &mut self.alt_coeffs);
                std::mem::swap(&mut self.states, &mut self.alt_states);
                self.xfading = false;
                self.xfade_pos = 0;
                self.xfade_gain = 0.0;
                if let Some(next_kind) = self.pending_kind.take() {
                    if next_kind != self.kind {
                        self.begin_kind_crossfade(next_kind);
                    }
                }
            } else {
                let t = (self.xfade_pos as f64) / (self.xfade_len as f64);
                self.xfade_gain = 0.5 * (1.0 - (PI * t).cos());
            }
        }
    }

    /// Procesa una muestra de un canal dado sin asignar memoria.
    #[inline]
    pub fn process_sample(&mut self, channel: usize, x: f64) -> f64 {
        if self.current_mix <= 0.0 && self.target_mix <= 0.0 {
            return x;
        }
        let wet = if self.xfading {
            let y_old = self.states[channel].process(x, &self.coeffs);
            let y_new = self.alt_states[channel].process(x, &self.alt_coeffs);
            y_old + (y_new - y_old) * self.xfade_gain
        } else {
            self.states[channel].process(x, &self.coeffs)
        };
        if self.current_mix >= 1.0 {
            wet
        } else {
            x + (wet - x) * self.current_mix
        }
    }

    fn recompute_coeffs(&mut self) {
        let p = EqBandParams {
            enabled: true,
            kind: self.kind,
            freq_hz: self.current_freq as f32,
            gain_db: self.current_gain_db as f32,
            q: self.current_q as f32,
        };
        self.coeffs = BiquadCoeffs::from_params(p, self.sample_rate);
    }

    fn recompute_alt_coeffs(&mut self) {
        let p = EqBandParams {
            enabled: true,
            kind: self.alt_kind,
            freq_hz: self.current_freq as f32,
            gain_db: self.current_gain_db as f32,
            q: self.current_q as f32,
        };
        self.alt_coeffs = BiquadCoeffs::from_params(p, self.sample_rate);
    }
}

#[inline]
fn xfade_frames_from_ms(smoothing_ms: f64, sample_rate: f64) -> usize {
    if smoothing_ms <= 0.0 || sample_rate <= 0.0 {
        return 0;
    }
    ((smoothing_ms * 0.001 * sample_rate).round() as usize).max(16)
}

/// Calcula el coeficiente de polo `exp(-1 / (tau * fs))` usando tiempo de establecimiento
/// aproximado `tau = smoothing_ms / 3.0`.
#[inline]
pub(crate) fn one_pole_coeff(smoothing_ms: f64, sample_rate: f64) -> f64 {
    if smoothing_ms <= 0.0 || sample_rate <= 0.0 {
        return 0.0;
    }
    let tau_samples = (smoothing_ms * 0.001 * sample_rate) / 3.0;
    if tau_samples <= 0.0 {
        0.0
    } else {
        (-1.0 / tau_samples).exp()
    }
}
