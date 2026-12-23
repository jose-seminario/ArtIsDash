use artisdash_app_lib::error::AppError;
use artisdash_app_lib::playback::engine::{
    ConversionInfo, PlaybackBuffers, PlaybackRenderer, PlaybackShared, PlaybackSource,
    PlaybackState,
};
use artisdash_app_lib::playback::PlaybackAction;
use artisdash_app_lib::state::{AppState, DemoSignalKind};
use artisdash_dsp::{
    generate_signal, read_wav_file, write_wav_file, BiquadCoeffs, DspParams, EqBandParams,
    FilterKind, LimiterParams, TestSignal, WavBuffer, WavOutputFormat,
};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("artisdash_app_{tag}_{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn playback_exact_passthrough_ab_crossfade_and_end_state() {
    let sr = 48_000_u32;
    let frames = 2048_usize;
    let original = vec![0.25_f32; frames * 2];
    let processed = vec![-0.25_f32; frames * 2];

    let shared = Arc::new(PlaybackShared::new());
    shared.set_buffers(Some(Arc::new(PlaybackBuffers {
        sample_rate: sr,
        channels: 2,
        frames,
        original: original.clone(),
        processed: Some(processed.clone()),
    })));
    shared.set_source(PlaybackSource::Original);
    shared.set_state(PlaybackState::Playing);

    let mut renderer = PlaybackRenderer::new(Arc::clone(&shared));

    // Passthrough bit-exact en Original.
    let mut out = vec![0.0_f32; 256 * 2];
    renderer.render_interleaved(&mut out, 2, sr);
    for &s in &out {
        assert_eq!(s.to_bits(), 0.25_f32.to_bits());
    }

    // Cambio A/B durante reproduccion: debe cruzar suavemente (sin salto instantaneo de 0.5).
    shared.set_source(PlaybackSource::Processed);
    let mut xfade = vec![0.0_f32; 512 * 2];
    renderer.render_interleaved(&mut xfade, 2, sr);

    let mut max_step = 0.0_f32;
    for i in 1..512 {
        let step = (xfade[i * 2] - xfade[(i - 1) * 2]).abs();
        if step > max_step {
            max_step = step;
        }
    }
    assert!(
        max_step < 0.05,
        "salto demasiado brusco durante crossfade A/B: {max_step}"
    );
    // Despues de 5 ms (240 frames @ 48 kHz) debe haber convergido al buffer Processed (-0.25).
    assert_eq!(xfade[511 * 2].to_bits(), (-0.25_f32).to_bits());

    // Pause entrega silencio sin perder posicion.
    let pos_before_pause = shared.position_frames();
    shared.set_state(PlaybackState::Paused);
    let mut paused = vec![1.0_f32; 64 * 2];
    renderer.render_interleaved(&mut paused, 2, sr);
    assert!(paused.iter().all(|&s| s == 0.0));
    assert_eq!(shared.position_frames(), pos_before_pause);

    // Seek + llegar al final del archivo debe pasar a Stopped y activar end_reached.
    shared.request_seek(frames - 10);
    shared.set_state(PlaybackState::Playing);
    let mut tail = vec![0.0_f32; 64 * 2];
    renderer.render_interleaved(&mut tail, 2, sr);
    assert_eq!(shared.state(), PlaybackState::Stopped);
    assert!(shared.end_reached());
    assert_eq!(shared.position_frames(), 0);
}

