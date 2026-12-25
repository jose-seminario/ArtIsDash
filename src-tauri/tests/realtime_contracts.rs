use artisdash_app_lib::realtime::{
    AudioSampleFormat, CaptureSourceKind, EndpointDirection, EndpointInfo, RealtimeEngineState,
    RealtimeError, RealtimeTelemetry, RoutingConfig, RoutingGuard, RoutingWarning,
};

fn ep(
    id: &str,
    name: &str,
    direction: EndpointDirection,
    sr: u32,
    ch: usize,
    is_default: bool,
    is_isolated_sink: Option<bool>,
) -> EndpointInfo {
    EndpointInfo {
        id: id.to_string(),
        name: name.to_string(),
        direction,
        is_default,
        mix_sample_rate: sr,
        mix_channels: ch,
        mix_format: AudioSampleFormat::F32,
        supports_audio_client3_query: true,
        supports_low_latency_shared: true,
        min_period_frames: Some(240),
        fundamental_period_frames: Some(240),
        default_period_frames: Some(480),
        max_period_frames: Some(480),
        is_isolated_sink,
    }
}

fn base_loopback_config(cap: &str, ren: &str) -> RoutingConfig {
    RoutingConfig {
        source_kind: CaptureSourceKind::EndpointLoopback,
        capture_endpoint_id: Some(cap.to_string()),
        render_endpoint_id: Some(ren.to_string()),
        target_process_id: None,
        sample_rate: 48_000,
        channels: 2,
        sample_format: AudioSampleFormat::F32,
        requested_period_frames: None,
        allow_resampling: false,
        allow_channel_remap: false,
    }
}

#[test]
fn loopback_a_to_b_valid_and_warns_when_isolation_unverified() {
    let cap = ep(
        "dev-a",
        "Sink A",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );
    let ren = ep(
        "dev-b",
        "Headphones B",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );
    let cfg = base_loopback_config("dev-a", "dev-b");

    let validated = RoutingGuard::validate(&cfg, Some(&cap), Some(&ren)).unwrap();
    assert!(!validated.requires_asrc);
    assert!(!validated.requires_channel_remap);
    // A != B no garantiza por si solo ausencia de doble audio.
    assert!(validated
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::PotentialDoubleAudio { .. })));

    // Si el sink de captura SI esta verificado como aislado y no predeterminado, no emite alerta de doble audio.
    let cap_iso = ep(
        "dev-a",
        "Isolated Sink A",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        Some(true),
    );
    let validated_iso = RoutingGuard::validate(&cfg, Some(&cap_iso), Some(&ren)).unwrap();
    assert!(!validated_iso
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::PotentialDoubleAudio { .. })));
}

#[test]
fn loopback_a_to_a_is_hard_blocked() {
    let dev = ep(
        "Dev-Same",
        "Headphones",
        EndpointDirection::Render,
        48_000,
        2,
        true,
        None,
    );
    let cfg = base_loopback_config("  dev-same ", "DEV-SAME");
    let err = RoutingGuard::validate(&cfg, Some(&dev), Some(&dev)).unwrap_err();
    assert!(matches!(err, RealtimeError::FeedbackLoopBlocked { .. }));
}

#[test]
fn physical_input_allows_independent_output_without_loopback_block() {
    let mic = ep(
        "shared-id-space",
        "USB Mic",
        EndpointDirection::Capture,
        48_000,
        2,
        true,
        None,
    );
    let spk = ep(
        "shared-id-space",
        "Headphones",
        EndpointDirection::Render,
        48_000,
        2,
        true,
        None,
    );
    let cfg = RoutingConfig {
        source_kind: CaptureSourceKind::PhysicalInput,
        capture_endpoint_id: Some("shared-id-space".to_string()),
        render_endpoint_id: Some("shared-id-space".to_string()),
        target_process_id: None,
        sample_rate: 48_000,
        channels: 2,
        sample_format: AudioSampleFormat::F32,
        requested_period_frames: None,
        allow_resampling: false,
        allow_channel_remap: false,
    };

    let validated = RoutingGuard::validate(&cfg, Some(&mic), Some(&spk)).unwrap();
    assert!(validated.warnings.is_empty());
}

