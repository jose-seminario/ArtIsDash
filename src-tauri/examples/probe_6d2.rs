//! Sonda real de hardware Windows 11 Release MSVC para el Paso 8 de 6D-2:
//! `WASAPI Capture -> SPSC_in -> SegmentBoundaries -> ASRC -> PI -> DSP -> tail_buf -> SPSC_out`.
//!
//! - Solo APIs oficiales WASAPI/Core Audio (sin hooks, sin drivers, sin Process Loopback).
//! - Sin WASAPI Render, sin reproduccion y sin escritura de audio a disco.
//! - Mide metricas reales y distingue explicitamente estimaciones de latencia.
//!
//! Uso:
//! ```powershell
//! cargo run --release --target x86_64-pc-windows-msvc --example probe_6d2 -- --list
//! cargo run --release --target x86_64-pc-windows-msvc --example probe_6d2 -- --duration 60 --mode loopback
//! cargo run --release --target x86_64-pc-windows-msvc --example probe_6d2 -- --duration 60 --mode physical --endpoint "Realtek"
//! ```

use artisdash_app_lib::realtime::capture::{CaptureConfig, CaptureMode};
use artisdash_app_lib::realtime::devices::{
    DefaultRole, DeviceService, DeviceState, DiscoveredEndpoint, FieldSource,
};
use artisdash_app_lib::realtime::session::{RealtimeCapturePipelineSession, RealtimeSessionConfig};
use artisdash_app_lib::realtime::EndpointDirection;
use artisdash_dsp::{DspParams, LimiterParams};
use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct Args {
    list_only: bool,
    duration_secs: u64,
    mode: CaptureMode,
    endpoint_filter: Option<String>,
    out_rate: Option<u32>,
    chunk_frames: usize,
    prefill_frames: usize,
    bypass_dsp: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            list_only: false,
            duration_secs: 60,
            mode: CaptureMode::EndpointLoopback,
            endpoint_filter: None,
            out_rate: None,
            chunk_frames: 256,
            prefill_frames: 2_048,
            bypass_dsp: false,
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--list" => args.list_only = true,
            "--bypass" => args.bypass_dsp = true,
            "--duration" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --duration".to_string())?;
                args.duration_secs = v
                    .parse::<u64>()
                    .map_err(|_| format!("--duration invalido: {v}"))?;
            }
            "--mode" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --mode".to_string())?;
                args.mode = match v.to_ascii_lowercase().as_str() {
                    "loopback" | "render" => CaptureMode::EndpointLoopback,
                    "physical" | "input" | "capture" => CaptureMode::PhysicalInput,
                    _ => return Err(format!("--mode invalido: {v} (use loopback|physical)")),
                };
            }
            "--endpoint" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --endpoint".to_string())?;
                args.endpoint_filter = Some(v);
            }
            "--out-rate" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --out-rate".to_string())?;
                args.out_rate = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("--out-rate invalido: {v}"))?,
                );
            }
            "--chunk" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --chunk".to_string())?;
                args.chunk_frames = v
                    .parse::<usize>()
                    .map_err(|_| format!("--chunk invalido: {v}"))?;
            }
            "--prefill" => {
                let v = it
                    .next()
                    .ok_or_else(|| "falta valor para --prefill".to_string())?;
                args.prefill_frames = v
                    .parse::<usize>()
                    .map_err(|_| format!("--prefill invalido: {v}"))?;
            }
            other => return Err(format!("flag desconocido: {other}")),
        }
    }
    Ok(args)
}

