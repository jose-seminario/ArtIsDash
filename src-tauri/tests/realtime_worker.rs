use artisdash_app_lib::realtime::buffer::{audio_ring_buffer, AudioRingConsumer};
use artisdash_app_lib::realtime::capture::{AtomicCaptureTelemetry, CaptureState};
use artisdash_app_lib::realtime::drift::{ClockDriftController, DriftControllerConfig};
use artisdash_app_lib::realtime::processor::{
    dsp_param_triple_buffer, processor_telemetry_channel, DiscontinuityWaitReason,
    PipelineErrorCode, PipelineState, ProcessBlockOutcome, ProcessingPipeline,
    ProcessingPipelineConfig, ProcessorTelemetryReader, ProcessorWorkerConfig,
    ProcessorWorkerError, ProcessorWorkerState, RealtimeProcessorEngine,
    DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
use artisdash_app_lib::realtime::segment::{
    segment_boundary_channel, BoundaryFlags, SegmentBoundary, SegmentBoundaryConsumer,
    SegmentBoundaryProducer,
};
use artisdash_app_lib::realtime::{AdaptiveResampler, AsrcConfig, AudioRingProducer};
use artisdash_dsp::{DspEngine, DspParams, LimiterParams};
use std::f64::consts::PI;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn disabled_limiter() -> LimiterParams {
    LimiterParams {
        enabled: false,
        lookahead_ms: 0.0,
        ..LimiterParams::default()
    }
}

fn unity_dsp_params() -> DspParams {
    DspParams {
        bypass: false,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        limiter: disabled_limiter(),
        ..DspParams::default()
    }
}

fn gen_sine_interleaved(
    sample_rate: u32,
    channels: usize,
    frames: usize,
    start_frame: usize,
    freq_hz: f64,
    amp: f32,
) -> Vec<f32> {
    let mut out = vec![0.0_f32; frames * channels];
    let sr = f64::from(sample_rate);
    for i in 0..frames {
        let phase = 2.0 * PI * freq_hz * ((start_frame + i) as f64) / sr;
        let s = (phase.sin() as f32) * amp;
        for c in 0..channels {
            out[i * channels + c] = s;
        }
    }
    out
}

struct RigConfig {
    sr: u32,
    channels: usize,
    chunk_frames: usize,
    prefill_frames: usize,
    fade_frames: usize,
    in_cap: usize,
    out_cap: usize,
    in_marker_cap: usize,
    out_marker_cap: usize,
}

impl Default for RigConfig {
    fn default() -> Self {
        Self {
            sr: 48_000,
            channels: 2,
            chunk_frames: 256,
            prefill_frames: 512,
            fade_frames: DEFAULT_DISCONTINUITY_FADE_FRAMES,
            in_cap: 8_192,
            out_cap: 8_192,
            in_marker_cap: 16,
            out_marker_cap: 16,
        }
    }
}

struct WorkerRig {
    pipeline: ProcessingPipeline,
    in_prod: AudioRingProducer,
    in_markers: SegmentBoundaryProducer,
    out_cons: AudioRingConsumer,
    out_markers: SegmentBoundaryConsumer,
    capture_telemetry: Arc<AtomicCaptureTelemetry>,
    tel_reader: ProcessorTelemetryReader,
}

fn build_rig(cfg: RigConfig) -> WorkerRig {
    let (in_prod, in_cons, _) = audio_ring_buffer(cfg.in_cap, cfg.channels).unwrap();
    let (out_prod, out_cons, _) = audio_ring_buffer(cfg.out_cap, cfg.channels).unwrap();
    let (in_markers, in_marker_cons) = segment_boundary_channel(cfg.in_marker_cap).unwrap();
    let (out_marker_prod, out_markers) = segment_boundary_channel(cfg.out_marker_cap).unwrap();
    let capture_telemetry = Arc::new(AtomicCaptureTelemetry::new());
    let asrc = AdaptiveResampler::new(AsrcConfig::balanced(
        cfg.sr,
        cfg.sr,
        cfg.channels,
        cfg.chunk_frames,
    ))
    .unwrap();
    let drift = ClockDriftController::new(DriftControllerConfig::default());
    let dsp = DspEngine::new_realtime(cfg.sr, cfg.channels, unity_dsp_params()).unwrap();
    let (_param_writer, param_reader) = dsp_param_triple_buffer(unity_dsp_params());
    let (tel_writer, tel_reader) = processor_telemetry_channel();

    let pipeline_cfg = ProcessingPipelineConfig {
        sample_rate_in: cfg.sr,
        sample_rate_out: cfg.sr,
        channels: cfg.channels,
        output_chunk_frames: cfg.chunk_frames,
        prefill_frames: cfg.prefill_frames,
        fade_frames: cfg.fade_frames,
        discard_chunk_frames: 256,
        block_budget_us: 5_000,
    };

    let pipeline = ProcessingPipeline::new(
        pipeline_cfg,
        in_cons,
        in_marker_cons,
        Arc::clone(&capture_telemetry),
        asrc,
        drift,
        dsp,
        param_reader,
        out_prod,
        out_marker_prod,
        tel_writer,
    )
    .unwrap();

    WorkerRig {
        pipeline,
        in_prod,
        in_markers,
        out_cons,
        out_markers,
        capture_telemetry,
        tel_reader,
    }
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    cond()
}

#[test]
fn config_validation_rejects_invalid_values() {
    let base = ProcessorWorkerConfig::default();
    assert_eq!(base.validate(), Ok(()));

    let zero_timeout = ProcessorWorkerConfig {
        wait_timeout_ms: 0,
        ..base
    };
    assert_eq!(
        zero_timeout.validate(),
        Err(ProcessorWorkerError::InvalidWaitTimeoutMs(0))
    );

    let infinite_timeout = ProcessorWorkerConfig {
        wait_timeout_ms: u32::MAX,
        ..base
    };
    assert_eq!(
        infinite_timeout.validate(),
        Err(ProcessorWorkerError::InvalidWaitTimeoutMs(u32::MAX))
    );

    let zero_blocks = ProcessorWorkerConfig {
        max_blocks_per_wake: 0,
        ..base
    };
    assert_eq!(
        zero_blocks.validate(),
        Err(ProcessorWorkerError::InvalidMaxBlocksPerWake(0))
    );
}

#[cfg(windows)]
#[test]
fn processes_prefilled_input_and_stop_is_idempotent() {
    let mut rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 2_048, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 2_048);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 10,
        max_blocks_per_wake: 8,
        measure_block_timing: true,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    assert!(wait_until(Duration::from_secs(2), || {
        rig.out_cons.available_frames() >= 512
    }));

    engine.request_stop();
    engine.stop();
    // Segunda llamada debe ser completamente segura e idempotente.
    engine.stop();

    assert_eq!(engine.state(), ProcessorWorkerState::Stopped);
    assert!(!engine.is_running());

    let summary = engine.exit_summary().expect("exit_summary debe existir");
    assert_eq!(summary.exit_state, ProcessorWorkerState::Stopped);
    assert!(!summary.truncated_discontinuity_at_exit);
    assert!(summary.blocks_processed_total > 0);
    assert!(summary.frames_written_out_total >= 512);
    assert_eq!(summary.blocks_timed_total, summary.blocks_processed_total);
    assert_eq!(summary.tail_len_at_exit, DEFAULT_DISCONTINUITY_FADE_FRAMES);
    assert_eq!(
        rig.tel_reader.snapshot().blocks_timed,
        summary.blocks_processed_total
    );
}