#[test]
fn rejects_empty_or_control_endpoint_ids() {
    let cap = ep(
        "dev-a",
        "Sink A",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        Some(true),
    );
    let ren = ep(
        "dev-b",
        "Out B",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );

    let empty_cap = base_loopback_config("   ", "dev-b");
    assert!(matches!(
        RoutingGuard::validate(&empty_cap, Some(&cap), Some(&ren)),
        Err(RealtimeError::InvalidEndpointId { role: "capture" })
    ));

    let ctrl_ren = base_loopback_config("dev-a", "dev\0b");
    assert!(matches!(
        RoutingGuard::validate(&ctrl_ren, Some(&cap), Some(&ren)),
        Err(RealtimeError::InvalidEndpointId { role: "render" })
    ));
}

#[test]
fn rejects_invalid_formats_and_incomplete_configs() {
    let cap = ep(
        "dev-a",
        "Sink A",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        Some(true),
    );
    let ren = ep(
        "dev-b",
        "Out B",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );

    let mut bad_sr = base_loopback_config("dev-a", "dev-b");
    bad_sr.sample_rate = 0;
    assert_eq!(
        RoutingGuard::validate(&bad_sr, Some(&cap), Some(&ren)),
        Err(RealtimeError::InvalidSampleRate(0))
    );

    let mut bad_ch = base_loopback_config("dev-a", "dev-b");
    bad_ch.channels = 0;
    assert_eq!(
        RoutingGuard::validate(&bad_ch, Some(&cap), Some(&ren)),
        Err(RealtimeError::InvalidChannelCount(0))
    );

    let mut bad_period = base_loopback_config("dev-a", "dev-b");
    bad_period.requested_period_frames = Some(0);
    assert_eq!(
        RoutingGuard::validate(&bad_period, Some(&cap), Some(&ren)),
        Err(RealtimeError::InvalidPeriodFrames(0))
    );

    let mut missing_ren = base_loopback_config("dev-a", "dev-b");
    missing_ren.render_endpoint_id = None;
    assert!(matches!(
        RoutingGuard::validate(&missing_ren, Some(&cap), Some(&ren)),
        Err(RealtimeError::IncompleteConfig(_))
    ));

    let wrong_dir = ep(
        "dev-a",
        "Mic A",
        EndpointDirection::Capture,
        48_000,
        2,
        false,
        None,
    );
    assert!(matches!(
        RoutingGuard::validate(
            &base_loopback_config("dev-a", "dev-b"),
            Some(&wrong_dir),
            Some(&ren)
        ),
        Err(RealtimeError::IncompatibleDirection { .. })
    ));

    let bad_proc = RoutingConfig {
        source_kind: CaptureSourceKind::ProcessLoopbackExperimental,
        capture_endpoint_id: None,
        render_endpoint_id: Some("dev-b".to_string()),
        target_process_id: Some(0),
        sample_rate: 48_000,
        channels: 2,
        sample_format: AudioSampleFormat::F32,
        requested_period_frames: None,
        allow_resampling: false,
        allow_channel_remap: false,
    };
    assert_eq!(
        RoutingGuard::validate(&bad_proc, None, Some(&ren)),
        Err(RealtimeError::InvalidTargetProcessId(0))
    );
}

#[test]
fn detects_incompatible_rates_and_channels_versus_warnings() {
    let cap = ep(
        "dev-a",
        "Sink A 44k 6ch",
        EndpointDirection::Render,
        44_100,
        6,
        false,
        Some(true),
    );
    let ren = ep(
        "dev-b",
        "Out B 48k 2ch",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );

    // Sin permisos de conversion -> error bloqueante.
    let strict = base_loopback_config("dev-a", "dev-b");
    assert_eq!(
        RoutingGuard::validate(&strict, Some(&cap), Some(&ren)),
        Err(RealtimeError::IncompatibleSampleRate {
            capture_hz: 44_100,
            render_hz: 48_000,
        })
    );

    let mut only_sr = strict.clone();
    only_sr.allow_resampling = true;
    assert_eq!(
        RoutingGuard::validate(&only_sr, Some(&cap), Some(&ren)),
        Err(RealtimeError::IncompatibleChannels {
            capture_channels: 6,
            render_channels: 2,
        })
    );

    // Con permisos de conversion -> valido con advertencias explicitas.
    let mut flexible = strict;
    flexible.allow_resampling = true;
    flexible.allow_channel_remap = true;
    let validated = RoutingGuard::validate(&flexible, Some(&cap), Some(&ren)).unwrap();
    assert!(validated.requires_asrc);
    assert!(validated.requires_channel_remap);
    assert!(validated
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::SampleRateConversionRequired { .. })));
    assert!(validated
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::ChannelRemapRequired { .. })));
}

