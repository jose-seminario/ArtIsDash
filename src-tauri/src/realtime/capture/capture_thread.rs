use crate::realtime::buffer::{AudioRingProducer, BufferMetrics};
use crate::realtime::capture::errors::{CaptureError, CaptureErrorKind};
use crate::realtime::capture::telemetry::{
    AtomicCaptureTelemetry, CaptureState, CaptureTelemetrySnapshot,
};
use crate::realtime::devices::NotificationSignal;
#[cfg(windows)]
use crate::realtime::devices::FLAG_STATE_CHANGED;
#[cfg(windows)]
use crate::realtime::segment::SegmentBoundaryProducer;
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

/// Resumen `Copy` de un ciclo de drenado de `IAudioCaptureClient` (cero asignaciones).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DrainSummary {
    pub(crate) pushed_frames: usize,
    pub(crate) saw_discontinuity: bool,
}

/// Determina si debe senalizarse `data_ready` al terminar un lote o al salir por error.
///
/// Matriz aprobada (Paso 4 / 6D-2):
/// - Frames publicados (`pushed_frames > 0`, incluye discontinuidad con frames y overrun parcial): `true`.
/// - Discontinuidad sin frames o con overrun total (`saw_discontinuity`): `true`.
/// - Error terminal (`Disconnected` o `Faulted`, con o sin frames previos): `true` (tras `set_state`).
/// - Overrun total sin discontinuidad ni error, o parada normal sin datos nuevos: `false`.
#[inline]
pub(crate) fn should_signal_data_ready(summary: DrainSummary, exit_state: CaptureState) -> bool {
    summary.pushed_frames > 0
        || summary.saw_discontinuity
        || matches!(
            exit_state,
            CaptureState::Disconnected | CaptureState::Faulted
        )
}

