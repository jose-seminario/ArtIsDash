use artisdash_app_lib::realtime::{
    audio_ring_buffer, run_drift_simulation, AdaptiveResampler, AsrcConfig, AsrcError,
    AsrcProcessStatus, ClockDriftController, DriftControllerConfig, DriftSimulationConfig,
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

#[test]
fn try_process_handles_empty_and_partial_ring_without_consuming_or_corrupting() {
    let mut asrc = AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
    let needed = asrc.input_frames_next();
    assert!(asrc.input_frames_max() >= needed);

    let (mut prod, mut cons, metrics) = audio_ring_buffer(2048, 2).unwrap();
    let sentinel = 0.777_f32;
    let mut out = vec![sentinel; 256 * 2];

    // 1. Ring vacio: InsufficientInput, sin consumo, sin underrun y salida intacta.
    assert_eq!(
        asrc.try_process_from_ring(&mut cons, &mut out).unwrap(),
        AsrcProcessStatus::InsufficientInput {
            needed,
            available: 0
        }
    );
    assert_eq!(cons.available_frames(), 0);
    assert_eq!(metrics.frames_read(), 0);
    assert_eq!(metrics.underruns(), 0);
    assert!(out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));

    // process_from_ring() tambien debe rechazar sin consumir ni introducir ceros.
    assert!(matches!(
        asrc.process_from_ring(&mut cons, &mut out),
        Err(AsrcError::InsufficientInput {
            needed: n,
            available: 0
        }) if n == needed
    ));
    assert_eq!(metrics.underruns(), 0);
    assert!(out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));

    // 2. Ring con `needed - 1` frames: sin consumo parcial, sin aumento de metricas.
    let partial_frames = needed - 1;
    let mut input = vec![0.0_f32; partial_frames * 2];
    for f in 0..partial_frames {
        input[f * 2] = (f as f32) * 0.001;
        input[f * 2 + 1] = -((f as f32) * 0.001);
    }
    assert_eq!(prod.push_frames(&input), partial_frames);
    assert_eq!(
        asrc.try_process_from_ring(&mut cons, &mut out).unwrap(),
        AsrcProcessStatus::InsufficientInput {
            needed,
            available: partial_frames
        }
    );
    assert_eq!(cons.available_frames(), partial_frames);
    assert_eq!(metrics.frames_read(), 0);
    assert_eq!(metrics.underruns(), 0);
    assert!(out.iter().all(|&s| s.to_bits() == sentinel.to_bits()));

    // 3. Al completar el frame faltante, procesa el bloque exacto conservando los datos previos.
    assert_eq!(prod.push_frames(&[0.5_f32, -0.5_f32]), 1);
    let status = asrc.try_process_from_ring(&mut cons, &mut out).unwrap();
    assert_eq!(
        status,
        AsrcProcessStatus::Processed {
            consumed: needed,
            written: 256
        }
    );
    assert_eq!(cons.available_frames(), 0);
    assert_eq!(metrics.frames_read(), needed as u64);
    assert_eq!(metrics.underruns(), 0);
    assert!(out.iter().all(|s| s.is_finite()));
}

#[test]
fn try_process_preserves_sinc_continuity_across_insufficient_input_and_recovery() {
    for (in_sr, out_sr) in [(48_000_u32, 48_000_u32), (44_100_u32, 48_000_u32)] {
        let total_in_frames = 4096_usize;
        let mut signal = vec![0.0_f32; total_in_frames * 2];
        for f in 0..total_in_frames {
            let s = (0.5
                * (2.0 * std::f64::consts::PI * 500.0 * (f as f64) / f64::from(in_sr)).sin())
                as f32;
            signal[f * 2] = s;
            signal[f * 2 + 1] = -s;
        }

        // Referencia continua sin pausa.
        let mut ref_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(in_sr, out_sr, 2, 256)).unwrap();
        let (mut ref_prod, mut ref_cons, _) = audio_ring_buffer(8192, 2).unwrap();
        assert_eq!(ref_prod.push_frames(&signal), total_in_frames);

        let mut test_asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(in_sr, out_sr, 2, 256)).unwrap();
        let (mut test_prod, mut test_cons, test_metrics) = audio_ring_buffer(8192, 2).unwrap();

        let mut ref_out = vec![0.0_f32; 256 * 2];
        let mut test_out = vec![0.0_f32; 256 * 2];

        // Alimentar inicialmente solo el primer bloque + (needed_2 - 1) para forzar InsufficientInput.
        let n1 = test_asrc.input_frames_next();
        let mut fed = n1;
        assert_eq!(test_prod.push_frames(&signal[..fed * 2]), fed);

        assert_eq!(
            ref_asrc
                .try_process_from_ring(&mut ref_cons, &mut ref_out)
                .unwrap(),
            AsrcProcessStatus::Processed {
                consumed: n1,
                written: 256
            }
        );
        assert_eq!(
            test_asrc
                .try_process_from_ring(&mut test_cons, &mut test_out)
                .unwrap(),
            AsrcProcessStatus::Processed {
                consumed: n1,
                written: 256
            }
        );

        let n2 = test_asrc.input_frames_next();
        let partial = n2 - 1;
        assert_eq!(
            test_prod.push_frames(&signal[fed * 2..(fed + partial) * 2]),
            partial
        );
        fed += partial;

        // Provocar tres intentos insuficientes consecutivos: no debe mutar el estado del sinc.
        for _ in 0..3 {
            assert_eq!(
                test_asrc
                    .try_process_from_ring(&mut test_cons, &mut test_out)
                    .unwrap(),
                AsrcProcessStatus::InsufficientInput {
                    needed: n2,
                    available: partial
                }
            );
        }
        assert_eq!(test_metrics.underruns(), 0);

        // Recuperar alimentando el resto de la senoide y verificar igualdad exacta bit a bit.
        let rest = total_in_frames - fed;
        assert_eq!(test_prod.push_frames(&signal[fed * 2..]), rest);

        for _ in 0..4 {
            let r = ref_asrc
                .try_process_from_ring(&mut ref_cons, &mut ref_out)
                .unwrap();
            let t = test_asrc
                .try_process_from_ring(&mut test_cons, &mut test_out)
                .unwrap();
            assert_eq!(r, t);
            for (&a, &b) in ref_out.iter().zip(test_out.iter()) {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "continuidad sinc rota tras InsufficientInput en {in_sr}->{out_sr}"
                );
            }
        }
    }
}