fn select_endpoint(
    endpoints: &[DiscoveredEndpoint],
    mode: CaptureMode,
    filter: Option<&str>,
) -> Option<DiscoveredEndpoint> {
    let dir = match mode {
        CaptureMode::EndpointLoopback => EndpointDirection::Render,
        CaptureMode::PhysicalInput => EndpointDirection::Capture,
    };
    let candidates: Vec<&DiscoveredEndpoint> = endpoints
        .iter()
        .filter(|ep| {
            ep.direction == dir
                && ep.state == DeviceState::Active
                && ep.mix_format_source == FieldSource::DirectApi
                && ep.mix_format.is_some()
        })
        .collect();

    if let Some(needle) = filter {
        let lower = needle.to_ascii_lowercase();
        if let Some(ep) = candidates
            .iter()
            .find(|ep| ep.id.to_ascii_lowercase() == lower || ep.id.contains(needle))
        {
            return Some((*ep).clone());
        }
        return candidates
            .iter()
            .find(|ep| ep.name.to_ascii_lowercase().contains(&lower))
            .map(|ep| (*ep).clone());
    }

    candidates
        .iter()
        .find(|ep| ep.default_roles.contains(&DefaultRole::Console))
        .or_else(|| {
            candidates
                .iter()
                .find(|ep| ep.default_roles.contains(&DefaultRole::Multimedia))
        })
        .or_else(|| candidates.first())
        .map(|ep| (*ep).clone())
}

#[cfg(windows)]
fn process_cpu_time_us() -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: consulta de solo lectura sobre el proceso actual con punteros validos.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_err() {
        return None;
    }
    let to_u64 =
        |ft: FILETIME| ((u64::from(ft.dwHighDateTime)) << 32) | u64::from(ft.dwLowDateTime);
    // FILETIME esta en unidades de 100 ns -> dividir entre 10 para microsegundos.
    Some(to_u64(kernel).saturating_add(to_u64(user)) / 10)
}

#[cfg(not(windows))]
fn process_cpu_time_us() -> Option<u64> {
    None
}