#[cfg(windows)]
#[inline]
fn signal_data_ready(
    data_ready: Option<&win_sync::EventHandle>,
    telemetry: &AtomicCaptureTelemetry,
) {
    if let Some(ev) = data_ready {
        if !ev.signal() {
            telemetry.record_error_count();
        }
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
        Self::start_impl(
            config,
            producer,
            supervisor_signal,
            Arc::new(AtomicCaptureTelemetry::new()),
            #[cfg(windows)]
            None,
            #[cfg(windows)]
            None,
        )
    }

    /// Arranca el hilo de captura conectando un evento `data_ready` (auto-reset) que se
    /// senaliza como maximo una vez por lote drenado (fuera de `GetBuffer`/`ReleaseBuffer`)
    /// o una vez al salir por error terminal (despues de publicar `Disconnected`/`Faulted`).
    #[cfg(windows)]
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Paso 4 prepara la API para el worker procesador de Paso 7"
        )
    )]
    pub(crate) fn start_with_data_ready(
        config: CaptureConfig,
        producer: AudioRingProducer,
        supervisor_signal: Option<Arc<NotificationSignal>>,
        data_ready: Option<Arc<win_sync::EventHandle>>,
    ) -> Result<Self, CaptureError> {
        Self::start_impl(
            config,
            producer,
            supervisor_signal,
            Arc::new(AtomicCaptureTelemetry::new()),
            None,
            data_ready,
        )
    }

    /// Constructor de produccion para 6D-2: exige obligatoriamente `boundary_producer`
    /// (`SPSC_in_markers`) y `data_ready` (`EventHandle` auto-reset).
    #[cfg(windows)]
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Conveniencia interna usada por tests; session.rs usa start_realtime_with_telemetry"
        )
    )]
    pub(crate) fn start_realtime(
        config: CaptureConfig,
        producer: AudioRingProducer,
        boundary_producer: SegmentBoundaryProducer,
        data_ready: Arc<win_sync::EventHandle>,
        supervisor_signal: Option<Arc<NotificationSignal>>,
    ) -> Result<Self, CaptureError> {
        Self::start_realtime_with_telemetry(
            config,
            producer,
            boundary_producer,
            Arc::new(AtomicCaptureTelemetry::new()),
            data_ready,
            supervisor_signal,
        )
    }

    /// Constructor de sesion integrada 6D-2 (Paso 8): permite compartir el mismo
    /// `Arc<AtomicCaptureTelemetry>` entre `CaptureEngine`, `ProcessingPipeline` y
    /// `RealtimeProcessorEngine`.
    #[cfg(windows)]
    pub(crate) fn start_realtime_with_telemetry(
        config: CaptureConfig,
        producer: AudioRingProducer,
        boundary_producer: SegmentBoundaryProducer,
        telemetry: Arc<AtomicCaptureTelemetry>,
        data_ready: Arc<win_sync::EventHandle>,
        supervisor_signal: Option<Arc<NotificationSignal>>,
    ) -> Result<Self, CaptureError> {
        Self::start_impl(
            config,
            producer,
            supervisor_signal,
            telemetry,
            Some(boundary_producer),
            Some(data_ready),
        )
    }

    fn start_impl(
        config: CaptureConfig,
        producer: AudioRingProducer,
        supervisor_signal: Option<Arc<NotificationSignal>>,
        telemetry: Arc<AtomicCaptureTelemetry>,
        #[cfg(windows)] boundary_producer: Option<SegmentBoundaryProducer>,
        #[cfg(windows)] data_ready: Option<Arc<win_sync::EventHandle>>,
    ) -> Result<Self, CaptureError> {
        config.validate()?;

        let stop_flag = Arc::new(AtomicBool::new(false));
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
                        boundary_producer,
                        worker_stop,
                        ev,
                        data_ready,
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

    /// Devuelve una instantanea serializable de telemetria combinada con metricas SPSC de 6B.
    ///
    /// - `telemetry()` / `snapshot()`: pueden adquirir `RwLock` y clonar `String` (`last_error`),
    ///   por lo que estan destinados al plano de control / UI fuera del camino critico.
    /// - `telemetry_handle()`, `discontinuities_atomic()` y `state()`: accesores atomicos
    ///   destinados al consumo sin bloqueos desde el plano realtime.
    pub fn telemetry(&self) -> CaptureTelemetrySnapshot {
        self.telemetry.snapshot(Some(&self.buffer_metrics))
    }

    /// Clona el `Arc` hacia los contadores atomicos (llamar en configuracion, fuera del hilo RT).
    pub fn telemetry_handle(&self) -> Arc<AtomicCaptureTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Lectura atomica lock-free (`Acquire`) del contador de discontinuidades.
    #[inline]
    pub fn discontinuities_atomic(&self) -> u64 {
        self.telemetry.discontinuities()
    }

    /// Lectura atomica lock-free (`Acquire`) de fallos al publicar fronteras (`SPSC_in_markers`).
    #[inline]
    pub fn marker_overruns_atomic(&self) -> u64 {
        self.telemetry.marker_overruns()
    }

    /// Lectura atomica lock-free (`Acquire`) de desbordamientos de indices de captura.
    #[inline]
    pub fn index_overflows_atomic(&self) -> u64 {
        self.telemetry.index_overflows()
    }

    /// Lectura atomica lock-free (`Acquire`) del estado de captura.
    #[inline]
    pub fn state(&self) -> CaptureState {
        self.telemetry.state()
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
pub(crate) mod win_sync {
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

        pub(crate) fn signal(&self) -> bool {
            // SAFETY: `self.0` es un handle kernel Event valido mientras exista `self`.
            // No bloquea al emisor ni hace panic si el kernel reporta fallo.
            unsafe { SetEvent(self.0) }.is_ok()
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
    ) -> Result<DrainSummary, (DrainSummary, CaptureError)> {
        match self {
            Self::Loopback(s) => s.drain_packets(processor, stop_flag),
            Self::Physical(s) => s.drain_packets(processor, stop_flag),
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_capture_windows(
    config: CaptureConfig,
    producer: AudioRingProducer,
    boundary_producer: Option<SegmentBoundaryProducer>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<win_sync::EventHandle>,
    data_ready: Option<Arc<win_sync::EventHandle>>,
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
        signal_data_ready(data_ready.as_deref(), &telemetry);
        return;
    }

    // 1. Apartamento COM exclusivo de este hilo de captura.
    let _com = match ComApartmentGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            fail_before_loop(
                &telemetry,
                data_ready.as_deref(),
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
            fail_before_loop(&telemetry, data_ready.as_deref(), e);
            return;
        }
    };

    // 3. Crear enumerador COM local y abrir el endpoint solicitado (una sola vez al iniciar).
    let enumerator = match create_enumerator() {
        Ok(en) => en,
        Err(e) => {
            fail_before_loop(
                &telemetry,
                data_ready.as_deref(),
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
            fail_before_loop(&telemetry, data_ready.as_deref(), err);
            return;
        }
    };
    // Soltar el enumerador: nunca se enumera dentro del bucle RT.
    drop(enumerator);

    telemetry.set_stream_format(session.sample_rate(), session.channels());

    let max_packet_frames = (session.buffer_frames() as usize).max(1024);
    let processor_opt = match boundary_producer {
        Some(bp) => CapturePacketProcessor::new_with_boundaries(
            session.layout(),
            max_packet_frames,
            producer,
            bp,
            Arc::clone(&telemetry),
        ),
        None => CapturePacketProcessor::new(
            session.layout(),
            max_packet_frames,
            producer,
            Arc::clone(&telemetry),
        ),
    };
    let mut processor = match processor_opt {
        Some(p) => p,
        None => {
            fail_before_loop(
                &telemetry,
                data_ready.as_deref(),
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
        fail_before_loop(&telemetry, data_ready.as_deref(), err);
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
            match session.drain_packets(&mut processor, &stop_flag) {
                Ok(summary) => {
                    if should_signal_data_ready(summary, CaptureState::Capturing) {
                        signal_data_ready(data_ready.as_deref(), &telemetry);
                    }
                }
                Err((summary, err)) => {
                    exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
                    // Publicar estado terminal ANTES de senalizar `data_ready` para que el
                    // procesador drene frames pendientes y observe el error sin esperar timeout.
                    telemetry.set_state(exit_state);
                    if should_signal_data_ready(summary, exit_state) {
                        signal_data_ready(data_ready.as_deref(), &telemetry);
                    }
                    break;
                }
            }
        } else if wait_res.0 == WAIT_TIMEOUT.0 {
            telemetry.record_timeout();
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            // Drenado preventivo: si un driver antiguo no dispara el evento en loopback,
            // evita perder paquetes pendientes sin bloquear el apagado.
            match session.drain_packets(&mut processor, &stop_flag) {
                Ok(summary) => {
                    if should_signal_data_ready(summary, CaptureState::Capturing) {
                        signal_data_ready(data_ready.as_deref(), &telemetry);
                    }
                }
                Err((summary, err)) => {
                    exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
                    telemetry.set_state(exit_state);
                    if should_signal_data_ready(summary, exit_state) {
                        signal_data_ready(data_ready.as_deref(), &telemetry);
                    }
                    break;
                }
            }
        } else if wait_res.0 == WAIT_FAILED.0 {
            let err = CaptureError::new(
                CaptureErrorKind::InternalError,
                "WaitForMultipleObjects",
                None,
                "WAIT_FAILED esperando evento de captura",
            );
            exit_state = handle_loop_error(&telemetry, &supervisor_signal, err);
            telemetry.set_state(exit_state);
            signal_data_ready(data_ready.as_deref(), &telemetry);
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
    // En parada normal, senalizar el mismo `data_ready` compartido *despues* de publicar
    // `CaptureState::Stopped` para que el worker despierte de inmediato sin esperar timeout.
    if exit_state == CaptureState::Stopped {
        signal_data_ready(data_ready.as_deref(), &telemetry);
    }
}

#[cfg(windows)]
fn fail_before_loop(
    telemetry: &AtomicCaptureTelemetry,
    data_ready: Option<&win_sync::EventHandle>,
    err: CaptureError,
) {
    let target = if err.is_disconnect() {
        CaptureState::Disconnected
    } else {
        CaptureState::Faulted
    };
    telemetry.record_error_count();
    telemetry.set_last_error(Some(err.to_string()));
    telemetry.set_state(target);
    signal_data_ready(data_ready, telemetry);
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

#[cfg(test)]
mod tests {
    use super::{should_signal_data_ready, CaptureState, DrainSummary};

    #[test]
    fn drain_summary_and_signal_policy_matrix() {
        // 1. Frames publicados correctamente.
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 480,
                saw_discontinuity: false,
            },
            CaptureState::Capturing
        ));

        // 2. Discontinuidad con frames publicados.
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 480,
                saw_discontinuity: true,
            },
            CaptureState::Capturing
        ));

        // 3. Discontinuidad con cero frames (o con overrun total + discontinuidad).
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 0,
                saw_discontinuity: true,
            },
            CaptureState::Capturing
        ));

        // 4. Overrun parcial (0 < pushed < requested).
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 120,
                saw_discontinuity: false,
            },
            CaptureState::Capturing
        ));

        // 5. Overrun total sin discontinuidad ni error -> NO despertar innecesariamente.
        assert!(!should_signal_data_ready(
            DrainSummary {
                pushed_frames: 0,
                saw_discontinuity: false,
            },
            CaptureState::Capturing
        ));

        // 6. Error despues de publicar frames (Disconnected y Faulted).
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 240,
                saw_discontinuity: false,
            },
            CaptureState::Disconnected
        ));
        assert!(should_signal_data_ready(
            DrainSummary {
                pushed_frames: 240,
                saw_discontinuity: false,
            },
            CaptureState::Faulted
        ));

        // 7. Desconexion o fallo sin frames publicados -> despertar para salir del timeout.
        assert!(should_signal_data_ready(
            DrainSummary::default(),
            CaptureState::Disconnected
        ));
        assert!(should_signal_data_ready(
            DrainSummary::default(),
            CaptureState::Faulted
        ));

        // 8. Parada normal sin frames ni discontinuidades nuevas -> NO senalizar data_ready.
        assert!(!should_signal_data_ready(
            DrainSummary::default(),
            CaptureState::Stopped
        ));
    }

    #[cfg(windows)]
    #[test]
    fn event_handle_auto_reset_coalesces_prioritizes_stop_and_survives_drop() {
        use super::win_sync::EventHandle;
        use std::sync::Arc;
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};

        let data_ready = Arc::new(EventHandle::new_auto_reset().unwrap());
        let stop_event = Arc::new(EventHandle::new_manual_reset(false).unwrap());

        // Inicialmente no senalizado -> WAIT_TIMEOUT.
        let r0 = unsafe { WaitForSingleObject(data_ready.raw(), 10) };
        assert_eq!(r0.0, WAIT_TIMEOUT.0);

        // Multiples signal() antes de esperar se coalescen en un unico despertar.
        assert!(data_ready.signal());
        assert!(data_ready.signal());
        assert!(data_ready.signal());
        let r1 = unsafe { WaitForSingleObject(data_ready.raw(), 100) };
        assert_eq!(r1.0, WAIT_OBJECT_0.0);
        // Al ser auto-reset, la segunda espera expira sin necesitar ResetEvent.
        let r2 = unsafe { WaitForSingleObject(data_ready.raw(), 15) };
        assert_eq!(r2.0, WAIT_TIMEOUT.0);

        // stop_event en indice 0 tiene prioridad cuando ambos estan senalizados.
        assert!(data_ready.signal());
        assert!(stop_event.signal());
        let handles = [stop_event.raw(), data_ready.raw()];
        let r_prio = unsafe { WaitForMultipleObjects(&handles, false, 100) };
        assert_eq!(r_prio.0, WAIT_OBJECT_0.0);

        // Clonar Arc, soltar referencia del consumidor y seguir senalizando desde otro hilo:
        // no debe fallar ni producir use-after-close.
        let producer_ref = Arc::clone(&data_ready);
        drop(data_ready);
        let t = std::thread::spawn(move || {
            for _ in 0..8 {
                assert!(producer_ref.signal());
            }
        });
        t.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn start_with_data_ready_signals_terminal_state_on_open_failure() {
        use super::win_sync::EventHandle;
        use super::{CaptureConfig, CaptureEngine, CaptureMode};
        use crate::realtime::buffer::audio_ring_buffer;
        use std::sync::Arc;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;

        let data_ready = Arc::new(EventHandle::new_auto_reset().unwrap());
        let (producer, _consumer, _metrics) = audio_ring_buffer(256, 2).unwrap();
        let mut engine = CaptureEngine::start_with_data_ready(
            CaptureConfig {
                endpoint_id: "{nonexistent-artisdash-step4-test}".to_string(),
                mode: CaptureMode::EndpointLoopback,
                buffer_duration_ms: 60,
                wait_timeout_ms: 50,
            },
            producer,
            None,
            Some(Arc::clone(&data_ready)),
        )
        .unwrap();

        let wait_res = unsafe { WaitForSingleObject(data_ready.raw(), 2_000) };
        assert_eq!(wait_res.0, WAIT_OBJECT_0.0);
        // Al despertar, el estado terminal ya fue publicado con Release.
        let state_on_wake = engine.state();
        assert!(matches!(
            state_on_wake,
            CaptureState::Disconnected | CaptureState::Faulted
        ));
        assert_eq!(engine.discontinuities_atomic(), 0);
        assert_eq!(engine.marker_overruns_atomic(), 0);
        assert!(engine.telemetry_handle().errors() >= 1);
        engine.stop();
    }

    #[cfg(windows)]
    #[test]
    fn start_realtime_requires_boundaries_and_signals_terminal_state() {
        use super::win_sync::EventHandle;
        use super::{CaptureConfig, CaptureEngine, CaptureMode};
        use crate::realtime::buffer::audio_ring_buffer;
        use crate::realtime::segment::segment_boundary_channel;
        use std::sync::Arc;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;

        let data_ready = Arc::new(EventHandle::new_auto_reset().unwrap());
        let (producer, _consumer, _metrics) = audio_ring_buffer(256, 2).unwrap();
        let (b_prod, _b_cons) = segment_boundary_channel(8).unwrap();
        let mut engine = CaptureEngine::start_realtime(
            CaptureConfig {
                endpoint_id: "{nonexistent-artisdash-realtime-test}".to_string(),
                mode: CaptureMode::EndpointLoopback,
                buffer_duration_ms: 60,
                wait_timeout_ms: 50,
            },
            producer,
            b_prod,
            Arc::clone(&data_ready),
            None,
        )
        .unwrap();

        let wait_res = unsafe { WaitForSingleObject(data_ready.raw(), 2_000) };
        assert_eq!(wait_res.0, WAIT_OBJECT_0.0);
        assert!(matches!(
            engine.state(),
            CaptureState::Disconnected | CaptureState::Faulted
        ));
        assert_eq!(engine.marker_overruns_atomic(), 0);
        assert_eq!(engine.index_overflows_atomic(), 0);
        engine.stop();
    }

    #[cfg(windows)]
    #[test]
    fn run_capture_windows_normal_stop_signals_shared_data_ready_after_state() {
        use super::win_sync::EventHandle;
        use super::{run_capture_windows, CaptureConfig, CaptureMode};
        use crate::realtime::buffer::audio_ring_buffer;
        use crate::realtime::capture::AtomicCaptureTelemetry;
        use crate::realtime::segment::segment_boundary_channel;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;

        let data_ready = Arc::new(EventHandle::new_auto_reset().unwrap());
        let stop_event = Arc::new(EventHandle::new_manual_reset(true).unwrap());
        let stop_flag = Arc::new(AtomicBool::new(true));
        let telemetry = Arc::new(AtomicCaptureTelemetry::new());
        telemetry.set_state(CaptureState::Capturing);
        let (producer, _consumer, _metrics) = audio_ring_buffer(256, 2).unwrap();
        let (b_prod, _b_cons) = segment_boundary_channel(8).unwrap();

        let cap_handle = std::thread::spawn({
            let data_ready = Arc::clone(&data_ready);
            let telemetry = Arc::clone(&telemetry);
            move || {
                run_capture_windows(
                    CaptureConfig {
                        endpoint_id: "{artisdash-m1-early-stop-test}".to_string(),
                        mode: CaptureMode::EndpointLoopback,
                        buffer_duration_ms: 60,
                        wait_timeout_ms: 50,
                    },
                    producer,
                    Some(b_prod),
                    stop_flag,
                    stop_event,
                    Some(data_ready),
                    telemetry,
                    None,
                );
            }
        });

        let wait_res = unsafe { WaitForSingleObject(data_ready.raw(), 2_000) };
        assert_eq!(wait_res.0, WAIT_OBJECT_0.0);
        // Al despertar, `CaptureState::Stopped` ya debe estar publicado con `Release`.
        assert_eq!(telemetry.state(), CaptureState::Stopped);
        cap_handle.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn normal_capture_stop_wakes_processor_worker_via_shared_data_ready_without_timeout() {
        use super::win_sync::EventHandle;
        use super::{run_capture_windows, CaptureConfig, CaptureMode};
        use crate::realtime::asrc::{AdaptiveResampler, AsrcConfig};
        use crate::realtime::buffer::audio_ring_buffer;
        use crate::realtime::capture::AtomicCaptureTelemetry;
        use crate::realtime::drift::{ClockDriftController, DriftControllerConfig};
        use crate::realtime::processor::{
            dsp_param_triple_buffer, processor_telemetry_channel, ProcessingPipeline,
            ProcessingPipelineConfig, ProcessorWorkerConfig, ProcessorWorkerState,
            RealtimeProcessorEngine,
        };
        use crate::realtime::segment::segment_boundary_channel;
        use artisdash_dsp::{DspEngine, DspParams, LimiterParams};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let sr = 48_000;
        let ch = 2;
        let chunk = 256;
        let (cap_prod, in_cons, _) = audio_ring_buffer(4_096, ch).unwrap();
        let (out_prod, _out_cons, _) = audio_ring_buffer(4_096, ch).unwrap();
        let (in_b_prod, in_b_cons) = segment_boundary_channel(16).unwrap();
        let (out_b_prod, _out_b_cons) = segment_boundary_channel(16).unwrap();
        let capture_telemetry = Arc::new(AtomicCaptureTelemetry::new());
        capture_telemetry.set_state(CaptureState::Capturing);

        let unity = DspParams {
            bypass: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            limiter: LimiterParams {
                enabled: false,
                lookahead_ms: 0.0,
                ..LimiterParams::default()
            },
            ..DspParams::default()
        };
        let asrc = AdaptiveResampler::new(AsrcConfig::balanced(sr, sr, ch, chunk)).unwrap();
        let drift = ClockDriftController::new(DriftControllerConfig::default());
        let dsp = DspEngine::new_realtime(sr, ch, unity).unwrap();
        let (_param_writer, param_reader) = dsp_param_triple_buffer(unity);
        let (tel_writer, _tel_reader) = processor_telemetry_channel();

        let pipeline = ProcessingPipeline::new(
            ProcessingPipelineConfig::balanced(sr, sr, ch, chunk, 512),
            in_cons,
            in_b_cons,
            Arc::clone(&capture_telemetry),
            asrc,
            drift,
            dsp,
            param_reader,
            out_prod,
            out_b_prod,
            tel_writer,
        )
        .unwrap();

        let data_ready = Arc::new(EventHandle::new_auto_reset().unwrap());
        let mut worker = RealtimeProcessorEngine::start_with_event(
            ProcessorWorkerConfig {
                // Timeout amplio: solo limite de seguridad para detectar espera innecesaria.
                wait_timeout_ms: 4_000,
                ..Default::default()
            },
            pipeline,
            Arc::clone(&data_ready),
        )
        .unwrap();

        let start_deadline = Instant::now() + Duration::from_secs(2);
        while worker.state() != ProcessorWorkerState::Running {
            assert!(
                Instant::now() < start_deadline,
                "el worker no paso a Running dentro del limite de seguridad"
            );
            std::thread::yield_now();
        }
        assert!(worker.exit_summary().is_none());

        // Parada normal real de `run_capture_windows` compartiendo el mismo `data_ready`
        // (sin senalizacion manual desde el test).
        let stop_flag = Arc::new(AtomicBool::new(true));
        let stop_event = Arc::new(EventHandle::new_manual_reset(true).unwrap());
        let t0 = Instant::now();
        let cap_handle = std::thread::spawn({
            let data_ready = Arc::clone(&data_ready);
            let capture_telemetry = Arc::clone(&capture_telemetry);
            move || {
                run_capture_windows(
                    CaptureConfig {
                        endpoint_id: "{artisdash-m1-worker-wakeup-test}".to_string(),
                        mode: CaptureMode::EndpointLoopback,
                        buffer_duration_ms: 60,
                        wait_timeout_ms: 50,
                    },
                    cap_prod,
                    Some(in_b_prod),
                    stop_flag,
                    stop_event,
                    Some(data_ready),
                    capture_telemetry,
                    None,
                );
            }
        });

        let stop_deadline = Instant::now() + Duration::from_secs(2);
        while worker.is_running() {
            assert!(
                Instant::now() < stop_deadline,
                "el worker no desperto tras parada normal de captura"
            );
            std::thread::yield_now();
        }
        let elapsed = t0.elapsed();
        cap_handle.join().unwrap();
        worker.stop();

        assert!(
            elapsed < Duration::from_secs(1),
            "el worker tardo demasiado frente a wait_timeout_ms=4000: {elapsed:?}"
        );
        assert_eq!(capture_telemetry.state(), CaptureState::Stopped);
        let summary = worker.exit_summary().unwrap();
        assert_eq!(summary.exit_state, ProcessorWorkerState::CaptureStopped);
        assert_eq!(summary.capture_state_at_exit, CaptureState::Stopped);
        assert_eq!(summary.wait_timeouts_total, 0);
        assert!(!summary.truncated_discontinuity_at_exit);
    }
}
