use artisdash_dsp::{
    generate_signal, measure_interleaved, process_wav_buffer, process_wav_file, read_wav_bytes,
    read_wav_file, write_wav_bytes, write_wav_file, AtomicDspParams, BiquadCoeffs, DspEngine,
    DspParams, EqBandParams, FilterKind, LimiterParams, TestSignal, WavBuffer, WavOutputFormat,
};
use std::time::{SystemTime, UNIX_EPOCH};

const SR: u32 = 48_000;

fn disabled_limiter() -> LimiterParams {
    LimiterParams {
        enabled: false,
        ..LimiterParams::default()
    }
}

fn flat_band(kind: FilterKind, freq_hz: f32, q: f32) -> EqBandParams {
    EqBandParams {
        enabled: true,
        kind,
        freq_hz,
        gain_db: 0.0,
        q,
    }
}

fn steady_state_rms_db(samples: &[f32], channels: usize, skip_frames: usize) -> f64 {
    let start = skip_frames * channels;
    let m = measure_interleaved(&samples[start..], channels);
    m.rms_db
}

fn max_sample_delta(samples: &[f32], channels: usize, start_frame: usize, end_frame: usize) -> f32 {
    let mut max_d = 0.0_f32;
    for f in (start_frame + 1)..end_frame {
        let prev = samples[(f - 1) * channels];
        let curr = samples[f * channels];
        let d = (curr - prev).abs();
        if d > max_d {
            max_d = d;
        }
    }
    max_d
}

#[test]
fn bypass_is_bit_exact_even_with_extreme_dsp_settings() {
    let input = generate_signal(
        TestSignal::PinkNoise {
            amplitude: 1.5,
            seed: 42,
        },
        SR,
        2,
        4096,
    );

    let params = DspParams {
        bypass: true,
        input_gain_db: 18.0,
        output_gain_db: -12.0,
        smoothing_ms: 5.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowShelf,
                freq_hz: 120.0,
                gain_db: 12.0,
                q: 0.707,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 2000.0,
                gain_db: -15.0,
                q: 4.0,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::HighShelf,
                freq_hz: 8000.0,
                gain_db: 10.0,
                q: 0.707,
            },
        ],
        limiter: LimiterParams {
            enabled: true,
            ceiling_db: -6.0,
            attack_ms: 0.0,
            release_ms: 50.0,
            lookahead_ms: 2.0,
        },
    };

    let mut engine = DspEngine::new(SR, 2, params).unwrap();
    let mut output = vec![0.0_f32; input.len()];
    let report = engine.process_interleaved(&input, &mut output).unwrap();

    assert!(report.bypassed);
    assert_eq!(report.lookahead_frames, 0);
    assert_eq!(report.max_gain_reduction_db.to_bits(), 0.0_f64.to_bits());
    for (idx, (&src, &dst)) in input.iter().zip(output.iter()).enumerate() {
        assert_eq!(
            src.to_bits(),
            dst.to_bits(),
            "muestra {idx} difiere en modo bypass bit-exact"
        );
    }
}

