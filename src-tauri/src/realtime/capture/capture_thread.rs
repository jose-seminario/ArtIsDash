use crate::realtime::buffer::{AudioRingProducer, BufferMetrics};
use crate::realtime::capture::errors::{CaptureError, CaptureErrorKind};
use crate::realtime::capture::telemetry::{
    AtomicCaptureTelemetry, CaptureState, CaptureTelemetrySnapshot,
};
use crate::realtime::devices::NotificationSignal;
#[cfg(windows)]
use crate::realtime::devices::FLAG_STATE_CHANGED;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Modo de captura WASAPI soportado en Subetapa 6D-1.
///
/// No incluye `ProcessLoopbackExperimental` ni rutas de renderizado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMode {
    /// Captura loopback de un endpoint de salida (`eRender`) en Shared Mode.
    EndpointLoopback,
    /// Captura directa de una entrada fisica (`eCapture`) en Shared Mode.
    PhysicalInput,
}

/// Configuracion del hilo dedicado de captura WASAPI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureConfig {
    pub endpoint_id: String,
    pub mode: CaptureMode,
    /// Duracion solicitada del buffer interno de WASAPI (en ms, rango efectivo 20..=500).
    pub buffer_duration_ms: u32,
    /// Timeout finito de espera de eventos para evitar bloqueos indefinidos al apagar.
    pub wait_timeout_ms: u32,
}

impl CaptureConfig {
    pub fn loopback(endpoint_id: impl Into<String>) -> Self {
        Self {
            endpoint_id: endpoint_id.into(),
            mode: CaptureMode::EndpointLoopback,
            buffer_duration_ms: 100,
            wait_timeout_ms: 100,
        }
    }

    pub fn physical_input(endpoint_id: impl Into<String>) -> Self {
        Self {
            endpoint_id: endpoint_id.into(),
            mode: CaptureMode::PhysicalInput,
            buffer_duration_ms: 100,
            wait_timeout_ms: 100,
        }
    }

    pub fn validate(&self) -> Result<(), CaptureError> {
        if self.endpoint_id.trim().is_empty() {
            return Err(CaptureError::new(
                CaptureErrorKind::InvalidConfig,
                "CaptureConfig::validate",
                None,
                "endpoint_id vacio",
            ));
        }
        if !(10..=2_000).contains(&self.wait_timeout_ms) {
            return Err(CaptureError::new(
                CaptureErrorKind::InvalidConfig,
                "CaptureConfig::validate",
                None,
                format!(
                    "wait_timeout_ms fuera de rango (10..=2000): {}",
                    self.wait_timeout_ms
                ),
            ));
        }
        if !(20..=500).contains(&self.buffer_duration_ms) {
            return Err(CaptureError::new(
                CaptureErrorKind::InvalidConfig,
                "CaptureConfig::validate",
                None,
                format!(
                    "buffer_duration_ms fuera de rango (20..=500): {}",
                    self.buffer_duration_ms
                ),
            ));
        }
        Ok(())
    }
}

/// Motor propietario del hilo de captura WASAPI (sin renderizado ni ASRC ni DSP).
///
/// Propiedad de hilos:
/// - **Hilo de captura (`artisdash-wasapi-capture`)**: posee exclusivamente su apartamento
///   COM (`COINIT_MULTITHREADED`), `IMMDeviceEnumerator`, `IMMDevice`, `IAudioClient`,
///   `IAudioCaptureClient`, el buffer preasignado `scratch` y `AudioRingProducer`.
/// - **Supervisor / control**: controla el apagado mediante `AtomicBool` + evento Win32,
///   y lee telemetria atomica lock-free sin bloquear el hilo de audio.
pub struct CaptureEngine {
    stop_flag: Arc<AtomicBool>,
    #[cfg(windows)]
    stop_event: Option<Arc<win_sync::EventHandle>>,
    telemetry: Arc<AtomicCaptureTelemetry>,
    buffer_metrics: Arc<BufferMetrics>,
    handle: Option<JoinHandle<()>>,
}

