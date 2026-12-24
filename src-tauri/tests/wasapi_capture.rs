// Pruebas headless/simuladas de la Subetapa 6D-1.
// Ninguna prueba afirma haber capturado audio desde hardware fisico real.
use artisdash_app_lib::realtime::buffer::audio_ring_buffer;
use artisdash_app_lib::realtime::capture::{
    convert_packet_to_f32, AtomicCaptureTelemetry, BackoffPolicy, CaptureConfig, CaptureEngine,
    CaptureError, CaptureErrorKind, CaptureMode, CapturePacketProcessor, CaptureState,
    SampleLayout, HRESULT_AUDCLNT_E_BUFFER_ERROR, HRESULT_AUDCLNT_E_DEVICE_INVALIDATED,
    HRESULT_AUDCLNT_E_OUT_OF_ORDER, HRESULT_AUDCLNT_E_SERVICE_NOT_RUNNING,
    HRESULT_AUDCLNT_E_UNSUPPORTED_FORMAT,
};
use artisdash_app_lib::realtime::devices::{DeviceService, FLAG_STATE_CHANGED};
use artisdash_app_lib::realtime::AudioSampleFormat;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn converts_f32_pcm16_pcm24_packed_pcm24_in_32_and_pcm32_accurately() {
    // 1. IEEE Float 32 estereo con NaN/+Inf/-Inf sanitizados a 0.0.
    let f32_layout = SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
    let src_vals = [
        0.25_f32,
        -0.5_f32,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.75,
    ];
    let mut raw = Vec::new();
    for v in src_vals {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    let mut out = vec![0.0_f32; 6];
    let stats = convert_packet_to_f32(&f32_layout, &raw, 3, false, &mut out).unwrap();
    assert_eq!(stats.frames_written, 3);
    assert_eq!(stats.samples_written, 6);
    assert_eq!(stats.non_finite_sanitized, 3);
    assert_eq!(out, vec![0.25, -0.5, 0.0, 0.0, 0.0, 0.75]);

    // 2. PCM 16-bit mono.
    let i16_layout = SampleLayout::new(AudioSampleFormat::I16, 1, 16, 16, 2).unwrap();
    let i16_vals: [i16; 3] = [i16::MIN, 0, 16_384];
    let mut raw_i16 = Vec::new();
    for v in i16_vals {
        raw_i16.extend_from_slice(&v.to_le_bytes());
    }
    let mut out_i16 = vec![0.0_f32; 3];
    convert_packet_to_f32(&i16_layout, &raw_i16, 3, false, &mut out_i16).unwrap();
    assert!((out_i16[0] - (-1.0)).abs() < 1e-6);
    assert_eq!(out_i16[1], 0.0);
    assert!((out_i16[2] - 0.5).abs() < 1e-6);

    // 3. PCM 24-bit empaquetado (3 bytes LE) estereo.
    let i24_packed = SampleLayout::new(AudioSampleFormat::I24, 2, 24, 24, 6).unwrap();
    let mut raw_24 = Vec::new();
    // -8_388_608 (0x800000 -> -1.0) y +4_194_304 (0x400000 -> +0.5)
    raw_24.extend_from_slice(&[0x00, 0x00, 0x80]);
    raw_24.extend_from_slice(&[0x00, 0x00, 0x40]);
    let mut out_24 = vec![0.0_f32; 2];
    convert_packet_to_f32(&i24_packed, &raw_24, 1, false, &mut out_24).unwrap();
    assert!((out_24[0] - (-1.0)).abs() < 1e-6);
    assert!((out_24[1] - 0.5).abs() < 1e-6);

    // 4. PCM 24-in-32 (contenedor 32-bit MSB-aligned, padding LSB ignorado).
    let i24_32 = SampleLayout::new(AudioSampleFormat::I24, 2, 32, 24, 8).unwrap();
    let s0: i32 = ((-8_388_608_i32) << 8) | 0x7F; // los 8 LSB se ignoran
    let s1: i32 = (4_194_304_i32) << 8;
    let mut raw_24_32 = Vec::new();
    raw_24_32.extend_from_slice(&s0.to_le_bytes());
    raw_24_32.extend_from_slice(&s1.to_le_bytes());
    let mut out_24_32 = vec![0.0_f32; 2];
    convert_packet_to_f32(&i24_32, &raw_24_32, 1, false, &mut out_24_32).unwrap();
    assert!((out_24_32[0] - (-1.0)).abs() < 1e-6);
    assert!((out_24_32[1] - 0.5).abs() < 1e-6);

    // 5. PCM 32-bit estereo.
    let i32_layout = SampleLayout::new(AudioSampleFormat::I32, 2, 32, 32, 8).unwrap();
    let mut raw_32 = Vec::new();
    raw_32.extend_from_slice(&i32::MIN.to_le_bytes());
    raw_32.extend_from_slice(&(1_073_741_824_i32).to_le_bytes());
    let mut out_32 = vec![0.0_f32; 2];
    convert_packet_to_f32(&i32_layout, &raw_32, 1, false, &mut out_32).unwrap();
    assert!((out_32[0] - (-1.0)).abs() < 1e-6);
    assert!((out_32[1] - 0.5).abs() < 1e-6);
}

#[test]
fn multichannel_6ch_preserves_order_and_rejects_invalid_layouts() {
    let layout = SampleLayout::new(AudioSampleFormat::F32, 6, 32, 32, 24).unwrap();
    let frames = 4_usize;
    let mut raw = Vec::with_capacity(frames * 24);
    for f in 0..frames {
        for ch in 0..6_usize {
            let sample = (f as f32) * 0.1 + (ch as f32) * 0.01;
            raw.extend_from_slice(&sample.to_le_bytes());
        }
    }
    let (producer, mut consumer, metrics) = audio_ring_buffer(16, 6).unwrap();
    let telemetry = Arc::new(AtomicCaptureTelemetry::new());
    telemetry.set_stream_format(48_000, 6);
    let mut processor =
        CapturePacketProcessor::new(layout, 2, producer, Arc::clone(&telemetry)).unwrap();

    // Paquete de 4 frames con scratch de 2 frames -> prueba particion alineada por frame.
    let pushed = processor
        .process_packet(&raw, frames, false, false)
        .unwrap();
    assert_eq!(pushed, frames);

    let mut read_buf = vec![0.0_f32; frames * 6];
    assert_eq!(consumer.pop_frames(&mut read_buf), frames);
    for f in 0..frames {
        for ch in 0..6_usize {
            let expected = (f as f32) * 0.1 + (ch as f32) * 0.01;
            assert!(
                (read_buf[f * 6 + ch] - expected).abs() < 1e-6,
                "canal {ch} frame {f} desalineado"
            );
        }
    }

    let snap = telemetry.snapshot(Some(&metrics));
    assert_eq!(snap.frames_captured, frames as u64);
    assert_eq!(snap.packets_received, 1);
    assert_eq!(snap.overruns, 0);
    assert_eq!(snap.channels, 6);
    assert_eq!(snap.sample_rate, 48_000);

    // Rechazar block_align inconsistente, canales en cero o valid_bits incompatibles.
    assert!(SampleLayout::new(AudioSampleFormat::F32, 0, 32, 32, 0).is_err());
    assert!(SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 4).is_err());
    assert!(SampleLayout::new(AudioSampleFormat::I24, 2, 32, 16, 8).is_err());
    assert!(SampleLayout::new(AudioSampleFormat::F32, 2, 32, 24, 8).is_err());
    assert!(SampleLayout::new(AudioSampleFormat::I16, 2, 16, 12, 4).is_err());
}

