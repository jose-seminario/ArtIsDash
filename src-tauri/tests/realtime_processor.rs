use artisdash_app_lib::realtime::buffer::audio_ring_buffer;
use artisdash_app_lib::realtime::capture::AtomicCaptureTelemetry;
use artisdash_app_lib::realtime::drift::{ClockDriftController, DriftControllerConfig};
use artisdash_app_lib::realtime::processor::{
    dsp_param_triple_buffer, processor_telemetry_channel, DiscontinuityWaitReason, ParamWriter,
    PipelineBuildError, PipelineErrorCode, PipelineState, ProcessBlockOutcome, ProcessingPipeline,
    ProcessingPipelineConfig, ProcessorTelemetryReader, DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
use artisdash_app_lib::realtime::segment::{
    segment_boundary_channel, BoundaryFlags, SegmentBoundary, SegmentBoundaryConsumer,
    SegmentBoundaryProducer,
};
use artisdash_app_lib::realtime::{AdaptiveResampler, AsrcConfig, AudioRingProducer};
use artisdash_dsp::{DspEngine, DspParams, LimiterParams};
use std::f64::consts::PI;
use std::sync::Arc;

fn disabled_limiter() -> LimiterParams {
    LimiterParams {
        enabled: false,
        lookahead_ms: 0.0,
        ..LimiterParams::default()
    }
}

fn unity_dsp_params(bypass: bool) -> DspParams {
    DspParams {
        bypass,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms: 5.0,
        limiter: disabled_limiter(),
        ..DspParams::default()
    }
}

struct TestRig {
    pipeline: ProcessingPipeline,
    in_prod: AudioRingProducer,
    in_markers: SegmentBoundaryProducer,
    capture_tel: Arc<AtomicCaptureTelemetry>,
    param_writer: ParamWriter,
    out_cons: artisdash_app_lib::realtime::AudioRingConsumer,
    out_markers: SegmentBoundaryConsumer,
    tel_reader: ProcessorTelemetryReader,
}

struct RigConfig {
    sr_in: u32,
    sr_out: u32,
    channels: usize,
    output_chunk_frames: usize,
    prefill_frames: usize,
    fade_frames: usize,
    in_cap: usize,
    out_cap: usize,
    out_marker_cap: usize,
    dsp_params: DspParams,
}

fn build_rig(c: RigConfig) -> TestRig {
    let (in_prod, in_cons, _) = audio_ring_buffer(c.in_cap, c.channels).unwrap();
    let (out_prod, out_cons, _) = audio_ring_buffer(c.out_cap, c.channels).unwrap();
    let (in_markers, in_marker_cons) = segment_boundary_channel(32).unwrap();
    let (out_marker_prod, out_markers) = segment_boundary_channel(c.out_marker_cap).unwrap();
    let capture_tel = Arc::new(AtomicCaptureTelemetry::new());
    let asrc = AdaptiveResampler::new(AsrcConfig::balanced(
        c.sr_in,
        c.sr_out,
        c.channels,
        c.output_chunk_frames,
    ))
    .unwrap();
    let drift = ClockDriftController::new(DriftControllerConfig::default());
    let dsp = DspEngine::new_realtime(c.sr_out, c.channels, c.dsp_params).unwrap();
    let (param_writer, param_reader) = dsp_param_triple_buffer(c.dsp_params);
    let (tel_writer, tel_reader) = processor_telemetry_channel();

    let mut cfg = ProcessingPipelineConfig::balanced(
        c.sr_in,
        c.sr_out,
        c.channels,
        c.output_chunk_frames,
        c.prefill_frames,
    );
    cfg.fade_frames = c.fade_frames;

    let pipeline = ProcessingPipeline::new(
        cfg,
        in_cons,
        in_marker_cons,
        Arc::clone(&capture_tel),
        asrc,
        drift,
        dsp,
        param_reader,
        out_prod,
        out_marker_prod,
        tel_writer,
    )
    .unwrap();

    TestRig {
        pipeline,
        in_prod,
        in_markers,
        capture_tel,
        param_writer,
        out_cons,
        out_markers,
        tel_reader,
    }
}

fn default_rig(
    sr_in: u32,
    sr_out: u32,
    channels: usize,
    output_chunk_frames: usize,
    prefill_frames: usize,
    fade_frames: usize,
) -> TestRig {
    build_rig(RigConfig {
        sr_in,
        sr_out,
        channels,
        output_chunk_frames,
        prefill_frames,
        fade_frames,
        in_cap: 4096,
        out_cap: 4096,
        out_marker_cap: 16,
        dsp_params: unity_dsp_params(false),
    })
}

fn gen_sine_interleaved(
    sr: u32,
    channels: usize,
    frames: usize,
    start_frame: usize,
    freq_hz: f64,
    amp: f32,
) -> Vec<f32> {
    let mut buf = vec![0.0_f32; frames * channels];
    for f in 0..frames {
        let phase = 2.0 * PI * freq_hz * ((start_frame + f) as f64) / f64::from(sr);
        let s = (f64::from(amp) * phase.sin()) as f32;
        for c in 0..channels {
            buf[f * channels + c] = if c % 2 == 0 { s } else { -s };
        }
    }
    buf
}

fn assert_conservation(rig: &TestRig) {
    let snap = rig.tel_reader.snapshot();
    assert_eq!(
        rig.pipeline.frames_consumed_total(),
        snap.frames_consumed + snap.frames_discarded_on_discontinuity,
        "desajuste de conservacion en entrada"
    );
    assert_eq!(
        rig.pipeline.frames_consumed_total(),
        rig.pipeline.asrc_consumed_total() + rig.pipeline.frames_discarded_total()
    );
    assert_eq!(
        rig.pipeline.frames_written_out_total(),
        snap.frames_produced + rig.pipeline.fade_out_frames_total(),
        "desajuste de conservacion en salida"
    );
    assert_eq!(
        rig.pipeline.frames_written_out_total(),
        rig.pipeline.dsp_emitted_frames_total() + rig.pipeline.fade_out_frames_total()
    );
    assert_eq!(
        rig.pipeline.discontinuity_events_total(),
        snap.discontinuity_events
    );
    assert_eq!(
        rig.pipeline.discontinuity_resets_total(),
        snap.discontinuity_resets
    );
    assert_eq!(rig.pipeline.output_epoch(), snap.output_epoch);
}

#[test]
fn continuous_processing_mono_stereo_and_multichannel() {
    for ch in [1_usize, 2, 6, 8] {
        let mut rig = default_rig(
            48_000,
            48_000,
            ch,
            256,
            512,
            DEFAULT_DISCONTINUITY_FADE_FRAMES,
        );
        let input = gen_sine_interleaved(48_000, ch, 1536, 0, 440.0, 0.5);
        assert_eq!(rig.in_prod.push_frames(&input), 1536);

        let mut total_emitted = 0_usize;
        for _ in 0..4 {
            match rig.pipeline.process_block() {
                ProcessBlockOutcome::Processed { emitted_frames, .. } => {
                    total_emitted += emitted_frames;
                }
                other => panic!("esperado Processed para ch={ch}, obtenido {other:?}"),
            }
        }
        assert!(total_emitted > 0);
        assert_eq!(rig.pipeline.state(), PipelineState::Running);
        assert_eq!(rig.tel_reader.state(), PipelineState::Running);
        assert_eq!(rig.pipeline.tail_len(), DEFAULT_DISCONTINUITY_FADE_FRAMES);

        let mut out = vec![0.0_f32; total_emitted * ch];
        assert_eq!(rig.out_cons.pop_frames_exact(&mut out), Ok(total_emitted));
        assert!(out.iter().all(|s| s.is_finite()));
        assert!(out.iter().any(|s| s.abs() > 0.05));
        assert_conservation(&rig);
    }
}

#[test]
fn continuous_processing_multiple_sample_rates() {
    for (sr_in, sr_out) in [
        (44_100_u32, 48_000_u32),
        (48_000, 48_000),
        (48_000, 44_100),
        (96_000, 48_000),
    ] {
        let mut rig = default_rig(
            sr_in,
            sr_out,
            2,
            256,
            1024,
            DEFAULT_DISCONTINUITY_FADE_FRAMES,
        );
        let input = gen_sine_interleaved(sr_in, 2, 3072, 0, 1000.0, 0.4);
        assert_eq!(rig.in_prod.push_frames(&input), 3072);

        let mut emitted = 0_usize;
        for _ in 0..3 {
            match rig.pipeline.process_block() {
                ProcessBlockOutcome::Processed { emitted_frames, .. } => emitted += emitted_frames,
                other => panic!("fallo ({sr_in}->{sr_out}): {other:?}"),
            }
        }
        // El primer bloque retiene `fade_frames` en `tail_buf`.
        assert_eq!(emitted, 256 * 3 - DEFAULT_DISCONTINUITY_FADE_FRAMES);
        assert_eq!(rig.pipeline.tail_len(), DEFAULT_DISCONTINUITY_FADE_FRAMES);
        assert_conservation(&rig);
    }
}

#[test]
fn dsp_bypass_keeps_asrc_active_and_fixed_lookahead() {
    let mut params = unity_dsp_params(true);
    params.limiter = LimiterParams {
        enabled: true,
        lookahead_ms: 2.0,
        ..LimiterParams::default()
    };
    let mut rig = build_rig(RigConfig {
        sr_in: 44_100,
        sr_out: 48_000,
        channels: 2,
        output_chunk_frames: 256,
        prefill_frames: 1024,
        fade_frames: DEFAULT_DISCONTINUITY_FADE_FRAMES,
        in_cap: 4096,
        out_cap: 4096,
        out_marker_cap: 16,
        dsp_params: params,
    });
    let initial_la = rig.pipeline.fixed_lookahead_frames();
    assert_eq!(initial_la, 96);

    let input = gen_sine_interleaved(44_100, 2, 3072, 0, 500.0, 0.5);
    assert_eq!(rig.in_prod.push_frames(&input), 3072);

    let mut total_emitted = 0_usize;
    for i in 0..4 {
        if i == 2 {
            params.bypass = false;
            params.limiter.enabled = false;
            rig.param_writer.publish(&params);
        }
        match rig.pipeline.process_block() {
            ProcessBlockOutcome::Processed {
                consumed_frames,
                emitted_frames,
            } => {
                assert!(consumed_frames > 0);
                total_emitted += emitted_frames;
            }
            other => panic!("esperado Processed, obtenido {other:?}"),
        }
        assert_eq!(rig.pipeline.fixed_lookahead_frames(), initial_la);
    }
    assert_eq!(total_emitted, 256 * 4 - DEFAULT_DISCONTINUITY_FADE_FRAMES);
    assert!(!rig.tel_reader.is_bypassed());
    assert_conservation(&rig);
}

#[test]
fn insufficient_input_does_not_consume_or_perturb_state() {
    let mut rig = default_rig(
        48_000,
        48_000,
        2,
        256,
        256,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    let input = gen_sine_interleaved(48_000, 2, 300, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 300);

    // Primer bloque consume parte y entra en Running.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let consumed_before = rig.pipeline.frames_consumed_total();
    let written_before = rig.pipeline.frames_written_out_total();
    let avail_before = rig.out_cons.available_frames();

    // Segundo bloque no tiene suficientes frames: no debe consumir ni escribir.
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::InsufficientInput { .. } => {}
        other => panic!("esperado InsufficientInput, obtenido {other:?}"),
    }
    assert_eq!(rig.pipeline.frames_consumed_total(), consumed_before);
    assert_eq!(rig.pipeline.frames_written_out_total(), written_before);
    assert_eq!(rig.out_cons.available_frames(), avail_before);
    assert!(rig.tel_reader.snapshot().insufficient_input_events >= 1);
    assert_conservation(&rig);
}

#[test]
fn fade_out_uses_real_consecutive_sine_samples_preserves_stereo_and_ends_at_zero() {
    let ch = 2_usize;
    let fade = DEFAULT_DISCONTINUITY_FADE_FRAMES;
    let freq = 4_000.0;
    let mut rig = default_rig(48_000, 48_000, ch, 256, 512, fade);

    // Referencia continua exacta sin discontinuidad (solo para comparar muestras del fade).
    let mut ref_rig = default_rig(48_000, 48_000, ch, 256, 512, 0);

    let full_sine = gen_sine_interleaved(48_000, ch, 2048, 0, freq, 0.5);
    assert_eq!(rig.in_prod.push_frames(&full_sine), 2048);
    assert_eq!(ref_rig.in_prod.push_frames(&full_sine), 2048);

    // Procesar 4 bloques en ambos pipelines.
    for _ in 0..4 {
        assert!(matches!(
            rig.pipeline.process_block(),
            ProcessBlockOutcome::Processed { .. }
        ));
        assert!(matches!(
            ref_rig.pipeline.process_block(),
            ProcessBlockOutcome::Processed { .. }
        ));
    }

    let consumed_at_cut = rig.pipeline.frames_consumed_total();
    let written_before_disc = rig.pipeline.frames_written_out_total() as usize;
    let mut normal_out = vec![0.0_f32; written_before_disc * ch];
    assert_eq!(
        rig.out_cons.pop_frames_exact(&mut normal_out),
        Ok(written_before_disc)
    );
    let last_normal_l = normal_out[normal_out.len() - 2];

    // Extraer la continuacion real exacta producida por `ref_rig` en el mismo indice.
    let mut ref_all = vec![0.0_f32; (written_before_disc + fade) * ch];
    assert_eq!(
        ref_rig.out_cons.pop_frames_exact(&mut ref_all),
        Ok(written_before_disc + fade)
    );
    let ref_tail = &ref_all[written_before_disc * ch..(written_before_disc + fade) * ch];

    // Publicar discontinuidad exactamente en `consumed_at_cut` seguida de audio nuevo.
    rig.in_markers
        .push(SegmentBoundary::new(
            consumed_at_cut,
            1,
            BoundaryFlags::DISCONTINUITY,
        ))
        .unwrap();
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            emitted_fade_frames,
            published_output_boundary,
            new_output_epoch,
            ..
        } => {
            assert_eq!(emitted_fade_frames, fade);
            assert!(published_output_boundary);
            assert_eq!(new_output_epoch, 1);
        }
        other => panic!("esperado DiscontinuityHandled, obtenido {other:?}"),
    }

    let mut fade_out = vec![0.0_f32; fade * ch];
    assert_eq!(rig.out_cons.pop_frames_exact(&mut fade_out), Ok(fade));

    // 1. La frontera de salida se publico justo al final del fade-out.
    let out_b = rig.out_markers.pop().unwrap();
    assert_eq!(out_b.epoch, 1);
    assert_eq!(out_b.frame_index, (written_before_disc + fade) as u64);
    assert!(out_b.flags.contains(BoundaryFlags::DISCONTINUITY));

    // 2. Verificar que el fade-out corresponde a muestras reales consecutivas * coseno alzado
    //    (y NO a un sample-and-hold constante) y preserva imagen estereo L + R == 0.
    let mut max_err = 0.0_f32;
    let mut diff_from_hold = 0.0_f32;
    for i in 0..fade {
        let g = (0.5 * (1.0 + (PI * ((i + 1) as f64) / (fade as f64)).cos())) as f32;
        let expected_l = ref_tail[i * 2] * if i == fade - 1 { 0.0 } else { g };
        let actual_l = fade_out[i * 2];
        let actual_r = fade_out[i * 2 + 1];
        max_err = max_err.max((actual_l - expected_l).abs());
        diff_from_hold = diff_from_hold.max((actual_l - last_normal_l * g).abs());
        assert!(
            (actual_l + actual_r).abs() < 1e-5,
            "imagen estereo rota en i={i}: L={actual_l}, R={actual_r}"
        );
    }
    assert!(
        max_err < 1e-4,
        "fade-out no coincide con senoide real atenuada: max_err={max_err}"
    );
    assert!(
        diff_from_hold > 0.1,
        "fade-out se parece demasiado a sample-and-hold: diff={diff_from_hold}"
    );

    // 3. Llegada exacta a 0.0 en todos los canales.
    assert_eq!(fade_out[fade_out.len() - 2], 0.0);
    assert_eq!(fade_out[fade_out.len() - 1], 0.0);

    // 4. La nueva epoca arranca con fade-in suave y alcanza ganancia 1.0 en `fade - 1`.
    let new_epoch_audio = gen_sine_interleaved(48_000, ch, 1536, 0, 1000.0, 0.5);
    assert_eq!(rig.in_prod.push_frames(&new_epoch_audio), 1536);
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            emitted_frames: 160,
            ..
        }
    ));
    let mut new_out = vec![0.0_f32; 160 * ch];
    assert_eq!(rig.out_cons.pop_frames_exact(&mut new_out), Ok(160));
    assert!(
        new_out[0].abs() < 0.01 && new_out[1].abs() < 0.01,
        "fade-in no inicio cerca de cero: L={}, R={}",
        new_out[0],
        new_out[1]
    );
    assert_conservation(&rig);
}

