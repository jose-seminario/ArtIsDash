use crate::realtime::asrc::{AdaptiveResampler, AsrcConfig, AsrcError};
use crate::realtime::buffer::audio_ring_buffer;
use crate::realtime::drift::{ClockDriftController, DriftControllerConfig};
use crate::realtime::telemetry::{AtomicSyncTelemetry, SyncTelemetrySnapshot};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// Configuracion del simulador determinista de dos relojes independientes.
///
/// Solo se utiliza para validacion matematica en pruebas automatizadas; no representa
/// mediciones de hardware fisico real.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DriftSimulationConfig {
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    pub channels: usize,
    pub drift_ppm: f64,
    pub duration_secs: f64,
    pub output_chunk_frames: usize,
    pub buffer_capacity_frames: usize,
    /// Ocupacion inicial del buffer en `[0.0, 1.0]`.
    pub initial_fill_ratio: f64,
    pub controller: DriftControllerConfig,
    pub sine_freq_hz: f64,
    pub sine_amplitude: f64,
}

/// Resumen verificable de una corrida del simulador.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftSimulationResult {
    pub telemetry: SyncTelemetrySnapshot,
    pub initial_occupancy_ratio: f64,
    pub final_occupancy_ratio: f64,
    /// Media de ocupacion en el ultimo 25 % de la simulacion.
    pub steady_mean_occupancy_ratio: f64,
    /// Desviacion maxima respecto al setpoint en el ultimo 25 %.
    pub steady_max_abs_error_ratio: f64,
    pub max_abs_correction_ppm: f64,
    pub saturated_blocks: u64,
    /// Bloques saturados en el ultimo 25 % (debe ser 0: sin saturacion permanente).
    pub steady_saturated_blocks: u64,
    pub non_finite_output_samples: u64,
    pub max_sample_delta: f32,
    pub total_output_frames: u64,
}

