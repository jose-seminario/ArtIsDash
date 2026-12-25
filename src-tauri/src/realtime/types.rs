use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Direccion de un endpoint de audio de Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EndpointDirection {
    Render,
    Capture,
}

/// Formato de muestra soportado en los contratos de tiempo real.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioSampleFormat {
    F32,
    I16,
    I24,
    I32,
}

/// Origen de captura de audio en tiempo real.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureSourceKind {
    /// Captura loopback de un endpoint de salida (`Render`).
    /// Requiere `capture_endpoint_id != render_endpoint_id` para impedir feedback.
    EndpointLoopback,
    /// Entrada fisica dedicada (microfono, linea). No usa loopback de salida.
    PhysicalInput,
    /// Captura experimental por PID (Windows 10 build >= 20348 / Windows 11).
    /// No garantiza silencio del stream original del juego.
    ProcessLoopbackExperimental,
    /// Reserva para pruebas offline o fuentes sinteticas sin dispositivo fisico.
    OfflineBuffer,
}

/// Metadatos de un endpoint de audio (sin dependencias directas de WASAPI en 6A).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointInfo {
    pub id: String,
    pub name: String,
    pub direction: EndpointDirection,
    pub is_default: bool,
    pub mix_sample_rate: u32,
    pub mix_channels: usize,
    pub mix_format: AudioSampleFormat,
    /// `true` solo si `IAudioClient3::GetSharedModeEnginePeriod` devolvio datos validos
    /// y coherentes (no implica por si solo un periodo inferior al predeterminado).
    pub supports_audio_client3_query: bool,
    /// `true` solo si la consulta de periodos es valida y ofrece un periodo compartido
    /// estrictamente inferior al predeterminado (`min_period_frames < default_period_frames`).
    pub supports_low_latency_shared: bool,
    pub min_period_frames: Option<u32>,
    pub fundamental_period_frames: Option<u32>,
    pub default_period_frames: Option<u32>,
    pub max_period_frames: Option<u32>,
    /// `Some(true)` solo si se ha verificado que el endpoint no suena directamente
    /// en los auriculares fisicos del usuario. `None` significa desconocido.
    pub is_isolated_sink: Option<bool>,
}

/// Configuracion solicitada para una sesion de enrutamiento en tiempo real.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingConfig {
    pub source_kind: CaptureSourceKind,
    pub capture_endpoint_id: Option<String>,
    pub render_endpoint_id: Option<String>,
    pub target_process_id: Option<u32>,
    pub sample_rate: u32,
    pub channels: usize,
    pub sample_format: AudioSampleFormat,
    pub requested_period_frames: Option<u32>,
    /// Permite conversion de frecuencia (ASRC en 6B) cuando captura y salida difieren.
    pub allow_resampling: bool,
    /// Permite remapeo/downmix de canales cuando captura y salida difieren.
    pub allow_channel_remap: bool,
}

/// Advertencias no bloqueantes: la configuracion es valida, pero exige atencion del usuario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutingWarning {
    /// Incluso con `A != B`, no se puede garantizar ausencia de doble audio si `A`
    /// tambien llega fisicamente a los auriculares del usuario.
    PotentialDoubleAudio { reason: String },
    /// Se necesitara remuestreo adaptativo (previsto para Subetapa 6B).
    SampleRateConversionRequired { capture_hz: u32, render_hz: u32 },
    /// Se necesitara remapeo o downmix de canales.
    ChannelRemapRequired {
        capture_channels: usize,
        render_channels: usize,
    },
    /// El origen solicitado es experimental y requiere validacion en hardware real.
    ExperimentalProcessLoopback,
    /// El periodo solicitado no ha sido confirmado contra hardware `IAudioClient3`.
    UnverifiedLowLatencyPeriod { requested_frames: u32 },
}

/// Resultado de una validacion exitosa de `RoutingGuard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedRouting {
    pub config: RoutingConfig,
    pub requires_asrc: bool,
    pub requires_channel_remap: bool,
    pub warnings: Vec<RoutingWarning>,
}

/// Estados formales del motor de tiempo real.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RealtimeEngineState {
    Stopped,
    Starting,
    Running,
    Recovering,
    Stopping,
    Faulted,
}

