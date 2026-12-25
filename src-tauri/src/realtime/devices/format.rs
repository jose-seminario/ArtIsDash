use crate::realtime::types::{AudioSampleFormat, EndpointDirection, EndpointInfo};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Constantes estandar de encabezado WAVEFORMATEX / WAVEFORMATEXTENSIBLE.
pub const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
pub const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
pub const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

/// GUID `KSDATAFORMAT_SUBTYPE_PCM` (`{00000001-0000-0010-8000-00aa00389b71}`).
pub const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// GUID `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`{00000003-0000-0010-8000-00aa00389b71}`).
pub const SUBFORMAT_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// Estado de un endpoint reportado por Windows (`DEVICE_STATE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceState {
    Active,
    Disabled,
    NotPresent,
    Unplugged,
    Unknown(u32),
}

impl DeviceState {
    /// Convierte la mascara raw `DWORD` de Windows en un estado tipado seguro.
    pub fn from_raw(raw: u32) -> Self {
        match raw {
            0x0000_0001 => Self::Active,
            0x0000_0002 => Self::Disabled,
            0x0000_0004 => Self::NotPresent,
            0x0000_0008 => Self::Unplugged,
            other => Self::Unknown(other),
        }
    }
}

/// Rol de dispositivo predeterminado de Windows (`ERole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DefaultRole {
    Console,
    Multimedia,
    Communications,
}

/// Origen de cada dato reportado para distinguir mediciones directas vs. valores no disponibles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldSource {
    /// Consultado directamente al endpoint/API Windows.
    DirectApi,
    /// No disponible en este dispositivo, driver o plataforma.
    Unavailable,
    /// Error al consultar el campo especifico (no impide la enumeracion basica).
    QueryError,
}

/// Errores tipados del subsistema de descubrimiento y notificaciones WASAPI.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum DeviceError {
    #[error("error COM/WASAPI en {operation} (HRESULT 0x{hresult:08X}): {message}")]
    HResult {
        operation: String,
        hresult: u32,
        message: String,
    },

    #[error("formato de mezcla invalido: {0}")]
    InvalidFormat(String),

    #[error("endpoint no encontrado: {0}")]
    EndpointNotFound(String),

    #[error("descubrimiento WASAPI no disponible en esta plataforma")]
    UnsupportedPlatform,

    #[error("servicio de dispositivos detenido o no inicializado: {0}")]
    ServiceUnavailable(String),
}

impl DeviceError {
    pub fn from_hresult(
        operation: impl Into<String>,
        hresult: u32,
        message: impl Into<String>,
    ) -> Self {
        Self::HResult {
            operation: operation.into(),
            hresult,
            message: message.into(),
        }
    }
}

/// Descripcion raw validable de `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawWaveFormat {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub cb_size: u16,
    pub valid_bits_per_sample: Option<u16>,
    pub channel_mask: Option<u32>,
    pub subformat_guid: Option<[u8; 16]>,
}

/// Formato de mezcla (`GetMixFormat`) validado y seguro.
///
/// Nota: representa el **formato de mezcla del motor compartido**, no garantiza que el
/// hardware soporte exclusivamente ni todos los formatos mediante conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixFormatInfo {
    pub sample_format: AudioSampleFormat,
    pub is_extensible: bool,
    pub sample_rate: u32,
    pub channels: usize,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub block_align: u16,
    pub avg_bytes_per_sec: u32,
    pub channel_mask: Option<u32>,
}