/// Ejecuta una simulacion determinista `Reloj Captura -> rtrb -> ASRC (rubato) + PI -> Reloj Render`.
pub fn run_drift_simulation(
    cfg: DriftSimulationConfig,
) -> Result<DriftSimulationResult, AsrcError> {
    let (mut producer, mut consumer, metrics) =
        audio_ring_buffer(cfg.buffer_capacity_frames, cfg.channels)
            .ok_or(AsrcError::InvalidChunkSize(cfg.buffer_capacity_frames))?;

    let mut asrc = AdaptiveResampler::new(AsrcConfig::balanced(
        cfg.input_sample_rate,
        cfg.output_sample_rate,
        cfg.channels,
        cfg.output_chunk_frames,
    ))?;
    let mut pi = ClockDriftController::new(cfg.controller);
    let telemetry = AtomicSyncTelemetry::new(asrc.nominal_ratio());

    let actual_in_rate = f64::from(cfg.input_sample_rate) * (1.0 + cfg.drift_ppm * 1e-6);
    let dt_block = (cfg.output_chunk_frames as f64) / f64::from(cfg.output_sample_rate);
    let total_blocks = (cfg.duration_secs / dt_block).round().max(1.0) as u64;
    let steady_start = (total_blocks * 3) / 4;

    let mut producer_phase = 0.0_f64;
    let mut producer_accum = 0.0_f64;
    let mut push_buf = vec![0.0_f32; (cfg.buffer_capacity_frames + 1024) * cfg.channels];
    let mut out_buf = vec![0.0_f32; cfg.output_chunk_frames * cfg.channels];

    // Prellenar buffer al nivel inicial solicitado.
    let initial_frames = ((cfg.buffer_capacity_frames as f64)
        * cfg.initial_fill_ratio.clamp(0.0, 1.0))
    .round() as usize;
    if initial_frames > 0 {
        fill_sine(
            &mut push_buf[..initial_frames * cfg.channels],
            cfg.channels,
            cfg.sine_freq_hz,
            cfg.sine_amplitude,
            f64::from(cfg.input_sample_rate),
            &mut producer_phase,
        );
        let _ = producer.push_frames(&push_buf[..initial_frames * cfg.channels]);
    }
    let initial_occupancy_ratio = consumer.occupancy_ratio();

    let mut steady_sum = 0.0_f64;
    let mut steady_count = 0_u64;
    let mut steady_max_abs_err = 0.0_f64;
    let mut max_abs_corr_ppm = 0.0_f64;
    let mut saturated_blocks = 0_u64;
    let mut steady_saturated_blocks = 0_u64;
    let mut non_finite_output_samples = 0_u64;
    let mut max_sample_delta = 0.0_f32;
    let mut prev_ch0: Option<f32> = None;
    let mut total_output_frames = 0_u64;

    for block in 0..total_blocks {
        // 1. El reloj de captura genera los frames correspondientes a `dt_block`.
        producer_accum += actual_in_rate * dt_block;
        let produce_frames = producer_accum.floor() as usize;
        producer_accum -= produce_frames as f64;
        if produce_frames > 0 {
            let max_chunk = push_buf.len() / cfg.channels;
            let mut remaining = produce_frames;
            while remaining > 0 {
                let n = remaining.min(max_chunk);
                let len = n * cfg.channels;
                fill_sine(
                    &mut push_buf[..len],
                    cfg.channels,
                    cfg.sine_freq_hz,
                    cfg.sine_amplitude,
                    actual_in_rate,
                    &mut producer_phase,
                );
                let _ = producer.push_frames(&push_buf[..len]);
                remaining -= n;
            }
        }

        // 2. Ejecutar remuestreo ASRC consumiendo del buffer SPSC lock-free y medir
        // la ocupacion media real del bloque (punto medio entre pico y valle del diente de sierra).
        let occ_before_frames = consumer.available_frames();
        let (_, written) = asrc.process_from_ring(&mut consumer, &mut out_buf)?;
        let occ_after_frames = consumer.available_frames();
        total_output_frames += written as u64;

        let occ_mean_frames = (occ_before_frames + occ_after_frames) / 2;
        let step = pi.update(
            occ_mean_frames,
            consumer.capacity_frames(),
            f64::from(cfg.input_sample_rate),
            asrc.nominal_ratio(),
            dt_block,
        );
        if step.saturated {
            saturated_blocks += 1;
            if block >= steady_start {
                steady_saturated_blocks += 1;
            }
        }
        let abs_ppm = step.correction_ppm.abs();
        if abs_ppm > max_abs_corr_ppm {
            max_abs_corr_ppm = abs_ppm;
        }

        let corrected_ratio = asrc.set_drift_correction(step.correction_rel)?;

        for f in 0..written {
            for ch in 0..cfg.channels {
                let s = out_buf[f * cfg.channels + ch];
                if !s.is_finite() {
                    non_finite_output_samples += 1;
                }
            }
            let s0 = out_buf[f * cfg.channels];
            if block > 4 {
                if let Some(prev) = prev_ch0 {
                    let d = (s0 - prev).abs();
                    if d > max_sample_delta {
                        max_sample_delta = d;
                    }
                }
            }
            prev_ch0 = Some(s0);
        }

        let occ_ratio = (occ_mean_frames as f64) / (consumer.capacity_frames() as f64);
        telemetry.record_block(
            occ_ratio,
            metrics.underruns(),
            metrics.overruns(),
            pi.integrator_ppm(),
            asrc.nominal_ratio(),
            corrected_ratio,
            step.correction_ppm,
        );

        if block >= steady_start {
            steady_sum += occ_ratio;
            steady_count += 1;
            let err = (occ_ratio - cfg.controller.setpoint).abs();
            if err > steady_max_abs_err {
                steady_max_abs_err = err;
            }
        }
    }

    let snap = telemetry.snapshot();
    Ok(DriftSimulationResult {
        telemetry: snap,
        initial_occupancy_ratio,
        final_occupancy_ratio: consumer.occupancy_ratio(),
        steady_mean_occupancy_ratio: if steady_count > 0 {
            steady_sum / (steady_count as f64)
        } else {
            consumer.occupancy_ratio()
        },
        steady_max_abs_error_ratio: steady_max_abs_err,
        max_abs_correction_ppm: max_abs_corr_ppm,
        saturated_blocks,
        steady_saturated_blocks,
        non_finite_output_samples,
        max_sample_delta,
        total_output_frames,
    })
}

fn fill_sine(
    out: &mut [f32],
    channels: usize,
    freq_hz: f64,
    amplitude: f64,
    sample_rate: f64,
    phase: &mut f64,
) {
    let phase_inc = 2.0 * PI * freq_hz / sample_rate;
    for frame in out.chunks_exact_mut(channels) {
        let s = (amplitude * phase.sin()) as f32;
        frame.fill(s);
        *phase += phase_inc;
        if *phase >= 2.0 * PI {
            *phase -= 2.0 * PI;
        }
    }
}