#[test]
fn eq_filters_match_analytical_frequency_response() {
    let cases = [
        (
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 2.0,
            },
            &[100.0_f32, 500.0, 1000.0, 2000.0, 8000.0][..],
        ),
        (
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowShelf,
                freq_hz: 200.0,
                gain_db: -9.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
            &[40.0_f32, 100.0, 200.0, 1000.0, 8000.0][..],
        ),
        (
            EqBandParams {
                enabled: true,
                kind: FilterKind::HighShelf,
                freq_hz: 4000.0,
                gain_db: 7.5,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
            &[100.0_f32, 1000.0, 4000.0, 8000.0, 14000.0][..],
        ),
        (
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowPass,
                freq_hz: 1500.0,
                gain_db: 0.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
            &[100.0_f32, 750.0, 1500.0, 3000.0, 6000.0][..],
        ),
        (
            EqBandParams {
                enabled: true,
                kind: FilterKind::HighPass,
                freq_hz: 1500.0,
                gain_db: 0.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
            &[250.0_f32, 750.0, 1500.0, 3000.0, 10000.0][..],
        ),
    ];

    for (band, freqs) in cases {
        let coeffs = BiquadCoeffs::from_params(band, f64::from(SR));
        let params = DspParams {
            bypass: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            smoothing_ms: 0.0,
            eq_bands: [
                band,
                flat_band(FilterKind::Peak, 1000.0, 1.0),
                flat_band(FilterKind::HighShelf, 6000.0, 0.707),
            ],
            limiter: disabled_limiter(),
        };

        for &freq in freqs {
            let frames = 16_384;
            let input = generate_signal(
                TestSignal::Sine {
                    freq_hz: freq,
                    amplitude: 0.25,
                },
                SR,
                2,
                frames,
            );
            let mut output = vec![0.0_f32; input.len()];
            let mut engine = DspEngine::new(SR, 2, params).unwrap();
            engine.snap_params(params);
            engine.process_interleaved(&input, &mut output).unwrap();

            let in_db = steady_state_rms_db(&input, 2, 4096);
            let out_db = steady_state_rms_db(&output, 2, 4096);
            let measured_gain = out_db - in_db;
            let expected_gain = coeffs.magnitude_db(f64::from(freq), f64::from(SR));

            assert!(
                (measured_gain - expected_gain).abs() < 0.25,
                "filtro {:?} @ {freq} Hz: medido={measured_gain:.3} dB, teorico={expected_gain:.3} dB",
                band.kind
            );
        }
    }
}

#[test]
fn limiter_scales_gr_by_level_preserves_stereo_balance_and_handles_lookahead() {
    let ceiling_db = -3.0_f32;
    let ceiling_lin = 10.0_f64.powf(f64::from(ceiling_db) / 20.0);

    let run = |amp: f32, attack_ms: f32, lookahead_ms: f32| {
        let params = DspParams {
            bypass: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            smoothing_ms: 0.0,
            eq_bands: [
                flat_band(FilterKind::LowShelf, 100.0, 0.707),
                flat_band(FilterKind::Peak, 1000.0, 1.0),
                flat_band(FilterKind::HighShelf, 6000.0, 0.707),
            ],
            limiter: LimiterParams {
                enabled: true,
                ceiling_db,
                attack_ms,
                release_ms: 50.0,
                lookahead_ms,
            },
        };
        let input = generate_signal(
            TestSignal::Sine {
                freq_hz: 1000.0,
                amplitude: amp,
            },
            SR,
            2,
            4096,
        );
        let mut output = vec![0.0_f32; input.len()];
        let mut engine = DspEngine::new(SR, 2, params).unwrap();
        let report = engine.process_interleaved(&input, &mut output).unwrap();
        (output, report)
    };

    // Debajo del techo: sin reduccion de ganancia.
    let (_, low) = run(0.25, 0.0, 1.5);
    assert!(low.max_gain_reduction_db < 0.05);

    // Sobre el techo (+0 dBFS vs -3 dBFS y +6 dBFS vs -3 dBFS).
    let (out_mid, mid) = run(1.0, 0.0, 1.5);
    let (out_hot, hot) = run(2.0, 0.0, 1.5);
    assert!(mid.max_gain_reduction_db > 2.5);
    assert!(hot.max_gain_reduction_db > mid.max_gain_reduction_db + 5.0);
    assert!(
        mid.output.sample_peak_lin <= ceiling_lin + 1e-4,
        "peak={}",
        mid.output.sample_peak_lin
    );
    assert!(
        hot.output.sample_peak_lin <= ceiling_lin + 1e-4,
        "peak={}",
        hot.output.sample_peak_lin
    );

    // Canales identicos deben permanecer identicos tras el limitador.
    for frame in out_mid.chunks_exact(2) {
        assert_eq!(frame[0].to_bits(), frame[1].to_bits());
    }
    for frame in out_hot.chunks_exact(2) {
        assert_eq!(frame[0].to_bits(), frame[1].to_bits());
    }

    // Balance estereo asimetrico (R = 0.5 * L) debe conservarse porque la GR es enlazada.
    let asym_frames = 2048;
    let mut asym_in = vec![0.0_f32; asym_frames * 2];
    for f in 0..asym_frames {
        let s = (2.0 * std::f64::consts::PI * 1000.0 * (f as f64) / f64::from(SR)).sin() as f32;
        asym_in[f * 2] = 1.6 * s;
        asym_in[f * 2 + 1] = 0.8 * s;
    }
    let asym_params = DspParams {
        limiter: LimiterParams {
            enabled: true,
            ceiling_db,
            attack_ms: 0.0,
            release_ms: 50.0,
            lookahead_ms: 1.5,
        },
        ..DspParams::default()
    };
    let mut asym_out = vec![0.0_f32; asym_in.len()];
    let mut engine = DspEngine::new(SR, 2, asym_params).unwrap();
    engine.process_interleaved(&asym_in, &mut asym_out).unwrap();
    for frame in asym_out.chunks_exact(2).skip(256) {
        let l = frame[0];
        let r = frame[1];
        if l.abs() > 0.05 {
            assert!((r / l - 0.5).abs() < 1e-4);
        }
    }

    // Transitorio abrupto: con lookahead = 1.5 ms queda contenido; sin lookahead y con attack > 0
    // se mide el sobreimpulso esperado de forma transparente.
    let impulse = generate_signal(
        TestSignal::Impulse {
            at_frame: 200,
            amplitude: 3.0,
        },
        SR,
        2,
        1024,
    );
    let make_engine = |attack_ms: f32, lookahead_ms: f32| {
        let p = DspParams {
            limiter: LimiterParams {
                enabled: true,
                ceiling_db,
                attack_ms,
                release_ms: 40.0,
                lookahead_ms,
            },
            ..DspParams::default()
        };
        DspEngine::new(SR, 2, p).unwrap()
    };
    let mut out_la = vec![0.0_f32; impulse.len()];
    let rep_la = make_engine(0.0, 1.5)
        .process_interleaved(&impulse, &mut out_la)
        .unwrap();
    assert!(rep_la.output.sample_peak_lin <= ceiling_lin + 1e-4);

    let mut out_no_la = vec![0.0_f32; impulse.len()];
    let rep_no_la = make_engine(5.0, 0.0)
        .process_interleaved(&impulse, &mut out_no_la)
        .unwrap();
    assert!(rep_no_la.output.sample_peak_lin > ceiling_lin);
}

#[test]
fn true_peak_differs_from_sample_peak_on_intersample_sine() {
    let signal = generate_signal(
        TestSignal::InterSamplePeakSine { amplitude: 1.0 },
        SR,
        2,
        4096,
    );
    let metrics = measure_interleaved(&signal, 2);

    // Pico de muestra ~ 1/sqrt(2) (-3.01 dBFS), true peak estimado ~ 1.0 (0 dBFS).
    assert!(
        (metrics.sample_peak_db - (-3.01)).abs() < 0.15,
        "sample_peak_db={}",
        metrics.sample_peak_db
    );
    assert!(
        metrics.true_peak_db > metrics.sample_peak_db + 2.5,
        "sample_peak_db={}, true_peak_db={}",
        metrics.sample_peak_db,
        metrics.true_peak_db
    );
}

#[test]
fn parameter_smoothing_reduces_clicks_on_abrupt_changes() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.2,
        },
        SR,
        2,
        4096,
    );

    let run_jump = |smoothing_ms: f32| {
        let mut p = DspParams {
            smoothing_ms,
            limiter: disabled_limiter(),
            ..DspParams::default()
        };
        let mut engine = DspEngine::new(SR, 2, p).unwrap();
        let mut out = vec![0.0_f32; sine.len()];
        engine
            .process_interleaved(&sine[..2048], &mut out[..2048])
            .unwrap();

        // Salto brusco de ganancia +12 dB y banda Peak +12 dB.
        p.input_gain_db = 12.0;
        p.eq_bands[1].gain_db = 12.0;
        p.eq_bands[1].freq_hz = 1000.0;
        engine.set_params(p);

        engine
            .process_interleaved(&sine[2048..], &mut out[2048..])
            .unwrap();
        max_sample_delta(&out, 2, 1020, 1060)
    };

    let unsmoothed_delta = run_jump(0.0);
    let smoothed_delta = run_jump(15.0);
    assert!(
        smoothed_delta < unsmoothed_delta * 0.5,
        "smoothed_delta={smoothed_delta}, unsmoothed_delta={unsmoothed_delta}"
    );
}

