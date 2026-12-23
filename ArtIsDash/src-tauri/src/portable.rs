use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Nombre del archivo marcador que activa el modo portable junto al ejecutable.
pub const PORTABLE_MARKER_FILE: &str = "portable.flag";

/// Modo de almacenamiento detectado en tiempo de ejecucion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageMode {
    Portable,
    Installed,
}

/// Rutas reales resueltas para datos, perfiles y cache de WebView2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoragePaths {
    pub mode: StorageMode,
    pub base_dir: PathBuf,
    pub data_dir: PathBuf,
    pub profiles_dir: PathBuf,
    pub webview_data_dir: PathBuf,
    pub exe_dir: PathBuf,
}

impl StoragePaths {
    /// Detecta automaticamente si el ejecutable corre en modo portable o instalado.
    pub fn resolve_current() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        Self::resolve_from(&exe_dir, local_app_data.as_deref())
    }

    /// Resolucion determinista (testeable sin depender del entorno real).
    ///
    /// Se activa `StorageMode::Portable` cuando junto al ejecutable existe:
    /// - el archivo marcador `portable.flag`, o
    /// - la carpeta `Data/`.
    pub fn resolve_from(exe_dir: &Path, local_app_data: Option<&Path>) -> Self {
        let has_marker = exe_dir.join(PORTABLE_MARKER_FILE).is_file();
        let has_data_dir = exe_dir.join("Data").is_dir();

        if has_marker || has_data_dir {
            let data_dir = exe_dir.join("Data");
            let profiles_dir = exe_dir.join("Profiles");
            let webview_data_dir = data_dir.join("EBWebView");
            Self {
                mode: StorageMode::Portable,
                base_dir: exe_dir.to_path_buf(),
                data_dir,
                profiles_dir,
                webview_data_dir,
                exe_dir: exe_dir.to_path_buf(),
            }
        } else {
            let base_dir = local_app_data
                .map(|p| p.join("ArtIsDash"))
                .unwrap_or_else(|| exe_dir.join("ArtIsDashUserData"));
            let data_dir = base_dir.join("Data");
            let profiles_dir = base_dir.join("Profiles");
            let webview_data_dir = data_dir.join("EBWebView");
            Self {
                mode: StorageMode::Installed,
                base_dir,
                data_dir,
                profiles_dir,
                webview_data_dir,
                exe_dir: exe_dir.to_path_buf(),
            }
        }
    }

    /// Crea las carpetas necesarias (sin tocar el registro ni directorios externos).
    pub fn ensure_directories(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.profiles_dir)?;
        fs::create_dir_all(&self.webview_data_dir)?;
        Ok(())
    }

    /// Comprueba de forma real si una carpeta permite escribir archivos (y borra la sonda).
    pub fn is_dir_writable(dir: &Path) -> bool {
        if fs::create_dir_all(dir).is_err() {
            return false;
        }
        let probe = dir.join(".artisdash_write_probe");
        match fs::write(&probe, b"ok") {
            Ok(()) => {
                let _ = fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}
