use artisdash_app_lib::realtime::capture::{CaptureConfig, CaptureState};
use artisdash_app_lib::realtime::processor::ProcessorWorkerState;
use artisdash_app_lib::realtime::session::{
    RealtimeCapturePipelineSession, RealtimeSessionConfig, RealtimeSessionError,
};
use artisdash_dsp::{DspParams, LimiterParams};
use std::time::{Duration, Instant};

fn default_dsp_params() -> DspParams {
    DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        limiter: LimiterParams {
            enabled: true,
            lookahead_ms: 1.5,
            ceiling_db: -1.0,
            ..LimiterParams::default()
        },
        ..DspParams::default()
    }
}

#[test]
fn session_config_validation_rejects_invalid_values() {
    let base = RealtimeSessionConfig::balanced(
        CaptureConfig::loopback("{test-endpoint}"),
        48_000,
        48_000,
        2,
        default_dsp_params(),
    );
    assert!(base.validate().is_ok());

    let bad_sr = RealtimeSessionConfig {
        sample_rate_in: 1_000,
        ..base.clone()
    };
    assert!(matches!(
        bad_sr.validate(),
        Err(RealtimeSessionError::InvalidConfig(_))
    ));

    let bad_ch = RealtimeSessionConfig {
        channels: 0,
        ..base.clone()
    };
    assert!(matches!(
        bad_ch.validate(),
        Err(RealtimeSessionError::InvalidConfig(_))
    ));

    let bad_prefill = RealtimeSessionConfig {
        prefill_frames: base.input_ring_frames + 1,
        ..base.clone()
    };
    assert!(matches!(
        bad_prefill.validate(),
        Err(RealtimeSessionError::InvalidConfig(_))
    ));

    let bad_timeout = RealtimeSessionConfig {
        worker: artisdash_app_lib::realtime::processor::ProcessorWorkerConfig {
            wait_timeout_ms: 0,
            ..base.worker
        },
        ..base
    };
    assert!(matches!(
        bad_timeout.validate(),
        Err(RealtimeSessionError::Worker(_))
    ));
}

#[cfg(windows)]
#[test]
fn session_nonexistent_endpoint_terminates_cleanly_without_deadlock() {
    let mut cfg = RealtimeSessionConfig::balanced(
        CaptureConfig::loopback("{nonexistent-artisdash-step8-test}"),
        48_000,
        48_000,
        2,
        default_dsp_params(),
    );
    cfg.worker.wait_timeout_ms = 2_000;
    cfg.worker_drain_timeout = Duration::from_secs(2);

    let t0 = Instant::now();
    let (mut session, output) = RealtimeCapturePipelineSession::start(cfg, None).unwrap();

    // Esperar a que la captura falle al abrir y despierte al worker mediante el mismo evento.
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.is_running() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(!session.is_running());

    // `stop()` debe ser rapido, seguro e idempotente.
    let report1 = session.stop();
    let report2 = session.stop();
    let elapsed = t0.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "cierre demasiado lento o deadlock: {elapsed:?}"
    );
    assert!(matches!(
        report1.capture.capture_state,
        CaptureState::Disconnected | CaptureState::Faulted
    ));
    let summary = report1
        .worker_exit
        .expect("worker_exit debe estar publicado");
    assert!(matches!(
        summary.exit_state,
        ProcessorWorkerState::CaptureDisconnected | ProcessorWorkerState::CaptureFaulted
    ));
    // Confirma que CaptureEngine y ProcessingPipeline compartieron el mismo AtomicCaptureTelemetry.
    assert_eq!(report1.capture.capture_state, summary.capture_state_at_exit);
    assert!(report1.capture.errors >= 1);
    assert_eq!(report1.capture.capture_state, report2.capture.capture_state);
    assert_eq!(
        report1.worker_exit.unwrap().exit_state,
        report2.worker_exit.unwrap().exit_state
    );
    assert_eq!(output.available_frames(), 0);
    assert!(report1.estimated_prefill_latency_ms > 0.0);
    assert!(report1.estimated_chunk_latency_ms > 0.0);
    assert!(report1.estimated_fade_latency_ms > 0.0);
    assert!(report1.estimated_dsp_lookahead_latency_ms > 0.0);
    assert_eq!(report1.output_overruns, 0);
    assert_eq!(report1.capture.marker_overruns, 0);
}

#[cfg(windows)]
#[test]
fn session_drop_cleans_up_without_panic_or_hang() {
    let mut cfg = RealtimeSessionConfig::balanced(
        CaptureConfig::physical_input("{nonexistent-artisdash-step8-drop-test}"),
        48_000,
        48_000,
        2,
        default_dsp_params(),
    );
    cfg.worker_drain_timeout = Duration::from_secs(1);

    let (session, _output) = RealtimeCapturePipelineSession::start(cfg, None).unwrap();
    drop(session);
}