#[test]
fn silent_and_discontinuity_packets_update_telemetry_and_ignore_raw_bytes() {
    let layout = SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
    let (producer, mut consumer, metrics) = audio_ring_buffer(32, 2).unwrap();
    let telemetry = Arc::new(AtomicCaptureTelemetry::new());
    let mut processor =
        CapturePacketProcessor::new(layout, 16, producer, Arc::clone(&telemetry)).unwrap();

    // Paquete silencioso sin bytes (simula AUDCLNT_BUFFERFLAGS_SILENT con puntero no leido).
    let pushed_silent = processor.process_packet(&[], 4, true, false).unwrap();
    assert_eq!(pushed_silent, 4);

    // Paquete valido con bandera de discontinuidad.
    let mut raw = Vec::new();
    for v in [0.5_f32, -0.5_f32, 0.25, -0.25] {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    let pushed_disc = processor.process_packet(&raw, 2, false, true).unwrap();
    assert_eq!(pushed_disc, 2);

    let mut read_buf = vec![0.0_f32; 12];
    assert_eq!(consumer.pop_frames(&mut read_buf), 6);
    assert_eq!(&read_buf[..8], &[0.0; 8]);
    assert_eq!(&read_buf[8..12], &[0.5, -0.5, 0.25, -0.25]);

    let snap = telemetry.snapshot(Some(&metrics));
    assert_eq!(snap.packets_received, 2);
    assert_eq!(snap.silent_packets, 1);
    assert_eq!(snap.discontinuities, 1);
    assert_eq!(snap.frames_captured, 6);
    assert_eq!(snap.errors, 0);
}

#[test]
fn ring_buffer_overrun_preserves_unread_samples_and_counts_accurately() {
    let layout = SampleLayout::new(AudioSampleFormat::F32, 2, 32, 32, 8).unwrap();
    let (producer, mut consumer, metrics) = audio_ring_buffer(4, 2).unwrap();
    let telemetry = Arc::new(AtomicCaptureTelemetry::new());
    let mut processor =
        CapturePacketProcessor::new(layout, 8, producer, Arc::clone(&telemetry)).unwrap();

    let mut first = Vec::new();
    for f in 1..=4_u32 {
        first.extend_from_slice(&(f as f32).to_le_bytes());
        first.extend_from_slice(&(-(f as f32)).to_le_bytes());
    }
    assert_eq!(
        processor.process_packet(&first, 4, false, false).unwrap(),
        4
    );

    // Segundo paquete cuando el SPSC ya esta lleno -> no sobrescribe y cuenta overrun.
    let mut second = Vec::new();
    for f in 90..=91_u32 {
        second.extend_from_slice(&(f as f32).to_le_bytes());
        second.extend_from_slice(&(-(f as f32)).to_le_bytes());
    }
    assert_eq!(
        processor.process_packet(&second, 2, false, false).unwrap(),
        0
    );

    let mut read_buf = vec![0.0_f32; 8];
    assert_eq!(consumer.pop_frames(&mut read_buf), 4);
    assert_eq!(read_buf, vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0, -4.0]);

    let snap = telemetry.snapshot(Some(&metrics));
    assert_eq!(snap.frames_captured, 4);
    assert_eq!(snap.overruns, 1);

    // Paquete truncado debe devolver error y contabilizarlo.
    assert!(processor
        .process_packet(&[0_u8; 4], 2, false, false)
        .is_err());
    assert_eq!(telemetry.snapshot(Some(&metrics)).errors, 1);

    // Paquete multi-bloque truncado (scratch=8, solicitado=12 frames, bytes insuficientes):
    // debe fallar ANTES de empujar el primer sub-bloque (cero pushes parciales).
    let (p2, mut c2, m2) = audio_ring_buffer(32, 2).unwrap();
    let t2 = Arc::new(AtomicCaptureTelemetry::new());
    let mut proc2 = CapturePacketProcessor::new(layout, 4, p2, Arc::clone(&t2)).unwrap();
    assert!(proc2.process_packet(&[0_u8; 40], 10, false, false).is_err());
    let mut tmp = vec![0.0_f32; 4];
    assert_eq!(c2.pop_frames(&mut tmp), 0);
    assert_eq!(t2.snapshot(Some(&m2)).frames_captured, 0);
    assert_eq!(t2.snapshot(Some(&m2)).errors, 1);
}