#[test]
fn coincident_and_mixed_boundaries_count_individually_and_preserve_or_flags() {
    let mut rig = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    let input = gen_sine_interleaved(48_000, 2, 1536, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 1536);
    for _ in 0..2 {
        assert!(matches!(
            rig.pipeline.process_block(),
            ProcessBlockOutcome::Processed { .. }
        ));
    }

    let cut = rig.pipeline.frames_consumed_total();
    // 3 marcadores coincidentes: solo 2 tienen BOUNDARY_DISCONTINUITY.
    rig.in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    rig.in_markers
        .push(SegmentBoundary::new(
            cut,
            2,
            BoundaryFlags::RECOVERY.union(BoundaryFlags::REBUILD),
        ))
        .unwrap();
    rig.in_markers
        .push(SegmentBoundary::new(cut, 3, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            new_input_epoch,
            new_output_epoch,
            published_output_boundary,
            ..
        } => {
            assert_eq!(new_input_epoch, 3);
            assert_eq!(new_output_epoch, 1);
            assert!(published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled, obtenido {other:?}"),
    }

    let b = rig.out_markers.pop().unwrap();
    assert_eq!(b.epoch, 1);
    assert!(b.flags.contains(BoundaryFlags::DISCONTINUITY));
    assert!(b.flags.contains(BoundaryFlags::RECOVERY));
    assert!(b.flags.contains(BoundaryFlags::REBUILD));
    assert_eq!(rig.pipeline.discontinuity_events_total(), 2);
    assert_eq!(rig.pipeline.markers_collapsed_total(), 3);
    assert_eq!(rig.pipeline.discontinuity_resets_total(), 1);
    assert_conservation(&rig);
}

#[test]
fn discontinuity_pending_backpressure_does_not_discard_or_double_count() {
    let fade = 128_usize;
    // `chunk = 160`, `fade = 128`, `out_cap = 256`:
    // bloque 1 emite 32 (free=224); bloque 2 emite 160 (total=192, free=64 < fade=128).
    let mut rig = build_rig(RigConfig {
        sr_in: 48_000,
        sr_out: 48_000,
        channels: 2,
        output_chunk_frames: 160,
        prefill_frames: 512,
        fade_frames: fade,
        in_cap: 4096,
        out_cap: 256,
        out_marker_cap: 1,
        dsp_params: unity_dsp_params(false),
    });
    let input = gen_sine_interleaved(48_000, 2, 2048, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 2048);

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
    assert_eq!(rig.out_producer_free_approx(), 64);

    let cut = rig.pipeline.frames_consumed_total() + 10;
    rig.in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    rig.in_markers
        .push(SegmentBoundary::new(cut, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    // Llamar 5 veces sin espacio en SPSC_out: cero descartes, cero pops, cero doble conteo.
    let consumed_before = rig.pipeline.frames_consumed_total();
    for _ in 0..5 {
        assert_eq!(
            rig.pipeline.process_block(),
            ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForOutputSpace
            )
        );
        assert_eq!(rig.pipeline.frames_consumed_total(), consumed_before);
        assert_eq!(rig.pipeline.discontinuity_events_total(), 0);
        assert_eq!(rig.pipeline.frames_discarded_total(), 0);
    }

    // Liberar espacio suficiente en SPSC_out -> se cierra exactamente una vez.
    let mut drain = vec![0.0_f32; 192 * 2];
    assert_eq!(rig.out_cons.pop_frames_exact(&mut drain), Ok(192));

    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames,
            emitted_fade_frames,
            new_input_epoch,
            new_output_epoch,
            published_output_boundary,
        } => {
            assert_eq!(discarded_frames, 10);
            assert_eq!(emitted_fade_frames, fade);
            assert_eq!(new_input_epoch, 2);
            assert_eq!(new_output_epoch, 1);
            assert!(published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled, obtenido {other:?}"),
    }
    assert_eq!(rig.pipeline.discontinuity_events_total(), 2);
    assert_eq!(rig.pipeline.discontinuity_resets_total(), 1);
    assert_conservation(&rig);
}

#[test]
fn multiple_discontinuities_during_rebuffering_do_not_emit_empty_output_boundaries() {
    let mut rig = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    let input = gen_sine_interleaved(48_000, 2, 2048, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 2048);

    // Arrancar en Running.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));

    // Discontinuidad #1 (desde Running): publica frontera de salida epoch 1 y pasa a Rebuffering.
    let f1 = rig.pipeline.frames_consumed_total();
    rig.in_markers
        .push(SegmentBoundary::new(f1, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityHandled {
            new_output_epoch: 1,
            published_output_boundary: true,
            ..
        }
    ));
    assert_eq!(rig.pipeline.state(), PipelineState::Rebuffering);

    // Discontinuidades #2 y #3 durante Rebuffering (tramos mas cortos que prefill=512).
    let f2 = f1 + 100;
    let f3 = f2 + 120;
    rig.in_markers
        .push(SegmentBoundary::new(f2, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    rig.in_markers
        .push(SegmentBoundary::new(f3, 3, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames,
            emitted_fade_frames,
            new_input_epoch,
            new_output_epoch,
            published_output_boundary,
        } => {
            assert_eq!(discarded_frames, 100);
            assert_eq!(emitted_fade_frames, 0);
            assert_eq!(new_input_epoch, 2);
            assert_eq!(new_output_epoch, 1);
            assert!(!published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled #2, obtenido {other:?}"),
    }
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames,
            emitted_fade_frames,
            new_input_epoch,
            new_output_epoch,
            published_output_boundary,
        } => {
            assert_eq!(discarded_frames, 120);
            assert_eq!(emitted_fade_frames, 0);
            assert_eq!(new_input_epoch, 3);
            assert_eq!(new_output_epoch, 1);
            assert!(!published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled #3, obtenido {other:?}"),
    }

    assert_eq!(rig.pipeline.input_epoch(), 3);
    assert_eq!(rig.pipeline.output_epoch(), 1);
    assert_eq!(rig.pipeline.discontinuity_events_total(), 3);
    assert_eq!(rig.pipeline.discontinuity_resets_total(), 1);
    assert_eq!(rig.out_markers.available(), 1);
    assert_conservation(&rig);
}

#[test]
fn discontinuity_during_initial_tail_fill_and_prefilling_full_output_emit_no_empty_boundary() {
    // fade_frames (128) > output_chunk_frames (64): el primer bloque llena tail_buf sin emitir.
    let mut rig = build_rig(RigConfig {
        sr_in: 48_000,
        sr_out: 48_000,
        channels: 2,
        output_chunk_frames: 64,
        prefill_frames: 256,
        fade_frames: 128,
        in_cap: 2048,
        out_cap: 256,
        out_marker_cap: 1,
        dsp_params: unity_dsp_params(false),
    });
    let input = gen_sine_interleaved(48_000, 2, 1024, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 1024);

    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed {
            consumed_frames: rig.pipeline.frames_consumed_total() as usize,
            emitted_frames: 0,
        }
    );
    assert_eq!(rig.pipeline.tail_len(), 64);
    assert_eq!(rig.pipeline.frames_written_out_total(), 0);

    let f1 = rig.pipeline.frames_consumed_total();
    rig.in_markers
        .push(SegmentBoundary::new(f1, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            emitted_fade_frames,
            published_output_boundary,
            new_output_epoch,
            ..
        } => {
            assert_eq!(emitted_fade_frames, 0);
            assert!(!published_output_boundary);
            assert_eq!(new_output_epoch, 0);
        }
        other => panic!("esperado DiscontinuityHandled sin salida, obtenido {other:?}"),
    }
    assert_eq!(rig.pipeline.tail_len(), 0);
    // Hubo un reset efectivo porque ASRC/DSP ya habian procesado 1 bloque hacia `tail_buf`,
    // pero cero fade-out y cero frontera vacia en salida.
    assert_eq!(rig.pipeline.discontinuity_resets_total(), 1);
    assert_eq!(rig.pipeline.state(), PipelineState::Rebuffering);
    assert!(rig.out_markers.is_empty());
    assert_conservation(&rig);
}

#[test]
fn added_fade_latency_is_fixed_and_exact_with_impulse() {
    let fade = DEFAULT_DISCONTINUITY_FADE_FRAMES;
    let mut no_fade_rig = default_rig(48_000, 48_000, 2, 256, 512, 0);
    let mut fade_rig = default_rig(48_000, 48_000, 2, 256, 512, fade);

    let mut imp = vec![0.0_f32; 2048 * 2];
    imp[300 * 2] = 0.9;
    imp[300 * 2 + 1] = 0.9;
    assert_eq!(no_fade_rig.in_prod.push_frames(&imp), 2048);
    assert_eq!(fade_rig.in_prod.push_frames(&imp), 2048);

    let mut n_no_fade = 0_usize;
    let mut n_fade = 0_usize;
    for _ in 0..5 {
        if let ProcessBlockOutcome::Processed { emitted_frames, .. } =
            no_fade_rig.pipeline.process_block()
        {
            n_no_fade += emitted_frames;
        }
        if let ProcessBlockOutcome::Processed { emitted_frames, .. } =
            fade_rig.pipeline.process_block()
        {
            n_fade += emitted_frames;
        }
    }

    // `tail_buf` retiene exactamente `fade_frames` frames reales respecto al mismo numero de bloques
    // sin introducir ceros artificiales ni distorsionar el indice de muestra de la epoca.
    assert_eq!(n_no_fade - n_fade, fade);
    assert_eq!(fade_rig.pipeline.tail_len(), fade);
    assert_eq!(fade_rig.pipeline.added_fade_latency_frames(), fade);

    let mut out0 = vec![0.0_f32; n_no_fade * 2];
    let mut out1 = vec![0.0_f32; n_fade * 2];
    assert_eq!(
        no_fade_rig.out_cons.pop_frames_exact(&mut out0),
        Ok(n_no_fade)
    );
    assert_eq!(fade_rig.out_cons.pop_frames_exact(&mut out1), Ok(n_fade));

    // Las muestras ya liberadas coinciden exactamente y el impulso conserva su posicion.
    for i in 0..n_fade * 2 {
        assert_eq!(out0[i].to_bits(), out1[i].to_bits());
    }
    let peak0 = (0..n_no_fade)
        .max_by(|&a, &b| out0[a * 2].abs().partial_cmp(&out0[b * 2].abs()).unwrap())
        .unwrap();
    let peak1 = (0..n_fade)
        .max_by(|&a, &b| out1[a * 2].abs().partial_cmp(&out1[b * 2].abs()).unwrap())
        .unwrap();
    assert_eq!(peak0, peak1);
    assert_conservation(&no_fade_rig);
    assert_conservation(&fade_rig);
}

#[test]
fn marker_overrun_index_overflow_fail_closed_and_rebuild_succeeds() {
    // 1. Marker overrun.
    let mut rig1 = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    rig1.capture_tel.record_marker_overrun();
    assert_eq!(
        rig1.pipeline.process_block(),
        ProcessBlockOutcome::Faulted(PipelineErrorCode::InputMarkerOverrun)
    );
    assert_eq!(rig1.pipeline.state(), PipelineState::Faulted);
    assert_eq!(rig1.tel_reader.state(), PipelineState::Faulted);
    assert_eq!(
        rig1.tel_reader.last_error_code(),
        PipelineErrorCode::InputMarkerOverrun
    );
    // Permanece en Faulted en llamadas posteriores.
    assert_eq!(
        rig1.pipeline.process_block(),
        ProcessBlockOutcome::Faulted(PipelineErrorCode::InputMarkerOverrun)
    );

    // 2. Index overflow.
    let mut rig2 = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    rig2.capture_tel.record_index_overflow();
    assert_eq!(
        rig2.pipeline.process_block(),
        ProcessBlockOutcome::Faulted(PipelineErrorCode::IndexOverflow)
    );
    assert_eq!(rig2.tel_reader.state(), PipelineState::Faulted);
    assert_eq!(
        rig2.tel_reader.last_error_code(),
        PipelineErrorCode::IndexOverflow
    );

    // 3. Reconstruccion coordinada (nueva instancia + nuevos canales + nueva telemetria).
    let mut rebuilt = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    let input = gen_sine_interleaved(48_000, 2, 1024, 0, 440.0, 0.4);
    assert_eq!(rebuilt.in_prod.push_frames(&input), 1024);
    assert!(matches!(
        rebuilt.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    assert_eq!(rebuilt.pipeline.state(), PipelineState::Running);
    // La instancia antigua sigue en Faulted.
    assert_eq!(rig1.tel_reader.state(), PipelineState::Faulted);
    assert_conservation(&rebuilt);
}

#[test]
fn discontinuity_pending_blocked_by_full_output_marker_queue() {
    let fade = DEFAULT_DISCONTINUITY_FADE_FRAMES;
    let mut rig = build_rig(RigConfig {
        sr_in: 48_000,
        sr_out: 48_000,
        channels: 2,
        output_chunk_frames: 256,
        prefill_frames: 512,
        fade_frames: fade,
        in_cap: 4096,
        out_cap: 4096,
        out_marker_cap: 1,
        dsp_params: unity_dsp_params(false),
    });
    let input = gen_sine_interleaved(48_000, 2, 3072, 0, 440.0, 0.4);
    assert_eq!(rig.in_prod.push_frames(&input), 3072);

    // Emitir bloque en epoca 0.
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));

    // Discontinuidad #1 llena el unico slot de `SPSC_out_markers`.
    let f1 = rig.pipeline.frames_consumed_total();
    rig.in_markers
        .push(SegmentBoundary::new(f1, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityHandled {
            new_output_epoch: 1,
            published_output_boundary: true,
            ..
        }
    ));
    assert_eq!(rig.out_markers.available(), 1);

    // Emitir audio en epoca 1 (hay amplio espacio en `SPSC_out`, pero `SPSC_out_markers` sigue lleno).
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Processed { .. }
    ));
    let mut drain = vec![0.0_f32; rig.out_cons.available_frames() * 2];
    let _ = rig.out_cons.pop_frames_exact(&mut drain).unwrap();
    assert!(rig.out_producer_free_approx() >= fade);

    let f2 = rig.pipeline.frames_consumed_total() + 12;
    rig.in_markers
        .push(SegmentBoundary::new(f2, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();

    let consumed_before = rig.pipeline.frames_consumed_total();
    let written_before = rig.pipeline.frames_written_out_total();
    for _ in 0..5 {
        assert_eq!(
            rig.pipeline.process_block(),
            ProcessBlockOutcome::DiscontinuityPending(
                DiscontinuityWaitReason::WaitingForOutputMarkerSlot
            )
        );
        assert_eq!(rig.pipeline.state(), PipelineState::DiscontinuityPending);
        assert_eq!(rig.tel_reader.state(), PipelineState::DiscontinuityPending);
        assert_eq!(rig.pipeline.frames_consumed_total(), consumed_before);
        assert_eq!(rig.pipeline.frames_written_out_total(), written_before);
        assert_eq!(rig.pipeline.discontinuity_events_total(), 1);
        assert_eq!(rig.pipeline.frames_discarded_total(), 0);
    }

    // Al consumir #1 de `SPSC_out_markers`, #2 se completa exactamente una vez.
    assert_eq!(rig.out_markers.pop().unwrap().epoch, 1);
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames,
            new_input_epoch,
            new_output_epoch,
            emitted_fade_frames,
            published_output_boundary,
        } => {
            assert_eq!(discarded_frames, 12);
            assert_eq!(new_input_epoch, 2);
            assert_eq!(new_output_epoch, 2);
            assert_eq!(emitted_fade_frames, fade);
            assert!(published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled #2, obtenido {other:?}"),
    }
    assert_eq!(rig.out_markers.pop().unwrap().epoch, 2);
    assert_eq!(rig.pipeline.discontinuity_events_total(), 2);
    assert_conservation(&rig);
}

#[test]
fn chunks_smaller_than_fade_reach_steady_state_and_finish_fade_in_at_one() {
    let chunk = 64_usize;
    let fade = 128_usize;
    let mut rig = default_rig(48_000, 48_000, 2, chunk, 256, fade);
    let mut ref_rig = default_rig(48_000, 48_000, 2, chunk, 256, 0);

    let input = gen_sine_interleaved(48_000, 2, 2048, 0, 500.0, 0.45);
    assert_eq!(rig.in_prod.push_frames(&input), 2048);
    assert_eq!(ref_rig.in_prod.push_frames(&input), 2048);

    let expected_emitted = [0_usize, 0, 64, 64, 64];
    let expected_tail = [64_usize, 128, 128, 128, 128];
    let mut total_emitted = 0_usize;
    for (idx, (&exp_emit, &exp_tail)) in expected_emitted
        .iter()
        .zip(expected_tail.iter())
        .enumerate()
    {
        match rig.pipeline.process_block() {
            ProcessBlockOutcome::Processed { emitted_frames, .. } => {
                assert_eq!(emitted_frames, exp_emit, "bloque {idx}");
                total_emitted += emitted_frames;
            }
            other => panic!("bloque {idx}: esperado Processed, obtenido {other:?}"),
        }
        assert_eq!(rig.pipeline.tail_len(), exp_tail, "tail en bloque {idx}");
        assert!(matches!(
            ref_rig.pipeline.process_block(),
            ProcessBlockOutcome::Processed {
                emitted_frames: 64,
                ..
            }
        ));
    }

    assert_eq!(total_emitted, 192);
    let mut out_fade = vec![0.0_f32; total_emitted * 2];
    let mut out_ref = vec![0.0_f32; total_emitted * 2];
    assert_eq!(
        rig.out_cons.pop_frames_exact(&mut out_fade),
        Ok(total_emitted)
    );
    assert_eq!(
        ref_rig.out_cons.pop_frames_exact(&mut out_ref),
        Ok(total_emitted)
    );
    for i in 0..total_emitted * 2 {
        assert_eq!(out_fade[i].to_bits(), out_ref[i].to_bits());
    }

    // Discontinuidad seguida de epoca constante para verificar fade-in llegando a 1.0 exacto.
    let cut = rig.pipeline.frames_consumed_total();
    rig.in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert!(matches!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityHandled {
            emitted_fade_frames: 128,
            published_output_boundary: true,
            ..
        }
    ));
    let mut fade_tail = vec![0.0_f32; fade * 2];
    assert_eq!(rig.out_cons.pop_frames_exact(&mut fade_tail), Ok(fade));
    let _ = rig.out_markers.pop().unwrap();

    // Epoca nueva: comparar contra una referencia sin fade-in alimentada con exactamente
    // los mismos frames restantes en `SPSC_in` (para que la ocupacion/PI y la senal sean
    // identicas) y verificar ganancia exactamente 1.0 en el frame `fade - 1`.
    let cut_usize = cut as usize;
    let remaining_old_sine = &input[cut_usize * 2..];
    let mut dc_ref_rig = default_rig(48_000, 48_000, 2, chunk, 256, 0);
    assert_eq!(
        dc_ref_rig.in_prod.push_frames(remaining_old_sine),
        2048 - cut_usize
    );

    // 4 bloques de 64 = 256 procesados, 128 emitidos (justo `fade_frames`).
    let mut new_emitted = 0_usize;
    let mut ref_emitted = 0_usize;
    for _ in 0..4 {
        if let ProcessBlockOutcome::Processed { emitted_frames, .. } = rig.pipeline.process_block()
        {
            new_emitted += emitted_frames;
        }
        if let ProcessBlockOutcome::Processed { emitted_frames, .. } =
            dc_ref_rig.pipeline.process_block()
        {
            ref_emitted += emitted_frames;
        }
    }
    assert_eq!(new_emitted, fade);
    let mut fi = vec![0.0_f32; fade * 2];
    let mut ref_dc = vec![0.0_f32; ref_emitted * 2];
    assert_eq!(rig.out_cons.pop_frames_exact(&mut fi), Ok(fade));
    assert_eq!(
        dc_ref_rig.out_cons.pop_frames_exact(&mut ref_dc),
        Ok(ref_emitted)
    );
    // Inicio cerca de cero y final con ganancia exacta 1.0 respecto a la referencia sin fade-in.
    assert!(fi[0].abs() < 0.01 && fi[1].abs() < 0.01);
    assert_eq!(
        fi[(fade - 1) * 2].to_bits(),
        ref_dc[(fade - 1) * 2].to_bits()
    );
    assert_eq!(
        fi[(fade - 1) * 2 + 1].to_bits(),
        ref_dc[(fade - 1) * 2 + 1].to_bits()
    );
    assert_conservation(&rig);
}

#[test]
fn empty_epoch_discontinuity_sets_discontinuity_pending_and_epoch_regression_faults() {
    // 1. `c1_available < delta` en Prefilling debe mantener estado coherente `DiscontinuityPending`.
    let mut rig = default_rig(
        48_000,
        48_000,
        2,
        256,
        512,
        DEFAULT_DISCONTINUITY_FADE_FRAMES,
    );
    rig.in_markers
        .push(SegmentBoundary::new(100, 2, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::DiscontinuityPending(DiscontinuityWaitReason::WaitingForInput)
    );
    assert_eq!(rig.pipeline.state(), PipelineState::DiscontinuityPending);
    assert_eq!(rig.tel_reader.state(), PipelineState::DiscontinuityPending);
    assert_eq!(rig.pipeline.discontinuity_events_total(), 0);
    assert_eq!(rig.pipeline.frames_discarded_total(), 0);

    // Al llegar los 100 frames, cierra y vuelve a Prefilling sin frontera de salida vacia.
    let stale = gen_sine_interleaved(48_000, 2, 100, 0, 440.0, 0.3);
    assert_eq!(rig.in_prod.push_frames(&stale), 100);
    match rig.pipeline.process_block() {
        ProcessBlockOutcome::DiscontinuityHandled {
            discarded_frames,
            new_input_epoch,
            published_output_boundary,
            ..
        } => {
            assert_eq!(discarded_frames, 100);
            assert_eq!(new_input_epoch, 2);
            assert!(!published_output_boundary);
        }
        other => panic!("esperado DiscontinuityHandled, obtenido {other:?}"),
    }
    assert_eq!(rig.pipeline.state(), PipelineState::Prefilling);
    assert_eq!(rig.tel_reader.state(), PipelineState::Prefilling);

    // 2. Epoch regresivo (1 < 2) debe fallar cerrado con `InputEpochRegression`.
    rig.in_markers
        .push(SegmentBoundary::new(100, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    assert_eq!(
        rig.pipeline.process_block(),
        ProcessBlockOutcome::Faulted(PipelineErrorCode::InputEpochRegression)
    );
    assert_eq!(rig.pipeline.state(), PipelineState::Faulted);
    assert_eq!(rig.tel_reader.state(), PipelineState::Faulted);
    assert_eq!(
        rig.tel_reader.last_error_code(),
        PipelineErrorCode::InputEpochRegression
    );
    assert!(rig.out_markers.is_empty());
}

#[test]
fn pipeline_constructor_validates_all_error_conditions() {
    let make_parts = |in_ch: usize,
                      out_ch: usize,
                      asrc_ch: usize,
                      dsp_ch: usize,
                      in_cap: usize,
                      out_cap: usize| {
        let (_in_prod, in_cons, _) = audio_ring_buffer(in_cap, in_ch).unwrap();
        let (out_prod, _out_cons, _) = audio_ring_buffer(out_cap, out_ch).unwrap();
        let (_in_m_prod, in_m_cons) = segment_boundary_channel(8).unwrap();
        let (out_m_prod, _out_m_cons) = segment_boundary_channel(8).unwrap();
        let capture_tel = Arc::new(AtomicCaptureTelemetry::new());
        let asrc =
            AdaptiveResampler::new(AsrcConfig::balanced(48_000, 48_000, asrc_ch, 256)).unwrap();
        let drift = ClockDriftController::new(DriftControllerConfig::default());
        let dsp = DspEngine::new_realtime(48_000, dsp_ch, unity_dsp_params(false)).unwrap();
        let (_pw, pr) = dsp_param_triple_buffer(unity_dsp_params(false));
        let (tw, _tr) = processor_telemetry_channel();
        (
            in_cons,
            in_m_cons,
            capture_tel,
            asrc,
            drift,
            dsp,
            pr,
            out_prod,
            out_m_prod,
            tw,
        )
    };

    // InvalidChannels (0 y 17)
    for bad_ch in [0_usize, 17] {
        let p = make_parts(2, 2, 2, 2, 1024, 1024);
        let cfg = ProcessingPipelineConfig::balanced(48_000, 48_000, bad_ch, 256, 512);
        let err = ProcessingPipeline::new(cfg, p.0, p.1, p.2, p.3, p.4, p.5, p.6, p.7, p.8, p.9)
            .err()
            .unwrap();
        assert_eq!(err, PipelineBuildError::InvalidChannels(bad_ch));
    }

    // ChannelMismatch (in_consumer)
    let p = make_parts(1, 2, 2, 2, 1024, 1024);
    let cfg = ProcessingPipelineConfig::balanced(48_000, 48_000, 2, 256, 512);
    assert_eq!(
        ProcessingPipeline::new(cfg, p.0, p.1, p.2, p.3, p.4, p.5, p.6, p.7, p.8, p.9)
            .err()
            .unwrap(),
        PipelineBuildError::ChannelMismatch {
            component: "in_consumer",
            expected: 2,
            actual: 1,
        }
    );

    // OutputBufferTooSmall
    let p = make_parts(2, 2, 2, 2, 1024, 128);
    let cfg = ProcessingPipelineConfig::balanced(48_000, 48_000, 2, 256, 512);
    assert_eq!(
        ProcessingPipeline::new(cfg, p.0, p.1, p.2, p.3, p.4, p.5, p.6, p.7, p.8, p.9)
            .err()
            .unwrap(),
        PipelineBuildError::OutputBufferTooSmall {
            actual: 128,
            min_required: 256,
        }
    );

    // InvalidPrefillFrames (0 y > in_cap)
    for bad_prefill in [0_usize, 2048] {
        let p = make_parts(2, 2, 2, 2, 1024, 1024);
        let cfg = ProcessingPipelineConfig::balanced(48_000, 48_000, 2, 256, bad_prefill);
        assert_eq!(
            ProcessingPipeline::new(cfg, p.0, p.1, p.2, p.3, p.4, p.5, p.6, p.7, p.8, p.9)
                .err()
                .unwrap(),
            PipelineBuildError::InvalidPrefillFrames {
                prefill: bad_prefill,
                in_cap: 1024,
            }
        );
    }

    // OutputMarkerQueueTooSmall: `segment_boundary_channel(0)` impide construir un productor de
    // capacidad 0 via API publica; la guarda en `ProcessingPipeline::new` es defensa adicional.
    assert!(segment_boundary_channel(0).is_none());
}

impl TestRig {
    fn out_producer_free_approx(&self) -> usize {
        self.out_cons
            .capacity_frames()
            .saturating_sub(self.out_cons.available_frames())
    }
}
