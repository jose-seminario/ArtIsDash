use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// Fuente seleccionada para la reproduccion A/B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PlaybackSource {
    Original = 0,
    Processed = 1,
}

impl PlaybackSource {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Processed,
            _ => Self::Original,
        }
    }
}

/// Estado observable del reproductor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PlaybackState {
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

impl PlaybackState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Playing,
            2 => Self::Paused,
            _ => Self::Stopped,
        }
    }
}

/// Conversion explicita entre el WAV cargado y el dispositivo de salida real.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionInfo {
    pub source_sample_rate: u32,
    pub device_sample_rate: u32,
    pub source_channels: usize,
    pub device_channels: usize,
    pub resampling_active: bool,
    pub channel_mode: String,
    pub device_sample_format: String,
}

impl ConversionInfo {
    pub fn compute(
        source_sample_rate: u32,
        source_channels: usize,
        device_sample_rate: u32,
        device_channels: usize,
        device_sample_format: String,
    ) -> Self {
        let resampling_active = source_sample_rate != 0
            && device_sample_rate != 0
            && source_sample_rate != device_sample_rate;
        let channel_mode = match (source_channels, device_channels) {
            (s, d) if s == d => "exact".to_string(),
            (1, d) if d >= 2 => format!("mono_to_{d}ch"),
            (2, d) if d > 2 => format!("stereo_to_{d}ch_padded"),
            (s, 1) if s > 1 => format!("downmix_{s}ch_to_mono"),
            (s, 2) if s > 2 => format!("downmix_{s}ch_to_stereo"),
            (s, d) => format!("remap_{s}ch_to_{d}ch"),
        };

        Self {
            source_sample_rate,
            device_sample_rate,
            source_channels,
            device_channels,
            resampling_active,
            channel_mode,
            device_sample_format,
        }
    }
}

/// Buffers inmutables compartidos entre control y callback de audio.
#[derive(Debug)]
pub struct PlaybackBuffers {
    pub sample_rate: u32,
    pub channels: usize,
    pub frames: usize,
    pub original: Vec<f32>,
    pub processed: Option<Vec<f32>>,
}

const NO_SEEK: usize = usize::MAX;
const CROSSFADE_MS: f64 = 5.0;

/// Estado compartido lock-free (salvo swap de snapshot con `try_read` en el callback).
pub struct PlaybackShared {
    buffers: RwLock<Option<Arc<PlaybackBuffers>>>,
    state: AtomicU8,
    desired_source: AtomicU8,
    position_frames: AtomicUsize,
    pending_seek: AtomicUsize,
    stream_errors: AtomicUsize,
    contention_silences: AtomicUsize,
    end_reached: AtomicBool,
}

impl PlaybackShared {
    pub fn new() -> Self {
        Self {
            buffers: RwLock::new(None),
            state: AtomicU8::new(PlaybackState::Stopped as u8),
            desired_source: AtomicU8::new(PlaybackSource::Original as u8),
            position_frames: AtomicUsize::new(0),
            pending_seek: AtomicUsize::new(NO_SEEK),
            stream_errors: AtomicUsize::new(0),
            contention_silences: AtomicUsize::new(0),
            end_reached: AtomicBool::new(false),
        }
    }

    pub fn set_buffers(&self, next: Option<Arc<PlaybackBuffers>>) {
        if let Ok(mut guard) = self.buffers.write() {
            *guard = next;
        }
        self.pending_seek.store(0, Ordering::Release);
        self.position_frames.store(0, Ordering::Release);
        self.end_reached.store(false, Ordering::Release);
    }

    /// Reemplaza el snapshot sin reiniciar la posicion (util al reprocesar mientras se reproduce).
    pub fn update_processed_buffer(&self, processed: Vec<f32>) -> bool {
        let Ok(mut guard) = self.buffers.write() else {
            return false;
        };
        let Some(current) = guard.as_ref() else {
            return false;
        };
        if processed.len() != current.original.len() {
            return false;
        }
        let updated = Arc::new(PlaybackBuffers {
            sample_rate: current.sample_rate,
            channels: current.channels,
            frames: current.frames,
            original: current.original.clone(),
            processed: Some(processed),
        });
        *guard = Some(updated);
        true
    }

    pub fn meta(&self) -> Option<(u32, usize, usize, bool)> {
        self.buffers.read().ok().and_then(|g| {
            g.as_ref()
                .map(|b| (b.sample_rate, b.channels, b.frames, b.processed.is_some()))
        })
    }

