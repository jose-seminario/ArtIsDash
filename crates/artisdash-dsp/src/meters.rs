use crate::params::linear_to_db_f64;
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

const TRUE_PEAK_TAPS_PER_PHASE: usize = 12;
const TRUE_PEAK_PHASES: usize = 4;

/// Metricas reales de una senal o bloque de audio.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AudioMetrics {
    pub frames: usize,
    pub channels: usize,
    pub sample_peak_lin: f64,
    pub sample_peak_db: f64,
    /// Pico inter-muestra estimado mediante sobre-muestreo FIR 4x (12 taps/fase).
    /// No equivale a una certificacion formal ITU-R BS.1770-4, pero detecta picos inter-muestra.
    pub true_peak_lin: f64,
    pub true_peak_db: f64,
    pub rms_lin: f64,
    pub rms_db: f64,
    /// Cantidad exacta de muestras con `|x| >= 1.0`.
    pub clipping_samples: u64,
    /// Cantidad exacta de muestras NaN o Inf detectadas.
    pub non_finite_samples: u64,
}

impl Default for AudioMetrics {
    fn default() -> Self {
        Self {
            frames: 0,
            channels: 0,
            sample_peak_lin: 0.0,
            sample_peak_db: -120.0,
            true_peak_lin: 0.0,
            true_peak_db: -120.0,
            rms_lin: 0.0,
            rms_db: -120.0,
            clipping_samples: 0,
            non_finite_samples: 0,
        }
    }
}

/// Banco polifase de 4 fases (12 taps/fase) precalculado con ventana Blackman-sinc.
struct TruePeakEstimator {
    coeffs: [[f64; TRUE_PEAK_TAPS_PER_PHASE]; TRUE_PEAK_PHASES],
    histories: Vec<[f64; TRUE_PEAK_TAPS_PER_PHASE]>,
    write_pos: Vec<usize>,
}

impl TruePeakEstimator {
    fn new(channels: usize) -> Self {
        let mut coeffs = [[0.0_f64; TRUE_PEAK_TAPS_PER_PHASE]; TRUE_PEAK_PHASES];
        let half = (TRUE_PEAK_TAPS_PER_PHASE as f64) * 0.5;
        let total = (TRUE_PEAK_TAPS_PER_PHASE * TRUE_PEAK_PHASES) as f64;

        for (phase, row) in coeffs.iter_mut().enumerate() {
            let frac = (phase as f64) / (TRUE_PEAK_PHASES as f64);
            let mut sum = 0.0_f64;
            for (k, tap) in row.iter_mut().enumerate() {
                // Posicion relativa del nucleo sinc centrada respecto a la ventana de 12 muestras.
                let x = (k as f64) - (half - 1.0) - frac;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                // Ventana Blackman centrada sobre el filtro total de 48 taps.
                let pos = ((k * TRUE_PEAK_PHASES + (TRUE_PEAK_PHASES - 1 - phase)) as f64)
                    / (total - 1.0);
                let window = 0.42 - 0.5 * (2.0 * PI * pos).cos() + 0.08 * (4.0 * PI * pos).cos();
                *tap = sinc * window;
                sum += *tap;
            }
            if sum.abs() > 1e-12 {
                let inv = 1.0 / sum;
                for tap in row.iter_mut() {
                    *tap *= inv;
                }
            }
        }

        Self {
            coeffs,
            histories: vec![[0.0; TRUE_PEAK_TAPS_PER_PHASE]; channels],
            write_pos: vec![0; channels],
        }
    }

    fn reset(&mut self) {
        for hist in &mut self.histories {
            hist.fill(0.0);
        }
        self.write_pos.fill(0);
    }

