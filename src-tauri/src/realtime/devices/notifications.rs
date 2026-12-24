use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Bits de categoria de cambio de dispositivo registrados desde el callback COM.
pub const FLAG_DEVICE_ADDED: u32 = 1 << 0;
pub const FLAG_DEVICE_REMOVED: u32 = 1 << 1;
pub const FLAG_STATE_CHANGED: u32 = 1 << 2;
pub const FLAG_DEFAULT_CHANGED: u32 = 1 << 3;
pub const FLAG_PROPERTY_CHANGED: u32 = 1 << 4;

/// Modelo tipado de eventos publicados por el supervisor (fuera del callback COM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceEvent {
    DeviceAdded,
    DeviceRemoved,
    StateChanged,
    DefaultDeviceChanged,
    PropertyValueChanged,
    EnumerationFailed { message: String },
}

/// Instantanea de flags pendientes agrupados desde la ultima enumeracion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PendingNotificationBatch {
    pub flags: u32,
    pub raw_event_count: u64,
}

impl PendingNotificationBatch {
    pub fn is_empty(&self) -> bool {
        self.flags == 0
    }

    /// Convierte la mascara de bits en eventos unicos (agrupando duplicados).
    pub fn to_coalesced_events(&self) -> Vec<DeviceEvent> {
        let mut events = Vec::new();
        if self.flags & FLAG_DEVICE_ADDED != 0 {
            events.push(DeviceEvent::DeviceAdded);
        }
        if self.flags & FLAG_DEVICE_REMOVED != 0 {
            events.push(DeviceEvent::DeviceRemoved);
        }
        if self.flags & FLAG_STATE_CHANGED != 0 {
            events.push(DeviceEvent::StateChanged);
        }
        if self.flags & FLAG_DEFAULT_CHANGED != 0 {
            events.push(DeviceEvent::DefaultDeviceChanged);
        }
        if self.flags & FLAG_PROPERTY_CHANGED != 0 {
            events.push(DeviceEvent::PropertyValueChanged);
        }
        events
    }
}

/// Senal lock-free compartida entre el callback COM `IMMNotificationClient` y el supervisor.
///
/// El callback COM **unicamante** llama `mark_dirty(flag)`:
/// - No asigna memoria.
/// - No bloquea ni usa `Mutex`.
/// - No enumera dispositivos.
/// - No realiza I/O ni logging.
/// - No invoca Tauri ni la UI.
pub struct NotificationSignal {
    dirty: AtomicBool,
    pending_flags: AtomicU32,
    raw_event_count: AtomicU64,
}

impl NotificationSignal {
    pub fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            pending_flags: AtomicU32::new(0),
            raw_event_count: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn mark_dirty(&self, flag: u32) {
        self.pending_flags.fetch_or(flag, Ordering::Release);
        self.raw_event_count.fetch_add(1, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Extrae y limpia atomicamente todos los cambios acumulados para una unica re-enumeracion.
    pub fn take_batch(&self) -> PendingNotificationBatch {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return PendingNotificationBatch::default();
        }
        let flags = self.pending_flags.swap(0, Ordering::AcqRel);
        let raw_event_count = self.raw_event_count.swap(0, Ordering::AcqRel);
        PendingNotificationBatch {
            flags,
            raw_event_count,
        }
    }
}

impl Default for NotificationSignal {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
pub mod win {
    use super::{
        NotificationSignal, FLAG_DEFAULT_CHANGED, FLAG_DEVICE_ADDED, FLAG_DEVICE_REMOVED,
        FLAG_PROPERTY_CHANGED, FLAG_STATE_CHANGED,
    };
    use std::sync::Arc;
    use windows::core::{implement, Result, PCWSTR};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl, DEVICE_STATE,
    };

    /// Implementacion COM minima de `IMMNotificationClient`.
    /// Solo actualiza atomicos lock-free en `NotificationSignal`.
    #[implement(IMMNotificationClient)]
    pub struct WasapiNotificationClient {
        signal: Arc<NotificationSignal>,
    }

    impl WasapiNotificationClient {
        pub fn into_interface(signal: Arc<NotificationSignal>) -> IMMNotificationClient {
            Self { signal }.into()
        }
    }

    impl IMMNotificationClient_Impl for WasapiNotificationClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> Result<()> {
            self.signal.mark_dirty(FLAG_STATE_CHANGED);
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
            self.signal.mark_dirty(FLAG_DEVICE_ADDED);
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
            self.signal.mark_dirty(FLAG_DEVICE_REMOVED);
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            _flow: EDataFlow,
            _role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> Result<()> {
            self.signal.mark_dirty(FLAG_DEFAULT_CHANGED);
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> Result<()> {
            self.signal.mark_dirty(FLAG_PROPERTY_CHANGED);
            Ok(())
        }
    }
}

/// Crea una senal compartida para conectar listener y supervisor.
pub fn new_notification_signal() -> Arc<NotificationSignal> {
    Arc::new(NotificationSignal::new())
}
