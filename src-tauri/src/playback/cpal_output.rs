use crate::error::AppError;
use crate::playback::engine::{ConversionInfo, PlaybackRenderer, PlaybackShared, PlaybackState};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use serde::Serialize;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

/// Informacion real de un dispositivo de salida enumerado via CPAL.
#[derive(Debug, Clone, Serialize)]
pub struct OutputDeviceInfo {
    pub name: String,
    pub is_default: bool,
    pub default_sample_rate: u32,
    pub default_channels: usize,
    pub default_format: String,
}

/// Enumera los dispositivos de salida reales reportados por CPAL.
pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>, AppError> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());
    let devices = host
        .output_devices()
        .map_err(|e| AppError::Playback(e.to_string()))?;

    let mut result = Vec::new();
    for device in devices {
        let Ok(name) = device.name() else {
            continue;
        };
        let (default_sample_rate, default_channels, default_format) = device
            .default_output_config()
            .map(|c| {
                (
                    c.sample_rate().0,
                    usize::from(c.channels()),
                    format!("{:?}", c.sample_format()),
                )
            })
            .unwrap_or((0, 0, "Unknown".to_string()));
        let is_default = default_name.as_deref() == Some(name.as_str());
        result.push(OutputDeviceInfo {
            name,
            is_default,
            default_sample_rate,
            default_channels,
            default_format,
        });
    }
    Ok(result)
}

enum WorkerCmd {
    Start {
        device_name: Option<String>,
        wav_sr: u32,
        wav_ch: usize,
        reply: Sender<Result<(String, ConversionInfo), AppError>>,
    },
    Pause,
    Stop,
}

struct ActiveStream {
    _stream: Stream,
    device_name: String,
    conversion: ConversionInfo,
}

/// Hilo dedicado propietario de `cpal::Stream`.
/// Evita exigir `Send` sobre `cpal::Stream` y mantiene la UI desacoplada del audio.
pub struct CpalWorkerHandle {
    tx: Sender<WorkerCmd>,
}

impl CpalWorkerHandle {
    pub fn spawn(shared: Arc<PlaybackShared>) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("artisdash-cpal-output".to_string())
            .spawn(move || run_worker(shared, rx))
            .expect("no se pudo crear el hilo de salida CPAL");
        Self { tx }
    }

    pub fn start(
        &self,
        device_name: Option<String>,
        wav_sr: u32,
        wav_ch: usize,
    ) -> Result<(String, ConversionInfo), AppError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCmd::Start {
                device_name,
                wav_sr,
                wav_ch,
                reply: reply_tx,
            })
            .map_err(|_| AppError::Playback("el hilo de salida CPAL se ha cerrado".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| AppError::Playback("sin respuesta del hilo de salida CPAL".to_string()))?
    }

    pub fn pause(&self) {
        let _ = self.tx.send(WorkerCmd::Pause);
    }

    pub fn stop(&self) {
        let _ = self.tx.send(WorkerCmd::Stop);
    }
}

fn run_worker(shared: Arc<PlaybackShared>, rx: Receiver<WorkerCmd>) {
    let mut active: Option<ActiveStream> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Start {
                device_name,
                wav_sr,
                wav_ch,
                reply,
            } => {
                let res = start_or_reuse(
                    &mut active,
                    &shared,
                    device_name.as_deref(),
                    wav_sr,
                    wav_ch,
                );
                let _ = reply.send(res);
            }
            WorkerCmd::Pause => {
                shared.set_state(PlaybackState::Paused);
            }
            WorkerCmd::Stop => {
                shared.set_state(PlaybackState::Stopped);
                active = None;
            }
        }
    }
}