#[test]
fn process_loopback_and_default_endpoint_warn_double_audio() {
    let default_cap = ep(
        "dev-def",
        "Default Speakers",
        EndpointDirection::Render,
        48_000,
        2,
        true,
        Some(false),
    );
    let ren = ep(
        "dev-b",
        "Headphones B",
        EndpointDirection::Render,
        48_000,
        2,
        false,
        None,
    );
    let validated = RoutingGuard::validate(
        &base_loopback_config("dev-def", "dev-b"),
        Some(&default_cap),
        Some(&ren),
    )
    .unwrap();
    assert!(validated
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::PotentialDoubleAudio { .. })));

    let proc_cfg = RoutingConfig {
        source_kind: CaptureSourceKind::ProcessLoopbackExperimental,
        capture_endpoint_id: None,
        render_endpoint_id: Some("dev-b".to_string()),
        target_process_id: Some(1234),
        sample_rate: 48_000,
        channels: 2,
        sample_format: AudioSampleFormat::F32,
        requested_period_frames: Some(128),
        allow_resampling: false,
        allow_channel_remap: false,
    };
    let proc_val = RoutingGuard::validate(&proc_cfg, None, Some(&ren)).unwrap();
    assert!(proc_val
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::ExperimentalProcessLoopback)));
    assert!(proc_val
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::PotentialDoubleAudio { .. })));
    assert!(proc_val
        .warnings
        .iter()
        .any(|w| matches!(w, RoutingWarning::UnverifiedLowLatencyPeriod { .. })));
}

#[test]
fn state_machine_transitions_and_default_telemetry() {
    let s0 = RealtimeEngineState::Stopped;
    assert_eq!(
        s0.transition(RealtimeEngineState::Starting),
        Ok(RealtimeEngineState::Starting)
    );
    assert!(s0.transition(RealtimeEngineState::Running).is_err());
    assert!(s0.transition(RealtimeEngineState::Recovering).is_err());

    let s1 = RealtimeEngineState::Starting;
    assert_eq!(
        s1.transition(RealtimeEngineState::Running),
        Ok(RealtimeEngineState::Running)
    );
    assert_eq!(
        s1.transition(RealtimeEngineState::Faulted),
        Ok(RealtimeEngineState::Faulted)
    );
    assert!(s1.transition(RealtimeEngineState::Recovering).is_err());

    let s2 = RealtimeEngineState::Running;
    assert_eq!(
        s2.transition(RealtimeEngineState::Recovering),
        Ok(RealtimeEngineState::Recovering)
    );
    assert_eq!(
        s2.transition(RealtimeEngineState::Stopping),
        Ok(RealtimeEngineState::Stopping)
    );
    assert!(s2.transition(RealtimeEngineState::Starting).is_err());

    let s3 = RealtimeEngineState::Recovering;
    assert_eq!(
        s3.transition(RealtimeEngineState::Running),
        Ok(RealtimeEngineState::Running)
    );
    assert_eq!(
        s3.transition(RealtimeEngineState::Stopping),
        Ok(RealtimeEngineState::Stopping)
    );
    assert!(s3.transition(RealtimeEngineState::Stopped).is_err());

    let s4 = RealtimeEngineState::Stopping;
    assert_eq!(
        s4.transition(RealtimeEngineState::Stopped),
        Ok(RealtimeEngineState::Stopped)
    );
    assert!(s4.transition(RealtimeEngineState::Running).is_err());

    let s5 = RealtimeEngineState::Faulted;
    assert_eq!(
        s5.transition(RealtimeEngineState::Stopped),
        Ok(RealtimeEngineState::Stopped)
    );
    assert_eq!(
        s5.transition(RealtimeEngineState::Starting),
        Ok(RealtimeEngineState::Starting)
    );
    assert!(s5.transition(RealtimeEngineState::Running).is_err());

    let tel = RealtimeTelemetry::default();
    assert_eq!(tel.state, RealtimeEngineState::Stopped);
    assert_eq!(tel.estimated_buffer_latency_ms, None);
}
