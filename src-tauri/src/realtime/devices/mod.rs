#[cfg(windows)]
pub mod enumeration;
pub mod format;
pub mod notifications;
pub mod service;

pub use format::{
    DefaultRole, DeviceError, DeviceState, DiscoveredEndpoint, FieldSource, MixFormatInfo,
    RawWaveFormat, SharedPeriodCapabilities, SUBFORMAT_IEEE_FLOAT, SUBFORMAT_PCM,
    WAVE_FORMAT_EXTENSIBLE_TAG, WAVE_FORMAT_IEEE_FLOAT_TAG, WAVE_FORMAT_PCM_TAG,
};
pub use notifications::{
    new_notification_signal, DeviceEvent, NotificationSignal, PendingNotificationBatch,
    FLAG_DEFAULT_CHANGED, FLAG_DEVICE_ADDED, FLAG_DEVICE_REMOVED, FLAG_PROPERTY_CHANGED,
    FLAG_STATE_CHANGED,
};
pub use service::{DeviceService, DeviceServiceStatus};
