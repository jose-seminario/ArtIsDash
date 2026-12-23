use crate::realtime::types::{
    EndpointInfo, RealtimeEngineState, RealtimeError, RealtimeTelemetry, RoutingConfig,
    ValidatedRouting,
};

/// Contrato extensible para motores de audio en tiempo real.
///
/// Permite incorporar en subetapas posteriores `WasapiBackend` (6C/6D),
/// un futuro APO oficial de Windows o un dispositivo virtual opcional,
/// manteniendo desacoplados `crates/artisdash-dsp` y la interfaz Tauri.
pub trait AudioBackend: Send {
    /// Identificador estable del backend (ej. `"wasapi-shared"`).
    fn backend_id(&self) -> &'static str;

    /// Enumera los endpoints disponibles para captura y salida.
    fn enumerate_endpoints(&self) -> Result<Vec<EndpointInfo>, RealtimeError>;

    /// Valida una configuracion de enrutamiento antes de iniciar streams.
    fn validate_routing(
        &self,
        config: &RoutingConfig,
        capture: Option<&EndpointInfo>,
        render: Option<&EndpointInfo>,
    ) -> Result<ValidatedRouting, RealtimeError>;

    /// Configura el pipeline (captura, procesamiento DSP y renderizado) sin iniciar audio.
    fn configure(&mut self, routing: ValidatedRouting) -> Result<(), RealtimeError>;

    /// Inicia captura, procesamiento y salida en tiempo real.
    fn start(&mut self) -> Result<(), RealtimeError>;

    /// Detiene de forma limpia captura y salida.
    fn stop(&mut self) -> Result<(), RealtimeError>;

    /// Estado formal actual del motor RT.
    fn state(&self) -> RealtimeEngineState;

    /// Instantanea de telemetria real (sin bloquear el hilo de audio).
    fn telemetry(&self) -> RealtimeTelemetry;
}