impl CaptureEngine {
    /// Arranca el hilo dedicado de captura y publica frames en `producer` (SPSC 6B).
    ///
    /// Si se proporciona `supervisor_signal` (de `DeviceService::notification_signal()`),
    /// ante desconexion del dispositivo el hilo marca la senal lock-free para que el
    /// supervisor de 6C re-enumere **fuera** del hilo RT.
    pub fn start(
        config: CaptureConfig,
        producer: AudioRingProducer,
        supervisor_signal: Option<Arc<NotificationSignal>>,
    ) -> Result<Self, CaptureError> {
        config.validate()?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(AtomicCaptureTelemetry::new());
        let buffer_metrics = Arc::clone(producer.metrics());
        telemetry.set_state(CaptureState::Starting);

        #[cfg(windows)]
        let stop_event = Some(Arc::new(win_sync::EventHandle::new_manual_reset(false)?));

        let worker_stop = Arc::clone(&stop_flag);
        let worker_telemetry = Arc::clone(&telemetry);
        #[cfg(windows)]
        let worker_stop_event = stop_event.as_ref().map(Arc::clone);

        let handle = thread::Builder::new()
            .name("artisdash-wasapi-capture".to_string())
            .spawn(move || {
                #[cfg(windows)]
                if let Some(ev) = worker_stop_event {
                    run_capture_windows(
                        config,
                        producer,
                        worker_stop,
                        ev,
                        worker_telemetry,
                        supervisor_signal,
                    );
                }
                #[cfg(not(windows))]
                {
                    let _ = (config, producer, worker_stop, supervisor_signal);
                    worker_telemetry.record_error_count();
                    worker_telemetry.set_last_error(Some(
                        CaptureError::new(
                            CaptureErrorKind::UnsupportedPlatform,
                            "CaptureEngine::start",
                            None,
                            "la captura WASAPI solo esta disponible en Windows",
                        )
                        .to_string(),
                    ));
                    worker_telemetry.set_state(CaptureState::Faulted);
                }
            })
            .map_err(|e| {
                telemetry.set_state(CaptureState::Faulted);
                CaptureError::new(
                    CaptureErrorKind::InitializationFailed,
                    "thread::spawn(artisdash-wasapi-capture)",
                    None,
                    e.to_string(),
                )
            })?;

        Ok(Self {
            stop_flag,
            #[cfg(windows)]
            stop_event,
            telemetry,
            buffer_metrics,
            handle: Some(handle),
        })
    }