#[cfg(windows)]
#[test]
fn measure_block_timing_false_skips_timing_collection() {
    let mut rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 2_048, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 2_048);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 10,
        measure_block_timing: false,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        rig.out_cons.available_frames() >= 512
    }));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert!(summary.blocks_processed_total > 0);
    assert_eq!(summary.blocks_timed_total, 0);
    assert_eq!(rig.tel_reader.snapshot().blocks_timed, 0);
}

#[cfg(windows)]
#[test]
fn coalesced_events_drain_beyond_max_blocks_per_wake_without_sleeping() {
    let mut rig = build_rig(RigConfig {
        chunk_frames: 256,
        prefill_frames: 512,
        in_cap: 8_192,
        out_cap: 8_192,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 4_096, 0, 330.0, 0.25);
    assert_eq!(rig.in_prod.push_frames(&input), 4_096);

    // Timeout muy largo: si el worker durmiera tras 2 bloques esperando otro SetEvent,
    // no drenaria los >= 10 bloques en menos de 2 s.
    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5_000,
        max_blocks_per_wake: 2,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    assert!(wait_until(Duration::from_secs(2), || {
        rig.out_cons.available_frames() >= 2_560
    }));
    rig.capture_telemetry.set_state(CaptureState::Stopped);
    engine.notify_data_ready();
    assert!(wait_until(Duration::from_secs(2), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
    assert!(summary.blocks_processed_total >= 10);
    assert_eq!(summary.wait_timeouts_total, 0);
}

#[cfg(windows)]
#[test]
fn terminal_capture_states_map_to_corresponding_worker_exit_states() {
    for (cap_state, expected_exit) in [
        (CaptureState::Stopped, ProcessorWorkerState::CaptureStopped),
        (
            CaptureState::Disconnected,
            ProcessorWorkerState::CaptureDisconnected,
        ),
        (CaptureState::Faulted, ProcessorWorkerState::CaptureFaulted),
    ] {
        let rig = build_rig(RigConfig::default());
        rig.capture_telemetry.set_state(cap_state);
        let cfg = ProcessorWorkerConfig {
            wait_timeout_ms: 500,
            ..Default::default()
        };
        let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
        assert!(wait_until(Duration::from_secs(1), || !engine.is_running()));
        engine.stop();

        let summary = engine.exit_summary().unwrap();
        assert_eq!(summary.exit_state, expected_exit);
        assert_eq!(summary.capture_state_at_exit, cap_state);
        assert!(!summary.truncated_discontinuity_at_exit);
    }
}

#[cfg(windows)]
#[test]
fn capture_marker_overrun_faults_pipeline_and_terminates_worker() {
    let rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    rig.capture_telemetry.record_marker_overrun();

    let mut engine =
        RealtimeProcessorEngine::start(ProcessorWorkerConfig::default(), rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_secs(1), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::PipelineFaulted);
    assert_eq!(summary.pipeline_state_at_exit, PipelineState::Faulted);
    assert_eq!(
        summary.pipeline_error_at_exit,
        PipelineErrorCode::InputMarkerOverrun
    );
    assert_eq!(rig.tel_reader.state(), PipelineState::Faulted);
}

#[cfg(windows)]
#[test]
fn output_full_backpressure_times_out_with_separate_worker_counter() {
    let mut rig = build_rig(RigConfig {
        chunk_frames: 256,
        prefill_frames: 256,
        fade_frames: 96,
        in_cap: 4_096,
        out_cap: 256,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 2_048, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&input), 2_048);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_output_full_waits: 3,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_secs(2), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(
        summary.exit_state,
        ProcessorWorkerState::OutputBackpressureTimeout
    );
    assert_eq!(summary.output_full_waits_total, 3);
    assert_eq!(summary.discontinuity_pending_waits_total, 0);
    assert!(rig.tel_reader.snapshot().output_full_events >= 3);
}

#[cfg(windows)]
#[test]
fn output_full_recovers_when_consumer_drains_output() {
    let mut rig = build_rig(RigConfig {
        chunk_frames: 256,
        prefill_frames: 256,
        fade_frames: 96,
        in_cap: 4_096,
        out_cap: 256,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 2_048, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&input), 2_048);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_output_full_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    assert!(wait_until(Duration::from_secs(2), || {
        rig.tel_reader.snapshot().output_full_events >= 1
    }));
    assert!(engine.is_running());

    // Drenar salida hasta que se procesen varios bloques.
    let mut scratch = vec![0.0_f32; 256 * 2];
    let mut drained = 0usize;
    assert!(wait_until(Duration::from_secs(2), || {
        let avail = rig.out_cons.available_frames().min(256);
        if avail > 0 {
            let n = rig
                .out_cons
                .pop_frames_exact(&mut scratch[..avail * 2])
                .unwrap();
            drained += n;
        }
        drained >= 768
    }));

    engine.stop();
    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::Stopped);
    assert!(summary.output_full_waits_total >= 1);
    assert!(summary.frames_written_out_total >= 768);
}

#[cfg(windows)]
#[test]
fn terminal_capture_with_cause_a_exits_immediately_without_padding() {
    let mut rig = build_rig(RigConfig::default());
    // 100 frames disponibles, frontera en 500 -> Causa A (`c1_available < delta`).
    let stale = gen_sine_interleaved(48_000, 2, 100, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&stale), 100);
    rig.in_markers
        .push(SegmentBoundary::new(500, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    rig.capture_telemetry.set_state(CaptureState::Stopped);

    // Timeout muy largo y sin limite de waits: demuestra que NO espera frames inexistentes.
    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5_000,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let t0 = Instant::now();
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_millis(500), || !engine.is_running()));
    let elapsed = t0.elapsed();
    engine.stop();

    assert!(
        elapsed < Duration::from_millis(500),
        "Causa A con captura terminal no debe esperar timeout largo: {elapsed:?}"
    );
    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
    assert!(summary.truncated_discontinuity_at_exit);
    assert_eq!(
        summary.pipeline_state_at_exit,
        PipelineState::DiscontinuityPending
    );
    assert_eq!(summary.discontinuity_pending_waits_total, 0);
    assert_eq!(summary.discontinuity_input_waits_total, 0);
    assert_eq!(summary.discontinuity_events_total, 0);
    assert_eq!(summary.frames_discarded_total, 0);
    assert_eq!(summary.in_available_frames_at_exit, 100);
    assert_eq!(summary.frames_written_out_total, 0);
}

#[cfg(windows)]
#[test]
fn terminal_capture_with_cause_b_recovers_when_output_space_frees() {
    let chunk = 160;
    let fade = 128;
    let mut rig = build_rig(RigConfig {
        chunk_frames: chunk,
        prefill_frames: 320,
        fade_frames: fade,
        in_cap: 4_096,
        out_cap: 256,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 1_500, 0, 440.0, 0.35);
    assert_eq!(rig.in_prod.push_frames(&input), 1_500);

    // Llevar de forma determinista el pipeline a `out_free = 64 < fade (128)`.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            emitted_frames: 32,
            ..
        }
    ));
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            emitted_frames: 160,
            ..
        }
    ));
    let cut = rig.pipeline.frames_consumed_total() + 10;
    rig.in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityPending(DiscontinuityWaitReason::WaitingForOutputSpace)
    );
    let out_full_before_worker = rig.tel_reader.snapshot().output_full_events;
    assert!(out_full_before_worker >= 1);

    // Ahora la captura termina mientras el fade-out sigue esperando espacio en SPSC_out.
    rig.capture_telemetry.set_state(CaptureState::Stopped);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    // Debe seguir vivo esperando a que el consumidor drene SPSC_out.
    assert!(wait_until(Duration::from_secs(1), || {
        rig.tel_reader.snapshot().output_full_events > out_full_before_worker
    }));
    assert!(engine.is_running());

    // Drenar SPSC_out -> Causa B debe completarse limpiamente.
    let mut drain = vec![0.0_f32; 256 * 2];
    assert_eq!(
        rig.out_cons.pop_frames_exact(&mut drain[..192 * 2]),
        Ok(192)
    );

    // Confirmar que Causa B se resolvio (`output_epoch == 1`).
    assert!(wait_until(Duration::from_secs(2), || {
        let avail = rig.out_cons.available_frames().min(256);
        if avail > 0 {
            let _ = rig.out_cons.pop_frames_exact(&mut drain[..avail * 2]);
        }
        rig.tel_reader.snapshot().output_epoch == 1 && !engine.is_running()
    }));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
    assert!(!summary.truncated_discontinuity_at_exit);
    assert_eq!(summary.discontinuities_handled_total, 1);
    assert_eq!(summary.discontinuity_events_total, 1);
    assert_eq!(summary.fade_out_frames_total, fade as u64);
    assert_eq!(summary.output_epoch, 1);
    assert!(summary.discontinuity_output_space_waits_total >= 1);
    assert_eq!(
        summary.discontinuity_pending_waits_total,
        summary.discontinuity_output_space_waits_total
    );
    assert_eq!(rig.out_markers.pop().unwrap().epoch, 1);
}