#[test]
fn numerical_stability_against_nan_inf_denormals_silence_and_extremes() {
    let mut bad = vec![0.0_f32; 4096 * 2];
    bad[0] = f32::NAN;
    bad[1] = f32::INFINITY;
    bad[2] = f32::NEG_INFINITY;
    bad[3] = 1e-40;
    bad[4] = -1e-40;
    bad[5] = 1e6;
    bad[6] = -1e6;

    let params = DspParams {
        bypass: false,
        input_gain_db: 24.0,
        output_gain_db: 0.0,
        smoothing_ms: 5.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowShelf,
                freq_hz: 20.0,
                gain_db: 24.0,
                q: 20.0,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: -24.0,
                q: 20.0,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::HighShelf,
                freq_hz: 18000.0,
                gain_db: 24.0,
                q: 20.0,
            },
        ],
        limiter: LimiterParams {
            enabled: true,
            ceiling_db: -1.0,
            attack_ms: 0.0,
            release_ms: 50.0,
            lookahead_ms: 1.5,
        },
    };

    let mut engine = DspEngine::new(SR, 2, params).unwrap();
    let mut out = vec![0.0_f32; bad.len()];
    let report = engine.process_interleaved(&bad, &mut out).unwrap();

    // La entrada si tenia 3 muestras no finitas; la salida debe tener 0.
    assert_eq!(report.input.non_finite_samples, 3);
    assert_eq!(report.output.non_finite_samples, 0);
    assert!(out.iter().all(|s| s.is_finite()));

    // Tras silencio prolongado, la salida debe decaer sin NaN ni explosion.
    let silence = generate_signal(TestSignal::Silence, SR, 2, 100_000);
    let mut silence_out = vec![0.0_f32; silence.len()];
    let rep_sil = engine
        .process_interleaved(&silence, &mut silence_out)
        .unwrap();
    assert_eq!(rep_sil.output.non_finite_samples, 0);
    assert!(rep_sil.output.sample_peak_lin.is_finite());
}

#[test]
fn clipping_detection_counts_exact_samples() {
    let samples = vec![
        0.5_f32, 1.0, 1.2, -1.0, -1.5, 0.99, 0.0, 1.0001, -0.9999, -2.0,
    ];
    let m = measure_interleaved(&samples, 2);
    // >= 1.0: 1.0, 1.2, -1.0, -1.5, 1.0001, -2.0 => 6 muestras exactas.
    assert_eq!(m.clipping_samples, 6);
    assert_eq!(m.frames, 5);
    assert_eq!(m.channels, 2);
}