fn start_or_reuse(
    active: &mut Option<ActiveStream>,
    shared: &Arc<PlaybackShared>,
    device_name: Option<&str>,
    wav_sr: u32,
    wav_ch: usize,
) -> Result<(String, ConversionInfo), AppError> {
    let (device, resolved_name) = find_device(device_name)?;

    if let Some(current) = active.as_ref() {
        if current.device_name == resolved_name
            && current.conversion.source_sample_rate == wav_sr
            && current.conversion.source_channels == wav_ch
        {
            shared.set_state(PlaybackState::Playing);
            return Ok((current.device_name.clone(), current.conversion.clone()));
        }
    }

    // Cerrar el stream previo antes de abrir otro para evitar duplicacion de audio.
    *active = None;

    let (config, sample_format) = negotiate_config(&device, wav_sr, wav_ch)?;
    let out_ch = usize::from(config.channels);
    let out_sr = config.sample_rate.0;

    let conversion = ConversionInfo::compute(
        wav_sr,
        wav_ch,
        out_sr,
        out_ch,
        format!("{sample_format:?}"),
    );

    let err_shared = Arc::clone(shared);
    let err_fn = move |_err: cpal::StreamError| {
        err_shared.record_stream_error();
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut renderer = PlaybackRenderer::new(Arc::clone(shared));
            device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    renderer.render_interleaved(data, out_ch, out_sr);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut renderer = PlaybackRenderer::new(Arc::clone(shared));
            let mut tmp = vec![0.0_f32; (out_sr as usize).min(16_384) * out_ch.max(1)];
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let mut offset = 0;
                    while offset < data.len() {
                        let n = (data.len() - offset).min(tmp.len());
                        renderer.render_interleaved(&mut tmp[..n], out_ch, out_sr);
                        for (dst, &src) in data[offset..offset + n].iter_mut().zip(&tmp[..n]) {
                            *dst = (src.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                        }
                        offset += n;
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut renderer = PlaybackRenderer::new(Arc::clone(shared));
            let mut tmp = vec![0.0_f32; (out_sr as usize).min(16_384) * out_ch.max(1)];
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let mut offset = 0;
                    while offset < data.len() {
                        let n = (data.len() - offset).min(tmp.len());
                        renderer.render_interleaved(&mut tmp[..n], out_ch, out_sr);
                        for (dst, &src) in data[offset..offset + n].iter_mut().zip(&tmp[..n]) {
                            *dst = ((src.clamp(-1.0, 1.0) * 32_767.0) + 32_768.0)
                                .round()
                                .clamp(0.0, 65_535.0) as u16;
                        }
                        offset += n;
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            return Err(AppError::Playback(format!(
                "formato de salida no soportado: {other:?}"
            )));
        }
    }
    .map_err(|e| AppError::Playback(e.to_string()))?;

    shared.set_state(PlaybackState::Playing);
    stream
        .play()
        .map_err(|e| AppError::Playback(e.to_string()))?;

    *active = Some(ActiveStream {
        _stream: stream,
        device_name: resolved_name.clone(),
        conversion: conversion.clone(),
    });

    Ok((resolved_name, conversion))
}

fn find_device(device_name: Option<&str>) -> Result<(Device, String), AppError> {
    let host = cpal::default_host();
    if let Some(target) = device_name {
        let devices = host
            .output_devices()
            .map_err(|e| AppError::Playback(e.to_string()))?;
        for device in devices {
            if let Ok(name) = device.name() {
                if name == target {
                    return Ok((device, name));
                }
            }
        }
        return Err(AppError::Playback(format!(
            "dispositivo de salida no encontrado: {target}"
        )));
    }
    let device = host
        .default_output_device()
        .ok_or_else(|| AppError::Playback("no hay dispositivo de salida por defecto".to_string()))?;
    let name = device
        .name()
        .unwrap_or_else(|_| "Default Output".to_string());
    Ok((device, name))
}

fn negotiate_config(
    device: &Device,
    desired_sr: u32,
    desired_ch: usize,
) -> Result<(StreamConfig, SampleFormat), AppError> {
    if let Ok(configs) = device.supported_output_configs() {
        for range in configs {
            if usize::from(range.channels()) == desired_ch
                && range.min_sample_rate().0 <= desired_sr
                && range.max_sample_rate().0 >= desired_sr
                && matches!(
                    range.sample_format(),
                    SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
                )
            {
                let supported = range.with_sample_rate(cpal::SampleRate(desired_sr));
                return Ok((supported.config(), supported.sample_format()));
            }
        }
    }

    let default_cfg = device
        .default_output_config()
        .map_err(|e| AppError::Playback(e.to_string()))?;
    Ok((default_cfg.config(), default_cfg.sample_format()))
}