    pub fn set_state(&self, state: PlaybackState) {
        if state == PlaybackState::Stopped {
            self.pending_seek.store(0, Ordering::Release);
            self.position_frames.store(0, Ordering::Release);
        }
        self.end_reached.store(false, Ordering::Release);
        self.state.store(state as u8, Ordering::Release);
    }

    pub fn state(&self) -> PlaybackState {
        PlaybackState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_source(&self, source: PlaybackSource) {
        self.desired_source.store(source as u8, Ordering::Release);
    }

    pub fn source(&self) -> PlaybackSource {
        PlaybackSource::from_u8(self.desired_source.load(Ordering::Acquire))
    }

    pub fn request_seek(&self, frame: usize) {
        let max_frame = self.meta().map(|m| m.2).unwrap_or(0);
        let clamped = frame.min(max_frame);
        self.end_reached.store(false, Ordering::Release);
        self.pending_seek.store(clamped, Ordering::Release);
        self.position_frames.store(clamped, Ordering::Release);
    }

    pub fn position_frames(&self) -> usize {
        self.position_frames.load(Ordering::Acquire)
    }

    pub fn record_stream_error(&self) {
        self.stream_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stream_errors(&self) -> usize {
        self.stream_errors.load(Ordering::Relaxed)
    }

    pub fn contention_silences(&self) -> usize {
        self.contention_silences.load(Ordering::Relaxed)
    }

    pub fn end_reached(&self) -> bool {
        self.end_reached.load(Ordering::Acquire)
    }
}

impl Default for PlaybackShared {
    fn default() -> Self {
        Self::new()
    }
}

/// Renderizador de propiedad exclusiva del hilo de audio (cero locks sobre su propio estado).
///
/// - No realiza asignaciones dinamicas dentro de `render_interleaved`.
/// - Usa `try_read()` sobre el snapshot de buffers (si hay actualizacion simultanea,
///   emite silencio temporal y suma el contador `contention_silences`).
/// - Aplica crossfade lineal de 5 ms al conmutar entre `Original` y `Processed`.
/// - Conserva muestras bit-exact cuando `source_sr == out_sr` y `source_ch == out_ch`
///   sin crossfade activo.
pub struct PlaybackRenderer {
    shared: Arc<PlaybackShared>,
    active_source: PlaybackSource,
    prev_source: PlaybackSource,
    fade_pos: usize,
    fade_len: usize,
    read_cursor: f64,
}

impl PlaybackRenderer {
    pub fn new(shared: Arc<PlaybackShared>) -> Self {
        let initial = shared.source();
        Self {
            shared,
            active_source: initial,
            prev_source: initial,
            fade_pos: 0,
            fade_len: 0,
            read_cursor: 0.0,
        }
    }

    pub fn render_interleaved(
        &mut self,
        out: &mut [f32],
        out_channels: usize,
        out_sample_rate: u32,
    ) {
        if out_channels == 0 || out.is_empty() {
            return;
        }

        if self.shared.state() != PlaybackState::Playing {
            out.fill(0.0);
            return;
        }

        let guard = match self.shared.buffers.try_read() {
            Ok(g) => g,
            Err(_) => {
                self.shared
                    .contention_silences
                    .fetch_add(1, Ordering::Relaxed);
                out.fill(0.0);
                return;
            }
        };

        let Some(buf) = guard.as_ref() else {
            out.fill(0.0);
            return;
        };

        if buf.frames == 0 || buf.channels == 0 || out_sample_rate == 0 {
            out.fill(0.0);
            return;
        }

        let seek = self.shared.pending_seek.swap(NO_SEEK, Ordering::AcqRel);
        if seek != NO_SEEK {
            self.read_cursor = (seek.min(buf.frames)) as f64;
        }

        let desired = self.shared.source();
        let target_source = match desired {
            PlaybackSource::Processed if buf.processed.is_some() => PlaybackSource::Processed,
            _ => PlaybackSource::Original,
        };

        if target_source != self.active_source {
            self.prev_source = self.active_source;
            self.active_source = target_source;
            self.fade_len =
                ((CROSSFADE_MS * 0.001 * f64::from(out_sample_rate)).round() as usize).max(1);
            self.fade_pos = 0;
        }

        let exact_rate = buf.sample_rate == out_sample_rate;
        let step = f64::from(buf.sample_rate) / f64::from(out_sample_rate);
        let max_frame = buf.frames.saturating_sub(1);

        let mut ended = false;
        for out_frame in out.chunks_exact_mut(out_channels) {
            if ended {
                out_frame.fill(0.0);
                continue;
            }
            if self.read_cursor >= (buf.frames as f64) {
                out_frame.fill(0.0);
                self.read_cursor = 0.0;
                self.shared.position_frames.store(0, Ordering::Release);
                self.shared
                    .state
                    .store(PlaybackState::Stopped as u8, Ordering::Release);
                self.shared.end_reached.store(true, Ordering::Release);
                ended = true;
                continue;
            }

            let cur_idx = (self.read_cursor.floor() as usize).min(max_frame);
            let frac = if exact_rate {
                0.0_f32
            } else {
                (self.read_cursor - (cur_idx as f64)).clamp(0.0, 1.0) as f32
            };
            let next_idx = (cur_idx + 1).min(max_frame);

            let active_slice = select_slice(buf, self.active_source);
            let fading = self.fade_pos < self.fade_len;
            let (gain_new, gain_old) = if fading {
                let t = (self.fade_pos as f32) / (self.fade_len as f32);
                self.fade_pos += 1;
                (t, 1.0 - t)
            } else {
                (1.0_f32, 0.0_f32)
            };
            let prev_slice = if fading {
                Some(select_slice(buf, self.prev_source))
            } else {
                None
            };

            let sample_fn = |ch_idx: usize| -> f32 {
                let s_new =
                    sample_channel(active_slice, buf.channels, cur_idx, next_idx, frac, ch_idx);
                let mixed = if let Some(prev) = prev_slice {
                    let s_old = sample_channel(prev, buf.channels, cur_idx, next_idx, frac, ch_idx);
                    s_old * gain_old + s_new * gain_new
                } else {
                    s_new
                };
                if mixed.is_finite() {
                    mixed
                } else {
                    0.0
                }
            };

            map_channels(buf.channels, out_frame, sample_fn);
            if exact_rate {
                self.read_cursor = (cur_idx + 1) as f64;
            } else {
                self.read_cursor += step;
            }
        }

        if !ended {
            let pos = (self.read_cursor.floor() as usize).min(buf.frames);
            self.shared.position_frames.store(pos, Ordering::Release);
        }
    }
}

#[inline]
fn select_slice(buf: &PlaybackBuffers, source: PlaybackSource) -> &[f32] {
    match source {
        PlaybackSource::Processed => buf.processed.as_deref().unwrap_or(&buf.original),
        PlaybackSource::Original => &buf.original,
    }
}

#[inline]
fn sample_channel(
    data: &[f32],
    channels: usize,
    cur_idx: usize,
    next_idx: usize,
    frac: f32,
    ch: usize,
) -> f32 {
    let a = data[cur_idx * channels + ch];
    if frac <= 0.0 || cur_idx == next_idx {
        a
    } else {
        let b = data[next_idx * channels + ch];
        a + (b - a) * frac
    }
}

#[inline]
fn map_channels<F: Fn(usize) -> f32>(src_channels: usize, out_frame: &mut [f32], sample: F) {
    let dst_channels = out_frame.len();
    if src_channels == dst_channels {
        for (ch, dst) in out_frame.iter_mut().enumerate() {
            *dst = sample(ch);
        }
        return;
    }

    match (src_channels, dst_channels) {
        (1, _) => {
            let m = sample(0);
            for (ch, dst) in out_frame.iter_mut().enumerate() {
                *dst = if ch < 2 { m } else { 0.0 };
            }
        }
        (2, _) => {
            out_frame[0] = sample(0);
            if dst_channels > 1 {
                out_frame[1] = sample(1);
            }
            for dst in out_frame.iter_mut().skip(2) {
                *dst = 0.0;
            }
        }
        (s, 1) => {
            let mut sum = 0.0_f32;
            for ch in 0..s {
                sum += sample(ch);
            }
            out_frame[0] = sum / (s as f32);
        }
        (s, 2) => {
            let mut left = 0.0_f32;
            let mut right = 0.0_f32;
            let mut lc = 0_u32;
            let mut rc = 0_u32;
            for ch in 0..s {
                if ch % 2 == 0 {
                    left += sample(ch);
                    lc += 1;
                } else {
                    right += sample(ch);
                    rc += 1;
                }
            }
            out_frame[0] = if lc > 0 { left / (lc as f32) } else { 0.0 };
            out_frame[1] = if rc > 0 { right / (rc as f32) } else { 0.0 };
        }
        (s, d) => {
            for (ch, dst) in out_frame.iter_mut().enumerate().take(d) {
                *dst = if ch < s { sample(ch) } else { 0.0 };
            }
        }
    }
}
