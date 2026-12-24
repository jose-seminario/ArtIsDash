use crate::realtime::devices::format::{DefaultRole, DeviceError, DiscoveredEndpoint};
use crate::realtime::devices::notifications::{
    new_notification_signal, DeviceEvent, NotificationSignal,
};
use crate::realtime::types::EndpointDirection;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Instantanea serializable del estado del supervisor de dispositivos.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceServiceStatus {
    pub running: bool,
    pub com_initialized: bool,
    pub listener_registered: bool,
    pub enumeration_count: u64,
    pub coalesced_batch_count: u64,
    pub pending_dirty: bool,
    pub last_events: Vec<DeviceEvent>,
    pub last_error: Option<String>,
}

enum SupervisorCmd {
    RefreshNow,
    Stop,
}

struct SharedSnapshot {
    endpoints: RwLock<Vec<DiscoveredEndpoint>>,
    last_events: RwLock<Vec<DeviceEvent>>,
    last_error: RwLock<Option<String>>,
    running: AtomicBool,
    com_initialized: AtomicBool,
    listener_registered: AtomicBool,
    enumeration_count: AtomicU64,
    coalesced_batch_count: AtomicU64,
    signal: Arc<NotificationSignal>,
}

impl SharedSnapshot {
    fn new(signal: Arc<NotificationSignal>) -> Self {
        Self {
            endpoints: RwLock::new(Vec::new()),
            last_events: RwLock::new(Vec::new()),
            last_error: RwLock::new(None),
            running: AtomicBool::new(false),
            com_initialized: AtomicBool::new(false),
            listener_registered: AtomicBool::new(false),
            enumeration_count: AtomicU64::new(0),
            coalesced_batch_count: AtomicU64::new(0),
            signal,
        }
    }
}

/// Supervisor dedicado de descubrimiento WASAPI y hot-plug.
///
/// Propiedad de hilos:
/// - **Hilo supervisor (`artisdash-wasapi-devices`)**: posee exclusivamente el apartamento
///   COM (`COINIT_MULTITHREADED`), `IMMDeviceEnumerator` y la referencia registrada de
///   `IMMNotificationClient`. Ninguna interfaz COM cruza hacia otros hilos.
/// - **Callback COM**: solo llama `NotificationSignal::mark_dirty(flag)` (lock-free).
/// - **Hilo principal / IPC Tauri**: solo lee instantaneas inmutables de Rust puro.
pub struct DeviceService {
    shared: Arc<SharedSnapshot>,
    tx: Option<Sender<SupervisorCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl DeviceService {
    pub fn start() -> Self {
        let signal = new_notification_signal();
        let shared = Arc::new(SharedSnapshot::new(Arc::clone(&signal)));
        let (tx, rx) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("artisdash-wasapi-devices".to_string())
            .spawn(move || run_supervisor(worker_shared, rx))
            .ok();

        Self {
            shared,
            tx: if handle.is_some() { Some(tx) } else { None },
            handle,
        }
    }

    pub fn request_refresh(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(SupervisorCmd::RefreshNow);
        }
    }

    /// Devuelve la senal lock-free de notificaciones para que el hilo de captura
    /// pueda solicitar una re-enumeracion ante desconexion sin enumerar ni bloquear.
    pub fn notification_signal(&self) -> Arc<NotificationSignal> {
        Arc::clone(&self.shared.signal)
    }

    pub fn endpoints(&self) -> Result<Vec<DiscoveredEndpoint>, DeviceError> {
        let list = self
            .shared
            .endpoints
            .read()
            .map_err(|_| DeviceError::ServiceUnavailable("lock envenenado".into()))?
            .clone();
        if list.is_empty() {
            if let Ok(err) = self.shared.last_error.read() {
                if let Some(msg) = err.as_ref() {
                    return Err(DeviceError::ServiceUnavailable(msg.clone()));
                }
            }
        }
        Ok(list)
    }

    pub fn default_endpoint(
        &self,
        direction: EndpointDirection,
        role: DefaultRole,
    ) -> Result<Option<DiscoveredEndpoint>, DeviceError> {
        let list = self.endpoints()?;
        Ok(list
            .into_iter()
            .find(|ep| ep.direction == direction && ep.default_roles.contains(&role)))
    }

    pub fn endpoint_by_id(&self, endpoint_id: &str) -> Result<DiscoveredEndpoint, DeviceError> {
        let trimmed = endpoint_id.trim();
        let list = self.endpoints()?;
        list.into_iter()
            .find(|ep| ep.id.eq_ignore_ascii_case(trimmed))
            .ok_or_else(|| DeviceError::EndpointNotFound(trimmed.to_string()))
    }