#[test]
fn try_process_supports_mono_stereo_6ch_8ch_and_validates_errors() {
    for channels in [1_usize, 2, 6, 8] {
        let mut asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, channels, 256)).unwrap();
        let (mut prod, mut cons, _) = audio_ring_buffer(4096, channels).unwrap();
        let in_frames = 2048_usize;
        let mut input = vec![0.0_f32; in_frames * channels];
        for f in 0..in_frames {
            let base =
                (0.4 * (2.0 * std::f64::consts::PI * 440.0 * (f as f64) / 44_100.0).sin()) as f32;
            for ch in 0..channels {
                // Polaridad alterna y escala distinta por canal para verificar separacion exacta.
                let sign = if ch % 2 == 0 { 1.0 } else { -1.0 };
                let scale = 1.0 - (ch as f32) * 0.08;
                input[f * channels + ch] = base * sign * scale;
            }
        }
        assert_eq!(prod.push_frames(&input), in_frames);

        // Buffer de salida insuficiente -> error sin consumir.
        let before = cons.available_frames();
        let mut too_small = vec![0.0_f32; channels * 10];
        assert!(matches!(
            asrc.try_process_from_ring(&mut cons, &mut too_small),
            Err(AsrcError::OutputBufferTooSmall { .. })
        ));
        assert_eq!(cons.available_frames(), before);

        let mut out = vec![0.0_f32; 256 * channels];
        let mut processed_blocks = 0_usize;
        while let AsrcProcessStatus::Processed { written, .. } =
            asrc.try_process_from_ring(&mut cons, &mut out).unwrap()
        {
            assert_eq!(written, 256);
            assert!(out.iter().all(|s| s.is_finite()));
            if channels >= 2 && processed_blocks >= 1 {
                for frame in out.chunks_exact(channels) {
                    let ch0 = frame[0];
                    let ch1 = frame[1];
                    let expected_ch1 = ch0 * (-0.92);
                    assert!(
                        (ch1 - expected_ch1).abs() < 1e-4,
                        "ch={channels} separacion/polaridad incorrecta: ch0={ch0}, ch1={ch1}"
                    );
                }
            }
            processed_blocks += 1;
        }
        assert!(processed_blocks >= 2);
    }

    // Mismatch de canales entre AudioRingConsumer y AdaptiveResampler.
    let mut asrc_st = AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
    let (mut prod_6, mut cons_6, metrics_6) = audio_ring_buffer(2048, 6).unwrap();
    assert_eq!(prod_6.push_frames(&vec![0.1_f32; 512 * 6]), 512);
    let mut out_st = vec![0.0_f32; 256 * 2];
    assert!(matches!(
        asrc_st.try_process_from_ring(&mut cons_6, &mut out_st),
        Err(AsrcError::ChannelMismatch {
            expected: 2,
            actual: 6
        })
    ));
    assert_eq!(cons_6.available_frames(), 512);
    assert_eq!(metrics_6.frames_read(), 0);
}

