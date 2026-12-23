//! `artisdash-dsp` — Motor DSP nativo de ArtIsDash.
//!
//! Crate puro en Rust, desacoplado de Tauri, React y WASAPI.
//! Implementa:
//! - Filtros biquad RBJ (`Peak`, `LowShelf`, `HighShelf`, `LowPass`, `HighPass`) en precision `f64`
//!   con suavizado de parametros y proteccion anti-denormales.
//! - Limitador de picos vinculado entre canales con lookahead opcional y medicion real de GR.
//! - Medicion de Sample Peak, True Peak (estimador FIR 4x), RMS, clipping y muestras no finitas.
//! - Bypass A/B bit-exact.
//! - Generacion determinista de senales de prueba.
//! - Lectura, procesamiento offline y exportacion WAV (PCM16, PCM24 y Float32) sin normalizacion
//!   automatica.

#![forbid(unsafe_code)]

pub mod biquad;
pub mod error;
pub mod limiter;
pub mod meters;
pub mod params;
pub mod pipeline;
pub mod signals;
pub mod wav_io;

pub use biquad::{BiquadBand, BiquadCoeffs};
pub use error::DspError;
pub use limiter::PeakLimiter;
pub use meters::{measure_interleaved, AudioMetrics};
pub use params::{
    AtomicDspParams, DspParams, EqBandParams, FilterKind, LimiterParams, EQ_BAND_COUNT,
};
pub use pipeline::{BlockReport, DspEngine};
pub use signals::{generate_signal, TestSignal};
pub use wav_io::{
    process_wav_buffer, process_wav_file, read_wav_bytes, read_wav_file, write_wav_bytes,
    write_wav_file, WavBuffer, WavComparisonReport, WavOutputFormat,
};