#[test]
fn wav_roundtrip_pcm16_pcm24_float32_and_no_auto_normalization() {
    // Senal intencionalmente baja (-12 dBFS) para probar que NO hay normalizacion automatica.
    let quiet = generate_signal(
        TestSignal::Sine {
            freq_hz: 440.0,
            amplitude: 0.25,
        },
        44_100,
        2,
        2048,
    );

    for fmt in [
        WavOutputFormat::Pcm16,
        WavOutputFormat::Pcm24,
        WavOutputFormat::Float32,
    ] {
        let src = WavBuffer {
            sample_rate: 44_100,
            channels: 2,
            format: fmt,
            samples: quiet.clone(),
        };
        let (bytes, clipped) = write_wav_bytes(&src, fmt).unwrap();
        assert_eq!(clipped, 0);

        let decoded = read_wav_bytes(&bytes).unwrap();
        assert_eq!(decoded.sample_rate, 44_100);
        assert_eq!(decoded.channels, 2);
        assert_eq!(decoded.format, fmt);
        assert_eq!(decoded.samples.len(), quiet.len());

        let tol = match fmt {
            WavOutputFormat::Pcm16 => 1e-4,
            WavOutputFormat::Pcm24 => 1e-6,
            WavOutputFormat::Float32 => 0.0,
        };
        for (&a, &b) in quiet.iter().zip(decoded.samples.iter()) {
            assert!((a - b).abs() <= tol, "fmt={fmt:?}, a={a}, b={b}");
        }
    }

    // Float32 con picos > 1.0 conserva valores sin normalizar ni recortar al leer/escribir.
    let hot = WavBuffer {
        sample_rate: SR,
        channels: 2,
        format: WavOutputFormat::Float32,
        samples: vec![1.5, -1.25, 0.5, -0.5],
    };
    let (hot_bytes, encoded_clipped) = write_wav_bytes(&hot, WavOutputFormat::Float32).unwrap();
    assert_eq!(encoded_clipped, 2);
    let hot_read = read_wav_bytes(&hot_bytes).unwrap();
    assert_eq!(hot_read.samples[0].to_bits(), 1.5_f32.to_bits());
    assert_eq!(hot_read.samples[1].to_bits(), (-1.25_f32).to_bits());

    // PCM16 con picos > 1.0 reporta recorte exacto al codificar.
    let (_, pcm16_clipped) = write_wav_bytes(&hot, WavOutputFormat::Pcm16).unwrap();
    assert_eq!(pcm16_clipped, 2);

    // Procesamiento WAV en disco con bypass bit-exact (Float32) y con DSP activo.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("artisdash_wav_test_{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let in_path = dir.join("in.wav");
    let out_bypass = dir.join("out_bypass.wav");
    let out_proc = dir.join("out_proc.wav");

    write_wav_file(
        &in_path,
        &WavBuffer {
            sample_rate: SR,
            channels: 2,
            format: WavOutputFormat::Float32,
            samples: quiet.clone(),
        },
        WavOutputFormat::Float32,
    )
    .unwrap();

    let rep_bypass = process_wav_file(
        &in_path,
        &out_bypass,
        DspParams {
            bypass: true,
            input_gain_db: 12.0,
            ..DspParams::default()
        },
        WavOutputFormat::Float32,
        Some(-1.0), // No debe normalizarse en bypass.
    )
    .unwrap();
    assert!(rep_bypass.bypassed);
    assert_eq!(rep_bypass.normalized_to_db, None);
    let decoded_bypass = read_wav_file(&out_bypass).unwrap();
    for (&a, &b) in quiet.iter().zip(decoded_bypass.samples.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    let rep_proc = process_wav_file(
        &in_path,
        &out_proc,
        DspParams {
            bypass: false,
            input_gain_db: 6.0,
            limiter: disabled_limiter(),
            ..DspParams::default()
        },
        WavOutputFormat::Pcm24,
        None,
    )
    .unwrap();
    assert!(!rep_proc.bypassed);
    assert!((rep_proc.processed.rms_db - rep_proc.original.rms_db - 6.0).abs() < 0.05);

    // Normalizacion explicita opcional.
    let (norm_buf, norm_rep) = process_wav_buffer(
        &WavBuffer {
            sample_rate: SR,
            channels: 2,
            format: WavOutputFormat::Float32,
            samples: quiet,
        },
        DspParams {
            limiter: disabled_limiter(),
            ..DspParams::default()
        },
        WavOutputFormat::Float32,
        Some(-1.0),
    )
    .unwrap();
    assert!((norm_rep.processed.sample_peak_db - (-1.0)).abs() < 0.05);
    assert_eq!(norm_buf.channels, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn atomic_params_roundtrip_is_exact() {
    let params = DspParams {
        bypass: true,
        input_gain_db: -3.5,
        output_gain_db: 2.25,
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
                gain_db: 4.5,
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
        limiter: LimiterParams {
            ceiling_db: -0.8,
            ..LimiterParams::default()
        },
        ..DspParams::default()
    };

    let store = AtomicDspParams::new(DspParams::default());
    store.store(&params);
    let loaded = store.load();
    assert_eq!(loaded, params);
}

#[test]
fn output_gain_positive_feeds_limiter_and_respects_ceiling() {
    let ceiling_db = -1.0_f32;
    let ceiling_lin = 10.0_f64.powf(f64::from(ceiling_db) / 20.0);

    // Senoide a -6.02 dBFS (amplitud 0.5) + output_gain_db = +12.0 dB => ~+5.98 dBFS antes
    // del limitador (~6.98 dB por encima del techo de -1.0 dBFS).
    let input = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.5,
        },
        SR,
        2,
        4096,
    );
    let params = DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 12.0,
        smoothing_ms: 0.0,
        eq_bands: [
            flat_band(FilterKind::LowShelf, 100.0, 0.707),
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: LimiterParams {
            enabled: true,
            ceiling_db,
            attack_ms: 0.0,
            release_ms: 60.0,
            lookahead_ms: 1.5,
        },
    };

    let mut engine = DspEngine::new(SR, 2, params).unwrap();
    engine.snap_params(params);
    let mut output = vec![0.0_f32; input.len()];
    let report = engine.process_interleaved(&input, &mut output).unwrap();

    // Tolerancia 1e-4 (~0.0009 dB) consistente con el resto de tests por redondeo f64 -> f32.
    assert!(
        report.output.sample_peak_lin <= ceiling_lin + 1e-4,
        "sample_peak_lin={} excede ceiling_lin={ceiling_lin}",
        report.output.sample_peak_lin
    );
    assert!(
        report.max_gain_reduction_db > 6.5,
        "max_gain_reduction_db={} deberia reflejar la reduccion sobre +12 dB",
        report.max_gain_reduction_db
    );
}

#[test]
fn true_peak_estimator_preserves_fir_history_across_block_boundaries() {
    let channels = 2_usize;
    let total_frames = 512_usize;
    let signal = generate_signal(
        TestSignal::InterSamplePeakSine { amplitude: 1.0 },
        SR,
        channels,
        total_frames,
    );

    // En bypass se preserva bit-exact la senal mientras `in_meter`/`out_meter` ejecutan FIR 4x12.
    let params = DspParams {
        bypass: true,
        ..DspParams::default()
    };

    // 1. Procesamiento en un unico bloque continuo.
    let mut single_engine = DspEngine::new(SR, channels, params).unwrap();
    let mut single_out = vec![0.0_f32; signal.len()];
    let single_rep = single_engine
        .process_interleaved(&signal, &mut single_out)
        .unwrap();

    // 2. Exactamente la misma senal dividida en bloques de 8 frames (menores que los 12 taps FIR).
    let chunk_frames = 8_usize;
    let chunk_samples = chunk_frames * channels;
    let mut chunked_engine = DspEngine::new(SR, channels, params).unwrap();
    let mut chunked_out = vec![0.0_f32; signal.len()];
    let mut max_chunk_in_tp = 0.0_f64;
    let mut max_chunk_out_tp = 0.0_f64;
    let mut last_chunk_out_tp = 0.0_f64;

    for (in_chunk, out_chunk) in signal
        .chunks_exact(chunk_samples)
        .zip(chunked_out.chunks_exact_mut(chunk_samples))
    {
        let rep = chunked_engine
            .process_interleaved(in_chunk, out_chunk)
            .unwrap();
        if rep.input.true_peak_lin > max_chunk_in_tp {
            max_chunk_in_tp = rep.input.true_peak_lin;
        }
        if rep.output.true_peak_lin > max_chunk_out_tp {
            max_chunk_out_tp = rep.output.true_peak_lin;
        }
        last_chunk_out_tp = rep.output.true_peak_lin;
    }

    // Al conservar el historial FIR, cada muestra recibe exactamente la misma convolucion.
    assert!(
        (single_rep.input.true_peak_lin - max_chunk_in_tp).abs() < 1e-12,
        "input TP continuo={} vs bloques={max_chunk_in_tp}",
        single_rep.input.true_peak_lin
    );
    assert!(
        (single_rep.output.true_peak_lin - max_chunk_out_tp).abs() < 1e-12,
        "output TP continuo={} vs bloques={max_chunk_out_tp}",
        single_rep.output.true_peak_lin
    );

    // 3. Comprobar que el ultimo bloque aislado (sin historial previo) NO produce el mismo true peak
    // que cuando se conserva el historial FIR acumulado.
    let tail_start = signal.len() - chunk_samples;
    let mut cold_engine = DspEngine::new(SR, channels, params).unwrap();
    let mut cold_out = vec![0.0_f32; chunk_samples];
    let cold_rep = cold_engine
        .process_interleaved(&signal[tail_start..], &mut cold_out)
        .unwrap();
    assert!(
        (last_chunk_out_tp - cold_rep.output.true_peak_lin).abs() > 1e-4,
        "el historial FIR no deberia coincidir con un bloque en frio: continuo={last_chunk_out_tp}, frio={}",
        cold_rep.output.true_peak_lin
    );

    // 4. `DspEngine::reset()` si debe limpiar el historial FIR por completo.
    chunked_engine.reset();
    let mut after_reset_out = vec![0.0_f32; chunk_samples];
    let after_reset_rep = chunked_engine
        .process_interleaved(&signal[tail_start..], &mut after_reset_out)
        .unwrap();
    assert!(
        (after_reset_rep.output.true_peak_lin - cold_rep.output.true_peak_lin).abs() < 1e-12,
        "tras reset(), el estimador debe comportarse como en frio"
    );
}

#[test]
fn filter_kind_crossfade_avoids_abrupt_discontinuity_and_completes() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.4,
        },
        SR,
        2,
        8192,
    );

    let base = |smoothing_ms: f32| DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 9.0,
                q: 1.5,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: disabled_limiter(),
    };

    let run_switch = |smoothing_ms: f32| {
        let mut p = base(smoothing_ms);
        let mut engine = DspEngine::new(SR, 2, p).unwrap();
        engine.snap_params(p);
        let mut out = vec![0.0_f32; sine.len()];

        // Calentar estado estacionario en `Peak`.
        let split = 2048_usize * 2;
        engine
            .process_interleaved(&sine[..split], &mut out[..split])
            .unwrap();

        // Cambiar FilterKind a LowPass a mitad de la senal continua.
        p.eq_bands[0].kind = FilterKind::LowPass;
        p.eq_bands[0].freq_hz = 600.0;
        p.eq_bands[0].gain_db = 0.0;
        p.eq_bands[0].q = std::f32::consts::FRAC_1_SQRT_2;
        engine.set_params(p);

        let mid_end = split + 64 * 2;
        engine
            .process_interleaved(&sine[split..mid_end], &mut out[split..mid_end])
            .unwrap();
        let mid_crossfading = engine.band(0).unwrap().is_crossfading();

        engine
            .process_interleaved(&sine[mid_end..], &mut out[mid_end..])
            .unwrap();
        let final_kind = engine.band(0).unwrap().active_kind();
        let final_crossfading = engine.band(0).unwrap().is_crossfading();
        let delta = max_sample_delta(&out, 2, 2044, 2120);
        let out_rms = steady_state_rms_db(&out, 2, 4096);
        let in_rms = steady_state_rms_db(&sine, 2, 4096);
        let measured_gain = out_rms - in_rms;
        let expected_lp = BiquadCoeffs::from_params(p.eq_bands[0], f64::from(SR))
            .magnitude_db(1000.0, f64::from(SR));
        assert!(out.iter().all(|s| s.is_finite()));
        (
            delta,
            mid_crossfading,
            final_kind,
            final_crossfading,
            measured_gain,
            expected_lp,
        )
    };

    let (instant_delta, inst_mid_xfade, _, _, _, _) = run_switch(0.0);
    let (xfade_delta, xfade_mid_xfade, final_kind, final_xfade, measured_lp, expected_lp) =
        run_switch(10.0);

    assert!(!inst_mid_xfade);
    assert!(
        xfade_mid_xfade,
        "el crossfade debe estar activo tras 64 frames @ 10 ms"
    );
    assert!(
        !final_xfade,
        "el crossfade debe completarse al finalizar la rampa"
    );
    assert_eq!(final_kind, FilterKind::LowPass);
    assert!(
        xfade_delta < instant_delta * 0.5,
        "xfade_delta={xfade_delta} deberia ser < 0.5 * instant_delta={instant_delta}"
    );
    assert!(
        (measured_lp - expected_lp).abs() < 0.25,
        "tras crossfade LowPass medido={measured_lp:.3} dB vs teorico={expected_lp:.3} dB"
    );
}

