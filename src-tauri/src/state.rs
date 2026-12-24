use crate::diagnostics::{collect_diagnostics, SystemDiagnosticsReport};
use crate::error::AppError;
use crate::playback::{PlaybackController, PlaybackStatus};
use crate::portable::StoragePaths;
use crate::realtime::devices::DeviceService;
use artisdash_dsp::{
    generate_signal, measure_interleaved, process_wav_buffer, read_wav_file, write_wav_file,
    AtomicDspParams, AudioMetrics, BiquadCoeffs, DspParams, TestSignal, WavBuffer,
    WavComparisonReport, WavOutputFormat, EQ_BAND_COUNT,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;

/// Informacion real del archivo WAV o senal determinista cargada.
#[derive(Debug, Clone, Serialize)]
pub struct WavInfo {
    pub label: String,
    pub path: Option<String>,
    pub sample_rate: u32,
    pub channels: usize,
    pub frames: usize,
    pub duration_secs: f64,
    pub format: WavOutputFormat,
    pub metrics: AudioMetrics,
}

/// Respuesta de curva de frecuencia calculada por el motor `artisdash-dsp`.
#[derive(Debug, Clone, Serialize)]
pub struct EqCurveResponse {
    pub sample_rate: u32,
    pub freqs_hz: Vec<f64>,
    pub total_db: Vec<f64>,
    pub band_db: [Vec<f64>; EQ_BAND_COUNT],
}

/// Resultado de exportar el archivo procesado.
#[derive(Debug, Clone, Serialize)]
pub struct ExportResult {
    pub output_path: String,
    pub format: WavOutputFormat,
    pub encoded_clipping_samples: u64,
}

/// Estado global serializable consultado por la UI.
#[derive(Debug, Clone, Serialize)]
pub struct EngineStatus {
    pub dsp_version: String,
    pub processing_busy: bool,
    pub storage: StoragePaths,
    pub wav: Option<WavInfo>,
    pub params: DspParams,
    pub last_comparison: Option<WavComparisonReport>,
    pub playback: PlaybackStatus,
}

/// Senal determinista seleccionable desde la UI.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum DemoSignalKind {
    Sine1k,
    PinkNoise,
    LogSweep,
    InterSamplePeak,
}

/// Estado compartido del backend Tauri.
pub struct AppState {
    pub storage: StoragePaths,
    pub params: AtomicDspParams,
    pub processing_busy: AtomicBool,
    pub loaded: RwLock<Option<(WavInfo, WavBuffer)>>,
    pub processed: RwLock<Option<(WavBuffer, WavComparisonReport)>>,
    pub playback: PlaybackController,
    pub device_service: DeviceService,
}

impl AppState {
    pub fn new() -> Self {
        Self::new_with_storage(StoragePaths::resolve_current())
    }

    pub fn new_with_storage(storage: StoragePaths) -> Self {
        Self {
            storage,
            params: AtomicDspParams::new(DspParams::default()),
            processing_busy: AtomicBool::new(false),
            loaded: RwLock::new(None),
            processed: RwLock::new(None),
            playback: PlaybackController::new(),
            device_service: DeviceService::start(),
        }
    }

    pub fn diagnostics(&self) -> SystemDiagnosticsReport {
        collect_diagnostics(&self.storage)
    }

