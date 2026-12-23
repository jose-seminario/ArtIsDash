use serde::{Deserialize, Serialize};

/// Configuracion del controlador PI para compensacion de clock drift.
///
/// Modelo de planta:
/// Sea `e = (ocupacion_frames - objetivo_frames) / fs_entrada_nominal` (en segundos).
/// `de/dt = delta - u`, donde `delta` es la deriva relativa del reloj de captura
/// respecto al de salida (`+150 ppm = +150e-6`) y `u` es la correccion relativa.
///
/// Convencion de signos:
/// - **Drift positivo (`+ppm`, captura mas rapida):** el buffer sube sobre el setpoint
///   (`e > 0`), por lo que `u > 0`. El ASRC aplica `ratio = nominal / (1 + u)` (< nominal),
///   consumiendo MAS frames de entrada por cada bloque de salida para vaciar el exceso.
/// - **Drift negativo (`-ppm`, captura mas lenta):** el buffer baja del setpoint
///   (`e < 0`), por lo que `u < 0`. El ASRC aplica `ratio = nominal / (1 + u)` (> nominal),
///   consumiendo MENOS frames de entrada por bloque para recuperar el nivel objetivo.
///
/// Valores por defecto derivados de un polo de segundo orden criticamente amortiguado
/// (`zeta = 1.0`, `omega_n = 0.5 rad/s`): `Kp = 2 * zeta * omega_n = 1.0 s^-1`,
/// `Ki = omega_n^2 = 0.25 s^-2`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DriftControllerConfig {
    /// Ocupacion objetivo del buffer en `[0.05, 0.95]` (por defecto `0.50` = 50 %).
    pub setpoint: f64,
    /// Ganancia proporcional (`1/s`).
    pub kp: f64,
    /// Ganancia integral (`1/s^2`).
    pub ki: f64,
    /// Limite maximo absoluto de correccion en ppm (por defecto `1000.0` = ±0.1 %).
    pub max_correction_ppm: f64,
    /// Constante de suavizado exponencial de salida en segundos (por defecto `0.05` s).
    pub smoothing_tau_s: f64,
}

impl Default for DriftControllerConfig {
    fn default() -> Self {
        Self {
            setpoint: 0.50,
            kp: 1.0,
            ki: 0.25,
            max_correction_ppm: 1000.0,
            smoothing_tau_s: 0.05,
        }
    }
}

impl DriftControllerConfig {
    pub fn sanitized(self) -> Self {
        Self {
            setpoint: finite_or(self.setpoint, 0.50).clamp(0.05, 0.95),
            kp: finite_or(self.kp, 1.0).clamp(0.0, 20.0),
            ki: finite_or(self.ki, 0.25).clamp(0.0, 10.0),
            max_correction_ppm: finite_or(self.max_correction_ppm, 1000.0).clamp(10.0, 20_000.0),
            smoothing_tau_s: finite_or(self.smoothing_tau_s, 0.05).clamp(0.0, 2.0),
        }
    }

    /// Calcula `(kp, ki)` a partir de amortiguamiento `zeta` y frecuencia natural `omega_n`.
    pub fn from_damping(setpoint: f64, zeta: f64, omega_n: f64, max_correction_ppm: f64) -> Self {
        let z = finite_or(zeta, 1.0).clamp(0.5, 4.0);
        let w = finite_or(omega_n, 0.5).clamp(0.05, 4.0);
        Self {
            setpoint,
            kp: 2.0 * z * w,
            ki: w * w,
            max_correction_ppm,
            smoothing_tau_s: 0.05,
        }
        .sanitized()
    }
}

/// Resultado de un paso del controlador PI.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DriftStep {
    pub error_seconds: f64,
    pub proportional_rel: f64,
    pub integral_rel: f64,
    /// Correccion relativa suavizada (`+150e-6` = `+150 ppm`).
    pub correction_rel: f64,
    pub correction_ppm: f64,
    pub corrected_ratio: f64,
    pub saturated: bool,
}

/// Controlador PI con anti-windup condicional, suavizado exponencial y proteccion NaN/Inf.
pub struct ClockDriftController {
    config: DriftControllerConfig,
    integrator: f64,
    smoothed_rel: f64,
}

impl ClockDriftController {
    pub fn new(config: DriftControllerConfig) -> Self {
        Self {
            config: config.sanitized(),
            integrator: 0.0,
            smoothed_rel: 0.0,
        }
    }

