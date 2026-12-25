use atomic_float::AtomicF32;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Numero fijo de bandas del ecualizador parametrico MVP.
pub const EQ_BAND_COUNT: usize = 3;

/// Rango permitido para ganancia en dB de entrada, salida o banda EQ.
pub const MIN_GAIN_DB: f32 = -24.0;
pub const MAX_GAIN_DB: f32 = 24.0;

/// Rango permitido para factor Q de filtros biquad.
pub const MIN_Q: f32 = 0.1;
pub const MAX_Q: f32 = 20.0;

/// Tipo de filtro biquad soportado por el motor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FilterKind {
    Peak = 0,
    LowShelf = 1,
    HighShelf = 2,
    LowPass = 3,
    HighPass = 4,
}

impl FilterKind {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::LowShelf,
            2 => Self::HighShelf,
            3 => Self::LowPass,
            4 => Self::HighPass,
            _ => Self::Peak,
        }
    }
}

/// Parametros de una banda de ecualizacion parametrica.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EqBandParams {
    pub enabled: bool,
    pub kind: FilterKind,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl EqBandParams {
    pub fn sanitized(self, sample_rate: f64) -> Self {
        let max_freq = (sample_rate * 0.45).max(20.0) as f32;
        Self {
            enabled: self.enabled,
            kind: self.kind,
            freq_hz: sanitize_finite(self.freq_hz, 1000.0).clamp(10.0, max_freq),
            gain_db: sanitize_finite(self.gain_db, 0.0).clamp(MIN_GAIN_DB, MAX_GAIN_DB),
            q: sanitize_finite(self.q, std::f32::consts::FRAC_1_SQRT_2).clamp(MIN_Q, MAX_Q),
        }
    }
}

/// Parametros del limitador de picos vinculado entre canales.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LimiterParams {
    pub enabled: bool,
    /// Techo objetivo en dBFS (ej. -1.0 dBFS).
    pub ceiling_db: f32,
    /// Tiempo de ataque en milisegundos (0.0 = ataque inmediato de ganancia).
    pub attack_ms: f32,
    /// Tiempo de recuperacion (release) en milisegundos.
    pub release_ms: f32,
    /// Retardo de anticipacion (lookahead) en milisegundos.
    pub lookahead_ms: f32,
}

impl Default for LimiterParams {
    fn default() -> Self {
        Self {
            enabled: true,
            ceiling_db: -1.0,
            attack_ms: 0.0,
            release_ms: 60.0,
            lookahead_ms: 1.5,
        }
    }
}

impl LimiterParams {
    pub fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            ceiling_db: sanitize_finite(self.ceiling_db, -1.0).clamp(-36.0, 0.0),
            attack_ms: sanitize_finite(self.attack_ms, 0.0).clamp(0.0, 50.0),
            release_ms: sanitize_finite(self.release_ms, 60.0).clamp(1.0, 1000.0),
            lookahead_ms: sanitize_finite(self.lookahead_ms, 1.5).clamp(0.0, 10.0),
        }
    }
}

/// Configuracion completa del pipeline DSP MVP.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DspParams {
    /// Cuando es `true`, la salida es una copia bit-exact de la entrada.
    pub bypass: bool,
    pub input_gain_db: f32,
    /// Ganancia de salida en dB. Se aplica antes de `PeakLimiter` y alimenta al
    /// limitador cuando este esta habilitado.
    pub output_gain_db: f32,
    /// Tiempo de suavizado de parametros en milisegundos para evitar clics.
    pub smoothing_ms: f32,
    pub eq_bands: [EqBandParams; EQ_BAND_COUNT],
    pub limiter: LimiterParams,
}

impl Default for DspParams {
    fn default() -> Self {
        Self {
            bypass: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            smoothing_ms: 10.0,
            eq_bands: [
                EqBandParams {
                    enabled: true,
                    kind: FilterKind::LowShelf,
                    freq_hz: 100.0,
                    gain_db: 0.0,
                    q: std::f32::consts::FRAC_1_SQRT_2,
                },
                EqBandParams {
                    enabled: true,
                    kind: FilterKind::Peak,
                    freq_hz: 1000.0,
                    gain_db: 0.0,
                    q: 1.0,
                },
                EqBandParams {
                    enabled: true,
                    kind: FilterKind::HighShelf,
                    freq_hz: 6000.0,
                    gain_db: 0.0,
                    q: std::f32::consts::FRAC_1_SQRT_2,
                },
            ],
            limiter: LimiterParams::default(),
        }
    }
}

impl DspParams {
    pub fn sanitized(self, sample_rate: f64) -> Self {
        Self {
            bypass: self.bypass,
            input_gain_db: sanitize_finite(self.input_gain_db, 0.0).clamp(MIN_GAIN_DB, MAX_GAIN_DB),
            output_gain_db: sanitize_finite(self.output_gain_db, 0.0)
                .clamp(MIN_GAIN_DB, MAX_GAIN_DB),
            smoothing_ms: sanitize_finite(self.smoothing_ms, 10.0).clamp(0.0, 100.0),
            eq_bands: [
                self.eq_bands[0].sanitized(sample_rate),
                self.eq_bands[1].sanitized(sample_rate),
                self.eq_bands[2].sanitized(sample_rate),
            ],
            limiter: self.limiter.sanitized(),
        }
    }
}

/// Almacenamiento atomico sin bloqueos (lock-free) para compartir parametros
/// entre el hilo de control (UI/IPC) y el hilo de audio en tiempo real.
pub struct AtomicEqBandParams {
    enabled: AtomicBool,
    kind: AtomicU8,
    freq_hz: AtomicF32,
    gain_db: AtomicF32,
    q: AtomicF32,
}