#[test]
fn filter_kind_change_during_active_crossfade_is_deterministic_and_bounded() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.35,
        },
        SR,
        2,
        256,
    );

    let mut p = DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms: 10.0, // 480 frames @ 48 kHz
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 1.0,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: disabled_limiter(),
    };

    let mut engine = DspEngine::new(SR, 2, p).unwrap();
    let mut out = vec![0.0_f32; sine.len()];

    // 1. Iniciar crossfade Peak -> LowPass.
    p.eq_bands[0].kind = FilterKind::LowPass;
    engine.set_params(p);
    assert!(engine.band(0).unwrap().is_crossfading());

    // Avanzar 100 frames (todavia dentro de los 480 frames).
    engine
        .process_interleaved(&sine[..200], &mut out[..200])
        .unwrap();
    assert!(engine.band(0).unwrap().is_crossfading());

    // 2. Dos cambios rapidos en medio del crossfade: HighPass y luego HighShelf.
    // Politica: slot unico acotado (`latest wins`), conserva solo HighShelf.
    p.eq_bands[0].kind = FilterKind::HighPass;
    engine.set_params(p);
    assert_eq!(
        engine.band(0).unwrap().pending_kind(),
        Some(FilterKind::HighPass)
    );

    p.eq_bands[0].kind = FilterKind::HighShelf;
    engine.set_params(p);
    assert_eq!(
        engine.band(0).unwrap().pending_kind(),
        Some(FilterKind::HighShelf)
    );

    // 3. Procesar suficientes bloques para completar Peak->LowPass y LowPass->HighShelf.
    for _ in 0..8 {
        engine.process_interleaved(&sine, &mut out).unwrap();
        assert!(out.iter().all(|s| s.is_finite()));
    }
    assert_eq!(engine.band(0).unwrap().active_kind(), FilterKind::HighShelf);
    assert!(!engine.band(0).unwrap().is_crossfading());
    assert_eq!(engine.band(0).unwrap().pending_kind(), None);

    // 4. Transiciones repetidas (50 cambios) sin NaN/Inf ni estado colgado.
    let kinds = [
        FilterKind::Peak,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
        FilterKind::LowPass,
        FilterKind::HighPass,
    ];
    for i in 0..50 {
        p.eq_bands[0].kind = kinds[i % kinds.len()];
        engine.set_params(p);
        engine
            .process_interleaved(&sine[..128], &mut out[..128])
            .unwrap();
        assert!(out[..128].iter().all(|s| s.is_finite()));
    }
    // Drenar ultimos crossfades pendientes.
    let expected_last = kinds[49 % kinds.len()];
    for _ in 0..8 {
        engine.process_interleaved(&sine, &mut out).unwrap();
        assert!(out.iter().all(|s| s.is_finite()));
    }
    assert_eq!(engine.band(0).unwrap().active_kind(), expected_last);
    assert!(!engine.band(0).unwrap().is_crossfading());
    assert_eq!(engine.band(0).unwrap().pending_kind(), None);
}