    pub fn status(&self) -> DeviceServiceStatus {
        let last_events = self
            .shared
            .last_events
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let last_error = self
            .shared
            .last_error
            .read()
            .map(|g| g.clone())
            .unwrap_or(None);
        DeviceServiceStatus {
            running: self.shared.running.load(Ordering::Acquire),
            com_initialized: self.shared.com_initialized.load(Ordering::Acquire),
            listener_registered: self.shared.listener_registered.load(Ordering::Acquire),
            enumeration_count: self.shared.enumeration_count.load(Ordering::Relaxed),
            coalesced_batch_count: self.shared.coalesced_batch_count.load(Ordering::Relaxed),
            pending_dirty: self.shared.signal.is_dirty(),
            last_events,
            last_error,
        }
    }

    /// Apagado ordenado: desregistra el listener antes de liberar COM y espera al hilo.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SupervisorCmd::Stop);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Default for DeviceService {
    fn default() -> Self {
        Self::start()
    }
}

impl Drop for DeviceService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
fn run_supervisor(shared: Arc<SharedSnapshot>, rx: mpsc::Receiver<SupervisorCmd>) {
    use crate::realtime::devices::enumeration::{create_enumerator, ComApartmentGuard};
    use crate::realtime::devices::notifications::win::WasapiNotificationClient;

    shared.running.store(true, Ordering::Release);

    let _com = match ComApartmentGuard::init_mta() {
        Ok(g) => {
            shared.com_initialized.store(true, Ordering::Release);
            g
        }
        Err(e) => {
            record_error(&shared, e.to_string());
            shared.running.store(false, Ordering::Release);
            return;
        }
    };

    let enumerator = match create_enumerator() {
        Ok(en) => en,
        Err(e) => {
            record_error(&shared, e.to_string());
            shared.com_initialized.store(false, Ordering::Release);
            shared.running.store(false, Ordering::Release);
            return;
        }
    };

    // Mantener viva la instancia COM `client` durante todo el registro.
    let client = WasapiNotificationClient::into_interface(Arc::clone(&shared.signal));
    // SAFETY: `enumerator` y `client` pertenecen a este hilo COM y `client` seguira vivo
    // hasta despues de llamar `UnregisterEndpointNotificationCallback`.
    let registered = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok();
    shared
        .listener_registered
        .store(registered, Ordering::Release);

    // Enumeracion inicial inmediata.
    perform_enumeration(&shared, &enumerator, Vec::new());

    loop {
        match rx.recv_timeout(Duration::from_millis(120)) {
            Ok(SupervisorCmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(SupervisorCmd::RefreshNow) => {
                let batch = shared.signal.take_batch();
                let events = batch.to_coalesced_events();
                if !batch.is_empty() {
                    shared.coalesced_batch_count.fetch_add(1, Ordering::Relaxed);
                }
                perform_enumeration(&shared, &enumerator, events);
            }
            Err(RecvTimeoutError::Timeout) => {
                let batch = shared.signal.take_batch();
                if !batch.is_empty() {
                    shared.coalesced_batch_count.fetch_add(1, Ordering::Relaxed);
                    perform_enumeration(&shared, &enumerator, batch.to_coalesced_events());
                }
            }
        }
    }

    if registered {
        // SAFETY: desregistro obligatorio antes de soltar `client` y desinicializar COM.
        let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
        shared.listener_registered.store(false, Ordering::Release);
    }
    drop(client);
    drop(enumerator);
    shared.com_initialized.store(false, Ordering::Release);
    shared.running.store(false, Ordering::Release);
}

#[cfg(windows)]
fn perform_enumeration(
    shared: &SharedSnapshot,
    enumerator: &windows::Win32::Media::Audio::IMMDeviceEnumerator,
    events: Vec<DeviceEvent>,
) {
    match crate::realtime::devices::enumeration::enumerate_all_endpoints(enumerator) {
        Ok(list) => {
            if let Ok(mut guard) = shared.endpoints.write() {
                *guard = list;
            }
            if let Ok(mut err) = shared.last_error.write() {
                *err = None;
            }
            if !events.is_empty() {
                if let Ok(mut ev) = shared.last_events.write() {
                    *ev = events;
                }
            }
            shared.enumeration_count.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            let msg = e.to_string();
            record_error(shared, msg.clone());
            if let Ok(mut ev) = shared.last_events.write() {
                let mut next = events;
                next.push(DeviceEvent::EnumerationFailed { message: msg });
                *ev = next;
            }
        }
    }
}

#[cfg(not(windows))]
fn run_supervisor(shared: Arc<SharedSnapshot>, rx: mpsc::Receiver<SupervisorCmd>) {
    shared.running.store(true, Ordering::Release);
    record_error(&shared, DeviceError::UnsupportedPlatform.to_string());
    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, SupervisorCmd::Stop) {
            break;
        }
    }
    shared.running.store(false, Ordering::Release);
}

fn record_error(shared: &SharedSnapshot, message: String) {
    if let Ok(mut err) = shared.last_error.write() {
        *err = Some(message);
    }
}