#[test]
fn playback_explicit_resampling_and_multichannel_mapping() {
    let conv_exact = ConversionInfo::compute(48_000, 2, 48_000, 2, "F32".to_string());
    assert!(!conv_exact.resampling_active);
    assert_eq!(conv_exact.channel_mode, "exact");

    let conv_rs = ConversionInfo::compute(44_100, 1, 48_000, 2, "I16".to_string());
    assert!(conv_rs.resampling_active);
    assert_eq!(conv_rs.channel_mode, "mono_to_2ch");

    let conv_down = ConversionInfo::compute(48_000, 6, 48_000, 2, "F32".to_string());
    assert_eq!(conv_down.channel_mode, "downmix_6ch_to_stereo");

    // Mono 44.1 kHz -> Estereo 48 kHz: ambos canales L/R deben igualarse y ser finitos.
    let mono_44k = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.5,
        },
        44_100,
        1,
        2048,
    );
    let shared = Arc::new(PlaybackShared::new());
    shared.set_buffers(Some(Arc::new(PlaybackBuffers {
        sample_rate: 44_100,
        channels: 1,
        frames: 2048,
        original: mono_44k,
        processed: None,
    })));
    shared.set_state(PlaybackState::Playing);
    let mut renderer = PlaybackRenderer::new(Arc::clone(&shared));
    let mut out = vec![0.0_f32; 512 * 2];
    renderer.render_interleaved(&mut out, 2, 48_000);
    assert!(out.iter().all(|s| s.is_finite()));
    for frame in out.chunks_exact(2) {
        assert_eq!(frame[0].to_bits(), frame[1].to_bits());
    }

    // Estereo -> 5.1 (6 ch): L/R se preservan y canales extra quedan en silencio.
    let stereo = vec![0.4_f32, -0.3_f32].repeat(64);
    shared.set_buffers(Some(Arc::new(PlaybackBuffers {
        sample_rate: 48_000,
        channels: 2,
        frames: 64,
        original: stereo,
        processed: None,
    })));
    shared.set_state(PlaybackState::Playing);
    let mut out_6 = vec![0.0_f32; 32 * 6];
    renderer.render_interleaved(&mut out_6, 6, 48_000);
    for frame in out_6.chunks_exact(6) {
        assert_eq!(frame[0].to_bits(), 0.4_f32.to_bits());
        assert_eq!(frame[1].to_bits(), (-0.3_f32).to_bits());
        assert!(frame[2..].iter().all(|&s| s == 0.0));
    }

    // 4ch -> Estereo (downmix determinista): L = avg(ch0, ch2), R = avg(ch1, ch3).
    let quad = vec![0.8_f32, 0.2_f32, 0.4_f32, 0.6_f32].repeat(32);
    shared.set_buffers(Some(Arc::new(PlaybackBuffers {
        sample_rate: 48_000,
        channels: 4,
        frames: 32,
        original: quad,
        processed: None,
    })));
    shared.set_state(PlaybackState::Playing);
    let mut out_2 = vec![0.0_f32; 16 * 2];
    renderer.render_interleaved(&mut out_2, 2, 48_000);
    for frame in out_2.chunks_exact(2) {
        assert!((frame[0] - 0.6).abs() < 1e-6);
        assert!((frame[1] - 0.4).abs() < 1e-6);
    }
}

