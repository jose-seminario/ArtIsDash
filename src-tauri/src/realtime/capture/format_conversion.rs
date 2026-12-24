use crate::realtime::capture::errors::{CaptureError, CaptureErrorKind};
use crate::realtime::devices::MixFormatInfo;
use crate::realtime::types::AudioSampleFormat;

/// Descripcion validada del layout de bytes de entrada para conversion sin asignaciones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleLayout {
    pub sample_format: AudioSampleFormat,
    pub channels: usize,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub block_align: usize,
}

impl SampleLayout {
    pub fn from_mix_format(mix: &MixFormatInfo) -> Result<Self, CaptureError> {
        Self::new(
            mix.sample_format,
            mix.channels,
            mix.bits_per_sample,
            mix.valid_bits_per_sample,
            usize::from(mix.block_align),
        )
    }

    pub fn new(
        sample_format: AudioSampleFormat,
        channels: usize,
        bits_per_sample: u16,
        valid_bits_per_sample: u16,
        block_align: usize,
    ) -> Result<Self, CaptureError> {
        if channels == 0 || channels > 32 {
            return Err(CaptureError::new(
                CaptureErrorKind::UnsupportedFormat,
                "SampleLayout::new",
                None,
                format!("cantidad de canales no soportada: {channels}"),
            ));
        }
        let expected_align = usize::from(bits_per_sample / 8)
            .checked_mul(channels)
            .ok_or_else(|| {
                CaptureError::new(
                    CaptureErrorKind::UnsupportedFormat,
                    "SampleLayout::new",
                    None,
                    "overflow calculando block_align",
                )
            })?;
        if bits_per_sample == 0 || bits_per_sample % 8 != 0 || block_align != expected_align {
            return Err(CaptureError::new(
                CaptureErrorKind::UnsupportedFormat,
                "SampleLayout::new",
                None,
                format!(
                    "alineacion invalida: bits={bits_per_sample}, channels={channels}, block_align={block_align}"
                ),
            ));
        }
        let supported = matches!(
            (sample_format, bits_per_sample, valid_bits_per_sample),
            (AudioSampleFormat::F32, 32, 32)
                | (AudioSampleFormat::I16, 16, 16)
                | (AudioSampleFormat::I24, 24, 24)
                | (AudioSampleFormat::I24, 32, 24)
                | (AudioSampleFormat::I32, 32, 32)
        );
        if !supported {
            return Err(CaptureError::new(
                CaptureErrorKind::UnsupportedFormat,
                "SampleLayout::new",
                None,
                format!(
                    "combinacion no soportada: format={sample_format:?}, bits={bits_per_sample}, valid={valid_bits_per_sample}"
                ),
            ));
        }
        Ok(Self {
            sample_format,
            channels,
            bits_per_sample,
            valid_bits_per_sample,
            block_align,
        })
    }

    pub fn bytes_per_sample(&self) -> usize {
        usize::from(self.bits_per_sample / 8)
    }
}

/// Resultado de convertir un paquete de captura a frames `f32` interleaved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketConversionStats {
    pub frames_written: usize,
    pub samples_written: usize,
    pub non_finite_sanitized: u64,
}

/// Convierte un paquete interleaved (PCM 16/24/24-in-32/32 o IEEE Float 32) a `f32`
/// dentro de un buffer preasignado, sin realizar asignaciones dinamicas ni mezclar canales.
///
/// Cuando `is_silent` es `true`, ignora completamente `raw_bytes` (segun contrato WASAPI
/// para `AUDCLNT_BUFFERFLAGS_SILENT`) y rellena la salida con `0.0`.
pub fn convert_packet_to_f32(
    layout: &SampleLayout,
    raw_bytes: &[u8],
    frames: usize,
    is_silent: bool,
    out_f32: &mut [f32],
) -> Result<PacketConversionStats, CaptureError> {
    let total_samples = frames.checked_mul(layout.channels).ok_or_else(|| {
        CaptureError::new(
            CaptureErrorKind::BufferError,
            "convert_packet_to_f32",
            None,
            "overflow calculando total de muestras",
        )
    })?;
    if out_f32.len() < total_samples {
        return Err(CaptureError::new(
            CaptureErrorKind::BufferError,
            "convert_packet_to_f32",
            None,
            format!(
                "buffer de salida insuficiente: requerido={total_samples}, disponible={}",
                out_f32.len()
            ),
        ));
    }
    if frames == 0 {
        return Ok(PacketConversionStats::default());
    }
    if is_silent {
        out_f32[..total_samples].fill(0.0);
        return Ok(PacketConversionStats {
            frames_written: frames,
            samples_written: total_samples,
            non_finite_sanitized: 0,
        });
    }

    let required_bytes = frames.checked_mul(layout.block_align).ok_or_else(|| {
        CaptureError::new(
            CaptureErrorKind::BufferError,
            "convert_packet_to_f32",
            None,
            "overflow calculando tamano en bytes",
        )
    })?;
    if raw_bytes.len() < required_bytes {
        return Err(CaptureError::new(
            CaptureErrorKind::BufferError,
            "convert_packet_to_f32",
            None,
            format!(
                "paquete truncado: requerido={required_bytes} bytes, recibido={} bytes",
                raw_bytes.len()
            ),
        ));
    }

    let src = &raw_bytes[..required_bytes];
    let dst = &mut out_f32[..total_samples];
    let mut non_finite = 0_u64;

    match (layout.sample_format, layout.bits_per_sample) {
        (AudioSampleFormat::F32, 32) => {
            for (chunk, slot) in src.chunks_exact(4).zip(dst.iter_mut()) {
                let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if value.is_finite() {
                    *slot = value;
                } else {
                    *slot = 0.0;
                    non_finite += 1;
                }
            }
        }
        (AudioSampleFormat::I16, 16) => {
            for (chunk, slot) in src.chunks_exact(2).zip(dst.iter_mut()) {
                let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
                *slot = (f32::from(sample) / 32_768.0).clamp(-1.0, 1.0);
            }
        }
        (AudioSampleFormat::I24, 24) => {
            for (chunk, slot) in src.chunks_exact(3).zip(dst.iter_mut()) {
                // Extension de signo desde 24-bit signed little-endian a i32.
                let raw = ((chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16))
                    as i32;
                let signed = (raw << 8) >> 8;
                *slot = ((signed as f64) / 8_388_608.0).clamp(-1.0, 1.0) as f32;
            }
        }
        (AudioSampleFormat::I24, 32) => {
            // WASAPI WAVEFORMATEXTENSIBLE PCM 24-in-32: los 24 bits validos estan alineados MSB.
            for (chunk, slot) in src.chunks_exact(4).zip(dst.iter_mut()) {
                let container = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let signed24 = container >> 8;
                *slot = ((signed24 as f64) / 8_388_608.0).clamp(-1.0, 1.0) as f32;
            }
        }
        (AudioSampleFormat::I32, 32) => {
            for (chunk, slot) in src.chunks_exact(4).zip(dst.iter_mut()) {
                let sample = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                *slot = ((sample as f64) / 2_147_483_648.0).clamp(-1.0, 1.0) as f32;
            }
        }
        _ => {
            return Err(CaptureError::new(
                CaptureErrorKind::UnsupportedFormat,
                "convert_packet_to_f32",
                None,
                format!(
                    "formato inesperado: {:?} / {} bits",
                    layout.sample_format, layout.bits_per_sample
                ),
            ));
        }
    }

    Ok(PacketConversionStats {
        frames_written: frames,
        samples_written: total_samples,
        non_finite_sanitized: non_finite,
    })
}
