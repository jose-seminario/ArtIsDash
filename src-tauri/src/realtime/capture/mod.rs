pub mod capture_thread;
#[cfg(windows)]
pub mod endpoint_loopback;
pub mod errors;
pub mod format_conversion;
#[cfg(windows)]
pub mod physical_input;
pub mod telemetry;

pub use capture_thread::{CaptureConfig, CaptureEngine, CaptureMode};
pub use errors::{
    BackoffPolicy, CaptureError, CaptureErrorKind, HRESULT_AUDCLNT_E_BUFFER_ERROR,
    HRESULT_AUDCLNT_E_DEVICE_INVALIDATED, HRESULT_AUDCLNT_E_DEVICE_IN_USE,
    HRESULT_AUDCLNT_E_ENDPOINT_CREATE_FAILED, HRESULT_AUDCLNT_E_NOT_INITIALIZED,
    HRESULT_AUDCLNT_E_OUT_OF_ORDER, HRESULT_AUDCLNT_E_SERVICE_NOT_RUNNING,
    HRESULT_AUDCLNT_E_UNSUPPORTED_FORMAT, HRESULT_AUDCLNT_E_WRONG_ENDPOINT_TYPE,
    HRESULT_E_INVALIDARG,
};
pub use format_conversion::{convert_packet_to_f32, PacketConversionStats, SampleLayout};
pub use telemetry::{
    AtomicCaptureTelemetry, CapturePacketProcessor, CaptureState, CaptureTelemetrySnapshot,
};
