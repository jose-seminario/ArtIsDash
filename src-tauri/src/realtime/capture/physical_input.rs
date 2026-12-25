use crate::realtime::capture::capture_thread::DrainSummary;
use crate::realtime::capture::endpoint_loopback::{
    drain_capture_client, initialize_shared_capture, map_win_error,
};
use crate::realtime::capture::errors::{CaptureError, CaptureErrorKind};
use crate::realtime::capture::format_conversion::SampleLayout;
use crate::realtime::capture::telemetry::CapturePacketProcessor;
use crate::realtime::devices::enumeration::{query_direction, read_device_id};
use crate::realtime::devices::MixFormatInfo;
use crate::realtime::types::EndpointDirection;
use std::sync::atomic::AtomicBool;
use windows::core::HSTRING;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
};

/// Sesion WASAPI de captura para una **entrada fisica** (microfono, interfaz de linea).
///
/// A diferencia de `EndpointLoopbackCapture`:
/// - Requiere un endpoint con direccion `EndpointDirection::Capture`.
/// - No usa `AUDCLNT_STREAMFLAGS_LOOPBACK`.
/// - No aplica la regla de bloqueo `capture_endpoint_id == render_endpoint_id` de loopback.
pub struct PhysicalInputCapture {
    pub endpoint_id: String,
    pub mix_format: MixFormatInfo,
    pub layout: SampleLayout,
    pub buffer_frames: u32,
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    _device: IMMDevice,
    started: bool,
}

impl PhysicalInputCapture {
    /// Abre un endpoint fisico de captura (`eCapture`) en Shared Mode impulsado por eventos.
    pub fn open(
        enumerator: &IMMDeviceEnumerator,
        endpoint_id: &str,
        audio_event: HANDLE,
        buffer_duration_ms: u32,
    ) -> Result<Self, CaptureError> {
        let trimmed = endpoint_id.trim();
        if trimmed.is_empty() {
            return Err(CaptureError::new(
                CaptureErrorKind::InvalidConfig,
                "PhysicalInputCapture::open",
                None,
                "endpoint_id vacio",
            ));
        }

        let wide_id = HSTRING::from(trimmed);
        // SAFETY: `enumerator` pertenece al apartamento COM MTA de este hilo.
        let device: IMMDevice = unsafe { enumerator.GetDevice(&wide_id) }
            .map_err(|e| map_win_error("IMMDeviceEnumerator::GetDevice", &e))?;

        let resolved_id = read_device_id(&device).map_err(|e| {
            CaptureError::new(
                CaptureErrorKind::InvalidEndpoint,
                "read_device_id",
                None,
                e.to_string(),
            )
        })?;

        match query_direction(&device) {
            Some(EndpointDirection::Capture) => {}
            Some(other) => {
                return Err(CaptureError::new(
                    CaptureErrorKind::InvalidEndpoint,
                    "PhysicalInputCapture::open",
                    None,
                    format!("PhysicalInput requiere direccion Capture, se recibio {other:?}"),
                ));
            }
            None => {
                return Err(CaptureError::new(
                    CaptureErrorKind::InvalidEndpoint,
                    "PhysicalInputCapture::open",
                    None,
                    "no se pudo consultar la direccion del endpoint",
                ));
            }
        }

        let init = initialize_shared_capture(
            &device,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            audio_event,
            buffer_duration_ms,
        )?;

        Ok(Self {
            endpoint_id: resolved_id,
            mix_format: init.mix_format,
            layout: init.layout,
            buffer_frames: init.buffer_frames,
            audio_client: init.audio_client,
            capture_client: init.capture_client,
            _device: device,
            started: false,
        })
    }

    pub fn start(&mut self) -> Result<(), CaptureError> {
        // SAFETY: `audio_client` fue inicializado correctamente y pertenece a este hilo.
        unsafe { self.audio_client.Start() }
            .map_err(|e| map_win_error("IAudioClient::Start(physical_input)", &e))?;
        self.started = true;
        Ok(())
    }

    pub fn stop(&mut self) {
        if self.started {
            // SAFETY: emparejado con `Start()` exitoso en el mismo hilo COM.
            let _ = unsafe { self.audio_client.Stop() };
            self.started = false;
        }
    }

    /// Drena paquetes disponibles hacia `processor` sin asignar memoria ni bloquear el apagado.
    pub(crate) fn drain_packets(
        &self,
        processor: &mut CapturePacketProcessor,
        stop_flag: &AtomicBool,
    ) -> Result<DrainSummary, (DrainSummary, CaptureError)> {
        drain_capture_client(
            &self.capture_client,
            self.layout.block_align,
            processor,
            stop_flag,
        )
    }
}

impl Drop for PhysicalInputCapture {
    fn drop(&mut self) {
        self.stop();
    }
}