impl AtomicEqBandParams {
    pub fn new(p: EqBandParams) -> Self {
        Self {
            enabled: AtomicBool::new(p.enabled),
            kind: AtomicU8::new(p.kind as u8),
            freq_hz: AtomicF32::new(p.freq_hz),
            gain_db: AtomicF32::new(p.gain_db),
            q: AtomicF32::new(p.q),
        }
    }

    pub fn store(&self, p: EqBandParams) {
        self.enabled.store(p.enabled, Ordering::Relaxed);
        self.kind.store(p.kind as u8, Ordering::Relaxed);
        self.freq_hz.store(p.freq_hz, Ordering::Relaxed);
        self.gain_db.store(p.gain_db, Ordering::Relaxed);
        self.q.store(p.q, Ordering::Relaxed);
    }

    pub fn load(&self) -> EqBandParams {
        EqBandParams {
            enabled: self.enabled.load(Ordering::Relaxed),
            kind: FilterKind::from_u8(self.kind.load(Ordering::Relaxed)),
            freq_hz: self.freq_hz.load(Ordering::Relaxed),
            gain_db: self.gain_db.load(Ordering::Relaxed),
            q: self.q.load(Ordering::Relaxed),
        }
    }
}

/// Almacenamiento lock-free de todos los parametros del motor DSP.
pub struct AtomicDspParams {
    bypass: AtomicBool,
    input_gain_db: AtomicF32,
    output_gain_db: AtomicF32,
    smoothing_ms: AtomicF32,
    eq_bands: [AtomicEqBandParams; EQ_BAND_COUNT],
    limiter_enabled: AtomicBool,
    limiter_ceiling_db: AtomicF32,
    limiter_attack_ms: AtomicF32,
    limiter_release_ms: AtomicF32,
    limiter_lookahead_ms: AtomicF32,
}

impl AtomicDspParams {
    pub fn new(p: DspParams) -> Self {
        Self {
            bypass: AtomicBool::new(p.bypass),
            input_gain_db: AtomicF32::new(p.input_gain_db),
            output_gain_db: AtomicF32::new(p.output_gain_db),
            smoothing_ms: AtomicF32::new(p.smoothing_ms),
            eq_bands: [
                AtomicEqBandParams::new(p.eq_bands[0]),
                AtomicEqBandParams::new(p.eq_bands[1]),
                AtomicEqBandParams::new(p.eq_bands[2]),
            ],
            limiter_enabled: AtomicBool::new(p.limiter.enabled),
            limiter_ceiling_db: AtomicF32::new(p.limiter.ceiling_db),
            limiter_attack_ms: AtomicF32::new(p.limiter.attack_ms),
            limiter_release_ms: AtomicF32::new(p.limiter.release_ms),
            limiter_lookahead_ms: AtomicF32::new(p.limiter.lookahead_ms),
        }
    }

    pub fn store(&self, p: &DspParams) {
        self.bypass.store(p.bypass, Ordering::Relaxed);
        self.input_gain_db.store(p.input_gain_db, Ordering::Relaxed);
        self.output_gain_db
            .store(p.output_gain_db, Ordering::Relaxed);
        self.smoothing_ms.store(p.smoothing_ms, Ordering::Relaxed);
        for (slot, band) in self.eq_bands.iter().zip(p.eq_bands.iter()) {
            slot.store(*band);
        }
        self.limiter_enabled
            .store(p.limiter.enabled, Ordering::Relaxed);
        self.limiter_ceiling_db
            .store(p.limiter.ceiling_db, Ordering::Relaxed);
        self.limiter_attack_ms
            .store(p.limiter.attack_ms, Ordering::Relaxed);
        self.limiter_release_ms
            .store(p.limiter.release_ms, Ordering::Relaxed);
        self.limiter_lookahead_ms
            .store(p.limiter.lookahead_ms, Ordering::Relaxed);
    }

    pub fn load(&self) -> DspParams {
        DspParams {
            bypass: self.bypass.load(Ordering::Relaxed),
            input_gain_db: self.input_gain_db.load(Ordering::Relaxed),
            output_gain_db: self.output_gain_db.load(Ordering::Relaxed),
            smoothing_ms: self.smoothing_ms.load(Ordering::Relaxed),
            eq_bands: [
                self.eq_bands[0].load(),
                self.eq_bands[1].load(),
                self.eq_bands[2].load(),
            ],
            limiter: LimiterParams {
                enabled: self.limiter_enabled.load(Ordering::Relaxed),
                ceiling_db: self.limiter_ceiling_db.load(Ordering::Relaxed),
                attack_ms: self.limiter_attack_ms.load(Ordering::Relaxed),
                release_ms: self.limiter_release_ms.load(Ordering::Relaxed),
                lookahead_ms: self.limiter_lookahead_ms.load(Ordering::Relaxed),
            },
        }
    }
}

impl Default for AtomicDspParams {
    fn default() -> Self {
        Self::new(DspParams::default())
    }
}

#[inline]
pub(crate) fn sanitize_finite(x: f32, fallback: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        fallback
    }
}

#[inline]
pub(crate) fn db_to_linear_f64(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

#[inline]
pub(crate) fn linear_to_db_f64(linear: f64) -> f64 {
    if linear <= 1e-6 {
        -120.0
    } else {
        (20.0 * linear.log10()).max(-120.0)
    }
}
