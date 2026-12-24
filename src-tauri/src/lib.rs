pub mod commands;
pub mod diagnostics;
pub mod error;
pub mod playback;
pub mod portable;
pub mod realtime;
pub mod state;

use portable::StoragePaths;
use state::AppState;
use std::sync::Arc;
use tauri::{WebviewUrl, WebviewWindowBuilder};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let storage = StoragePaths::resolve_current();
    let _ = storage.ensure_directories();
    let app_state = Arc::new(AppState::new_with_storage(storage.clone()));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .setup(move |app| {
            // Crea la ventana principal con `data_directory` explicito para que el modo
            // portable guarde cache/datos de WebView2 dentro de `Data/EBWebView` sin tocar
            // %LOCALAPPDATA% ni el registro de Windows.
            let title = match storage.mode {
                portable::StorageMode::Portable => {
                    "ArtIsDash Portable — Competitive Audio Engine (Offline WAV MVP)"
                }
                portable::StorageMode::Installed => {
                    "ArtIsDash — Competitive Audio Engine (Offline WAV MVP)"
                }
            };
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title(title)
                .inner_size(1280.0, 820.0)
                .min_inner_size(960.0, 640.0)
                .resizable(true)
                .data_directory(storage.webview_data_dir.clone())
                .build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_engine_status,
            commands::get_system_diagnostics,
            commands::list_output_devices,
            commands::load_wav,
            commands::load_demo_signal,
            commands::update_dsp_params,
            commands::set_bypass,
            commands::compute_eq_curve,
            commands::process_loaded_wav,
            commands::export_processed_wav,
            commands::set_playback_source,
            commands::playback_control,
            commands::get_playback_status,
            commands::wasapi_list_endpoints,
            commands::wasapi_get_default_endpoint,
            commands::wasapi_get_endpoint_capabilities,
            commands::wasapi_device_service_status,
        ])
        .run(tauri::generate_context!())
        .expect("error al iniciar la aplicacion Tauri 2 de ArtIsDash");
}
