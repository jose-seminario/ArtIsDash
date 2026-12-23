pub mod commands;
pub mod error;
pub mod playback;
pub mod state;

use state::AppState;
use std::sync::Arc;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state = Arc::new(AppState::new());

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            commands::get_engine_status,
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
        ])
        .run(tauri::generate_context!())
        .expect("error al iniciar la aplicacion Tauri 2 de ArtIsDash");
}
