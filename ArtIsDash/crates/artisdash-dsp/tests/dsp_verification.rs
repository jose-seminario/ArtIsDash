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
