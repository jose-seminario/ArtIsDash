use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

/// Codigos HRESULT de WASAPI (`audioclient.h` / `winerror.h`).
pub const HRESULT_AUDCLNT_E_NOT_INITIALIZED: u32 = 0x8889_0001;
pub const HRESULT_AUDCLNT_E_WRONG_ENDPOINT_TYPE: u32 = 0x8889_0003;
pub const HRESULT_AUDCLNT_E_DEVICE_INVALIDATED: u32 = 0x8889_0004;
pub const HRESULT_AUDCLNT_E_OUT_OF_ORDER: u32 = 0x8889_0007;
pub const HRESULT_AUDCLNT_E_UNSUPPORTED_FORMAT: u32 = 0x8889_0008;
pub const HRESULT_AUDCLNT_E_DEVICE_IN_USE: u32 = 0x8889_000A;
pub const HRESULT_AUDCLNT_E_ENDPOINT_CREATE_FAILED: u32 = 0x8889_000F;
pub const HRESULT_AUDCLNT_E_SERVICE_NOT_RUNNING: u32 = 0x8889_0010;
pub const HRESULT_AUDCLNT_E_BUFFER_ERROR: u32 = 0x8889_0018;
pub const HRESULT_E_INVALIDARG: u32 = 0x8007_0057;

/// Clasificacion semantica de fallos del motor de captura WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureErrorKind {
    DeviceDisconnected,
    ServiceUnavailable,
    BufferError,
    OutOfOrder,
    UnsupportedFormat,
    InitializationFailed,
    EventTimeout,
    InvalidEndpoint,
    InvalidConfig,
    ShutdownRequested,
    UnsupportedPlatform,
    InternalError,
}

/// Errores tipados del subsistema de captura WASAPI (Subetapa 6D-1).
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{kind:?} en {operation}{hresult_suffix}: {message}")]
pub struct CaptureError {
    pub kind: CaptureErrorKind,
    pub operation: String,
    pub hresult: Option<u32>,
    pub hresult_suffix: String,
    pub message: String,
}

impl CaptureError {
    pub fn new(
        kind: CaptureErrorKind,
        operation: impl Into<String>,
        hresult: Option<u32>,
        message: impl Into<String>,
    ) -> Self {
        let hresult_suffix = match hresult {
            Some(code) => format!(" (HRESULT 0x{code:08X})"),
            None => String::new(),
        };
        Self {
            kind,
            operation: operation.into(),
            hresult,
            hresult_suffix,
            message: message.into(),
        }
    }

    /// Clasifica un codigo `HRESULT` de COM/WASAPI en una categoria accionable.
    pub fn from_hresult(
        operation: impl Into<String>,
        hresult: u32,
        detail: impl Into<String>,
    ) -> Self {
        let (kind, default_msg) = match hresult {
            HRESULT_AUDCLNT_E_DEVICE_INVALIDATED => (
                CaptureErrorKind::DeviceDisconnected,
                "dispositivo de audio invalidado, desconectado o reconfigurado",
            ),
            HRESULT_AUDCLNT_E_SERVICE_NOT_RUNNING => (
                CaptureErrorKind::ServiceUnavailable,
                "servicio Windows Audio (Audiosrv) no esta en ejecucion",
            ),
            HRESULT_AUDCLNT_E_BUFFER_ERROR => (
                CaptureErrorKind::BufferError,
                "error de acceso al buffer WASAPI",
            ),
            HRESULT_AUDCLNT_E_OUT_OF_ORDER => (
                CaptureErrorKind::OutOfOrder,
                "llamada WASAPI fuera de secuencia (GetBuffer/ReleaseBuffer o Initialize)",
            ),
            HRESULT_AUDCLNT_E_UNSUPPORTED_FORMAT => (
                CaptureErrorKind::UnsupportedFormat,
                "formato de mezcla o de flujo no soportado por el endpoint",
            ),
            HRESULT_AUDCLNT_E_WRONG_ENDPOINT_TYPE => (
                CaptureErrorKind::InvalidEndpoint,
                "direccion del endpoint incompatible con el modo de captura solicitado",
            ),
            HRESULT_AUDCLNT_E_DEVICE_IN_USE
            | HRESULT_AUDCLNT_E_ENDPOINT_CREATE_FAILED
            | HRESULT_AUDCLNT_E_NOT_INITIALIZED => (
                CaptureErrorKind::InitializationFailed,
                "fallo al inicializar o crear el flujo de captura",
            ),
            HRESULT_E_INVALIDARG => (
                CaptureErrorKind::InvalidConfig,
                "argumento invalido en llamada WASAPI",
            ),
            _ => (CaptureErrorKind::InternalError, "error COM/WASAPI"),
        };
        let detail_str = detail.into();
        let message = if detail_str.trim().is_empty() {
            default_msg.to_string()
        } else {
            format!("{default_msg}: {detail_str}")
        };
        Self::new(kind, operation, Some(hresult), message)
    }

    /// Indica si el fallo corresponde a desconexion o invalidacion del dispositivo.
    pub fn is_disconnect(&self) -> bool {
        self.kind == CaptureErrorKind::DeviceDisconnected
    }

    /// Indica si un eventual reintento del plano supervisor debe aplicar backoff.
    pub fn requires_backoff(&self) -> bool {
        matches!(
            self.kind,
            CaptureErrorKind::DeviceDisconnected
                | CaptureErrorKind::ServiceUnavailable
                | CaptureErrorKind::BufferError
                | CaptureErrorKind::InitializationFailed
                | CaptureErrorKind::EventTimeout
        )
    }
}

/// Politica de backoff exponencial para evitar bucles de reconexion tras desconexion o error.
///
/// La captura nunca reconecta por su cuenta dentro del hilo RT; el supervisor externo
/// consulta esta politica si decide programar un nuevo intento.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffPolicy {
    initial_ms: u64,
    max_ms: u64,
    max_attempts: u32,
    attempts: u32,
    current_ms: u64,
}

impl BackoffPolicy {
    pub fn new(initial_ms: u64, max_ms: u64, max_attempts: u32) -> Result<Self, CaptureError> {
        if initial_ms == 0 || max_ms < initial_ms {
            return Err(CaptureError::new(
                CaptureErrorKind::InvalidConfig,
                "BackoffPolicy::new",
                None,
                format!(
                    "parametros de backoff invalidos: initial_ms={initial_ms}, max_ms={max_ms}"
                ),
            ));
        }
        Ok(Self {
            initial_ms,
            max_ms,
            max_attempts,
            attempts: 0,
            current_ms: initial_ms,
        })
    }

    /// Devuelve la siguiente espera o `None` si se agoto el limite de reintentos.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.attempts >= self.max_attempts {
            return None;
        }
        let delay_ms = self.current_ms.min(self.max_ms);
        self.attempts += 1;
        self.current_ms = self.current_ms.saturating_mul(2).min(self.max_ms);
        Some(Duration::from_millis(delay_ms))
    }

    pub fn reset(&mut self) {
        self.attempts = 0;
        self.current_ms = self.initial_ms;
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn exhausted(&self) -> bool {
        self.attempts >= self.max_attempts
    }
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            initial_ms: 250,
            max_ms: 8_000,
            max_attempts: 6,
            attempts: 0,
            current_ms: 250,
        }
    }
}