    pub fn config(&self) -> DriftControllerConfig {
        self.config
    }

    pub fn set_config(&mut self, config: DriftControllerConfig) {
        self.config = config.sanitized();
        let max_rel = self.config.max_correction_ppm * 1e-6;
        self.integrator = self.integrator.clamp(-max_rel, max_rel);
        self.smoothed_rel = self.smoothed_rel.clamp(-max_rel, max_rel);
    }

    /// Reinicia de forma controlada el integrador y el estado suavizado.
    pub fn reset(&mut self) {
        self.integrator = 0.0;
        self.smoothed_rel = 0.0;
    }

    pub fn integrator_ppm(&self) -> f64 {
        self.integrator * 1e6
    }

    /// Calcula el siguiente paso de correccion sin asignar memoria.
    ///
    /// Nunca devuelve una relacion de resampling cero, negativa ni no finita.
    pub fn update(
        &mut self,
        occupancy_frames: usize,
        capacity_frames: usize,
        nominal_input_rate_hz: f64,
        nominal_ratio: f64,
        dt_seconds: f64,
    ) -> DriftStep {
        let safe_nominal = if nominal_ratio.is_finite() && nominal_ratio > 0.0 {
            nominal_ratio
        } else {
            1.0
        };
        let safe_in_rate = if nominal_input_rate_hz.is_finite() && nominal_input_rate_hz >= 1000.0 {
            nominal_input_rate_hz
        } else {
            48_000.0
        };
        let safe_dt = if dt_seconds.is_finite() && dt_seconds > 0.0 {
            dt_seconds.min(0.5)
        } else {
            0.0
        };
        if capacity_frames == 0 {
            return DriftStep {
                error_seconds: 0.0,
                proportional_rel: 0.0,
                integral_rel: self.integrator,
                correction_rel: self.smoothed_rel,
                correction_ppm: self.smoothed_rel * 1e6,
                corrected_ratio: corrected_ratio_from(safe_nominal, self.smoothed_rel),
                saturated: false,
            };
        }

        let occ_clamped = occupancy_frames.min(capacity_frames) as f64;
        let target_frames = self.config.setpoint * (capacity_frames as f64);
        let error_s = (occ_clamped - target_frames) / safe_in_rate;

        let max_rel = self.config.max_correction_ppm * 1e-6;
        let p = self.config.kp * error_s;
        let tentative_i = (self.integrator + self.config.ki * error_s * safe_dt)
            .clamp(-max_rel, max_rel);
        let raw_tentative = p + tentative_i;

        // Anti-windup condicional: no seguir integrando si la salida ya satura
        // en el mismo sentido que el error.
        let saturates_high = raw_tentative > max_rel && error_s > 0.0;
        let saturates_low = raw_tentative < -max_rel && error_s < 0.0;
        let saturated = raw_tentative > max_rel || raw_tentative < -max_rel;

        if !saturates_high && !saturates_low && safe_dt > 0.0 {
            self.integrator = tentative_i;
        }
        if !self.integrator.is_finite() {
            self.integrator = 0.0;
        }

        let clamped = (p + self.integrator).clamp(-max_rel, max_rel);
        let alpha = if self.config.smoothing_tau_s <= 0.0 || safe_dt <= 0.0 {
            1.0
        } else {
            (1.0 - (-safe_dt / self.config.smoothing_tau_s).exp()).clamp(0.0, 1.0)
        };
        let next_smoothed = (self.smoothed_rel + alpha * (clamped - self.smoothed_rel))
            .clamp(-max_rel, max_rel);
        self.smoothed_rel = if next_smoothed.is_finite() {
            next_smoothed
        } else {
            0.0
        };

        DriftStep {
            error_seconds: error_s,
            proportional_rel: p,
            integral_rel: self.integrator,
            correction_rel: self.smoothed_rel,
            correction_ppm: self.smoothed_rel * 1e6,
            corrected_ratio: corrected_ratio_from(safe_nominal, self.smoothed_rel),
            saturated,
        }
    }
}

/// Convierte `(nominal_ratio, correction_rel)` en la relacion exacta `f_out / f_in_actual`.
#[inline]
pub fn corrected_ratio_from(nominal_ratio: f64, correction_rel: f64) -> f64 {
    let denom = 1.0 + finite_or(correction_rel, 0.0).clamp(-0.5, 0.5);
    let ratio = nominal_ratio / denom;
    if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    }
}

#[inline]
fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}
