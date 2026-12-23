use thiserror::Error;

/// Errores del motor DSP offline y procesamiento WAV.
#[derive(Debug, Error)]
pub enum DspError {
    #[error("frecuencia de muestreo invalida: {0} Hz")]
    InvalidSampleRate(u32),

    #[error("cantidad de canales invalida: {0}")]
    InvalidChannelCount(usize),

    #[error("tamanos de buffer incompatibles: entrada={input_len}, salida={output_len}")]
    BufferSizeMismatch { input_len: usize, output_len: usize },

    #[error("el buffer no es multiplo del numero de canales ({channels}): longitud={len}")]
    BufferNotAligned { len: usize, channels: usize },

    #[error("profundidad de bits WAV no soportada: {0} bits")]
    UnsupportedBitDepth(u16),

    #[error("error de E/S WAV: {0}")]
    Wav(#[from] hound::Error),

    #[error("error de sistema de archivos: {0}")]
    Io(#[from] std::io::Error),
}
