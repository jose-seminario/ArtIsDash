use crate::playback::cpal_output::list_output_devices;
use crate::portable::{StorageMode, StoragePaths};
use serde::Serialize;

pub const OFFICIAL_WEBVIEW2_URL: &str =
    "https://developer.microsoft.com/en-us/microsoft-edge/webview2/";
pub const OFFICIAL_WINDOWS_AUDIO_URL: &str =
    "https://support.microsoft.com/en-us/windows/fix-sound-or-audio-problems-in-windows-73025246-b61c-40fb-671a-2535c7cd56c8";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CheckStatus {
    Ok,
    Warning,
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticCheck {
    pub id: String,
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
    pub official_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemDiagnosticsReport {
    pub os: String,
    pub arch: String,
    pub storage_mode: StorageMode,
    pub data_dir: String,
    pub profiles_dir: String,
    pub webview_data_dir: String,
    pub webview2_version: Option<String>,
    pub audio_output_count: usize,
    pub default_audio_output: Option<String>,
    pub checks: Vec<DiagnosticCheck>,
}

/// Ejecuta comprobaciones reales de solo lectura (sin descargar ni instalar nada).
pub fn collect_diagnostics(storage: &StoragePaths) -> SystemDiagnosticsReport {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let webview2_version = tauri::webview_version().ok();

    let (audio_output_count, default_audio_output, audio_err) = match list_output_devices() {
        Ok(list) => {
            let def = list
                .iter()
                .find(|d| d.is_default)
                .or_else(|| list.first())
                .map(|d| d.name.clone());
            (list.len(), def, None)
        }
        Err(e) => (0, None, Some(e.to_string())),
    };

    let data_writable = StoragePaths::is_dir_writable(&storage.data_dir);
    let profiles_writable = StoragePaths::is_dir_writable(&storage.profiles_dir);

    let checks = build_checks(
        &os,
        &arch,
        storage,
        webview2_version.as_deref(),
        audio_output_count,
        default_audio_output.as_deref(),
        audio_err.as_deref(),
        data_writable,
        profiles_writable,
    );

    SystemDiagnosticsReport {
        os,
        arch,
        storage_mode: storage.mode,
        data_dir: storage.data_dir.to_string_lossy().to_string(),
        profiles_dir: storage.profiles_dir.to_string_lossy().to_string(),
        webview_data_dir: storage.webview_data_dir.to_string_lossy().to_string(),
        webview2_version,
        audio_output_count,
        default_audio_output,
        checks,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_checks(
    os: &str,
    arch: &str,
    storage: &StoragePaths,
    webview2_version: Option<&str>,
    audio_output_count: usize,
    default_audio_output: Option<&str>,
    audio_error: Option<&str>,
    data_writable: bool,
    profiles_writable: bool,
) -> Vec<DiagnosticCheck> {
    let os_ok = os == "windows" && arch == "x86_64";
    let os_check = DiagnosticCheck {
        id: "platform".to_string(),
        label: "Requisitos de Windows x64".to_string(),
        status: if os_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Warning
        },
        detail: if os_ok {
            format!("Detectado {os} ({arch}). Compatible con compilacion Windows x64.")
        } else {
            format!("Detectado {os} ({arch}); este paquete esta orientado a Windows 10/11 x64.")
        },
        official_url: None,
    };

    let wv_check = match webview2_version {
        Some(ver) => DiagnosticCheck {
            id: "webview2".to_string(),
            label: "Microsoft Edge WebView2 Runtime".to_string(),
            status: CheckStatus::Ok,
            detail: format!("Runtime detectado: v{ver}."),
            official_url: Some(OFFICIAL_WEBVIEW2_URL.to_string()),
        },
        None => DiagnosticCheck {
            id: "webview2".to_string(),
            label: "Microsoft Edge WebView2 Runtime".to_string(),
            status: CheckStatus::Missing,
            detail: "No se detecto WebView2 Runtime. Instalalo desde el sitio oficial de Microsoft (nunca se descarga automaticamente).".to_string(),
            official_url: Some(OFFICIAL_WEBVIEW2_URL.to_string()),
        },
    };

    let audio_check = if let Some(err) = audio_error {
        DiagnosticCheck {
            id: "audio".to_string(),
            label: "Dispositivos de salida de audio (CPAL)".to_string(),
            status: CheckStatus::Missing,
            detail: format!("Error al enumerar dispositivos: {err}"),
            official_url: Some(OFFICIAL_WINDOWS_AUDIO_URL.to_string()),
        }
    } else if audio_output_count == 0 {
        DiagnosticCheck {
            id: "audio".to_string(),
            label: "Dispositivos de salida de audio (CPAL)".to_string(),
            status: CheckStatus::Missing,
            detail: "No se detectaron dispositivos de salida de audio activos.".to_string(),
            official_url: Some(OFFICIAL_WINDOWS_AUDIO_URL.to_string()),
        }
    } else {
        let def_txt = default_audio_output.unwrap_or("sin predeterminado");
        DiagnosticCheck {
            id: "audio".to_string(),
            label: "Dispositivos de salida de audio (CPAL)".to_string(),
            status: CheckStatus::Ok,
            detail: format!(
                "{audio_output_count} dispositivo(s) detectado(s). Principal: {def_txt}."
            ),
            official_url: None,
        }
    };

    let storage_ok = data_writable && profiles_writable;
    let mode_label = match storage.mode {
        StorageMode::Portable => "Modo Portable",
        StorageMode::Installed => "Modo Instalado",
    };
    let storage_check = DiagnosticCheck {
        id: "storage".to_string(),
        label: format!("Almacenamiento ({mode_label})"),
        status: if storage_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Warning
        },
        detail: if storage_ok {
            format!(
                "Escritura verificada en Data ({}) y Profiles ({}).",
                storage.data_dir.display(),
                storage.profiles_dir.display()
            )
        } else {
            format!(
                "Permiso de escritura incompleto (Data={data_writable}, Profiles={profiles_writable}). Mueve la carpeta portable a una ubicacion con permisos de usuario."
            )
        },
        official_url: None,
    };

    vec![os_check, wv_check, audio_check, storage_check]
}