impl MixFormatInfo {
    /// Valida y convierte un `RawWaveFormat` de forma segura (sin `unsafe`).
    pub fn from_raw(raw: RawWaveFormat) -> Result<Self, DeviceError> {
        if raw.channels == 0 || usize::from(raw.channels) > 32 {
            return Err(DeviceError::InvalidFormat(format!(
                "numero de canales invalido: {}",
                raw.channels
            )));
        }
        if !(8_000..=384_000).contains(&raw.sample_rate) {
            return Err(DeviceError::InvalidFormat(format!(
                "frecuencia de muestreo invalida: {} Hz",
                raw.sample_rate
            )));
        }
        if raw.bits_per_sample == 0 || raw.bits_per_sample % 8 != 0 || raw.bits_per_sample > 64 {
            return Err(DeviceError::InvalidFormat(format!(
                "bits por muestra invalido: {}",
                raw.bits_per_sample
            )));
        }

        let expected_block_align = raw
            .channels
            .checked_mul(raw.bits_per_sample / 8)
            .ok_or_else(|| DeviceError::InvalidFormat("overflow calculando block_align".into()))?;
        if raw.block_align != expected_block_align {
            return Err(DeviceError::InvalidFormat(format!(
                "block_align inconsistente: esperado={expected_block_align}, recibido={}",
                raw.block_align
            )));
        }

        let expected_bytes_per_sec = raw
            .sample_rate
            .checked_mul(u32::from(raw.block_align))
            .ok_or_else(|| {
                DeviceError::InvalidFormat("overflow calculando avg_bytes_per_sec".into())
            })?;
        if raw.avg_bytes_per_sec != expected_bytes_per_sec {
            return Err(DeviceError::InvalidFormat(format!(
                "avg_bytes_per_sec inconsistente: esperado={expected_bytes_per_sec}, recibido={}",
                raw.avg_bytes_per_sec
            )));
        }

        let (is_extensible, is_float, valid_bits, channel_mask) = match raw.format_tag {
            WAVE_FORMAT_PCM_TAG => (false, false, raw.bits_per_sample, None),
            WAVE_FORMAT_IEEE_FLOAT_TAG => (false, true, raw.bits_per_sample, None),
            WAVE_FORMAT_EXTENSIBLE_TAG => {
                if raw.cb_size < 22 {
                    return Err(DeviceError::InvalidFormat(format!(
                        "WAVEFORMATEXTENSIBLE con cb_size insuficiente: {}",
                        raw.cb_size
                    )));
                }
                let sub = raw.subformat_guid.ok_or_else(|| {
                    DeviceError::InvalidFormat("falta SubFormat en WAVEFORMATEXTENSIBLE".into())
                })?;
                let is_float = if sub == SUBFORMAT_IEEE_FLOAT {
                    true
                } else if sub == SUBFORMAT_PCM {
                    false
                } else {
                    return Err(DeviceError::InvalidFormat(
                        "SubFormat no soportado en WAVEFORMATEXTENSIBLE".into(),
                    ));
                };
                let valid = raw.valid_bits_per_sample.unwrap_or(raw.bits_per_sample);
                if valid == 0 || valid > raw.bits_per_sample {
                    return Err(DeviceError::InvalidFormat(format!(
                        "valid_bits_per_sample invalido: {valid} (container={})",
                        raw.bits_per_sample
                    )));
                }
                (true, is_float, valid, raw.channel_mask)
            }
            other => {
                return Err(DeviceError::InvalidFormat(format!(
                    "format_tag no soportado: 0x{other:04X}"
                )));
            }
        };

        let sample_format = match (is_float, raw.bits_per_sample, valid_bits) {
            (true, 32, _) => AudioSampleFormat::F32,
            (false, 16, _) => AudioSampleFormat::I16,
            (false, 24, _) | (false, 32, 24) => AudioSampleFormat::I24,
            (false, 32, 32) => AudioSampleFormat::I32,
            _ => {
                return Err(DeviceError::InvalidFormat(format!(
                    "combinacion de formato no soportada: float={is_float}, bits={}, valid={valid_bits}",
                    raw.bits_per_sample
                )));
            }
        };

        Ok(Self {
            sample_format,
            is_extensible,
            sample_rate: raw.sample_rate,
            channels: usize::from(raw.channels),
            bits_per_sample: raw.bits_per_sample,
            valid_bits_per_sample: valid_bits,
            block_align: raw.block_align,
            avg_bytes_per_sec: raw.avg_bytes_per_sec,
            channel_mask,
        })
    }
}

/// Capacidades de periodo compartido consultadas mediante `IAudioClient3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedPeriodCapabilities {
    pub source: FieldSource,
    pub default_period_frames: Option<u32>,
    pub fundamental_period_frames: Option<u32>,
    pub min_period_frames: Option<u32>,
    pub max_period_frames: Option<u32>,
    pub note: Option<String>,
}

