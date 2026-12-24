use artisdash_app_lib::realtime::devices::{
    new_notification_signal, DefaultRole, DeviceError, DeviceEvent, DeviceService, DeviceState,
    DiscoveredEndpoint, FieldSource, MixFormatInfo, RawWaveFormat, SharedPeriodCapabilities,
    FLAG_DEFAULT_CHANGED, FLAG_DEVICE_ADDED, FLAG_DEVICE_REMOVED, FLAG_PROPERTY_CHANGED,
    FLAG_STATE_CHANGED, SUBFORMAT_IEEE_FLOAT, SUBFORMAT_PCM, WAVE_FORMAT_EXTENSIBLE_TAG,
    WAVE_FORMAT_IEEE_FLOAT_TAG, WAVE_FORMAT_PCM_TAG,
};
use artisdash_app_lib::realtime::{AudioSampleFormat, EndpointDirection};
use std::time::Duration;

#[test]
fn parses_pcm_float_and_waveformat_extensible_safely() {
    // PCM 16-bit estereo 48 kHz.
    let pcm16 = MixFormatInfo::from_raw(RawWaveFormat {
        format_tag: WAVE_FORMAT_PCM_TAG,
        channels: 2,
        sample_rate: 48_000,
        avg_bytes_per_sec: 48_000 * 4,
        block_align: 4,
        bits_per_sample: 16,
        cb_size: 0,
        valid_bits_per_sample: None,
        channel_mask: None,
        subformat_guid: None,
    })
    .unwrap();
    assert_eq!(pcm16.sample_format, AudioSampleFormat::I16);
    assert!(!pcm16.is_extensible);
    assert_eq!(pcm16.channels, 2);

    // IEEE Float 32-bit 44.1 kHz 2ch.
    let f32_fmt = MixFormatInfo::from_raw(RawWaveFormat {
        format_tag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        channels: 2,
        sample_rate: 44_100,
        avg_bytes_per_sec: 44_100 * 8,
        block_align: 8,
        bits_per_sample: 32,
        cb_size: 0,
        valid_bits_per_sample: None,
        channel_mask: None,
        subformat_guid: None,
    })
    .unwrap();
    assert_eq!(f32_fmt.sample_format, AudioSampleFormat::F32);
    assert_eq!(f32_fmt.sample_rate, 44_100);

    // WAVEFORMATEXTENSIBLE PCM 24-in-32 6ch (5.1).
    let ext_pcm24 = MixFormatInfo::from_raw(RawWaveFormat {
        format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        channels: 6,
        sample_rate: 48_000,
        avg_bytes_per_sec: 48_000 * 24,
        block_align: 24,
        bits_per_sample: 32,
        cb_size: 22,
        valid_bits_per_sample: Some(24),
        channel_mask: Some(0x3F),
        subformat_guid: Some(SUBFORMAT_PCM),
    })
    .unwrap();
    assert!(ext_pcm24.is_extensible);
    assert_eq!(ext_pcm24.sample_format, AudioSampleFormat::I24);
    assert_eq!(ext_pcm24.channels, 6);
    assert_eq!(ext_pcm24.valid_bits_per_sample, 24);
    assert_eq!(ext_pcm24.channel_mask, Some(0x3F));

    // WAVEFORMATEXTENSIBLE IEEE Float 32-bit 8ch (7.1).
    let ext_f32 = MixFormatInfo::from_raw(RawWaveFormat {
        format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        channels: 8,
        sample_rate: 96_000,
        avg_bytes_per_sec: 96_000 * 32,
        block_align: 32,
        bits_per_sample: 32,
        cb_size: 22,
        valid_bits_per_sample: Some(32),
        channel_mask: Some(0x63F),
        subformat_guid: Some(SUBFORMAT_IEEE_FLOAT),
    })
    .unwrap();
    assert!(ext_f32.is_extensible);
    assert_eq!(ext_f32.sample_format, AudioSampleFormat::F32);
    assert_eq!(ext_f32.channels, 8);
}

