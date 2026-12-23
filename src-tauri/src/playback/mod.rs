pub mod cpal_output;
pub mod engine;

use crate::error::AppError;
use cpal_output::{list_output_devices, CpalWorkerHandle, OutputDeviceInfo};
use engine::{ConversionInfo, PlaybackBuffers, PlaybackShared, PlaybackSource, PlaybackState};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// Acciones de control de reproduccion desde la UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaybackAction {
    Play,
    Pause,
    Stop,
    Seek,
}

/// Estado real observable por el frontend.
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackStatus {
    pub state: PlaybackState,
    pub active_source: PlaybackSource,
    pub position_frames: usize,
    pub total_frames: usize,
    pub sample_rate: u32,
    pub channels: usize,
    pub has_processed: bool,
    pub device_name: Option<String>,
    pub conversion: Option<ConversionInfo>,
    pub stream_errors: usize,
    pub contention_silences: usize,
    pub end_reached: bool,
}

/// Controlador de alto nivel de reproduccion WAV A/B basado en CPAL.
pub struct PlaybackController {
    shared: Arc<PlaybackShared>,
    worker: CpalWorkerHandle,
    active_meta: Mutex<(Option<String>, Option<ConversionInfo>)>,
}

impl PlaybackController {
    pub fn new() -> Self {
        let shared = Arc::new(PlaybackShared::new());
        let worker = CpalWorkerHandle::spawn(Arc::clone(&shared));
        Self {
            shared,
            worker,
            active_meta: Mutex::new((None, None)),
        }
    }

    pub fn list_devices(&self) -> Result<Vec<OutputDeviceInfo>, AppError> {
        list_output_devices()
    }

    pub fn load_original(
        &self,
        sample_rate: u32,
        channels: usize,
        samples: Vec<f32>,
    ) -> Result<(), AppError> {
        if channels == 0 || samples.is_empty() {
            return Err(AppError::InvalidParameter(
                "el buffer WAV esta vacio o no tiene canales".to_string(),
            ));
        }
        let frames = samples.len() / channels;
        self.worker.stop();
        self.shared.set_source(PlaybackSource::Original);
        self.shared.set_buffers(Some(Arc::new(PlaybackBuffers {
            sample_rate,
            channels,
            frames,
            original: samples,
            processed: None,
        })));
        if let Ok(mut meta) = self.active_meta.lock() {
            meta.1 = None;
        }
        Ok(())
    }

    pub fn update_processed(&self, processed: Vec<f32>) -> Result<(), AppError> {
        if self.shared.update_processed_buffer(processed) {
            Ok(())
        } else {
            Err(AppError::NoWavLoaded)
        }
    }

    pub fn set_source(&self, source: PlaybackSource) -> Result<PlaybackStatus, AppError> {
        if source == PlaybackSource::Processed {
            let has_proc = self.shared.meta().map(|m| m.3).unwrap_or(false);
            if !has_proc {
                return Err(AppError::NoProcessedAudio);
            }
        }
        self.shared.set_source(source);
        Ok(self.status())
    }

    pub fn control(
        &self,
        action: PlaybackAction,
        seek_frame: Option<usize>,
        device_name: Option<String>,
    ) -> Result<PlaybackStatus, AppError> {
        match action {
            PlaybackAction::Play => {
                let (sr, ch, frames, _) = self.shared.meta().ok_or(AppError::NoWavLoaded)?;
                if frames == 0 {
                    return Err(AppError::NoWavLoaded);
                }
                let (resolved, conversion) = self.worker.start(device_name, sr, ch)?;
                if let Ok(mut meta) = self.active_meta.lock() {
                    *meta = (Some(resolved), Some(conversion));
                }
            }
            PlaybackAction::Pause => {
                self.worker.pause();
            }
            PlaybackAction::Stop => {
                self.worker.stop();
            }
            PlaybackAction::Seek => {
                let target = seek_frame.ok_or_else(|| {
                    AppError::InvalidParameter("falta seek_frame para Seek".to_string())
                })?;
                self.shared.request_seek(target);
            }
        }
        Ok(self.status())
    }

    pub fn status(&self) -> PlaybackStatus {
        let (sample_rate, channels, total_frames, has_processed) =
            self.shared.meta().unwrap_or((0, 0, 0, false));
        let (device_name, conversion) = self
            .active_meta
            .lock()
            .map(|m| m.clone())
            .unwrap_or((None, None));
        PlaybackStatus {
            state: self.shared.state(),
            active_source: self.shared.source(),
            position_frames: self.shared.position_frames(),
            total_frames,
            sample_rate,
            channels,
            has_processed,
            device_name,
            conversion,
            stream_errors: self.shared.stream_errors(),
            contention_silences: self.shared.contention_silences(),
            end_reached: self.shared.end_reached(),
        }
    }
}

impl Default for PlaybackController {
    fn default() -> Self {
        Self::new()
    }
}