#[cfg(windows)]
#[test]
fn terminal_capture_with_cause_c_recovers_when_output_marker_is_popped() {
    let fade = 64;
    let mut rig = build_rig(RigConfig {
        chunk_frames: 256,
        prefill_frames: 256,
        fade_frames: fade,
        in_cap: 8_192,
        out_cap: 8_192,
        in_marker_cap: 16,
        out_marker_cap: 1,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 4_096, 0, 440.0, 0.35);
    assert_eq!(rig.in_prod.push_frames(&input), 4_096);

    // Completar epoca 0 -> discontinuidad #1 para ocupar el unico slot de SPSC_out_markers.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let f1 = rig.pipeline.frames_consumed_total() + 10;
    rig.in_markers
        .push(SegmentBoundary::new(f1, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityHandled {
            new_output_epoch: 1,
            ..
        }
    ));

    // Procesar epoca 1 y drenar audio para garantizar que el bloqueo sea SOLO Causa C.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let mut drain = vec![0.0_f32; rig.out_cons.available_frames() * 2];
    let _ = rig.out_cons.pop_frames_exact(&mut drain).unwrap();

    let f2 = rig.pipeline.frames_consumed_total() + 12;
    rig.in_markers
        .push(SegmentBoundary::new(f2, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityPending(
            DiscontinuityWaitReason::WaitingForOutputMarkerSlot
        )
    );
    let out_full_before = rig.tel_reader.snapshot().output_full_events;
    assert_eq!(out_full_before, 0);

    // Captura termina mientras Causa C sigue bloqueada.
    rig.capture_telemetry.set_state(CaptureState::Stopped);

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    thread::sleep(Duration::from_millis(25));
    assert!(engine.is_running());
    assert_eq!(rig.tel_reader.snapshot().output_full_events, 0);

    // Liberar slot en SPSC_out_markers -> Causa C se resuelve y worker cierra limpio.
    assert_eq!(rig.out_markers.pop().unwrap().epoch, 1);
    assert!(wait_until(Duration::from_secs(2), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
    assert!(!summary.truncated_discontinuity_at_exit);
    assert_eq!(summary.output_epoch, 2);
    assert_eq!(summary.discontinuities_handled_total, 1);
    assert_eq!(summary.discontinuity_events_total, 2);
    assert_eq!(summary.output_full_waits_total, 0);
    assert!(summary.discontinuity_marker_waits_total >= 1);
    assert_eq!(rig.tel_reader.snapshot().output_full_events, 0);
    assert_eq!(rig.out_markers.pop().unwrap().epoch, 2);
}

#[cfg(windows)]
#[test]
fn active_capture_with_cause_a_waits_and_resolves_when_frames_arrive() {
    let mut rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let part1 = gen_sine_interleaved(48_000, 2, 100, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&part1), 100);
    rig.in_markers
        .push(SegmentBoundary::new(300, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    assert!(wait_until(Duration::from_secs(1), || {
        rig.tel_reader.state() == PipelineState::DiscontinuityPending
    }));
    assert!(engine.is_running());

    // Llegan los 200 frames faltantes y se senaliza data_ready.
    let part2 = gen_sine_interleaved(48_000, 2, 200, 100, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&part2), 200);
    let notifier = engine.data_ready_notifier();
    assert!(notifier.signal());

    assert!(wait_until(Duration::from_secs(1), || {
        rig.tel_reader.snapshot().discontinuity_events == 1
    }));
    rig.capture_telemetry.set_state(CaptureState::Stopped);
    assert!(notifier.signal());
    assert!(wait_until(Duration::from_secs(1), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
    assert!(!summary.truncated_discontinuity_at_exit);
    assert_eq!(summary.discontinuities_handled_total, 1);
    assert_eq!(summary.frames_discarded_total, 300);
    assert!(summary.discontinuity_input_waits_total >= 1);
}

#[cfg(windows)]
#[test]
fn discontinuity_pending_timeout_triggers_when_limit_exceeded() {
    let mut rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let part1 = gen_sine_interleaved(48_000, 2, 100, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&part1), 100);
    rig.in_markers
        .push(SegmentBoundary::new(500, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5,
        max_discontinuity_pending_waits: 3,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_secs(2), || !engine.is_running()));
    engine.stop();

    let summary = engine.exit_summary().unwrap();
    assert_eq!(
        summary.exit_state,
        ProcessorWorkerState::DiscontinuityPendingTimeout
    );
    assert_eq!(summary.discontinuity_pending_waits_total, 3);
    assert_eq!(summary.discontinuity_input_waits_total, 3);
    assert_eq!(summary.output_full_waits_total, 0);
}

#[cfg(windows)]
#[test]
fn exit_summary_is_none_while_worker_is_running() {
    let rig = build_rig(RigConfig::default());
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5_000,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        engine.state() == ProcessorWorkerState::Running
    }));
    assert!(engine.is_running());
    assert!(engine.exit_summary().is_none());

    engine.stop();
    assert!(!engine.is_running());
    assert_eq!(engine.state(), ProcessorWorkerState::Stopped);
    assert_eq!(
        engine.exit_summary().unwrap().exit_state,
        ProcessorWorkerState::Stopped
    );
}

#[cfg(windows)]
#[test]
fn stop_interrupts_cause_b_wait_with_long_timeout() {
    let chunk = 160;
    let fade = 128;
    let mut rig = build_rig(RigConfig {
        chunk_frames: chunk,
        prefill_frames: 320,
        fade_frames: fade,
        in_cap: 4_096,
        out_cap: 256,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 1_500, 0, 440.0, 0.35);
    assert_eq!(rig.in_prod.push_frames(&input), 1_500);

    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            emitted_frames: 32,
            ..
        }
    ));
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            emitted_frames: 160,
            ..
        }
    ));
    let cut = rig.pipeline.frames_consumed_total() + 10;
    rig.in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityPending(DiscontinuityWaitReason::WaitingForOutputSpace)
    );
    let out_full_before = rig.tel_reader.snapshot().output_full_events;

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5_000,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    // Sincronizacion determinista: el worker ya entro a la rama Causa B y va a esperar.
    assert!(wait_until(Duration::from_secs(1), || {
        rig.tel_reader.snapshot().output_full_events > out_full_before
    }));
    assert!(engine.is_running());
    assert!(engine.exit_summary().is_none());

    let t0 = Instant::now();
    engine.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "stop() debe interrumpir Causa B sin esperar wait_timeout_ms=5000: {elapsed:?}"
    );

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::Stopped);
    assert_eq!(
        summary.pipeline_state_at_exit,
        PipelineState::DiscontinuityPending
    );
    assert!(!summary.truncated_discontinuity_at_exit);
    assert!(summary.discontinuity_output_space_waits_total >= 1);
    assert_eq!(summary.output_full_waits_total, 0);
}