    #[inline]
    fn push_and_peak(&mut self, channel: usize, sample: f64) -> f64 {
        let hist = &mut self.histories[channel];
        let pos = self.write_pos[channel];
        hist[pos] = sample;
        self.write_pos[channel] = (pos + 1) % TRUE_PEAK_TAPS_PER_PHASE;

        let mut max_abs = sample.abs();
        for phase_taps in &self.coeffs {
            let mut acc = 0.0_f64;
            for (k, &tap) in phase_taps.iter().enumerate() {
                let idx = (pos + TRUE_PEAK_TAPS_PER_PHASE - k) % TRUE_PEAK_TAPS_PER_PHASE;
                acc += hist[idx] * tap;
            }
            let a = acc.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
        max_abs
    }
}

/// Acumulador de metricas sin asignaciones durante `push_sample`.
pub struct MeterAccumulator {
    channels: usize,
    frames: usize,
    sample_count: u64,
    sum_sq: f64,
    sample_peak_lin: f64,
    true_peak_lin: f64,
    clipping_samples: u64,
    non_finite_samples: u64,
    true_peak: TruePeakEstimator,
}

impl MeterAccumulator {
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            frames: 0,
            sample_count: 0,
            sum_sq: 0.0,
            sample_peak_lin: 0.0,
            true_peak_lin: 0.0,
            clipping_samples: 0,
            non_finite_samples: 0,
            true_peak: TruePeakEstimator::new(channels),
        }
    }

    pub fn reset(&mut self) {
        self.reset_stats_keep_history();
        self.true_peak.reset();
    }

    /// Reinicia las estadisticas acumuladas del bloque actual conservando el historial FIR
    /// interno de `TruePeakEstimator` para mantener continuidad en fronteras de bloque.
    pub fn reset_stats_keep_history(&mut self) {
        self.frames = 0;
        self.sample_count = 0;
        self.sum_sq = 0.0;
        self.sample_peak_lin = 0.0;
        self.true_peak_lin = 0.0;
        self.clipping_samples = 0;
        self.non_finite_samples = 0;
    }

    #[inline]
    pub fn push_frame(&mut self, frame: &[f64]) {
        self.frames += 1;
        for (ch, &sample) in frame.iter().take(self.channels).enumerate() {
            self.sample_count += 1;
            if !sample.is_finite() {
                self.non_finite_samples += 1;
                continue;
            }
            let a = sample.abs();
            if a >= 1.0 {
                self.clipping_samples += 1;
            }
            if a > self.sample_peak_lin {
                self.sample_peak_lin = a;
            }
            let tp = self.true_peak.push_and_peak(ch, sample);
            if tp > self.true_peak_lin {
                self.true_peak_lin = tp;
            }
            self.sum_sq += sample * sample;
        }
    }

    pub fn snapshot(&self) -> AudioMetrics {
        let rms_lin = if self.sample_count > 0 {
            (self.sum_sq / (self.sample_count as f64)).sqrt()
        } else {
            0.0
        };
        AudioMetrics {
            frames: self.frames,
            channels: self.channels,
            sample_peak_lin: self.sample_peak_lin,
            sample_peak_db: linear_to_db_f64(self.sample_peak_lin),
            true_peak_lin: self.true_peak_lin,
            true_peak_db: linear_to_db_f64(self.true_peak_lin),
            rms_lin,
            rms_db: linear_to_db_f64(rms_lin),
            clipping_samples: self.clipping_samples,
            non_finite_samples: self.non_finite_samples,
        }
    }
}

/// Mide un buffer interleaved `f32` completo de forma determinista.
pub fn measure_interleaved(samples: &[f32], channels: usize) -> AudioMetrics {
    if channels == 0 || samples.is_empty() {
        return AudioMetrics::default();
    }
    let mut acc = MeterAccumulator::new(channels);
    let mut frame = vec![0.0_f64; channels];
    for chunk in samples.chunks_exact(channels) {
        for (dst, &src) in frame.iter_mut().zip(chunk.iter()) {
            *dst = f64::from(src);
        }
        acc.push_frame(&frame);
    }
    acc.snapshot()
}