#[test]
fn reset_restores_nominal_ratio_and_sanitizes_non_finite_samples() {
    let mut asrc = AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
    let nom = asrc.nominal_ratio();

    // Drift positivo -> reset -> nominal exacto.
    let r_pos = asrc.set_drift_correction(200e-6).unwrap();
    assert!(r_pos < nom);
    asrc.reset();
    assert_eq!(asrc.current_correction_rel().to_bits(), 0.0_f64.to_bits());
    assert_eq!(asrc.current_ratio().to_bits(), nom.to_bits());

    // Drift negativo -> reset -> nominal exacto.
    let r_neg = asrc.set_drift_correction(-200e-6).unwrap();
    assert!(r_neg > nom);
    asrc.reset();
    assert_eq!(asrc.current_correction_rel().to_bits(), 0.0_f64.to_bits());
    assert_eq!(asrc.current_ratio().to_bits(), nom.to_bits());

    // Comprobar que tras reset el primer bloque coincide bit-exact con una instancia limpia.
    let mut clean = AdaptiveResampler::new(AsrcConfig::balanced(44_100, 48_000, 2, 256)).unwrap();
    assert_eq!(asrc.input_frames_next(), clean.input_frames_next());

    let n = asrc.input_frames_next();
    let mut signal = vec![0.0_f32; n * 2];
    for f in 0..n {
        let s = (0.3 * (2.0 * std::f64::consts::PI * 1000.0 * (f as f64) / 44_100.0).sin()) as f32;
        signal[f * 2] = s;
        signal[f * 2 + 1] = s;
    }

    let (mut p1, mut c1, _) = audio_ring_buffer(2048, 2).unwrap();
    let (mut p2, mut c2, _) = audio_ring_buffer(2048, 2).unwrap();
    assert_eq!(p1.push_frames(&signal), n);
    assert_eq!(p2.push_frames(&signal), n);

    let mut o1 = vec![0.0_f32; 256 * 2];
    let mut o2 = vec![0.0_f32; 256 * 2];
    assert!(matches!(
        asrc.try_process_from_ring(&mut c1, &mut o1).unwrap(),
        AsrcProcessStatus::Processed { written: 256, .. }
    ));
    assert!(matches!(
        clean.try_process_from_ring(&mut c2, &mut o2).unwrap(),
        AsrcProcessStatus::Processed { written: 256, .. }
    ));
    for (&a, &b) in o1.iter().zip(o2.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    // Inyectar NaN, +Inf y -Inf: deben sanitizarse a 0.0 sin contaminar la salida ni bloques futuros.
    let n_bad = asrc.input_frames_next();
    let mut bad = vec![0.2_f32; n_bad * 2];
    bad[0] = f32::NAN;
    bad[1] = f32::INFINITY;
    bad[2] = f32::NEG_INFINITY;
    bad[10] = f32::NAN;
    assert_eq!(p1.push_frames(&bad), n_bad);
    assert!(matches!(
        asrc.try_process_from_ring(&mut c1, &mut o1).unwrap(),
        AsrcProcessStatus::Processed { written: 256, .. }
    ));
    assert!(o1.iter().all(|s| s.is_finite()));

    let n_after = asrc.input_frames_next();
    assert_eq!(p1.push_frames(&vec![0.1_f32; n_after * 2]), n_after);
    assert!(matches!(
        asrc.try_process_from_ring(&mut c1, &mut o1).unwrap(),
        AsrcProcessStatus::Processed { written: 256, .. }
    ));
    assert!(o1.iter().all(|s| s.is_finite()));
}

#[test]
fn try_process_concurrent_spsc_producer_and_consumer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let (mut prod, mut cons, metrics) = audio_ring_buffer(4096, 2).unwrap();
    let mut asrc = AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, 2, 256)).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_prod = Arc::clone(&done);
    let target_frames = 48_000_usize;

    let producer_handle = thread::spawn(move || {
        let mut produced = 0_usize;
        let mut buf = vec![0.0_f32; 128 * 2];
        while produced < target_frames {
            let chunk = (target_frames - produced).min(128);
            for f in 0..chunk {
                let idx = produced + f;
                let s = (0.4
                    * (2.0 * std::f64::consts::PI * 1000.0 * (idx as f64) / 48_000.0).sin())
                    as f32;
                buf[f * 2] = s;
                buf[f * 2 + 1] = -s;
            }
            let w = prod.push_frames(&buf[..chunk * 2]);
            produced += w;
            if w == 0 {
                thread::yield_now();
            }
        }
        done_prod.store(true, Ordering::Release);
        produced
    });

    let mut out = vec![0.0_f32; 256 * 2];
    let mut blocks_ok = 0_u64;
    let mut insufficient_count = 0_u64;
    loop {
        match asrc.try_process_from_ring(&mut cons, &mut out).unwrap() {
            AsrcProcessStatus::Processed { written, .. } => {
                assert_eq!(written, 256);
                assert!(out.iter().all(|s| s.is_finite()));
                blocks_ok += 1;
            }
            AsrcProcessStatus::InsufficientInput { .. } => {
                insufficient_count += 1;
                if done.load(Ordering::Acquire)
                    && cons.available_frames() < asrc.input_frames_next()
                {
                    break;
                }
                thread::yield_now();
            }
        }
    }

    let produced = producer_handle.join().unwrap();
    assert_eq!(produced, target_frames);
    assert!(blocks_ok >= 150, "demasiados pocos bloques: {blocks_ok}");
    assert_eq!(metrics.underruns(), 0);
    // Puede haber `InsufficientInput` esperados mientras el productor avanza.
    let _ = insufficient_count;
}