#[cfg(windows)]
#[test]
fn stop_interrupts_cause_c_wait_with_long_timeout() {
    let fade = 64;
    let mut rig = build_rig(RigConfig {
        chunk_frames: 256,
        prefill_frames: 256,
        fade_frames: fade,
        in_cap: 8_192,
        out_cap: 8_192,
        in_marker_cap: 16,
        out_marker_cap: 1,
        ..Default::default()
    });
    rig.capture_telemetry.set_state(CaptureState::Capturing);
    let input = gen_sine_interleaved(48_000, 2, 4_096, 0, 440.0, 0.35);
    assert_eq!(rig.in_prod.push_frames(&input), 4_096);

    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let f1 = rig.pipeline.frames_consumed_total() + 10;
    rig.in_markers
        .push(SegmentBoundary::new(f1, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityHandled {
            new_output_epoch: 1,
            ..
        }
    ));
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let mut drain = vec![0.0_f32; rig.out_cons.available_frames() * 2];
    let _ = rig.out_cons.pop_frames_exact(&mut drain).unwrap();

    let f2 = rig.pipeline.frames_consumed_total() + 12;
    rig.in_markers
        .push(SegmentBoundary::new(f2, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityPending(
            DiscontinuityWaitReason::WaitingForOutputMarkerSlot
        )
    );

    let cfg = ProcessorWorkerConfig {
        wait_timeout_ms: 5_000,
        max_discontinuity_pending_waits: 0,
        ..Default::default()
    };
    let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();

    assert!(wait_until(Duration::from_secs(1), || {
        engine.state() == ProcessorWorkerState::Running
    }));
    assert!(engine.exit_summary().is_none());

    let t0 = Instant::now();
    engine.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "stop() debe interrumpir Causa C sin esperar wait_timeout_ms=5000: {elapsed:?}"
    );

    let summary = engine.exit_summary().unwrap();
    assert_eq!(summary.exit_state, ProcessorWorkerState::Stopped);
    assert_eq!(
        summary.pipeline_state_at_exit,
        PipelineState::DiscontinuityPending
    );
    assert!(!summary.truncated_discontinuity_at_exit);
    assert_eq!(rig.tel_reader.snapshot().output_full_events, 0);
    assert_eq!(summary.output_full_waits_total, 0);
}

