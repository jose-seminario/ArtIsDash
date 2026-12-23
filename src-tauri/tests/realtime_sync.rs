use artisdash_app_lib::realtime::{
    audio_ring_buffer, run_drift_simulation, AdaptiveResampler, AsrcConfig, ClockDriftController,
    DriftControllerConfig, DriftSimulationConfig,
};

#[test]
fn ring_buffer_order_empty_full_wraparound_stereo_and_variable_chunks() {
    let (mut prod, mut cons, metrics) = audio_ring_buffer(16, 2).unwrap();
    assert!(cons.is_empty());
    assert_eq!(cons.available_frames(), 0);
    assert_eq!(prod.free_frames(), 16);

    // 1. Lectura en vacio: devuelve 0, rellena con silencio y suma underrun.
    let mut out_empty = [1.0_f32; 8];
    let read_empty = cons.pop_frames(&mut out_empty);
    assert_eq!(read_empty, 0);
    assert!(out_empty.iter().all(|&s| s == 0.0));
    assert_eq!(metrics.underruns(), 1);

    // 2. Escritura hasta llenar + intento de overrun (no sobrescribe datos no leidos).
    let mut full_in = Vec::with_capacity(20 * 2);
    for f in 0..20_u32 {
        full_in.push(f as f32);
        full_in.push(1000.0 + f as f32);
    }
    let written = prod.push_frames(&full_in);
    assert_eq!(written, 16);
    assert!(prod.is_full());
    assert_eq!(metrics.overruns(), 1);

    // 3. Leer parcialmente y volver a escribir para forzar wrap-around.
    let mut part = vec![0.0_f32; 10 * 2];
    assert_eq!(cons.pop_frames(&mut part), 10);
    for f in 0..10_u32 {
        assert_eq!(part[f as usize * 2].to_bits(), (f as f32).to_bits());
        assert_eq!(
            part[f as usize * 2 + 1].to_bits(),
            (1000.0 + f as f32).to_bits()
        );
    }

    let mut wrap_in = Vec::with_capacity(10 * 2);
    for f in 100..110_u32 {
        wrap_in.push(f as f32);
        wrap_in.push(2000.0 + f as f32);
    }
    assert_eq!(prod.push_frames(&wrap_in), 10);

    // Leer los 6 antiguos + 10 nuevos (wrap-around y separacion L/R intacta).
    let mut combined = vec![0.0_f32; 16 * 2];
    assert_eq!(cons.pop_frames(&mut combined), 16);
    for f in 10..16_u32 {
        let idx = (f - 10) as usize * 2;
        assert_eq!(combined[idx].to_bits(), (f as f32).to_bits());
        assert_eq!(combined[idx + 1].to_bits(), (1000.0 + f as f32).to_bits());
    }
    for f in 100..110_u32 {
        let idx = (f - 100 + 6) as usize * 2;
        assert_eq!(combined[idx].to_bits(), (f as f32).to_bits());
        assert_eq!(combined[idx + 1].to_bits(), (2000.0 + f as f32).to_bits());
    }
    assert!(cons.is_empty());

    // 4. Transferencias con bloques de tamanos variables.
    let mut next_push = 0_u32;
    let mut next_expected = 0_u32;
    let push_sizes = [7_usize, 3, 5, 9, 4];
    let pop_sizes = [5_usize, 4, 6, 8, 5];
    for (&pn, &rn) in push_sizes.iter().zip(pop_sizes.iter()) {
        let mut pbuf = Vec::with_capacity(pn * 2);
        for _ in 0..pn {
            pbuf.push(next_push as f32);
            pbuf.push(-(next_push as f32));
            next_push += 1;
        }
        let w = prod.push_frames(&pbuf);
        assert_eq!(w, pn);

        let mut rbuf = vec![0.0_f32; rn * 2];
        let r = cons.pop_frames(&mut rbuf);
        assert_eq!(r, rn);
        for i in 0..r {
            assert_eq!(rbuf[i * 2].to_bits(), (next_expected as f32).to_bits());
            assert_eq!(
                rbuf[i * 2 + 1].to_bits(),
                (-(next_expected as f32)).to_bits()
            );
            next_expected += 1;
        }
    }
}

