use crate::error::DspError;
use crate::meters::AudioMetrics;
use crate::params::{db_to_linear_f64, DspParams};
use crate::pipeline::DspEngine;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read, Seek, Write};
use std::path::Path;

/// Formatos WAV soportados para escritura/exportacion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WavOutputFormat {
    Pcm16,
    Pcm24,
    Float32,
}

impl WavOutputFormat {
    pub fn to_spec(self, sample_rate: u32, channels: u16) -> WavSpec {
        match self {
            Self::Pcm16 => WavSpec {
                channels,
                sample_rate,
                bits_per_sample: 16,
                sample_format: SampleFormat::Int,
            },
            Self::Pcm24 => WavSpec {
                channels,
                sample_rate,
                bits_per_sample: 24,
                sample_format: SampleFormat::Int,
            },
            Self::Float32 => WavSpec {
                channels,
                sample_rate,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            },
        }
    }

    pub fn from_spec(spec: WavSpec) -> Result<Self, DspError> {
        match (spec.sample_format, spec.bits_per_sample) {
            (SampleFormat::Int, 16) => Ok(Self::Pcm16),
            (SampleFormat::Int, 24) => Ok(Self::Pcm24),
            (SampleFormat::Float, 32) => Ok(Self::Float32),
            _ => Err(DspError::UnsupportedBitDepth(spec.bits_per_sample)),
        }
    }
}

/// Datos decodificados de un archivo WAV sin normalizacion automatica.
#[derive(Debug, Clone)]
pub struct WavBuffer {
    pub sample_rate: u32,
    pub channels: usize,
    pub format: WavOutputFormat,
    /// Muestras interleaved `f32` en escala original (no se normalizan).
    pub samples: Vec<f32>,
}

/// Informe verificable tras procesar un WAV comparando Original vs. Procesado.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WavComparisonReport {
    pub sample_rate: u32,
    pub channels: usize,
    pub frames: usize,
    pub input_format: WavOutputFormat,
    pub output_format: WavOutputFormat,
    pub bypassed: bool,
    pub normalized_to_db: Option<f32>,
    pub normalization_gain_db: f64,
    pub original: AudioMetrics,
    pub processed: AudioMetrics,
    pub max_gain_reduction_db: f64,
    pub encoded_clipping_samples: u64,
}

/// Lee un archivo WAV desde disco sin normalizar sus muestras.
pub fn read_wav_file(path: &Path) -> Result<WavBuffer, DspError> {
    let reader = WavReader::open(path)?;
    decode_wav_reader(reader)
}

/// Decodifica un WAV desde bytes en memoria sin normalizar sus muestras.
pub fn read_wav_bytes(bytes: &[u8]) -> Result<WavBuffer, DspError> {
    let reader = WavReader::new(Cursor::new(bytes))?;
    decode_wav_reader(reader)
}

fn decode_wav_reader<R: Read + Seek>(mut reader: WavReader<R>) -> Result<WavBuffer, DspError> {
    let spec = reader.spec();
    let format = WavOutputFormat::from_spec(spec)?;
    if spec.channels == 0 {
        return Err(DspError::InvalidChannelCount(0));
    }

    let samples = match format {
        WavOutputFormat::Float32 => reader
            .samples::<f32>()
            .collect::<Result<Vec<f32>, hound::Error>>()?,
        WavOutputFormat::Pcm16 => {
            let scale = 1.0_f64 / 32_768.0_f64;
            reader
                .samples::<i16>()
                .map(|s| s.map(|v| (f64::from(v) * scale) as f32))
                .collect::<Result<Vec<f32>, hound::Error>>()?
        }
        WavOutputFormat::Pcm24 => {
            let scale = 1.0_f64 / 8_388_608.0_f64;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| (f64::from(v) * scale) as f32))
                .collect::<Result<Vec<f32>, hound::Error>>()?
        }
    };

    Ok(WavBuffer {
        sample_rate: spec.sample_rate,
        channels: spec.channels as usize,
        format,
        samples,
    })
}

/// Escribe un buffer WAV en disco en el formato indicado y devuelve cuantas muestras
/// fueron recortadas (clamped) al codificar en entero PCM16 o PCM24.
pub fn write_wav_file(
    path: &Path,
    buffer: &WavBuffer,
    output_format: WavOutputFormat,
) -> Result<u64, DspError> {
    let spec = output_format.to_spec(buffer.sample_rate, buffer.channels as u16);
    let writer = WavWriter::create(path, spec)?;
    encode_wav_writer(writer, &buffer.samples, output_format)
}