#[test]
fn rejects_invalid_formats_rates_channels_and_alignment() {
    let base = RawWaveFormat {
        format_tag: WAVE_FORMAT_PCM_TAG,
        channels: 2,
        sample_rate: 48_000,
        avg_bytes_per_sec: 48_000 * 4,
        block_align: 4,
        bits_per_sample: 16,
        cb_size: 0,
        valid_bits_per_sample: None,
        channel_mask: None,
        subformat_guid: None,
    };

    // Canales invalidos.
    let mut bad_ch = base;
    bad_ch.channels = 0;
    assert!(matches!(
        MixFormatInfo::from_raw(bad_ch),
        Err(DeviceError::InvalidFormat(_))
    ));

    // Frecuencia invalida.
    let mut bad_sr = base;
    bad_sr.sample_rate = 1000;
    assert!(matches!(
        MixFormatInfo::from_raw(bad_sr),
        Err(DeviceError::InvalidFormat(_))
    ));

    // block_align inconsistente.
    let mut bad_align = base;
    bad_align.block_align = 6;
    assert!(matches!(
        MixFormatInfo::from_raw(bad_align),
        Err(DeviceError::InvalidFormat(_))
    ));

    // avg_bytes_per_sec inconsistente.
    let mut bad_bps = base;
    bad_bps.avg_bytes_per_sec = 1234;
    assert!(matches!(
        MixFormatInfo::from_raw(bad_bps),
        Err(DeviceError::InvalidFormat(_))
    ));

    // WAVEFORMATEXTENSIBLE sin cb_size suficiente.
    let bad_ext = RawWaveFormat {
        format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        cb_size: 10,
        subformat_guid: Some(SUBFORMAT_PCM),
        ..base
    };
    assert!(matches!(
        MixFormatInfo::from_raw(bad_ext),
        Err(DeviceError::InvalidFormat(_))
    ));

    // SubFormat desconocido.
    let bad_guid = RawWaveFormat {
        format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
        cb_size: 22,
        subformat_guid: Some([0xFF; 16]),
        ..base
    };
    assert!(matches!(
        MixFormatInfo::from_raw(bad_guid),
        Err(DeviceError::InvalidFormat(_))
    ));
}

#[test]
fn device_state_hresult_formatting_and_projection() {
    assert_eq!(DeviceState::from_raw(0x1), DeviceState::Active);
    assert_eq!(DeviceState::from_raw(0x2), DeviceState::Disabled);
    assert_eq!(DeviceState::from_raw(0x4), DeviceState::NotPresent);
    assert_eq!(DeviceState::from_raw(0x8), DeviceState::Unplugged);
    assert_eq!(DeviceState::from_raw(0x99), DeviceState::Unknown(0x99));

    let hr_err = DeviceError::from_hresult("GetMixFormat", 0x8889_0004, "device invalidated");
    let text = hr_err.to_string();
    assert!(text.contains("0x88890004"));
    assert!(text.contains("GetMixFormat"));

    let ep = DiscoveredEndpoint {
        id: "ep-test".to_string(),
        name: "Test Endpoint (no hardware)".to_string(),
        name_source: FieldSource::DirectApi,
        direction: EndpointDirection::Render,
        state: DeviceState::Active,
        default_roles: vec![DefaultRole::Console],
        mix_format: Some(
            MixFormatInfo::from_raw(RawWaveFormat {
                format_tag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                channels: 2,
                sample_rate: 48_000,
                avg_bytes_per_sec: 48_000 * 8,
                block_align: 8,
                bits_per_sample: 32,
                cb_size: 0,
                valid_bits_per_sample: None,
                channel_mask: None,
                subformat_guid: None,
            })
            .unwrap(),
        ),
        mix_format_source: FieldSource::DirectApi,
        mix_format_error: None,
        shared_periods: SharedPeriodCapabilities::unavailable("IAudioClient3 no disponible"),
    };
    let info = ep.to_endpoint_info().unwrap();
    assert!(info.is_default);
    assert!(!info.supports_low_latency_shared);
    assert_eq!(info.is_isolated_sink, None);
}

#[test]
fn notification_signal_coalesces_duplicate_events() {
    let signal = new_notification_signal();
    assert!(!signal.is_dirty());
    assert!(signal.take_batch().is_empty());

    // Simular rafaga de notificaciones duplicadas.
    signal.mark_dirty(FLAG_DEVICE_ADDED);
    signal.mark_dirty(FLAG_DEVICE_ADDED);
    signal.mark_dirty(FLAG_STATE_CHANGED);
    signal.mark_dirty(FLAG_DEFAULT_CHANGED);
    signal.mark_dirty(FLAG_DEFAULT_CHANGED);
    signal.mark_dirty(FLAG_DEVICE_REMOVED);
    signal.mark_dirty(FLAG_PROPERTY_CHANGED);

    assert!(signal.is_dirty());
    let batch = signal.take_batch();
    assert_eq!(batch.raw_event_count, 7);
    let events = batch.to_coalesced_events();
    assert_eq!(
        events,
        vec![
            DeviceEvent::DeviceAdded,
            DeviceEvent::DeviceRemoved,
            DeviceEvent::StateChanged,
            DeviceEvent::DefaultDeviceChanged,
            DeviceEvent::PropertyValueChanged,
        ]
    );
    assert!(!signal.is_dirty());
    assert!(signal.take_batch().is_empty());
}

#[test]
fn device_service_starts_and_shuts_down_cleanly_without_panic() {
    let mut service = DeviceService::start();
    // Dar breve margen al hilo supervisor para inicializar y enumerar (o reportar ausencia).
    std::thread::sleep(Duration::from_millis(250));
    let _status = service.status();
    // `shutdown` debe desregistrar listener, liberar COM y terminar el hilo sin deadlock.
    service.shutdown();
    let after = service.status();
    assert!(!after.running);
    assert!(!after.listener_registered);
    assert!(!after.com_initialized);
}