#[test]
fn pi_controller_sign_convention_anti_windup_reset_and_safety() {
    let cfg = DriftControllerConfig::from_damping(0.50, 1.0, 0.8, 500.0);
    let mut pi = ClockDriftController::new(cfg);

    // Ocupacion sobre setpoint -> correccion positiva -> ratio < nominal (drena exceso).
    let hi = pi.update(3000, 4000, 48_000.0, 1.0, 0.01);
    assert!(hi.error_seconds > 0.0);
    assert!(hi.correction_rel > 0.0);
    assert!(hi.corrected_ratio < 1.0);
    assert!(hi.corrected_ratio > 0.0);

    pi.reset();
    assert_eq!(pi.integrator_ppm().to_bits(), 0.0_f64.to_bits());

    // Ocupacion bajo setpoint -> correccion negativa -> ratio > nominal (rellena buffer).
    let lo = pi.update(1000, 4000, 48_000.0, 1.0, 0.01);
    assert!(lo.error_seconds < 0.0);
    assert!(lo.correction_rel < 0.0);
    assert!(lo.corrected_ratio > 1.0);

    // Anti-windup: saturacion prolongada no debe exceder ±max_correction_ppm.
    for _ in 0..2000 {
        let s = pi.update(4000, 4000, 48_000.0, 1.0, 0.05);
        assert!(s.correction_ppm.abs() <= 500.0 + 1e-9);
        assert!(pi.integrator_ppm().abs() <= 500.0 + 1e-9);
        assert!(s.corrected_ratio.is_finite() && s.corrected_ratio > 0.0);
    }

    // Seguridad ante NaN / Inf / capacidad 0 / dt invalido.
    let bad = pi.update(100, 0, f64::NAN, -5.0, f64::INFINITY);
    assert!(bad.corrected_ratio.is_finite() && bad.corrected_ratio > 0.0);
}

#[test]
fn asrc_separates_nominal_and_drift_and_preserves_stereo_channels() {
    let mut asrc = AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
    let expected_nom = 48_000.0 / 44_100.0;
    assert!((asrc.nominal_ratio() - expected_nom).abs() < 1e-9);

    let r = asrc.set_drift_correction(150e-6).unwrap();
    assert!(r < expected_nom);
    assert!(r > 0.0);

    // Buffer estereo con polaridad opuesta en L y R.
    let (mut prod, mut cons, _) = audio_ring_buffer(4096, 2).unwrap();
    let mut input = vec![0.0_f32; 2048 * 2];
    for f in 0..2048_usize {
        let s = (0.5 * (2.0 * std::f64::consts::PI * 500.0 * (f as f64) / 44_100.0).sin()) as f32;
        input[f * 2] = s;
        input[f * 2 + 1] = -s;
    }
    prod.push_frames(&input);

    let mut out = vec![0.0_f32; 256 * 2];
    let mut small = vec![0.0_f32; 16];
    assert!(asrc.process_from_ring(&mut cons, &mut small).is_err());

    let (_, written) = asrc.process_from_ring(&mut cons, &mut out).unwrap();
    assert_eq!(written, 256);
    assert!(out.iter().all(|s| s.is_finite()));
    for frame in out.chunks_exact(2) {
        assert!(
            (frame[0] + frame[1]).abs() < 1e-4,
            "L y R no conservaron polaridad opuesta: L={}, R={}",
            frame[0],
            frame[1]
        );
    }
}

