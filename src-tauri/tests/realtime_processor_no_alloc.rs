//! Prueba aislada de cero asignaciones dinamicas para `ProcessingPipeline` (6D-2 / Fase 2 / Paso 4).
//!
//! Se compila como un ejecutable de integracion independiente para que ningun otro test
//! comparta su `#[global_allocator]`. Todas las mediciones se realizan en un unico `#[test]`
//! secuencial con doble compuerta:
//! - Bandera atomica global (`COUNTING_ENABLED: AtomicBool`).
//! - Bandera local de hilo pre-inicializada (`COUNT_THIS_THREAD: Cell<bool>`).
//!
//! De este modo se excluyen inicializacion, hilos auxiliares del arnes de pruebas,
//! `assert!`, logging y diagnosticos.

use artisdash_app_lib::realtime::buffer::audio_ring_buffer;
use artisdash_app_lib::realtime::capture::AtomicCaptureTelemetry;
use artisdash_app_lib::realtime::drift::{ClockDriftController, DriftControllerConfig};
use artisdash_app_lib::realtime::processor::{
    dsp_param_triple_buffer, processor_telemetry_channel, ProcessBlockOutcome, ProcessingPipeline,
    ProcessingPipelineConfig, DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
use artisdash_app_lib::realtime::segment::{
    segment_boundary_channel, BoundaryFlags, SegmentBoundary,
};
use artisdash_app_lib::realtime::{AdaptiveResampler, AsrcConfig};
use artisdash_dsp::{DspEngine, DspParams, EqBandParams, FilterKind, LimiterParams};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::PI;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

struct CountingAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_ZEROED_COUNT: AtomicUsize = AtomicUsize::new(0);
static REALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static DEALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static COUNT_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

#[inline]
fn should_count() -> bool {
    COUNTING_ENABLED.load(Ordering::Relaxed) && COUNT_THIS_THREAD.with(Cell::get)
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_count() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if should_count() {
            ALLOC_ZEROED_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_count() {
            REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if should_count() {
            DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocSnapshot {
    allocs: usize,
    alloc_zeroed: usize,
    reallocs: usize,
    deallocs: usize,
    bytes: usize,
}

impl AllocSnapshot {
    const ZERO: Self = Self {
        allocs: 0,
        alloc_zeroed: 0,
        reallocs: 0,
        deallocs: 0,
        bytes: 0,
    };
}

fn reset_counters() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_ZEROED_COUNT.store(0, Ordering::Relaxed);
    REALLOC_COUNT.store(0, Ordering::Relaxed);
    DEALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn read_counters() -> AllocSnapshot {
    AllocSnapshot {
        allocs: ALLOC_COUNT.load(Ordering::Relaxed),
        alloc_zeroed: ALLOC_ZEROED_COUNT.load(Ordering::Relaxed),
        reallocs: REALLOC_COUNT.load(Ordering::Relaxed),
        deallocs: DEALLOC_COUNT.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
    }
}

#[inline(never)]
fn measure<R>(f: impl FnOnce() -> R) -> (R, AllocSnapshot) {
    // Asegurar inicializacion TLS fuera de la ventana medida.
    COUNT_THIS_THREAD.with(|c| c.set(false));
    reset_counters();
    COUNT_THIS_THREAD.with(|c| c.set(true));
    COUNTING_ENABLED.store(true, Ordering::Release);

    let result = f();

    COUNTING_ENABLED.store(false, Ordering::Release);
    COUNT_THIS_THREAD.with(|c| c.set(false));
    let snap = read_counters();
    (result, snap)
}

fn gen_sine_interleaved(sr: u32, channels: usize, frames: usize, freq_hz: f64) -> Vec<f32> {
    let mut out = vec![0.0_f32; frames * channels];
    for f in 0..frames {
        let s = (0.4 * (2.0 * PI * freq_hz * (f as f64) / f64::from(sr)).sin()) as f32;
        out[f * channels] = s;
        if channels > 1 {
            out[f * channels + 1] = -s;
        }
    }
    out
}

fn base_dsp_params(bypass: bool, limiter_enabled: bool, kind: FilterKind, freq: f32) -> DspParams {
    DspParams {
        bypass,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        smoothing_ms: 5.0,
        eq_bands: [
            EqBandParams {
                enabled: true,
                kind,
                freq_hz: freq,
                gain_db: 3.0,
                q: 1.2,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::Peak,
                freq_hz: 1000.0,
                gain_db: 0.0,
                q: 1.0,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::HighShelf,
                freq_hz: 6000.0,
                gain_db: 0.0,
                q: 0.707,
            },
        ],
        limiter: LimiterParams {
            enabled: limiter_enabled,
            lookahead_ms: 1.5,
            ..LimiterParams::default()
        },
    }
}

#[test]
fn processing_pipeline_performs_zero_allocations_across_realtime_scenarios() {
    // 0. Autoprueba del allocator: confirmar que si contabiliza alloc/alloc_zeroed/realloc/dealloc reales.
    let (_, self_test_snap) = measure(|| {
        let mut v = Vec::<u8>::with_capacity(64);
        v.push(1);
        v.reserve(4096);
        black_box(&v);
        drop(v);

        let zero_layout = Layout::from_size_align(64, 8).unwrap();
        let zero_ptr = unsafe { std::alloc::alloc_zeroed(zero_layout) };
        if !zero_ptr.is_null() {
            black_box(zero_ptr);
            unsafe { std::alloc::dealloc(zero_ptr, zero_layout) };
        }
    });
    assert!(
        self_test_snap.allocs >= 1 && self_test_snap.deallocs >= 1,
        "el CountingAllocator no registro asignaciones reales: {self_test_snap:?}"
    );
    assert!(
        self_test_snap.alloc_zeroed >= 1,
        "el CountingAllocator no registro alloc_zeroed real: {self_test_snap:?}"
    );
    assert!(
        self_test_snap.reallocs >= 1,
        "el CountingAllocator no registro realloc real: {self_test_snap:?}"
    );

    // 1. Inicializacion completa FUERA de toda ventana medida (44.1 -> 48 kHz estereo).
    const SR_IN: u32 = 44_100;
    const SR_OUT: u32 = 48_000;
    const CH: usize = 2;
    const CHUNK: usize = 256;
    const PREFILL: usize = 512;
    const FADE: usize = DEFAULT_DISCONTINUITY_FADE_FRAMES;
    const BLOCKS_PER_SCENARIO: usize = 16;

    let (mut in_prod, in_cons, _) = audio_ring_buffer(32_768, CH).unwrap();
    let (out_prod, mut out_cons, _) = audio_ring_buffer(16_384, CH).unwrap();
    let (mut in_markers, in_marker_cons) = segment_boundary_channel(32).unwrap();
    let (out_marker_prod, mut out_markers) = segment_boundary_channel(32).unwrap();
    let capture_tel = Arc::new(AtomicCaptureTelemetry::new());

    let initial_params = base_dsp_params(false, true, FilterKind::Peak, 800.0);
    let asrc = AdaptiveResampler::new(AsrcConfig::balanced(SR_IN, SR_OUT, CH, CHUNK)).unwrap();
    let drift = ClockDriftController::new(DriftControllerConfig::default());
    let dsp = DspEngine::new_realtime(SR_OUT, CH, initial_params).unwrap();
    let (mut param_writer, param_reader) = dsp_param_triple_buffer(initial_params);
    let (tel_writer, tel_reader) = processor_telemetry_channel();

    let cfg = ProcessingPipelineConfig::balanced(SR_IN, SR_OUT, CH, CHUNK, PREFILL);
    let mut pipeline = ProcessingPipeline::new(
        cfg,
        in_cons,
        in_marker_cons,
        capture_tel,
        asrc,
        drift,
        dsp,
        param_reader,
        out_prod,
        out_marker_prod,
        tel_writer,
    )
    .unwrap();

    let input_audio = gen_sine_interleaved(SR_IN, CH, 24_576, 440.0);
    assert_eq!(in_prod.push_frames(&input_audio), 24_576);
    let mut drain_buf = vec![0.0_f32; CHUNK * CH];

    // Pre-construir los 4 perfiles de parametros en stack para actualizar Triple Buffer.
    let param_profiles = [
        base_dsp_params(false, true, FilterKind::Peak, 1200.0),
        base_dsp_params(false, true, FilterKind::LowPass, 2200.0),
        base_dsp_params(false, false, FilterKind::HighPass, 600.0),
        base_dsp_params(true, true, FilterKind::Peak, 800.0),
    ];

    // 2. Calentamiento fuera de medicion (evita falsos positivos por inicializacion diferida).
    for _ in 0..2 {
        match pipeline.process_block() {
            ProcessBlockOutcome::Processed { emitted_frames, .. } => {
                if emitted_frames > 0 {
                    let n = emitted_frames * CH;
                    assert_eq!(
                        out_cons.pop_frames_exact(&mut drain_buf[..n]),
                        Ok(emitted_frames)
                    );
                }
            }
            other => panic!("fallo en warmup: {other:?}"),
        }
    }
    param_writer.publish(&param_profiles[0]);
    let _ = pipeline.process_block();
    let _ = out_cons.pop_frames(&mut drain_buf);
    pipeline.record_block_timing_us(120);

    // Escenario A: Running normal (ASRC 44.1->48 + PI + DSP activo + tail_buf + SPSC).
    let (ok_normal, snap_normal) = measure(|| {
        let mut count = 0_usize;
        for _ in 0..BLOCKS_PER_SCENARIO {
            if let ProcessBlockOutcome::Processed { emitted_frames, .. } = pipeline.process_block()
            {
                count += 1;
                if emitted_frames > 0 {
                    let n = emitted_frames * CH;
                    let _ = out_cons.pop_frames_exact(&mut drain_buf[..n]);
                }
            }
        }
        count
    });
    assert_eq!(ok_normal, BLOCKS_PER_SCENARIO);
    assert_eq!(
        snap_normal,
        AllocSnapshot::ZERO,
        "Running normal asigno memoria: {snap_normal:?}"
    );

    // Escenario B: Running con DSP bypass activo y ASRC activo.
    param_writer.publish(&param_profiles[3]); // bypass = true
    let (ok_bypass, snap_bypass) = measure(|| {
        let mut count = 0_usize;
        for _ in 0..BLOCKS_PER_SCENARIO {
            if let ProcessBlockOutcome::Processed { emitted_frames, .. } = pipeline.process_block()
            {
                count += 1;
                if emitted_frames > 0 {
                    let n = emitted_frames * CH;
                    let _ = out_cons.pop_frames_exact(&mut drain_buf[..n]);
                }
            }
        }
        count
    });
    assert_eq!(ok_bypass, BLOCKS_PER_SCENARIO);
    assert!(tel_reader.is_bypassed());
    assert_eq!(
        snap_bypass,
        AllocSnapshot::ZERO,
        "Bypass DSP con ASRC activo asigno memoria: {snap_bypass:?}"
    );

    // Escenario C: Actualizaciones en cada bloque via Triple Buffer (incluye crossfade FilterKind).
    let (ok_params, snap_params) = measure(|| {
        let mut count = 0_usize;
        for i in 0..BLOCKS_PER_SCENARIO {
            param_writer.publish(&param_profiles[i % param_profiles.len()]);
            if let ProcessBlockOutcome::Processed { emitted_frames, .. } = pipeline.process_block()
            {
                count += 1;
                if emitted_frames > 0 {
                    let n = emitted_frames * CH;
                    let _ = out_cons.pop_frames_exact(&mut drain_buf[..n]);
                }
            }
        }
        count
    });
    assert_eq!(ok_params, BLOCKS_PER_SCENARIO);
    assert_eq!(
        snap_params,
        AllocSnapshot::ZERO,
        "Actualizaciones por Triple Buffer asignaron memoria: {snap_params:?}"
    );

    // Escenario D: Discontinuidad completa (fade-out real, frontera de salida, reset ASRC/PI/DSP,
    // Rebuffering y reanudacion en Running con fade-in).
    let cut = pipeline.frames_consumed_total() + 24;
    in_markers
        .push(SegmentBoundary::new(cut, 1, BoundaryFlags::DISCONTINUITY))
        .unwrap();
    let ((handled, resumed, fade_emitted), snap_disc) = measure(|| {
        let mut handled_count = 0_usize;
        let mut resumed_count = 0_usize;
        let mut fade_count = 0_usize;
        for _ in 0..6 {
            match pipeline.process_block() {
                ProcessBlockOutcome::DiscontinuityHandled {
                    emitted_fade_frames,
                    published_output_boundary,
                    ..
                } => {
                    if published_output_boundary {
                        handled_count += 1;
                        fade_count += emitted_fade_frames;
                    }
                    let _ = out_markers.pop();
                    if emitted_fade_frames > 0 {
                        let n = emitted_fade_frames * CH;
                        let _ = out_cons.pop_frames_exact(&mut drain_buf[..n]);
                    }
                }
                ProcessBlockOutcome::Processed { emitted_frames, .. } => {
                    resumed_count += 1;
                    if emitted_frames > 0 {
                        let n = emitted_frames * CH;
                        let _ = out_cons.pop_frames_exact(&mut drain_buf[..n]);
                    }
                }
                _ => {}
            }
        }
        (handled_count, resumed_count, fade_count)
    });
    assert_eq!(handled, 1);
    assert_eq!(fade_emitted, FADE);
    assert_eq!(resumed, 5);
    assert_eq!(
        snap_disc,
        AllocSnapshot::ZERO,
        "Ruta de discontinuidad/reset/fade asigno memoria: {snap_disc:?}"
    );

    // Confirmar telemetria y ausencia de errores al cerrar.
    let final_snap = tel_reader.snapshot();
    assert_eq!(final_snap.errors, 0);
    assert_eq!(final_snap.discontinuity_events, 1);
    assert_eq!(final_snap.discontinuity_resets, 1);
    assert_eq!(final_snap.output_epoch, 1);
}