#[cfg(windows)]
#[test]
fn terminal_capture_disconnected_and_faulted_with_cause_a_exit_immediately() {
    for (cap_state, expected_exit) in [
        (
            CaptureState::Disconnected,
            ProcessorWorkerState::CaptureDisconnected,
        ),
        (CaptureState::Faulted, ProcessorWorkerState::CaptureFaulted),
    ] {
        let mut rig = build_rig(RigConfig::default());
        let stale = gen_sine_interleaved(48_000, 2, 100, 0, 440.0, 0.3);
        assert_eq!(rig.in_prod.push_frames(&stale), 100);
        rig.in_markers
            .push(SegmentBoundary::new(500, 2, BoundaryFlags::DISCONTINUITY))
            .unwrap();
        rig.capture_telemetry.set_state(cap_state);

        let cfg = ProcessorWorkerConfig {
            wait_timeout_ms: 5_000,
            max_discontinuity_pending_waits: 0,
            ..Default::default()
        };
        let t0 = Instant::now();
        let mut engine = RealtimeProcessorEngine::start(cfg, rig.pipeline).unwrap();
        assert!(wait_until(Duration::from_millis(500), || {
            !engine.is_running()
        }));
        let elapsed = t0.elapsed();
        engine.stop();

        assert!(
            elapsed < Duration::from_millis(500),
            "Causa A con {cap_state:?} no debe esperar timeout largo: {elapsed:?}"
        );
        let summary = engine.exit_summary().unwrap();
        assert_eq!(summary.exit_state, expected_exit);
        assert_eq!(summary.capture_state_at_exit, cap_state);
        assert!(summary.truncated_discontinuity_at_exit);
        assert_eq!(
            summary.pipeline_state_at_exit,
            PipelineState::DiscontinuityPending
        );
        assert_eq!(summary.discontinuity_pending_waits_total, 0);
        assert_eq!(summary.discontinuity_input_waits_total, 0);
        assert_eq!(summary.discontinuity_events_total, 0);
        assert_eq!(summary.frames_discarded_total, 0);
        assert_eq!(summary.in_available_frames_at_exit, 100);
        assert_eq!(summary.frames_written_out_total, 0);
    }
}