impl SharedPeriodCapabilities {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            source: FieldSource::Unavailable,
            default_period_frames: None,
            fundamental_period_frames: None,
            min_period_frames: None,
            max_period_frames: None,
            note: Some(reason.into()),
        }
    }

    pub fn query_error(reason: impl Into<String>) -> Self {
        Self {
            source: FieldSource::QueryError,
            default_period_frames: None,
            fundamental_period_frames: None,
            min_period_frames: None,
            max_period_frames: None,
            note: Some(reason.into()),
        }
    }

    /// Indica si se obtuvieron mediante API directa (`FieldSource::DirectApi`) todos los
    /// periodos compartidos y estos cumplen todas las reglas de validez:
    ///
    /// - Los cuatro periodos deben proceder de `FieldSource::DirectApi`.
    /// - Los cuatro valores deben estar presentes (`Some`) y ser mayores que cero.
    /// - Debe cumplirse `fundamental <= min <= default <= max`.
    /// - Los periodos `min`, `default` y `max` deben ser multiplos exactos de `fundamental`.
    ///
    /// Una consulta valida no implica necesariamente baja latencia: la baja latencia
    /// compartida solo se considera disponible cuando `min_period_frames < default_period_frames`.
    pub fn has_valid_period_query(&self) -> bool {
        if self.source != FieldSource::DirectApi {
            return false;
        }
        match (
            self.min_period_frames,
            self.fundamental_period_frames,
            self.default_period_frames,
            self.max_period_frames,
        ) {
            (Some(min_f), Some(fund_f), Some(def_f), Some(max_f)) => {
                min_f > 0
                    && fund_f > 0
                    && def_f > 0
                    && max_f > 0
                    && fund_f <= min_f
                    && min_f <= def_f
                    && def_f <= max_f
                    && min_f % fund_f == 0
                    && def_f % fund_f == 0
                    && max_f % fund_f == 0
            }
            _ => false,
        }
    }

    /// Indica si la consulta de periodos es valida **y** existe un periodo compartido
    /// estrictamente inferior al predeterminado (`min_period_frames < default_period_frames`).
    pub fn supports_low_latency_shared(&self) -> bool {
        if !self.has_valid_period_query() {
            return false;
        }
        match (self.min_period_frames, self.default_period_frames) {
            (Some(min_f), Some(def_f)) => min_f < def_f,
            _ => false,
        }
    }
}

/// Endpoint descubierto mediante WASAPI con trazabilidad de disponibilidad de cada campo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredEndpoint {
    pub id: String,
    pub name: String,
    pub name_source: FieldSource,
    pub direction: EndpointDirection,
    pub state: DeviceState,
    pub default_roles: Vec<DefaultRole>,
    pub mix_format: Option<MixFormatInfo>,
    pub mix_format_source: FieldSource,
    pub mix_format_error: Option<String>,
    pub shared_periods: SharedPeriodCapabilities,
}

impl DiscoveredEndpoint {
    /// Proyeccion segura hacia el contrato `EndpointInfo` de Subetapa 6A cuando el
    /// formato de mezcla esta disponible y valido.
    pub fn to_endpoint_info(&self) -> Option<EndpointInfo> {
        let mix = self.mix_format.as_ref()?;
        let query_valid = self.shared_periods.has_valid_period_query();
        let low_latency = self.shared_periods.supports_low_latency_shared();
        let (min_p, fund_p, def_p, max_p) = if query_valid {
            (
                self.shared_periods.min_period_frames,
                self.shared_periods.fundamental_period_frames,
                self.shared_periods.default_period_frames,
                self.shared_periods.max_period_frames,
            )
        } else {
            (None, None, None, None)
        };
        Some(EndpointInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            direction: self.direction,
            is_default: self.default_roles.contains(&DefaultRole::Console)
                || self.default_roles.contains(&DefaultRole::Multimedia),
            mix_sample_rate: mix.sample_rate,
            mix_channels: mix.channels,
            mix_format: mix.sample_format,
            supports_audio_client3_query: query_valid,
            supports_low_latency_shared: low_latency,
            min_period_frames: min_p,
            fundamental_period_frames: fund_p,
            default_period_frames: def_p,
            max_period_frames: max_p,
            // No se puede inferir aislamiento fisico solo desde enumeracion basica.
            is_isolated_sink: None,
        })
    }
}