#[test]
fn rt_bypass_crossfade_is_smooth_time_aligned_and_keeps_fixed_latency() {
    let impulse_at = 100_usize;
    let total_frames = 512_usize;
    let impulse = generate_signal(
        TestSignal::Impulse {
            at_frame: impulse_at,
            amplitude: 0.5,
        },
        SR,
        2,
        total_frames,
    );

    let peak_frame = |buf: &[f32]| -> usize {
        let mut best_f = 0_usize;
        let mut best_v = 0.0_f32;
        for (f, ch) in buf.chunks_exact(2).enumerate() {
            let v = ch[0].abs();
            if v > best_v {
                best_v = v;
                best_f = f;
            }
        }
        best_f
    };

    // 1. Alineacion temporal exacta entre wet, dry (bypass) y limiter deshabilitado.
    let base_params = DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms: 10.0,
        eq_bands: [
            flat_band(FilterKind::LowShelf, 100.0, 0.707),
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: LimiterParams {
            enabled: true,
            ceiling_db: -0.5,
            attack_ms: 0.0,
            release_ms: 60.0,
            lookahead_ms: 1.5, // 72 frames @ 48 kHz
        },
    };
    let mut eng_wet = DspEngine::new_realtime(SR, 2, base_params).unwrap();
    let expected_la = eng_wet.fixed_lookahead_frames();
    assert_eq!(expected_la, 72);
    let mut out_wet = vec![0.0_f32; impulse.len()];
    let rep_wet = eng_wet
        .process_interleaved_rt(&impulse, &mut out_wet)
        .unwrap();
    assert_eq!(rep_wet.lookahead_frames, expected_la);
    assert_eq!(peak_frame(&out_wet), impulse_at + expected_la);

    let dry_params = DspParams {
        bypass: true,
        ..base_params
    };
    let mut eng_dry = DspEngine::new_realtime(SR, 2, dry_params).unwrap();
    let mut out_dry = vec![0.0_f32; impulse.len()];
    let rep_dry = eng_dry
        .process_interleaved_rt(&impulse, &mut out_dry)
        .unwrap();
    assert_eq!(rep_dry.lookahead_frames, expected_la);
    assert!(rep_dry.bypassed);
    assert_eq!(peak_frame(&out_dry), impulse_at + expected_la);

    let lim_off_params = DspParams {
        limiter: LimiterParams {
            enabled: false,
            ..base_params.limiter
        },
        ..base_params
    };
    let mut eng_lim_off = DspEngine::new_realtime(SR, 2, lim_off_params).unwrap();
    let mut out_lim_off = vec![0.0_f32; impulse.len()];
    let rep_lim_off = eng_lim_off
        .process_interleaved_rt(&impulse, &mut out_lim_off)
        .unwrap();
    assert_eq!(rep_lim_off.lookahead_frames, expected_la);
    assert_eq!(peak_frame(&out_lim_off), impulse_at + expected_la);

    // 2. Cambio de lookahead_ms en caliente se ignora y marca bandera para rebuild.
    let mut change_la = base_params;
    change_la.limiter.lookahead_ms = 5.0;
    assert!(eng_wet.set_params_rt(change_la));
    assert!(eng_wet.lookahead_change_pending());
    assert_eq!(eng_wet.fixed_lookahead_frames(), expected_la);

    // 3. Activacion/desactivacion de bypass en vivo sobre senoide continua sin saltos de fase
    // (un unico buffer continuo para no inyectar discontinuidades artificiales en las fronteras),
    // incluyendo interaccion con un crossfade activo de FilterKind.
    let block_frames = 2048_usize;
    let block_len = block_frames * 2;
    let short_frames = 128_usize;
    let short_len = short_frames * 2;
    let total_cont_frames = block_frames * 4 + short_frames * 2;
    let sine_cont = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.2,
        },
        SR,
        2,
        total_cont_frames,
    );
    let mut cursor = 0_usize;
    let mut next_slice = |len: usize| -> &[f32] {
        let s = &sine_cont[cursor..cursor + len];
        cursor += len;
        s
    };

    let mut active = DspParams {
        bypass: false,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 9.0,
                q: 1.5,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        ..base_params
    };
    let mut rt = DspEngine::new_realtime(SR, 2, active).unwrap();
    let mut buf = vec![0.0_f32; block_len];

    // Estabilizar wet.
    let in_r0 = next_slice(block_len);
    let r0 = rt.process_interleaved_rt(in_r0, &mut buf).unwrap();
    assert_eq!(r0.lookahead_frames, expected_la);
    assert!(!r0.bypassed);
    let prev_tail = buf[buf.len() - 2];

    // Disparar crossfade de FilterKind + bypass=true a mitad de bloque corto (128 frames < 240 frames de rampa).
    active.eq_bands[0].kind = FilterKind::LowPass;
    active.bypass = true;
    assert!(!rt.set_params_rt(active));

    let in_mid = next_slice(short_len);
    let mut short_out = vec![0.0_f32; short_len];
    let r_mid = rt.process_interleaved_rt(in_mid, &mut short_out).unwrap();
    assert_eq!(r_mid.lookahead_frames, expected_la);
    assert!(
        !r_mid.bypassed,
        "rampa de 5 ms aun no debe completarse en 128 frames"
    );
    // Cota matematica derivada para senoide 1 kHz @ 48 kHz:
    // - A_dry = 0.2 -> |dx/dn| <= 2*pi*1000/48000 * 0.2 ≈ 0.0262
    // - A_wet (+9 dB Peak ≈ 2.818x) ≈ 0.5637 -> |dy/dn| <= 0.0738
    // - Pendiente maxima de rampa coseno alzado de 240 frames: (pi/2)/240 * |A_wet-A_dry| ≈ 0.0024
    // Suma teorica maxima ≈ 0.0762 -> cota 0.085 (muy inferior a un salto instantaneo de ~0.364).
    const MAX_SIN_TRANSITION_STEP: f32 = 0.085;
    let boundary_step = (short_out[0] - prev_tail).abs();
    assert!(
        boundary_step.is_finite() && boundary_step < MAX_SIN_TRANSITION_STEP,
        "salto en frontera al activar bypass={boundary_step} excede cota {MAX_SIN_TRANSITION_STEP}"
    );
    let max_d_act = max_sample_delta(&short_out, 2, 0, short_frames);
    assert!(
        max_d_act < MAX_SIN_TRANSITION_STEP,
        "delta al activar bypass={max_d_act} excede cota {MAX_SIN_TRANSITION_STEP}"
    );

    // Completar rampa a bypass=true y comprobar igualdad bit-exact con la entrada retrasada
    // exactamente `expected_la` (72) frames (sin NaN/Inf en `sine_cont`).
    let dry_start = block_len + short_len;
    let in_dry = next_slice(block_len);
    let r_dry = rt.process_interleaved_rt(in_dry, &mut buf).unwrap();
    assert_eq!(r_dry.lookahead_frames, expected_la);
    assert!(r_dry.bypassed);
    assert_eq!(r_dry.max_gain_reduction_db, 0.0);
    assert!(buf.iter().all(|s| s.is_finite()));
    for f in (expected_la + 240)..block_frames {
        for ch in 0..2 {
            let expected = sine_cont[dry_start + (f - expected_la) * 2 + ch];
            let actual = buf[f * 2 + ch];
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "dry_aligned frame {f} ch {ch} difiere de la entrada retrasada {expected_la} frames"
            );
        }
    }

    // Desactivar bypass=false y confirmar transicion suave sin NaN ni cambio de latencia.
    let dry_tail = buf[buf.len() - 2];
    active.bypass = false;
    assert!(!rt.set_params_rt(active));
    let in_back_mid = next_slice(short_len);
    let r_back_mid = rt
        .process_interleaved_rt(in_back_mid, &mut short_out)
        .unwrap();
    assert_eq!(r_back_mid.lookahead_frames, expected_la);
    assert!(!r_back_mid.bypassed);
    let back_boundary_step = (short_out[0] - dry_tail).abs();
    assert!(
        back_boundary_step.is_finite() && back_boundary_step < MAX_SIN_TRANSITION_STEP,
        "salto en frontera al desactivar bypass={back_boundary_step} excede cota {MAX_SIN_TRANSITION_STEP}"
    );
    let max_d_back = max_sample_delta(&short_out, 2, 0, short_frames);
    assert!(
        max_d_back < MAX_SIN_TRANSITION_STEP,
        "transicion de vuelta desde bypass demasiado brusca: max_delta={max_d_back}"
    );
    let in_wet_again = next_slice(block_len);
    let r_wet_again = rt.process_interleaved_rt(in_wet_again, &mut buf).unwrap();
    assert_eq!(r_wet_again.lookahead_frames, expected_la);
    assert!(!r_wet_again.bypassed);
    assert!(buf.iter().all(|s| s.is_finite()));
    assert!(!rt.band(0).unwrap().is_crossfading());
    assert_eq!(rt.band(0).unwrap().active_kind(), FilterKind::LowPass);
}

