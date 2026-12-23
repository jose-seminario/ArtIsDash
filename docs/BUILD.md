# Compilación Remota con GitHub Actions

ArtIsDash está configurado para compilarse y probarse **exclusivamente en runners Windows de GitHub Actions** (`windows-2022`), sin instalar Rust, Visual Studio Build Tools, Windows SDK ni Node.js en la computadora local.

## Workflows disponibles

| Archivo | Disparador | Función |
| :--- | :--- | :--- |
| `.github/workflows/ci.yml` | `push` / `pull_request` a `main`, o ejecución manual | Ejecuta `rustfmt --check`, `clippy -D warnings`, `cargo test` y build release de `artisdash-dsp`. Cuando exista `package.json`, también valida TypeScript y build del frontend. |
| `.github/workflows/build-windows.yml` | Manual (`workflow_dispatch`) o cambios en `src/`, `src-tauri/`, `crates/` | Compila la app de escritorio Tauri 2 para `x86_64-pc-windows-msvc` y sube el artefacto `ArtIsDash-windows-x64` (retención: 14 días). |
| `.github/workflows/release.yml` | Push de un tag `v*.*.*` | Genera instaladores Windows (NSIS/MSI) y crea un **borrador de Release** en GitHub sin certificados privados. |

## Cómo ejecutar y descargar artefactos

1. Sube los cambios a la rama `main` del repositorio `https://github.com/jose-seminario/ArtIsDash`.
2. Abre la pestaña **Actions** en GitHub.
3. Selecciona el workflow **CI** o **Build Windows (Tauri 2)** y entra en la ejecución más reciente.
4. En **CI**, revisa los logs de `Rust DSP (Windows MSVC)` (formato, lint, tests y compilación).
5. Cuando esté activa la compilación de escritorio (**Etapa 6+**), descarga el paquete `ArtIsDash-windows-x64` desde la sección **Artifacts** al final de la ejecución.

## Nota sobre firmas y seguridad

* No se almacenan certificados `.p12`/`.pfx`, contraseñas ni claves privadas en el repositorio.
* Los ejecutables e instaladores generados por `build-windows.yml` y `release.yml` inicialmente **no tienen firma digital comercial** (Windows SmartScreen puede mostrar advertencia hasta que exista firma oficial).

## Nota sobre pruebas de audio

GitHub Actions **no prueba hardware de audio real**. La verificación de dispositivos WASAPI, latencia real, estabilidad ante desconexión y comparación auditiva A/B debe realizarse manualmente ejecutando el artefacto descargado en Windows 11.
