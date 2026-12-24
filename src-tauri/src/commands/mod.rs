use crate::diagnostics::SystemDiagnosticsReport;
use crate::error::AppError;
use crate::playback::cpal_output::OutputDeviceInfo;
use crate::playback::engine::PlaybackSource;
use crate::playback::{PlaybackAction, PlaybackStatus};
use crate::realtime::devices::{
    DefaultRole, DeviceError, DeviceServiceStatus, DiscoveredEndpoint,
};
use crate::realtime::EndpointDirection;
use crate::state::{
    AppState, DemoSignalKind, EngineStatus, EqCurveResponse, ExportResult, WavInfo,
};
use artisdash_dsp::{DspParams, WavComparisonReport, WavOutputFormat};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub fn get_engine_status(state: State<'_, Arc<AppState>>) -> EngineStatus {
    state.status()
}

#[tauri::command]
pub fn get_system_diagnostics(state: State<'_, Arc<AppState>>) -> SystemDiagnosticsReport {
    state.diagnostics()
}

#[tauri::command]
pub fn list_output_devices(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<OutputDeviceInfo>, AppError> {
    state.playback.list_devices()
}

#[tauri::command]
pub async fn load_wav(path: String, state: State<'_, Arc<AppState>>) -> Result<WavInfo, AppError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidParameter(
            "ruta de archivo vacia".to_string(),
        ));
    }
    let app = Arc::clone(state.inner());
    let path_buf = PathBuf::from(trimmed);
    tauri::async_runtime::spawn_blocking(move || app.load_wav_from_path(&path_buf))
        .await
        .map_err(|e| AppError::State(e.to_string()))?
}

#[tauri::command]
pub async fn load_demo_signal(
    kind: DemoSignalKind,
    sample_rate: u32,
    channels: usize,
    duration_secs: f32,
    state: State<'_, Arc<AppState>>,
) -> Result<WavInfo, AppError> {
    let app = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        app.load_demo_signal(kind, sample_rate, channels, duration_secs)
    })
    .await
    .map_err(|e| AppError::State(e.to_string()))?
}

#[tauri::command]
pub fn update_dsp_params(params: DspParams, state: State<'_, Arc<AppState>>) -> DspParams {
    state.update_params(params)
}

#[tauri::command]
pub fn set_bypass(bypass: bool, state: State<'_, Arc<AppState>>) -> DspParams {
    let mut p = state.params.load();
    p.bypass = bypass;
    state.update_params(p)
}

#[tauri::command]
pub fn compute_eq_curve(
    params: DspParams,
    sample_rate: Option<u32>,
    points: Option<usize>,
    state: State<'_, Arc<AppState>>,
) -> EqCurveResponse {
    state.compute_eq_curve(params, sample_rate, points)
}

#[tauri::command]
pub async fn process_loaded_wav(
    params: Option<DspParams>,
    output_format: Option<WavOutputFormat>,
    state: State<'_, Arc<AppState>>,
) -> Result<WavComparisonReport, AppError> {
    let app = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || app.process_current(params, output_format))
        .await
        .map_err(|e| AppError::State(e.to_string()))?
}

#[tauri::command]
pub async fn export_processed_wav(
    output_path: String,
    output_format: WavOutputFormat,
    state: State<'_, Arc<AppState>>,
) -> Result<ExportResult, AppError> {
    let trimmed = output_path.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidParameter(
            "ruta de exportacion vacia".to_string(),
        ));
    }
    let app = Arc::clone(state.inner());
    let path_buf = PathBuf::from(trimmed);
    tauri::async_runtime::spawn_blocking(move || app.export_processed(&path_buf, output_format))
        .await
        .map_err(|e| AppError::State(e.to_string()))?
}

#[tauri::command]
pub fn set_playback_source(
    source: PlaybackSource,
    state: State<'_, Arc<AppState>>,
) -> Result<PlaybackStatus, AppError> {
    state.playback.set_source(source)
}

#[tauri::command]
pub fn playback_control(
    action: PlaybackAction,
    seek_frame: Option<usize>,
    device_name: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<PlaybackStatus, AppError> {
    state.playback.control(action, seek_frame, device_name)
}

#[tauri::command]
pub fn get_playback_status(state: State<'_, Arc<AppState>>) -> PlaybackStatus {
    state.playback.status()
}

#[tauri::command]
pub fn wasapi_list_endpoints(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<DiscoveredEndpoint>, DeviceError> {
    state.device_service.endpoints()
}

#[tauri::command]
pub fn wasapi_get_default_endpoint(
    direction: EndpointDirection,
    role: DefaultRole,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<DiscoveredEndpoint>, DeviceError> {
    state.device_service.default_endpoint(direction, role)
}

#[tauri::command]
pub fn wasapi_get_endpoint_capabilities(
    endpoint_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<DiscoveredEndpoint, DeviceError> {
    state.device_service.endpoint_by_id(&endpoint_id)
}

#[tauri::command]
pub fn wasapi_device_service_status(state: State<'_, Arc<AppState>>) -> DeviceServiceStatus {
    state.device_service.status()
}