#[test]
fn hresult_classification_and_backoff_policy_behave_deterministically() {
    let disc = CaptureError::from_hresult("GetBuffer", HRESULT_AUDCLNT_E_DEVICE_INVALIDATED, "");
    assert_eq!(disc.kind, CaptureErrorKind::DeviceDisconnected);
    assert!(disc.is_disconnect());
    assert!(disc.requires_backoff());
    assert!(disc.to_string().contains("0x88890004"));

    let svc = CaptureError::from_hresult("Initialize", HRESULT_AUDCLNT_E_SERVICE_NOT_RUNNING, "");
    assert_eq!(svc.kind, CaptureErrorKind::ServiceUnavailable);
    assert!(svc.requires_backoff());

    let buf_err = CaptureError::from_hresult("GetBuffer", HRESULT_AUDCLNT_E_BUFFER_ERROR, "");
    assert_eq!(buf_err.kind, CaptureErrorKind::BufferError);

    let ooo = CaptureError::from_hresult("GetBuffer", HRESULT_AUDCLNT_E_OUT_OF_ORDER, "");
    assert_eq!(ooo.kind, CaptureErrorKind::OutOfOrder);
    assert!(!ooo.is_disconnect());

    let fmt = CaptureError::from_hresult("Initialize", HRESULT_AUDCLNT_E_UNSUPPORTED_FORMAT, "");
    assert_eq!(fmt.kind, CaptureErrorKind::UnsupportedFormat);
    assert!(!fmt.requires_backoff());

    // Backoff exponencial con limite estricto.
    let mut backoff = BackoffPolicy::new(100, 350, 4).unwrap();
    assert_eq!(backoff.next_delay(), Some(Duration::from_millis(100)));
    assert_eq!(backoff.next_delay(), Some(Duration::from_millis(200)));
    assert_eq!(backoff.next_delay(), Some(Duration::from_millis(350)));
    assert_eq!(backoff.next_delay(), Some(Duration::from_millis(350)));
    assert_eq!(backoff.next_delay(), None);
    assert!(backoff.exhausted());
    backoff.reset();
    assert_eq!(backoff.attempts(), 0);
    assert_eq!(backoff.next_delay(), Some(Duration::from_millis(100)));
}