#[test]
fn drift_simulation_converges_for_plus_minus_150_and_50_ppm_and_44k_to_48k() {
    let base_pi = DriftControllerConfig::from_damping(0.50, 1.0, 0.8, 1200.0);

    let cases = [
        (48_000, 48_000, 150.0, 20.0, 0.50),
        (48_000, 48_000, -150.0, 20.0, 0.50),
        (48_000, 48_000, 50.0, 15.0, 0.50),
        (48_000, 48_000, -50.0, 15.0, 0.50),
        (44_100, 48_000, 150.0, 20.0, 0.50),
    ];

    for (in_sr, out_sr, drift_ppm, dur, fill) in cases {
        let res = run_drift_simulation(DriftSimulationConfig {
            input_sample_rate: in_sr,
            output_sample_rate: out_sr,
            channels: 2,
            drift_ppm,
            duration_secs: dur,
            output_chunk_frames: 256,
            buffer_capacity_frames: 4096,
            initial_fill_ratio: fill,
            controller: base_pi,
            sine_freq_hz: 1000.0,
            sine_amplitude: 0.5,
        })
        .unwrap();

        assert_eq!(res.non_finite_output_samples, 0);
        assert_eq!(
            res.telemetry.underruns, 0,
            "underrun en caso {in_sr}->{out_sr} {drift_ppm} ppm"
        );
        assert_eq!(
            res.telemetry.overruns, 0,
            "overrun en caso {in_sr}->{out_sr} {drift_ppm} ppm"
        );
        assert!(res.telemetry.blocks_processed > 100);
        assert!(
            (res.steady_mean_occupancy_ratio - 0.50).abs() < 0.05,
            "caso {in_sr}->{out_sr} {drift_ppm} ppm: occ={}",
            res.steady_mean_occupancy_ratio
        );
        assert!(
            res.steady_max_abs_error_ratio < 0.08,
            "caso {in_sr}->{out_sr} {drift_ppm} ppm: max_err={}",
            res.steady_max_abs_error_ratio
        );
        // El integrador PI debe converger al signo y orden de magnitud del drift real.
        let est = res.telemetry.estimated_drift_ppm;
        assert!(
            (est - drift_ppm).abs() < 45.0,
            "caso {in_sr}->{out_sr} {drift_ppm} ppm: est={est}"
        );
        // Continuidad de la senoide (sin saltos/clics).
        assert!(
            res.max_sample_delta < 0.2,
            "caso {in_sr}->{out_sr} {drift_ppm} ppm: delta={}",
            res.max_sample_delta
        );
        // Permitir saturacion transitoria breve en arranque por el escalon de medio bloque,
        // pero exigir cero saturacion permanente en estado estacionario (ultimo 25 %).
        assert_eq!(
            res.steady_saturated_blocks, 0,
            "saturacion permanente en caso {in_sr}->{out_sr} {drift_ppm} ppm: {}",
            res.steady_saturated_blocks
        );
        assert!(
            res.saturated_blocks < res.telemetry.blocks_processed / 5,
            "saturacion excesiva en caso {in_sr}->{out_sr} {drift_ppm} ppm: {}/{}",
            res.saturated_blocks,
            res.telemetry.blocks_processed
        );
        assert!(res.telemetry.pi_correction_ppm.abs() < base_pi.max_correction_ppm);
    }
}

#[test]
fn drift_simulation_recovers_from_near_empty_and_near_full_buffer() {
    let pi_cfg = DriftControllerConfig::from_damping(0.50, 1.1, 0.8, 2500.0);

    for init_fill in [0.10_f64, 0.90_f64] {
        let res = run_drift_simulation(DriftSimulationConfig {
            input_sample_rate: 48_000,
            output_sample_rate: 48_000,
            channels: 2,
            drift_ppm: 100.0,
            duration_secs: 25.0,
            output_chunk_frames: 256,
            buffer_capacity_frames: 4096,
            initial_fill_ratio: init_fill,
            controller: pi_cfg,
            sine_freq_hz: 1000.0,
            sine_amplitude: 0.4,
        })
        .unwrap();

        assert_eq!(res.non_finite_output_samples, 0);
        assert!(
            (res.final_occupancy_ratio - 0.50).abs() < (init_fill - 0.50).abs() * 0.25,
            "init={init_fill}, final={}",
            res.final_occupancy_ratio
        );
        assert!(res.telemetry.corrected_ratio.is_finite() && res.telemetry.corrected_ratio > 0.0);
        assert!(res.max_sample_delta < 0.2);
    }
}