#[test]
fn rt_enforces_minimum_smoothing_and_preserves_active_crossfade() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.3,
        },
        SR,
        2,
        2048,
    );

    // 1. new_realtime() con smoothing_ms = 0.0 debe seguir forzando el minimo de 5.0 ms (240 frames).
    let mut p = DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms: 0.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 9.0,
                q: 1.5,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: disabled_limiter(),
    };
    let mut rt = DspEngine::new_realtime(SR, 2, p).unwrap();
    let mut out = vec![0.0_f32; sine.len()];
    rt.process_interleaved_rt(&sine, &mut out).unwrap();

    p.eq_bands[0].kind = FilterKind::LowPass;
    p.eq_bands[0].freq_hz = 600.0;
    p.eq_bands[0].gain_db = 0.0;
    rt.set_params_rt(p);

    // Tras 64 frames (< 240 frames de 5.0 ms), el crossfade debe seguir activo.
    let step_len = 64 * 2;
    let mut step_out = vec![0.0_f32; step_len];
    rt.process_interleaved_rt(&sine[..step_len], &mut step_out)
        .unwrap();
    assert!(
        rt.band(0).unwrap().is_crossfading(),
        "new_realtime() con smoothing_ms=0.0 debe aplicar crossfade >= 5.0 ms"
    );
    let prev_sample = step_out[step_len - 2];

    // 2. Enviar smoothing_ms = 0.0 en set_params_rt() durante el crossfade activo
    // no debe resetear la rampa ni provocar salto instantaneo de coeficientes.
    p.smoothing_ms = 0.0;
    p.eq_bands[0].kind = FilterKind::HighPass;
    p.eq_bands[0].freq_hz = 3000.0;
    rt.set_params_rt(p);

    rt.process_interleaved_rt(&sine[step_len..step_len * 2], &mut step_out)
        .unwrap();
    assert!(rt.band(0).unwrap().is_crossfading());
    let mid_boundary = (step_out[0] - prev_sample).abs();
    assert!(
        mid_boundary < 0.12,
        "salto brusco al enviar smoothing_ms=0.0 mid-crossfade: {mid_boundary}"
    );
    assert!(step_out.iter().all(|s| s.is_finite()));

    // Completar ambas transiciones.
    for _ in 0..4 {
        rt.process_interleaved_rt(&sine, &mut out).unwrap();
        assert!(out.iter().all(|s| s.is_finite()));
    }
    assert!(!rt.band(0).unwrap().is_crossfading());
    assert_eq!(rt.band(0).unwrap().active_kind(), FilterKind::HighPass);
}