    pub fn status(&self) -> EngineStatus {
        let wav = self
            .loaded
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(info, _)| info.clone()));
        let last_comparison = self
            .processed
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, rep)| rep.clone()));
        EngineStatus {
            dsp_version: env!("CARGO_PKG_VERSION").to_string(),
            processing_busy: self.processing_busy.load(Ordering::Acquire),
            storage: self.storage.clone(),
            wav,
            params: self.params.load(),
            last_comparison,
            playback: self.playback.status(),
        }
    }

    pub fn load_wav_from_path(&self, path: &Path) -> Result<WavInfo, AppError> {
        let buffer = read_wav_file(path)?;
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "audio.wav".to_string());
        self.install_input_buffer(label, Some(path.to_string_lossy().to_string()), buffer)
    }

    pub fn load_demo_signal(
        &self,
        kind: DemoSignalKind,
        sample_rate: u32,
        channels: usize,
        duration_secs: f32,
    ) -> Result<WavInfo, AppError> {
        if !(8000..=192_000).contains(&sample_rate) {
            return Err(AppError::InvalidParameter(format!(
                "frecuencia de muestreo fuera de rango: {sample_rate}"
            )));
        }
        if !(1..=8).contains(&channels) {
            return Err(AppError::InvalidParameter(format!(
                "canales fuera de rango (1..=8): {channels}"
            )));
        }
        let dur = duration_secs.clamp(0.2, 30.0);
        let frames = (f64::from(sample_rate) * f64::from(dur)).round() as usize;
        let (signal, label) = match kind {
            DemoSignalKind::Sine1k => (
                TestSignal::Sine {
                    freq_hz: 1000.0,
                    amplitude: 0.5,
                },
                "demo_sine_1khz_-6dbfs.wav",
            ),
            DemoSignalKind::PinkNoise => (
                TestSignal::PinkNoise {
                    amplitude: 0.85,
                    seed: 2026_1223,
                },
                "demo_pink_noise.wav",
            ),
            DemoSignalKind::LogSweep => (
                TestSignal::LogSweep {
                    start_hz: 20.0,
                    end_hz: 20_000.0,
                    amplitude: 0.6,
                },
                "demo_log_sweep_20hz_20khz.wav",
            ),
            DemoSignalKind::InterSamplePeak => (
                TestSignal::InterSamplePeakSine { amplitude: 1.0 },
                "demo_intersample_peak.wav",
            ),
        };
        let samples = generate_signal(signal, sample_rate, channels, frames);
        let buffer = WavBuffer {
            sample_rate,
            channels,
            format: WavOutputFormat::Float32,
            samples,
        };
        self.install_input_buffer(label.to_string(), None, buffer)
    }

    fn install_input_buffer(
        &self,
        label: String,
        path: Option<String>,
        buffer: WavBuffer,
    ) -> Result<WavInfo, AppError> {
        let frames = buffer
            .samples
            .len()
            .checked_div(buffer.channels)
            .unwrap_or(0);
        if frames == 0 {
            return Err(AppError::InvalidParameter(
                "el archivo WAV no contiene muestras".to_string(),
            ));
        }
        let metrics = measure_interleaved(&buffer.samples, buffer.channels);
        let duration_secs = (frames as f64) / f64::from(buffer.sample_rate.max(1));
        let info = WavInfo {
            label,
            path,
            sample_rate: buffer.sample_rate,
            channels: buffer.channels,
            frames,
            duration_secs,
            format: buffer.format,
            metrics,
        };

        self.playback
            .load_original(buffer.sample_rate, buffer.channels, buffer.samples.clone())?;

        {
            let mut loaded = self
                .loaded
                .write()
                .map_err(|_| AppError::State("lock de WAV cargado envenenado".to_string()))?;
            *loaded = Some((info.clone(), buffer));
        }
        {
            let mut processed = self
                .processed
                .write()
                .map_err(|_| AppError::State("lock de WAV procesado envenenado".to_string()))?;
            *processed = None;
        }
        Ok(info)
    }

    pub fn update_params(&self, params: DspParams) -> DspParams {
        let sr = self
            .loaded
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(i, _)| f64::from(i.sample_rate)))
            .unwrap_or(48_000.0);
        let sanitized = params.sanitized(sr);
        self.params.store(&sanitized);
        sanitized
    }

    pub fn process_current(
        &self,
        override_params: Option<DspParams>,
        output_format: Option<WavOutputFormat>,
    ) -> Result<WavComparisonReport, AppError> {
        if self.processing_busy.swap(true, Ordering::AcqRel) {
            return Err(AppError::Busy);
        }

        let res = self.process_current_inner(override_params, output_format);
        self.processing_busy.store(false, Ordering::Release);
        res
    }

    fn process_current_inner(
        &self,
        override_params: Option<DspParams>,
        output_format: Option<WavOutputFormat>,
    ) -> Result<WavComparisonReport, AppError> {
        let input_buf = self
            .loaded
            .read()
            .map_err(|_| AppError::State("lock de WAV cargado envenenado".to_string()))?
            .as_ref()
            .map(|(_, b)| b.clone())
            .ok_or(AppError::NoWavLoaded)?;

        let params = match override_params {
            Some(p) => self.update_params(p),
            None => self
                .params
                .load()
                .sanitized(f64::from(input_buf.sample_rate)),
        };

        let target_fmt = output_format.unwrap_or(input_buf.format);
        // Sin normalizacion automatica (`None`).
        let (out_buf, report) = process_wav_buffer(&input_buf, params, target_fmt, None)?;

        self.playback.update_processed(out_buf.samples.clone())?;

        let mut proc_guard = self
            .processed
            .write()
            .map_err(|_| AppError::State("lock de WAV procesado envenenado".to_string()))?;
        *proc_guard = Some((out_buf, report.clone()));

        Ok(report)
    }

    pub fn export_processed(
        &self,
        output_path: &Path,
        format: WavOutputFormat,
    ) -> Result<ExportResult, AppError> {
        let out_buf = self
            .processed
            .read()
            .map_err(|_| AppError::State("lock de WAV procesado envenenado".to_string()))?
            .as_ref()
            .map(|(b, _)| b.clone())
            .ok_or(AppError::NoProcessedAudio)?;

        let clipped = write_wav_file(output_path, &out_buf, format)?;
        Ok(ExportResult {
            output_path: output_path.to_string_lossy().to_string(),
            format,
            encoded_clipping_samples: clipped,
        })
    }

    pub fn compute_eq_curve(
        &self,
        params: DspParams,
        sample_rate: Option<u32>,
        points: Option<usize>,
    ) -> EqCurveResponse {
        let sr = sample_rate
            .or_else(|| {
                self.loaded
                    .read()
                    .ok()
                    .and_then(|g| g.as_ref().map(|(i, _)| i.sample_rate))
            })
            .unwrap_or(48_000)
            .clamp(8000, 384_000);
        let sr_f = f64::from(sr);
        let p = params.sanitized(sr_f);
        let count = points.unwrap_or(96).clamp(16, 256);

        let min_f = 20.0_f64;
        let max_f = (sr_f * 0.45).clamp(100.0, 20_000.0);
        let log_min = min_f.ln();
        let log_max = max_f.ln();

        let coeffs: [Option<BiquadCoeffs>; EQ_BAND_COUNT] = [
            p.eq_bands[0]
                .enabled
                .then(|| BiquadCoeffs::from_params(p.eq_bands[0], sr_f)),
            p.eq_bands[1]
                .enabled
                .then(|| BiquadCoeffs::from_params(p.eq_bands[1], sr_f)),
            p.eq_bands[2]
                .enabled
                .then(|| BiquadCoeffs::from_params(p.eq_bands[2], sr_f)),
        ];

        let mut freqs_hz = Vec::with_capacity(count);
        let mut total_db = Vec::with_capacity(count);
        let mut band_db: [Vec<f64>; EQ_BAND_COUNT] = [
            Vec::with_capacity(count),
            Vec::with_capacity(count),
            Vec::with_capacity(count),
        ];

        for i in 0..count {
            let t = (i as f64) / ((count - 1) as f64);
            let f = (log_min + (log_max - log_min) * t).exp();
            freqs_hz.push(f);

            let mut sum = 0.0_f64;
            for (b_idx, c_opt) in coeffs.iter().enumerate() {
                let db = if p.bypass {
                    0.0
                } else if let Some(c) = c_opt {
                    c.magnitude_db(f, sr_f)
                } else {
                    0.0
                };
                band_db[b_idx].push(db);
                sum += db;
            }
            total_db.push(sum);
        }

        EqCurveResponse {
            sample_rate: sr,
            freqs_hz,
            total_db,
            band_db,
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}