#[test]
fn app_state_wav_pipeline_bypass_export_and_errors() {
    let state = AppState::new();
    let dir = temp_dir("pipeline");

    // Errores esperados sin archivo cargado.
    assert!(matches!(
        state.process_current(None, None),
        Err(AppError::NoWavLoaded)
    ));
    assert!(matches!(
        state.export_processed(&dir.join("none.wav"), WavOutputFormat::Pcm24),
        Err(AppError::NoProcessedAudio)
    ));
    assert!(matches!(
        state.playback.set_source(PlaybackSource::Processed),
        Err(AppError::NoProcessedAudio)
    ));
    assert!(matches!(
        state.playback.control(PlaybackAction::Play, None, None),
        Err(AppError::NoWavLoaded)
    ));
    assert!(state.load_wav_from_path(&dir.join("missing.wav")).is_err());

    // Archivo corrupto no debe causar panic.
    let bad_path = dir.join("corrupt.wav");
    std::fs::write(&bad_path, b"not a wav file").unwrap();
    assert!(state.load_wav_from_path(&bad_path).is_err());

    // Cargar WAV real Float32 en disco y conservar sample rate + canales.
    let src_samples = generate_signal(
        TestSignal::Sine {
            freq_hz: 1000.0,
            amplitude: 0.4,
        },
        44_100,
        2,
        4096,
    );
    let in_path = dir.join("input.wav");
    write_wav_file(
        &in_path,
        &WavBuffer {
            sample_rate: 44_100,
            channels: 2,
            format: WavOutputFormat::Float32,
            samples: src_samples.clone(),
        },
        WavOutputFormat::Float32,
    )
    .unwrap();

    let info = state.load_wav_from_path(&in_path).unwrap();
    assert_eq!(info.sample_rate, 44_100);
    assert_eq!(info.channels, 2);
    assert_eq!(info.frames, 4096);
    assert_eq!(info.format, WavOutputFormat::Float32);

    // A/B bypass bit-exact y exportacion.
    let bypass_params = DspParams {
        bypass: true,
        input_gain_db: 12.0,
        ..DspParams::default()
    };
    let rep_bypass = state
        .process_current(Some(bypass_params), Some(WavOutputFormat::Float32))
        .unwrap();
    assert!(rep_bypass.bypassed);
    assert_eq!(rep_bypass.normalized_to_db, None);

    let bypass_out = dir.join("bypass.wav");
    state
        .export_processed(&bypass_out, WavOutputFormat::Float32)
        .unwrap();
    let decoded_bypass = read_wav_file(&bypass_out).unwrap();
    for (&a, &b) in src_samples.iter().zip(decoded_bypass.samples.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    // Procesamiento real con ganancia +6 dB (sin limitador) y exportacion PCM24.
    let active_params = DspParams {
        bypass: false,
        input_gain_db: 6.0,
        limiter: LimiterParams {
            enabled: false,
            ..LimiterParams::default()
        },
        ..DspParams::default()
    };
    let rep_active = state
        .process_current(Some(active_params), Some(WavOutputFormat::Pcm24))
        .unwrap();
    assert!(!rep_active.bypassed);
    assert!((rep_active.processed.rms_db - rep_active.original.rms_db - 6.0).abs() < 0.05);

    // Tras procesar, debe habilitarse cambio A/B a Processed.
    let status = state
        .playback
        .set_source(PlaybackSource::Processed)
        .unwrap();
    assert_eq!(status.active_source, PlaybackSource::Processed);
    assert!(status.has_processed);

    let proc_out = dir.join("processed.wav");
    let exp = state
        .export_processed(&proc_out, WavOutputFormat::Pcm24)
        .unwrap();
    assert_eq!(exp.format, WavOutputFormat::Pcm24);
    let decoded_proc = read_wav_file(&proc_out).unwrap();
    assert_eq!(decoded_proc.sample_rate, 44_100);
    assert_eq!(decoded_proc.channels, 2);
    assert_eq!(decoded_proc.samples.len(), src_samples.len());

    // Sanitizacion de parametros no finitos / fuera de rango.
    let sanitized = state.update_params(DspParams {
        input_gain_db: f32::NAN,
        output_gain_db: 999.0,
        ..DspParams::default()
    });
    assert!(sanitized.input_gain_db.is_finite());
    assert!((sanitized.output_gain_db - 24.0).abs() < 1e-5);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn eq_curve_matches_dsp_biquad_coeffs_and_demo_signal_works() {
    let state = AppState::new();
    let info = state
        .load_demo_signal(DemoSignalKind::InterSamplePeak, 48_000, 2, 0.5)
        .unwrap();
    assert_eq!(info.sample_rate, 48_000);
    assert_eq!(info.channels, 2);
    assert!(info.metrics.true_peak_db > info.metrics.sample_peak_db + 2.5);

    let params = DspParams {
        bypass: false,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowShelf,
                freq_hz: 150.0,
                gain_db: -4.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 2.0,
            },
            EqBandParams {
                enabled: false,
                kind: FilterKind::HighShelf,
                freq_hz: 8000.0,
                gain_db: 9.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
            },
        ],
        ..DspParams::default()
    };

    let curve = state.compute_eq_curve(params, Some(48_000), Some(64));
    assert_eq!(curve.freqs_hz.len(), 64);
    assert!(curve.band_db[2].iter().all(|&v| v == 0.0));

    let c0 = BiquadCoeffs::from_params(params.eq_bands[0], 48_000.0);
    let c1 = BiquadCoeffs::from_params(params.eq_bands[1], 48_000.0);
    for (i, &f) in curve.freqs_hz.iter().enumerate() {
        let expected = c0.magnitude_db(f, 48_000.0) + c1.magnitude_db(f, 48_000.0);
        assert!((curve.total_db[i] - expected).abs() < 1e-9);
    }

    // Validacion de parametros de senal demo.
    assert!(state
        .load_demo_signal(DemoSignalKind::Sine1k, 1000, 2, 1.0)
        .is_err());
    assert!(state
        .load_demo_signal(DemoSignalKind::Sine1k, 48_000, 0, 1.0)
        .is_err());
}