impl RealtimeEngineState {
    /// Comprueba si la transicion `self -> next` esta permitida por la maquina de estados.
    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Stopped, Self::Starting)
                | (
                    Self::Starting,
                    Self::Running | Self::Stopping | Self::Faulted
                )
                | (
                    Self::Running,
                    Self::Recovering | Self::Stopping | Self::Faulted
                )
                | (
                    Self::Recovering,
                    Self::Running | Self::Stopping | Self::Faulted
                )
                | (Self::Stopping, Self::Stopped | Self::Faulted)
                | (Self::Faulted, Self::Stopped | Self::Starting)
        )
    }

    /// Ejecuta la transicion de estado validando las reglas formales.
    pub fn transition(self, next: Self) -> Result<Self, RealtimeError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(RealtimeError::InvalidStateTransition {
                from: self,
                to: next,
            })
        }
    }
}

/// Telemetria real reportada por el backend RT hacia el plano de control/UI.
/// `estimated_buffer_latency_ms` es siempre calculada por buffers, no medida en hardware.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RealtimeTelemetry {
    pub state: RealtimeEngineState,
    pub source_kind: Option<CaptureSourceKind>,
    pub capture_endpoint_id: Option<String>,
    pub render_endpoint_id: Option<String>,
    pub active_mode: Option<String>,
    pub sample_rate: u32,
    pub channels: usize,
    pub period_frames: u32,
    pub estimated_buffer_latency_ms: Option<f64>,
    pub drift_ratio_ppm: f64,
    pub xrun_underruns: u64,
    pub xrun_overruns: u64,
    pub contention_silences: u64,
    pub sample_peak_db: f64,
    pub true_peak_db: f64,
    pub rms_db: f64,
    pub gain_reduction_db: f64,
    pub clipping_samples: u64,
    pub non_finite_samples: u64,
    pub recovery_attempts: u32,
    pub last_error: Option<String>,
}

impl Default for RealtimeTelemetry {
    fn default() -> Self {
        Self {
            state: RealtimeEngineState::Stopped,
            source_kind: None,
            capture_endpoint_id: None,
            render_endpoint_id: None,
            active_mode: None,
            sample_rate: 0,
            channels: 0,
            period_frames: 0,
            estimated_buffer_latency_ms: None,
            drift_ratio_ppm: 0.0,
            xrun_underruns: 0,
            xrun_overruns: 0,
            contention_silences: 0,
            sample_peak_db: -120.0,
            true_peak_db: -120.0,
            rms_db: -120.0,
            gain_reduction_db: 0.0,
            clipping_samples: 0,
            non_finite_samples: 0,
            recovery_attempts: 0,
            last_error: None,
        }
    }
}

/// Errores tipados para contratos, validacion de enrutamiento y ciclo de vida RT.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum RealtimeError {
    #[error("identificador de endpoint {role} vacio o invalido")]
    InvalidEndpointId { role: &'static str },

    #[error("configuracion incompleta: {0}")]
    IncompleteConfig(&'static str),

    #[error("bucle de feedback bloqueado: Endpoint Loopback usa el mismo dispositivo ({endpoint_id}) para captura y salida")]
    FeedbackLoopBlocked { endpoint_id: String },

    #[error("frecuencia de muestreo invalida: {0} Hz")]
    InvalidSampleRate(u32),

    #[error("cantidad de canales invalida: {0}")]
    InvalidChannelCount(usize),

    #[error("tamano de periodo invalido: {0} frames")]
    InvalidPeriodFrames(u32),

    #[error("direccion de endpoint incompatible para {role}: esperada {expected:?}, recibida {actual:?}")]
    IncompatibleDirection {
        role: &'static str,
        expected: EndpointDirection,
        actual: EndpointDirection,
    },

    #[error("frecuencias de muestreo incompatibles sin resampling: captura={capture_hz} Hz, salida={render_hz} Hz")]
    IncompatibleSampleRate { capture_hz: u32, render_hz: u32 },

    #[error(
        "canales incompatibles sin remapeo: captura={capture_channels}, salida={render_channels}"
    )]
    IncompatibleChannels {
        capture_channels: usize,
        render_channels: usize,
    },

    #[error("PID objetivo invalido para Process Loopback experimental: {0}")]
    InvalidTargetProcessId(u32),

    #[error("transicion de estado invalida: {from:?} -> {to:?}")]
    InvalidStateTransition {
        from: RealtimeEngineState,
        to: RealtimeEngineState,
    },

    #[error("backend de audio en tiempo real no disponible: {0}")]
    BackendUnavailable(String),
}