struct ConsumerStats {
    frames_consumed: u64,
    boundaries_received: u64,
    nonzero_samples: u64,
    non_finite_samples: u64,
    peak_abs: f32,
    sum_sq: f64,
    total_samples: u64,
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Error de argumentos: {e}");
            std::process::exit(2);
        }
    };

    let mut device_service = DeviceService::start();
    let mut endpoints = Vec::new();
    let enum_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < enum_deadline {
        if let Ok(list) = device_service.endpoints() {
            if !list.is_empty() {
                endpoints = list;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    if args.list_only {
        println!(
            "=== Endpoints WASAPI descubiertos ({}) ===",
            endpoints.len()
        );
        for ep in &endpoints {
            let fmt = ep
                .mix_format
                .as_ref()
                .map(|m| {
                    format!(
                        "{} Hz / {} ch / {:?}",
                        m.sample_rate, m.channels, m.sample_format
                    )
                })
                .unwrap_or_else(|| "sin formato".to_string());
            println!(
                "- [{:?}] [{:?}] {} | id={} | {} | roles={:?}",
                ep.direction, ep.state, ep.name, ep.id, fmt, ep.default_roles
            );
        }
        device_service.shutdown();
        return;
    }

    let endpoint = match select_endpoint(&endpoints, args.mode, args.endpoint_filter.as_deref()) {
        Some(ep) => ep,
        None => {
            eprintln!(
                "No se encontro un endpoint activo compatible para mode={:?} filter={:?}",
                args.mode, args.endpoint_filter
            );
            device_service.shutdown();
            std::process::exit(1);
        }
    };
    let mix = endpoint
        .mix_format
        .as_ref()
        .expect("endpoint seleccionado tiene mix_format");

    let sr_in = mix.sample_rate;
    let sr_out = args.out_rate.unwrap_or(sr_in);
    let ch = mix.channels;
    let capture_cfg = match args.mode {
        CaptureMode::EndpointLoopback => CaptureConfig::loopback(endpoint.id.clone()),
        CaptureMode::PhysicalInput => CaptureConfig::physical_input(endpoint.id.clone()),
    };
    let dsp_params = DspParams {
        bypass: args.bypass_dsp,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        limiter: LimiterParams {
            enabled: !args.bypass_dsp,
            lookahead_ms: 1.5,
            ceiling_db: -1.0,
            ..LimiterParams::default()
        },
        ..DspParams::default()
    };

    let mut session_cfg =
        RealtimeSessionConfig::balanced(capture_cfg, sr_in, sr_out, ch, dsp_params);
    session_cfg.output_chunk_frames = args.chunk_frames;
    session_cfg.prefill_frames = args.prefill_frames;
    session_cfg.block_budget_us = ((args.chunk_frames as u64) * 1_000_000) / u64::from(sr_out);

    let supervisor_signal = device_service.notification_signal();

    println!("=== ArtIsDash 6D-2 / Paso 8 — Sonda Hardware WASAPI + RealtimeProcessorEngine ===");
    println!("Endpoint: {} ({})", endpoint.name, endpoint.id);
    println!("Modo: {:?}", args.mode);
    println!(
        "Formato mix (DirectApi): {} Hz | {} ch | {:?} | {} bits",
        mix.sample_rate, mix.channels, mix.sample_format, mix.bits_per_sample
    );
    println!(
        "Pipeline: in={} Hz -> out={} Hz | chunk={} | prefill={} | fade={} | dsp_bypass={}",
        sr_in,
        sr_out,
        args.chunk_frames,
        args.prefill_frames,
        session_cfg.fade_frames,
        args.bypass_dsp
    );
    println!("Duracion objetivo: {} s", args.duration_secs);
    println!("Seguridad: sin render, sin reproduccion, sin escritura a disco.");
    println!();

    let cpu_before_us = process_cpu_time_us();
    let wall_start = Instant::now();
    let (mut session, mut output) =
        match RealtimeCapturePipelineSession::start(session_cfg, Some(supervisor_signal)) {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("Error iniciando sesion realtime: {e}");
                device_service.shutdown();
                std::process::exit(1);
            }
        };

    // Hilo consumidor activo de `SPSC_out` (solo en memoria, sin disco ni render).
    let stop_consumer = Arc::new(AtomicBool::new(false));
    let cons_stop = Arc::clone(&stop_consumer);
    let consumer_handle = thread::Builder::new()
        .name("artisdash-probe-consumer".to_string())
        .spawn(move || {
            let max_chunk = 1_024usize;
            let mut scratch = vec![0.0_f32; max_chunk * ch];
            let mut stats = ConsumerStats {
                frames_consumed: 0,
                boundaries_received: 0,
                nonzero_samples: 0,
                non_finite_samples: 0,
                peak_abs: 0.0,
                sum_sq: 0.0,
                total_samples: 0,
            };

            loop {
                let mut progressed = false;
                while output.pop_boundary().is_some() {
                    stats.boundaries_received += 1;
                    progressed = true;
                }
                let avail = output.available_frames().min(max_chunk);
                if avail > 0 {
                    let n_samples = avail * ch;
                    if let Ok(read) = output.pop_frames_exact(&mut scratch[..n_samples]) {
                        stats.frames_consumed += read as u64;
                        for &s in &scratch[..read * ch] {
                            stats.total_samples += 1;
                            if !s.is_finite() {
                                stats.non_finite_samples += 1;
                                continue;
                            }
                            let a = s.abs();
                            if a > 0.0 {
                                stats.nonzero_samples += 1;
                            }
                            if a > stats.peak_abs {
                                stats.peak_abs = a;
                            }
                            let sd = f64::from(s);
                            stats.sum_sq += sd * sd;
                        }
                        progressed = true;
                    }
                }
                if !progressed {
                    if cons_stop.load(Ordering::Acquire) && output.available_frames() == 0 {
                        while output.pop_boundary().is_some() {
                            stats.boundaries_received += 1;
                        }
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
            stats
        })
        .expect("spawn consumer");

    let target_duration = Duration::from_secs(args.duration_secs);
    let mut next_heartbeat = Duration::from_secs(10);
    while wall_start.elapsed() < target_duration {
        if !session.is_running() {
            println!(
                "[aviso] sesion termino anticipadamente en {:.2} s (capture={:?}, worker={:?})",
                wall_start.elapsed().as_secs_f64(),
                session.capture_state(),
                session.worker_state()
            );
            break;
        }
        if wall_start.elapsed() >= next_heartbeat {
            let cap = session.capture_telemetry();
            let proc_snap = session.processor_telemetry();
            println!(
                "[{:>4.1}s] cap_frames={} pkts={} disc={} | proc_blocks={} out_frames={} avg_us={:.1} max_us={} pi_ppm={:.2} out_full={}",
                wall_start.elapsed().as_secs_f64(),
                cap.frames_captured,
                cap.packets_received,
                cap.discontinuities,
                proc_snap.blocks_processed,
                proc_snap.frames_produced,
                proc_snap.avg_block_time_us,
                proc_snap.max_block_time_us,
                proc_snap.pi_correction_ppm,
                proc_snap.output_full_events
            );
            next_heartbeat += Duration::from_secs(10);
        }
        thread::sleep(Duration::from_millis(50));
    }

    let report = session.stop();
    stop_consumer.store(true, Ordering::Release);
    let cons_stats = consumer_handle.join().expect("join consumer");
    let wall_elapsed = wall_start.elapsed();
    let cpu_after_us = process_cpu_time_us();
    device_service.shutdown();

    let wall_us = wall_elapsed.as_micros() as f64;
    let cpu_pct = match (cpu_before_us, cpu_after_us) {
        (Some(b), Some(a)) if wall_us > 0.0 => Some((a.saturating_sub(b) as f64) * 100.0 / wall_us),
        _ => None,
    };
    let rms_lin = if cons_stats.total_samples > 0 {
        (cons_stats.sum_sq / (cons_stats.total_samples as f64)).sqrt()
    } else {
        0.0
    };
    let rms_dbfs = if rms_lin > 1e-12 {
        20.0 * rms_lin.log10()
    } else {
        -120.0
    };
    let peak_dbfs = if cons_stats.peak_abs > 1e-12 {
        20.0 * f64::from(cons_stats.peak_abs).log10()
    } else {
        -120.0
    };

    println!();
    println!("=== INFORME FINAL (MEDIDO) ===");
    println!(
        "Duracion real medida: {:.3} s ({} ms)",
        wall_elapsed.as_secs_f64(),
        report.session_elapsed_ms
    );
    println!("Estado captura final: {:?}", report.capture.capture_state);
    if let Some(err) = &report.capture.last_error {
        println!("Ultimo error captura: {err}");
    }
    println!(
        "Captura: paquetes={} silent={} frames_capturados={} disc={} boundaries_pub={} marker_overruns={} idx_overruns={} err={} timeouts={}",
        report.capture.packets_received,
        report.capture.silent_packets,
        report.capture.frames_captured,
        report.capture.discontinuities,
        report.capture.boundaries_published,
        report.capture.marker_overruns,
        report.capture.index_overflows,
        report.capture.errors,
        report.capture.timeouts
    );
    println!(
        "SPSC_in: cap={} written={} read={} overruns={} underruns={}",
        report.input_capacity_frames,
        report.input_frames_written,
        report.input_frames_read,
        report.input_overruns,
        report.input_underruns
    );
    println!(
        "Procesador: state={:?} err={:?} blocks={} timed={} avg_us={:.2} last_us={} max_us={} over_budget={} rebuffers={} insuff_in={} out_full_events={} pi_ppm={:.2}",
        report.processor.state,
        report.processor.last_error_code,
        report.processor.blocks_processed,
        report.processor.blocks_timed,
        report.processor.avg_block_time_us,
        report.processor.last_block_time_us,
        report.processor.max_block_time_us,
        report.processor.over_budget_blocks,
        report.processor.rebuffering_events,
        report.processor.insufficient_input_events,
        report.processor.output_full_events,
        report.processor.pi_correction_ppm
    );
    println!(
        "DSP niveles ultimo bloque: in_peak_db={:.2} out_peak_db={:.2} out_tp_db={:.2} gr_last_db={:.2} gr_block_max_db={:.2} clip={} non_finite={}",
        report.processor.in_sample_peak_db,
        report.processor.out_sample_peak_db,
        report.processor.out_true_peak_db,
        report.processor.last_gain_reduction_db,
        report.processor.last_block_max_gain_reduction_db,
        report.processor.clipping_samples,
        report.processor.non_finite_samples
    );
    if let Some(w) = &report.worker_exit {
        println!(
            "WorkerExitSummary: exit_state={:?} truncated_disc={} frames_consumed={} asrc_consumed={} discarded={} frames_written_out={} dsp_emitted={} fade_out={} tail_len_at_exit={} in_avail_at_exit={}",
            w.exit_state,
            w.truncated_discontinuity_at_exit,
            w.frames_consumed_total,
            w.asrc_consumed_total,
            w.frames_discarded_total,
            w.frames_written_out_total,
            w.dsp_emitted_frames_total,
            w.fade_out_frames_total,
            w.tail_len_at_exit,
            w.in_available_frames_at_exit
        );
        println!(
            "Worker waits: wakeups={} timeouts={} blocks={} disc_handled={} output_full_waits={} disc_pending_waits={} (in={}, out_space={}, marker={})",
            w.wakeups_total,
            w.wait_timeouts_total,
            w.blocks_processed_total,
            w.discontinuities_handled_total,
            w.output_full_waits_total,
            w.discontinuity_pending_waits_total,
            w.discontinuity_input_waits_total,
            w.discontinuity_output_space_waits_total,
            w.discontinuity_marker_waits_total
        );
        println!(
            "Epocas: input_epoch={} output_epoch={} disc_events={} disc_resets={} markers_collapsed={}",
            w.input_epoch,
            w.output_epoch,
            w.discontinuity_events_total,
            w.discontinuity_resets_total,
            w.markers_collapsed_total
        );
    } else {
        println!("WorkerExitSummary: <no disponible>");
    }
    println!(
        "SPSC_out: cap={} written={} read={} overruns={} underruns={}",
        report.output_capacity_frames,
        report.output_frames_written,
        report.output_frames_read,
        report.output_overruns,
        report.output_underruns
    );
    println!(
        "Consumidor prueba (memoria): frames_consumidos={} fronteras={} muestras_no_nulas={}/{} no_finitas={} pico={:.6} ({:.2} dBFS) rms={:.2} dBFS",
        cons_stats.frames_consumed,
        cons_stats.boundaries_received,
        cons_stats.nonzero_samples,
        cons_stats.total_samples,
        cons_stats.non_finite_samples,
        cons_stats.peak_abs,
        peak_dbfs,
        rms_dbfs
    );
    if let Some(pct) = cpu_pct {
        println!(
            "CPU proceso total (kernel+user / wall, 1 core = 100%): {:.2}%",
            pct
        );
    }

    println!();
    println!("=== LATENCIAS DE BUFFER (ESTIMACIONES TEORICAS, NO MEDIDAS ACUSTICAMENTE) ===");
    println!(
        "Prefill SPSC_in estimado:     {:.2} ms",
        report.estimated_prefill_latency_ms
    );
    println!(
        "Bloque salida DSP estimado:   {:.2} ms",
        report.estimated_chunk_latency_ms
    );
    println!(
        "Buffer de cola fade estimado: {:.2} ms",
        report.estimated_fade_latency_ms
    );
    println!(
        "Lookahead DSP estimado:       {:.2} ms",
        report.estimated_dsp_lookahead_latency_ms
    );
    println!(
        "Suma fija estimada (sin driver/WASAPI/ASRC interno): {:.2} ms",
        report.estimated_prefill_latency_ms
            + report.estimated_chunk_latency_ms
            + report.estimated_fade_latency_ms
            + report.estimated_dsp_lookahead_latency_ms
    );
}