#[test]
fn biquad_reset_during_crossfade_promotes_alt_kind_and_syncs_state() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.4,
        },
        SR,
        2,
        256,
    );
    let mut p = DspParams {
        smoothing_ms: 10.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 1.5,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: disabled_limiter(),
        ..DspParams::default()
    };
    let mut rt = DspEngine::new_realtime(SR, 2, p).unwrap();
    let mut out = vec![0.0_f32; sine.len()];
    rt.process_interleaved_rt(&sine, &mut out).unwrap();

    p.eq_bands[0].kind = FilterKind::LowPass;
    p.eq_bands[0].freq_hz = 700.0;
    p.eq_bands[0].gain_db = 0.0;
    rt.set_params_rt(p);

    let partial = 64 * 2;
    rt.process_interleaved_rt(&sine[..partial], &mut out[..partial])
        .unwrap();
    assert!(rt.band(0).unwrap().is_crossfading());
    assert_eq!(rt.band(0).unwrap().active_kind(), FilterKind::Peak);
    assert_eq!(rt.band(0).unwrap().pending_kind(), None);

    rt.reset();

    let band0 = rt.band(0).unwrap();
    assert_eq!(band0.active_kind(), FilterKind::LowPass);
    assert!(!band0.is_crossfading());
    assert_eq!(band0.pending_kind(), None);

    // La respuesta tras reset debe coincidir con un filtro LowPass en estado limpio.
    let silence = vec![0.0_f32; 32 * 2];
    let mut zero_out = vec![1.0_f32; 32 * 2];
    rt.process_interleaved_rt(&silence, &mut zero_out).unwrap();
    assert!(zero_out.iter().all(|&s| s == 0.0));

    // Verificacion numerica exacta de coeficientes promovidos (`alt_kind`).
    let base_eq = EqBandParams {
        enabled: true,
        kind: FilterKind::Peak,
        freq_hz: 1000.0,
        gain_db: 6.0,
        q: 1.5,
    };
    let mut band = artisdash_dsp::BiquadBand::new(base_eq, f64::from(SR), 2, 10.0);
    let mut lp_eq = base_eq;
    lp_eq.kind = FilterKind::LowPass;
    band.set_target(lp_eq);
    assert!(band.is_crossfading());
    band.reset();
    let fresh_lp = artisdash_dsp::BiquadBand::new(lp_eq, f64::from(SR), 2, 10.0);
    assert_eq!(band.active_kind(), FilterKind::LowPass);
    let c = band.coeffs();
    let e = fresh_lp.coeffs();
    assert!((c.b0 - e.b0).abs() < 1e-12);
    assert!((c.b1 - e.b1).abs() < 1e-12);
    assert!((c.b2 - e.b2).abs() < 1e-12);
    assert!((c.a1 - e.a1).abs() < 1e-12);
    assert!((c.a2 - e.a2).abs() < 1e-12);
}

#[test]
fn biquad_reset_with_pending_kind_promotes_pending_kind_and_clears_crossfade() {
    let sine = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.4,
        },
        SR,
        2,
        256,
    );
    let mut p = DspParams {
        smoothing_ms: 10.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 1.5,
            },
            flat_band(FilterKind::Peak, 1000.0, 1.0),
            flat_band(FilterKind::HighShelf, 6000.0, 0.707),
        ],
        limiter: disabled_limiter(),
        ..DspParams::default()
    };
    let mut rt = DspEngine::new_realtime(SR, 2, p).unwrap();
    let mut out = vec![0.0_f32; sine.len()];
    rt.process_interleaved_rt(&sine, &mut out).unwrap();

    p.eq_bands[0].kind = FilterKind::LowPass;
    rt.set_params_rt(p);
    let partial = 64 * 2;
    rt.process_interleaved_rt(&sine[..partial], &mut out[..partial])
        .unwrap();
    assert!(rt.band(0).unwrap().is_crossfading());

    p.eq_bands[0].kind = FilterKind::HighPass;
    rt.set_params_rt(p);
    assert_eq!(
        rt.band(0).unwrap().pending_kind(),
        Some(FilterKind::HighPass)
    );

    rt.reset();

    let band0 = rt.band(0).unwrap();
    assert_eq!(band0.active_kind(), FilterKind::HighPass);
    assert!(!band0.is_crossfading());
    assert_eq!(band0.pending_kind(), None);

    // Con estados reiniciados y silencio de entrada, la salida debe permanecer en cero exacto.
    let silence = vec![0.0_f32; 32 * 2];
    let mut zero_out = vec![1.0_f32; 32 * 2];
    rt.process_interleaved_rt(&silence, &mut zero_out).unwrap();
    assert!(zero_out.iter().all(|&s| s == 0.0));

    // Verificacion numerica exacta de coeficientes promovidos (`pending_kind`).
    let base_eq = EqBandParams {
        enabled: true,
        kind: FilterKind::Peak,
        freq_hz: 1000.0,
        gain_db: 6.0,
        q: 1.5,
    };
    let mut band = artisdash_dsp::BiquadBand::new(base_eq, f64::from(SR), 2, 10.0);
    let mut lp_eq = base_eq;
    lp_eq.kind = FilterKind::LowPass;
    let mut hp_eq = base_eq;
    hp_eq.kind = FilterKind::HighPass;
    band.set_target(lp_eq);
    band.set_target(hp_eq);
    assert!(band.is_crossfading());
    assert_eq!(band.pending_kind(), Some(FilterKind::HighPass));
    band.reset();
    let fresh_hp = artisdash_dsp::BiquadBand::new(hp_eq, f64::from(SR), 2, 10.0);
    assert_eq!(band.active_kind(), FilterKind::HighPass);
    assert_eq!(band.pending_kind(), None);
    assert!(!band.is_crossfading());
    let c = band.coeffs();
    let e = fresh_hp.coeffs();
    assert!((c.b0 - e.b0).abs() < 1e-12);
    assert!((c.b1 - e.b1).abs() < 1e-12);
    assert!((c.b2 - e.b2).abs() < 1e-12);
    assert!((c.a1 - e.a1).abs() < 1e-12);
    assert!((c.a2 - e.a2).abs() < 1e-12);
}