/// Codifica un buffer WAV a bytes en memoria y devuelve las muestras recortadas al codificar.
pub fn write_wav_bytes(
    buffer: &WavBuffer,
    output_format: WavOutputFormat,
) -> Result<(Vec<u8>, u64), DspError> {
    let spec = output_format.to_spec(buffer.sample_rate, buffer.channels as u16);
    let mut cursor = Cursor::new(Vec::new());
    let clipped = {
        let writer = WavWriter::new(&mut cursor, spec)?;
        encode_wav_writer(writer, &buffer.samples, output_format)?
    };
    Ok((cursor.into_inner(), clipped))
}

fn encode_wav_writer<W: Write + Seek>(
    mut writer: WavWriter<W>,
    samples: &[f32],
    format: WavOutputFormat,
) -> Result<u64, DspError> {
    let mut clipped: u64 = 0;

    match format {
        WavOutputFormat::Float32 => {
            for &s in samples {
                let safe = if s.is_finite() { s } else { 0.0 };
                if safe.abs() >= 1.0 {
                    clipped += 1;
                }
                writer.write_sample::<f32>(safe)?;
            }
        }
        WavOutputFormat::Pcm16 => {
            for &s in samples {
                let safe = if s.is_finite() { f64::from(s) } else { 0.0 };
                let scaled = (safe * 32_768.0).round();
                let clamped = scaled.clamp(-32_768.0, 32_767.0);
                if clamped != scaled {
                    clipped += 1;
                }
                writer.write_sample::<i16>(clamped as i16)?;
            }
        }
        WavOutputFormat::Pcm24 => {
            for &s in samples {
                let safe = if s.is_finite() { f64::from(s) } else { 0.0 };
                let scaled = (safe * 8_388_608.0).round();
                let clamped = scaled.clamp(-8_388_608.0, 8_388_607.0);
                if clamped != scaled {
                    clipped += 1;
                }
                writer.write_sample::<i32>(clamped as i32)?;
            }
        }
    }

    writer.finalize()?;
    Ok(clipped)
}

/// Procesa un `WavBuffer` con el motor DSP real sin normalizar automaticamente.
///
/// La normalizacion solo se aplica si `normalize_output_to_db` es `Some(target_db)`
/// y `params.bypass == false`.
pub fn process_wav_buffer(
    input: &WavBuffer,
    params: DspParams,
    output_format: WavOutputFormat,
    normalize_output_to_db: Option<f32>,
) -> Result<(WavBuffer, WavComparisonReport), DspError> {
    let mut engine = DspEngine::new(input.sample_rate, input.channels, params)?;
    engine.snap_params(params);

    let mut out_samples = vec![0.0_f32; input.samples.len()];
    let report = engine.process_interleaved(&input.samples, &mut out_samples)?;

    let mut norm_gain_db = 0.0_f64;
    if !params.bypass {
        if let Some(target_db) = normalize_output_to_db {
            if report.output.sample_peak_lin > 1e-6 && target_db.is_finite() {
                let target_lin = db_to_linear_f64(f64::from(target_db.clamp(-36.0, 0.0)));
                let scale = target_lin / report.output.sample_peak_lin;
                if scale.is_finite() && scale > 0.0 {
                    norm_gain_db = 20.0 * scale.log10();
                    for s in &mut out_samples {
                        *s = (f64::from(*s) * scale) as f32;
                    }
                }
            }
        }
    }

    let processed_metrics = if norm_gain_db.abs() > 1e-9 {
        crate::meters::measure_interleaved(&out_samples, input.channels)
    } else {
        report.output
    };

    let out_buf = WavBuffer {
        sample_rate: input.sample_rate,
        channels: input.channels,
        format: output_format,
        samples: out_samples,
    };

    let (_, encoded_clipped) = write_wav_bytes(&out_buf, output_format)?;
    let frames = if input.channels > 0 {
        input.samples.len() / input.channels
    } else {
        0
    };

    let comparison = WavComparisonReport {
        sample_rate: input.sample_rate,
        channels: input.channels,
        frames,
        input_format: input.format,
        output_format,
        bypassed: report.bypassed,
        normalized_to_db: if params.bypass {
            None
        } else {
            normalize_output_to_db
        },
        normalization_gain_db: norm_gain_db,
        original: report.input,
        processed: processed_metrics,
        max_gain_reduction_db: report.max_gain_reduction_db,
        encoded_clipping_samples: encoded_clipped,
    };

    Ok((out_buf, comparison))
}

/// Lee, procesa y exporta un archivo WAV en disco devolviendo metricas comparativas.
pub fn process_wav_file(
    input_path: &Path,
    output_path: &Path,
    params: DspParams,
    output_format: WavOutputFormat,
    normalize_output_to_db: Option<f32>,
) -> Result<WavComparisonReport, DspError> {
    let input = read_wav_file(input_path)?;
    let (processed, mut comparison) =
        process_wav_buffer(&input, params, output_format, normalize_output_to_db)?;
    comparison.encoded_clipping_samples = write_wav_file(output_path, &processed, output_format)?;
    Ok(comparison)
}
