use serde::Serialize;
use thiserror::Error;

/// Errores tipados del backend de escritorio. Se serializan a texto legible hacia la UI.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("error DSP/WAV: {0}")]
    Dsp(#[from] artisdash_dsp::DspError),

    #[error("no hay ningun archivo WAV cargado")]
    NoWavLoaded,

    #[error("el audio aun no ha sido procesado; pulsa 'Procesar' primero")]
    NoProcessedAudio,

    #[error("operacion de procesamiento ya en curso")]
    Busy,

    #[error("parametro invalido: {0}")]
    InvalidParameter(String),

    #[error("error de reproduccion de audio (CPAL): {0}")]
    Playback(String),

    #[error("error interno de estado: {0}")]
    State(String),
}

impl Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}