    /// Solicita parada sin bloquear.
    pub fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(ev) = &self.stop_event {
            ev.signal();
        }
    }

    /// Solicita parada y espera limpiamente a que el hilo libere COM y termine.
    pub fn stop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.telemetry.state(),
            CaptureState::Starting | CaptureState::Capturing
        )
    }

    /// Instantanea lock-free de telemetria combinada con metricas SPSC de 6B.
    pub fn telemetry(&self) -> CaptureTelemetrySnapshot {
        self.telemetry.snapshot(Some(&self.buffer_metrics))
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
mod win_sync {
    use crate::realtime::capture::errors::CaptureError;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};

    /// Guardia RAII para un objeto Event del kernel Win32.
    ///
    /// SAFETY invariant: los objetos Event del kernel son seguros para `SetEvent` y
    /// `WaitForMultipleObjects` desde multiples hilos mientras el handle siga abierto.
    /// Al guardarse en `Arc`, `CloseHandle` solo se ejecuta cuando el ultimo propietario cae.
    pub(crate) struct EventHandle(HANDLE);

    // SAFETY: ver invariante superior; el handle no se cierra hasta `Drop` tras `Arc`.
    unsafe impl Send for EventHandle {}
    // SAFETY: `SetEvent` sobre un objeto de kernel Event es thread-safe en Win32.
    unsafe impl Sync for EventHandle {}

    impl EventHandle {
        pub(crate) fn new_manual_reset(initial_state: bool) -> Result<Self, CaptureError> {
            // SAFETY: argumentos por defecto; devuelve un handle kernel valido o error.
            let handle = unsafe { CreateEventW(None, true, initial_state, None) }.map_err(|e| {
                CaptureError::from_hresult(
                    "CreateEventW(manual_reset)",
                    e.code().0 as u32,
                    e.message(),
                )
            })?;
            Ok(Self(handle))
        }

        pub(crate) fn new_auto_reset() -> Result<Self, CaptureError> {
            // SAFETY: evento auto-reset usado por `IAudioClient::SetEventHandle`.
            let handle = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| {
                CaptureError::from_hresult(
                    "CreateEventW(auto_reset)",
                    e.code().0 as u32,
                    e.message(),
                )
            })?;
            Ok(Self(handle))
        }

        pub(crate) fn raw(&self) -> HANDLE {
            self.0
        }

        pub(crate) fn signal(&self) {
            // SAFETY: `self.0` es un handle kernel Event valido mientras exista `self`.
            let _ = unsafe { SetEvent(self.0) };
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` es propiedad unica de este guardia tras caer el ultimo `Arc`.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }
}

#[cfg(windows)]
enum ActiveCaptureSession {
    Loopback(crate::realtime::capture::endpoint_loopback::EndpointLoopbackCapture),
    Physical(crate::realtime::capture::physical_input::PhysicalInputCapture),
}

#[cfg(windows)]
impl ActiveCaptureSession {
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Loopback(s) => s.mix_format.sample_rate,
            Self::Physical(s) => s.mix_format.sample_rate,
        }
    }

    fn channels(&self) -> usize {
        match self {
            Self::Loopback(s) => s.mix_format.channels,
            Self::Physical(s) => s.mix_format.channels,
        }
    }

    fn layout(&self) -> crate::realtime::capture::format_conversion::SampleLayout {
        match self {
            Self::Loopback(s) => s.layout,
            Self::Physical(s) => s.layout,
        }
    }

    fn buffer_frames(&self) -> u32 {
        match self {
            Self::Loopback(s) => s.buffer_frames,
            Self::Physical(s) => s.buffer_frames,
        }
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        match self {
            Self::Loopback(s) => s.start(),
            Self::Physical(s) => s.start(),
        }
    }

    fn stop(&mut self) {
        match self {
            Self::Loopback(s) => s.stop(),
            Self::Physical(s) => s.stop(),
        }
    }

    fn drain_packets(
        &self,
        processor: &mut crate::realtime::capture::telemetry::CapturePacketProcessor,
        stop_flag: &AtomicBool,
    ) -> Result<usize, CaptureError> {
        match self {
            Self::Loopback(s) => s.drain_packets(processor, stop_flag),
            Self::Physical(s) => s.drain_packets(processor, stop_flag),
        }
    }
}

#[cfg(windows)]
fn run_capture_windows(
    config: CaptureConfig,
    producer: AudioRingProducer,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<win_sync::EventHandle>,
    telemetry: Arc<AtomicCaptureTelemetry>,
    supervisor_signal: Option<Arc<NotificationSignal>>,
) {
    use crate::realtime::capture::endpoint_loopback::EndpointLoopbackCapture;
    use crate::realtime::capture::physical_input::PhysicalInputCapture;
    use crate::realtime::capture::telemetry::CapturePacketProcessor;
    use crate::realtime::devices::enumeration::{create_enumerator, ComApartmentGuard};
    use windows::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::WaitForMultipleObjects;

    if stop_flag.load(Ordering::Acquire) {
        telemetry.set_state(CaptureState::Stopped);
        return;
    }

    // 1. Apartamento COM exclusivo de este hilo de captura.
    let _com = match ComApartmentGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            fail_before_loop(
                &telemetry,
                CaptureError::new(
                    CaptureErrorKind::InitializationFailed,
                    "ComApartmentGuard::init_mta",
                    None,
                    e.to_string(),
                ),
            );
            return;
        }
    };

    // 2. Evento auto-reset que WASAPI senalara cuando haya paquetes disponibles.
    let audio_event = match win_sync::EventHandle::new_auto_reset() {
        Ok(ev) => ev,
        Err(e) => {
            fail_before_loop(&telemetry, e);
            return;
        }
    };

    // 3. Crear enumerador COM local y abrir el endpoint solicitado (una sola vez al iniciar).
    let enumerator = match create_enumerator() {
        Ok(en) => en,
        Err(e) => {
            fail_before_loop(
                &telemetry,
                CaptureError::new(
                    CaptureErrorKind::InitializationFailed,
                    "create_enumerator",
                    None,
                    e.to_string(),
                ),
            );
            return;
        }
    };

    let session = match config.mode {
        CaptureMode::EndpointLoopback => EndpointLoopbackCapture::open(
            &enumerator,
            &config.endpoint_id,
            audio_event.raw(),
            config.buffer_duration_ms,
        )
        .map(ActiveCaptureSession::Loopback),
        CaptureMode::PhysicalInput => PhysicalInputCapture::open(
            &enumerator,
            &config.endpoint_id,
            audio_event.raw(),
            config.buffer_duration_ms,
        )
        .map(ActiveCaptureSession::Physical),
    };
    let mut session = match session {
        Ok(s) => s,
        Err(err) => {
            if err.is_disconnect() {
                if let Some(sig) = &supervisor_signal {
                    sig.mark_dirty(FLAG_STATE_CHANGED);
                }
            }
            fail_before_loop(&telemetry, err);
            return;
        }
    };
    // Soltar el enumerador: nunca se enumera dentro del bucle RT.
    drop(enumerator);

    telemetry.set_stream_format(session.sample_rate(), session.channels());

    let max_packet_frames = (session.buffer_frames() as usize).max(1024);
    let mut processor = match CapturePacketProcessor::new(
        session.layout(),
        max_packet_frames,
        producer,
        Arc::clone(&telemetry),
    ) {
        Some(p) => p,
        None => {
            fail_before_loop(
                &telemetry,
                CaptureError::new(
                    CaptureErrorKind::InitializationFailed,
                    "CapturePacketProcessor::new",
                    None,
                    "tamano de buffer scratch invalido",
                ),
            );
            return;
        }
    };

    if let Err(err) = session.start() {
        if err.is_disconnect() {
            if let Some(sig) = &supervisor_signal {
                sig.mark_dirty(FLAG_STATE_CHANGED);
            }
        }
        fail_before_loop(&telemetry, err);
        return;
    }

    telemetry.set_state(CaptureState::Capturing);
    let wait_handles = [stop_event.raw(), audio_event.raw()];
    let mut exit_state = CaptureState::Stopped;

    // 4. Bucle principal impulsado por eventos (cero asignaciones, cero logging, cero Mutex).
    loop {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        // SAFETY: ambos handles siguen vivos durante todo el bucle (`stop_event` en `Arc`,
        // `audio_event` en el stack de este hilo).
        let wait_res =
            unsafe { WaitForMultipleObjects(&wait_handles, false, config.wait_timeout_ms) };

        if wait_res.0 == WAIT_OBJECT_0.0 {
            break;
        } else if wait_res.0 == WAIT_OBJECT_0.0 + 1 {
            if let Err(err) = session.drain_packets(&mut processor, &stop_flag) {
                exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
                break;
            }
        } else if wait_res.0 == WAIT_TIMEOUT.0 {
            telemetry.record_timeout();
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            // Drenado preventivo: si un driver antiguo no dispara el evento en loopback,
            // evita perder paquetes pendientes sin bloquear el apagado.
            if let Err(err) = session.drain_packets(&mut processor, &stop_flag) {
                exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
                break;
            }
        } else if wait_res.0 == WAIT_FAILED.0 {
            let err = CaptureError::new(
                CaptureErrorKind::InternalError,
                "WaitForMultipleObjects",
                None,
                "WAIT_FAILED esperando evento de captura",
            );
            exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
            break;
        }
    }

    // 5. Parada limpia y liberacion ordenada de interfaces COM antes de caer `_com`.
    if exit_state == CaptureState::Stopped {
        telemetry.set_state(CaptureState::Stopping);
    }
    session.stop();
    drop(session);
    telemetry.set_state(exit_state);
}

#[cfg(windows)]
fn fail_before_loop(telemetry: &AtomicCaptureTelemetry, err: CaptureError) {
    let target = if err.is_disconnect() {
        CaptureState::Disconnected
    } else {
        CaptureState::Faulted
    };
    telemetry.record_error_count();
    telemetry.set_last_error(Some(err.to_string()));
    telemetry.set_state(target);
}

#[cfg(windows)]
fn handle_loop_error(
    telemetry: &AtomicCaptureTelemetry,
    supervisor_signal: &Option<Arc<NotificationSignal>>,
    err: CaptureError,
) -> CaptureState {
    telemetry.record_error_count();
    telemetry.set_last_error(Some(err.to_string()));
    if err.is_disconnect() {
        // Notificar al supervisor de 6C mediante atomicos lock-free; nunca enumerar aqui.
        if let Some(sig) = supervisor_signal {
            sig.mark_dirty(FLAG_STATE_CHANGED);
        }
        CaptureState::Disconnected
    } else {
        CaptureState::Faulted
    }
}