#[test]
fn capture_config_validation_and_safe_shutdown_with_supervisor_signal() {
    assert!(CaptureConfig::loopback("   ").validate().is_err());
    assert!(CaptureConfig::physical_input("mic-1").validate().is_ok());

    let mut bad_timeout = CaptureConfig::loopback("render-1");
    bad_timeout.wait_timeout_ms = 0;
    assert!(bad_timeout.validate().is_err());

    // Comprobar que el supervisor de 6C entrega senal lock-free compartible sin panic.
    let mut service = DeviceService::start();
    let signal = service.notification_signal();

    // Intentar iniciar contra un endpoint inexistente: debe fallar ordenadamente y detenerse
    // sin deadlock, sin bloquear el hilo principal y sin enumeracion en bucle.
    let (producer, _consumer, _metrics) = audio_ring_buffer(256, 2).unwrap();
    let mut engine = CaptureEngine::start(
        CaptureConfig {
            endpoint_id: "{nonexistent-artisdash-test-endpoint}".to_string(),
            mode: CaptureMode::EndpointLoopback,
            buffer_duration_ms: 60,
            wait_timeout_ms: 50,
        },
        producer,
        Some(Arc::clone(&signal)),
    )
    .unwrap();

    std::thread::sleep(Duration::from_millis(150));
    engine.stop();
    let snap = engine.telemetry();
    assert!(matches!(
        snap.capture_state,
        CaptureState::Stopped | CaptureState::Disconnected | CaptureState::Faulted
    ));

    // Verificar que la senal del supervisor puede marcarse sin bloquear.
    signal.mark_dirty(FLAG_STATE_CHANGED);
    assert!(signal.is_dirty());
    service.shutdown();
}
