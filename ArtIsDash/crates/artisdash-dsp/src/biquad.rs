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
/// para evitar clics y discontinuidades ante cambios bruscos.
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
        }
    }

    pub fn set_smoothing_ms(&mut self, smoothing_ms: f64) {
        self.smooth_coeff = one_pole_coeff(smoothing_ms, self.sample_rate);
    }

    pub fn set_target(&mut self, params: EqBandParams) {
        let p = params.sanitized(self.sample_rate);
        let kind_changed = p.kind != self.kind;
        self.kind = p.kind;
        self.target_freq = f64::from(p.freq_hz);
        self.target_gain_db = f64::from(p.gain_db);
        self.target_q = f64::from(p.q);
        self.target_mix = if p.enabled { 1.0 } else { 0.0 };

        if kind_changed {
            self.recompute_coeffs();
            self.reset();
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
    }

    pub fn reset(&mut self) {
        for state in &mut self.states {
            *state = ChannelState::default();
        }
    }

    pub fn coeffs(&self) -> &BiquadCoeffs {
        &self.coeffs
    }

    /// Avanza el suavizado un frame (una vez por frame antes de procesar los canales).
    #[inline]
    pub fn tick_smoothing(&mut self) {
        let df = self.target_freq - self.current_freq;
        let dg = self.target_gain_db - self.current_gain_db;
        let dq = self.target_q - self.current_q;
        let dm = self.target_mix - self.current_mix;

        let filter_moving = df.abs() > 1e-4 || dg.abs() > 1e-4 || dq.abs() > 1e-5;
        let mix_moving = dm.abs() > 1e-5;

        if !filter_moving && !mix_moving {
            return;
        }

        if self.smooth_coeff <= 0.0 {
            self.current_freq = self.target_freq;
            self.current_gain_db = self.target_gain_db;
            self.current_q = self.target_q;
            self.current_mix = self.target_mix;
            if filter_moving {
                self.recompute_coeffs();
            }
            return;
        }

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
            self.recompute_coeffs();
        }

        if mix_moving {
            let alpha = 1.0 - self.smooth_coeff;
            self.current_mix += dm * alpha;
            if (self.target_mix - self.current_mix).abs() <= 1e-5 {
                self.current_mix = self.target_mix;
            }
        }
    }

    /// Procesa una muestra de un canal dado sin asignar memoria.
    #[inline]
    pub fn process_sample(&mut self, channel: usize, x: f64) -> f64 {
        if self.current_mix <= 0.0 && self.target_mix <= 0.0 {
            return x;
        }
        let wet = self.states[channel].process(x, &self.coeffs);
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
