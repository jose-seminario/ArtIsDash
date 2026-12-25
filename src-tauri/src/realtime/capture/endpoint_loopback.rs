use crate::realtime::capture::capture_thread::DrainSummary;
use crate::realtime::capture::errors::{CaptureError, CaptureErrorKind};
use crate::realtime::capture::format_conversion::SampleLayout;
use crate::realtime::capture::telemetry::CapturePacketProcessor;
use crate::realtime::devices::enumeration::{
    parse_waveformat_ptr, query_direction, read_device_id, CoTaskMemGuard,
};
use crate::realtime::devices::MixFormatInfo;
use crate::realtime::types::EndpointDirection;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{Error as WinError, HSTRING};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::CLSCTX_ALL;

/// Sesion WASAPI de captura **Endpoint Loopback** sobre un endpoint de salida (`Render`).
///
/// Todas las interfaces COM (`IMMDevice`, `IAudioClient`, `IAudioCaptureClient`) pertenecen
/// exclusivamente al hilo de captura donde se abrio esta instancia.
pub struct EndpointLoopbackCapture {
    pub endpoint_id: String,
    pub mix_format: MixFormatInfo,
    pub layout: SampleLayout,
    pub buffer_frames: u32,
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    _device: IMMDevice,
    started: bool,
}

impl EndpointLoopbackCapture {
    /// Abre un endpoint de reproduccion (`eRender`) en modo compartido con
    /// `AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`.
    ///
    /// **Nota de compatibilidad:** El soporte nativo de `EVENTCALLBACK` combinado con
    /// `LOOPBACK` existe desde Windows 10 1703 y en Windows 11. En drivers antiguos o
    /// durante silencio total, el evento puede tardar; el hilo de captura aplica timeout
    /// finito y drenado seguro sin bloquear el apagado.
    ///
    /// No utiliza `IAudioClient3::InitializeSharedAudioStream` porque Microsoft documenta
    /// que no admite `AUDCLNT_STREAMFLAGS_LOOPBACK`.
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
                "EndpointLoopbackCapture::open",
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
            Some(EndpointDirection::Render) => {}
            Some(other) => {
                return Err(CaptureError::new(
                    CaptureErrorKind::InvalidEndpoint,
                    "EndpointLoopbackCapture::open",
                    None,
                    format!("Endpoint Loopback requiere direccion Render, se recibio {other:?}"),
                ));
            }
            None => {
                return Err(CaptureError::new(
                    CaptureErrorKind::InvalidEndpoint,
                    "EndpointLoopbackCapture::open",
                    None,
                    "no se pudo consultar la direccion del endpoint",
                ));
            }
        }

        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        let init = initialize_shared_capture(&device, flags, audio_event, buffer_duration_ms)?;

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
            .map_err(|e| map_win_error("IAudioClient::Start(loopback)", &e))?;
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

impl Drop for EndpointLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Resultado tipado de la inicializacion compartida de captura WASAPI.
pub(crate) struct InitializedCapture {
    pub(crate) audio_client: IAudioClient,
    pub(crate) capture_client: IAudioCaptureClient,
    pub(crate) mix_format: MixFormatInfo,
    pub(crate) layout: SampleLayout,
    pub(crate) buffer_frames: u32,
}

/// Inicializacion compartida para captura (`EndpointLoopback` o `PhysicalInput`).
///
/// Usa exclusivamente `IAudioClient::Initialize` en `AUDCLNT_SHAREMODE_SHARED` con el
/// formato de mezcla reportado por `GetMixFormat()` (sin asumir estereo, PCM16 ni 48 kHz).
pub(crate) fn initialize_shared_capture(
    device: &IMMDevice,
    stream_flags: u32,
    audio_event: HANDLE,
    buffer_duration_ms: u32,
) -> Result<InitializedCapture, CaptureError> {
    // SAFETY: activacion de `IAudioClient` sobre un `IMMDevice` valido del mismo hilo COM.
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| map_win_error("IMMDevice::Activate(IAudioClient)", &e))?;

    // SAFETY: `GetMixFormat` asigna un `WAVEFORMATEX*` mediante `CoTaskMemAlloc`.
    let mix_ptr = unsafe { audio_client.GetMixFormat() }
        .map_err(|e| map_win_error("IAudioClient::GetMixFormat", &e))?;
    let _mix_guard = CoTaskMemGuard(mix_ptr.cast());
    if mix_ptr.is_null() {
        return Err(CaptureError::new(
            CaptureErrorKind::UnsupportedFormat,
            "IAudioClient::GetMixFormat",
            None,
            "GetMixFormat devolvio puntero nulo",
        ));
    }

    let mix_format = parse_waveformat_ptr(mix_ptr).map_err(|e| {
        CaptureError::new(
            CaptureErrorKind::UnsupportedFormat,
            "parse_waveformat_ptr",
            None,
            e.to_string(),
        )
    })?;
    let layout = SampleLayout::from_mix_format(&mix_format)?;

    // Duracion en unidades de 100 ns (`REFERENCE_TIME`). Periodicity debe ser 0 en Shared Mode.
    let duration_ms = u64::from(buffer_duration_ms.clamp(20, 500));
    let hns_buffer_duration = (duration_ms * 10_000) as i64;

    // SAFETY: `mix_ptr` es valido durante la llamada; Shared Mode exige `hnsPeriodicity = 0`.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            hns_buffer_duration,
            0,
            mix_ptr,
            None,
        )
    }
    .map_err(|e| map_win_error("IAudioClient::Initialize", &e))?;

    // SAFETY: `audio_event` sigue vivo mientras exista el hilo de captura (gestionado con Arc).
    unsafe { audio_client.SetEventHandle(audio_event) }
        .map_err(|e| map_win_error("IAudioClient::SetEventHandle", &e))?;

    // SAFETY: `GetBufferSize` es valido tras `Initialize`.
    let buffer_frames = unsafe { audio_client.GetBufferSize() }
        .map_err(|e| map_win_error("IAudioClient::GetBufferSize", &e))?;

    // SAFETY: `GetService` solicita `IAudioCaptureClient` sobre el cliente ya inicializado.
    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|e| map_win_error("IAudioClient::GetService(IAudioCaptureClient)", &e))?;

    Ok(InitializedCapture {
        audio_client,
        capture_client,
        mix_format,
        layout,
        buffer_frames,
    })
}

/// Limite de paquetes drenados por ciclo de evento para garantizar apagado acotado
/// incluso ante un driver anomalo que no deje de reportar paquetes pendientes.
const MAX_PACKETS_PER_DRAIN: usize = 64;

/// Drena todos los paquetes pendientes de `IAudioCaptureClient` usando `GetNextPacketSize`.
///
/// Garantiza que cada `GetBuffer` exitoso tenga su `ReleaseBuffer` correspondiente antes de
/// continuar o retornar error, evitando `AUDCLNT_E_OUT_OF_ORDER`.
///
/// Si ocurre un error tras publicar paquetes previos validos, conserva `DrainSummary` en
/// `Err((summary, err))` para que el hilo de captura notifique al procesador tras fijar el
/// estado terminal. No ejecuta `SetEvent` dentro del bucle `GetBuffer`/`ReleaseBuffer`.
pub(crate) fn drain_capture_client(
    capture_client: &IAudioCaptureClient,
    block_align: usize,
    processor: &mut CapturePacketProcessor,
    stop_flag: &AtomicBool,
) -> Result<DrainSummary, (DrainSummary, CaptureError)> {
    let silent_flag = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
    let discont_flag = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;

    let mut summary = DrainSummary::default();
    let mut drained_packets = 0_usize;
    // SAFETY: llamada al estado de paquetes del cliente COM valido en este hilo.
    let mut next_packet = unsafe { capture_client.GetNextPacketSize() }.map_err(|e| {
        (
            summary,
            map_win_error("IAudioCaptureClient::GetNextPacketSize", &e),
        )
    })?;

    while next_packet > 0 && drained_packets < MAX_PACKETS_PER_DRAIN {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut frames_to_read = 0_u32;
        let mut flags = 0_u32;

        // SAFETY: punteros de salida validos en el stack; sin `pu64DevicePosition`/`QPCPosition`.
        unsafe {
            capture_client.GetBuffer(&mut data_ptr, &mut frames_to_read, &mut flags, None, None)
        }
        .map_err(|e| (summary, map_win_error("IAudioCaptureClient::GetBuffer", &e)))?;

        let is_silent = (flags & silent_flag) != 0;
        let is_discontinuity = (flags & discont_flag) != 0;
        let frames = frames_to_read as usize;

        let process_result = if is_silent || frames == 0 {
            // Segun contrato WASAPI, cuando `AUDCLNT_BUFFERFLAGS_SILENT` esta activo
            // NO se debe leer ni dereferenciar `data_ptr`.
            processor.process_packet(&[], frames, is_silent, is_discontinuity)
        } else if data_ptr.is_null() {
            Err(CaptureError::new(
                CaptureErrorKind::BufferError,
                "IAudioCaptureClient::GetBuffer",
                None,
                "GetBuffer devolvio data_ptr nulo sin bandera SILENT",
            ))
        } else {
            match frames.checked_mul(block_align) {
                Some(byte_len) if byte_len <= isize::MAX as usize => {
                    // SAFETY: `data_ptr` no nulo, `byte_len <= isize::MAX`, y `GetBuffer`
                    // garantiza `frames * block_align` bytes legibles hasta `ReleaseBuffer`.
                    let raw_bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                    processor.process_packet(raw_bytes, frames, false, is_discontinuity)
                }
                _ => Err(CaptureError::new(
                    CaptureErrorKind::BufferError,
                    "drain_capture_client",
                    None,
                    "overflow o tamano invalido calculando longitud en bytes del paquete",
                )),
            }
        };

        // Liberar siempre el buffer antes de propagar error (`0` si no se consumieron los datos).
        let release_frames = if process_result.is_ok() {
            frames_to_read
        } else {
            0
        };
        // SAFETY: emparejado 1:1 con el `GetBuffer` exitoso anterior.
        let release_res = unsafe { capture_client.ReleaseBuffer(release_frames) }
            .map_err(|e| map_win_error("IAudioCaptureClient::ReleaseBuffer", &e));

        if let Err(err) =
            record_drain_step(&mut summary, is_discontinuity, process_result, release_res)
        {
            return Err((summary, err));
        }
        drained_packets += 1;

        // SAFETY: consultar si hay mas paquetes acumulados antes de volver a esperar evento.
        next_packet = unsafe { capture_client.GetNextPacketSize() }.map_err(|e| {
            (
                summary,
                map_win_error("IAudioCaptureClient::GetNextPacketSize", &e),
            )
        })?;
    }

    Ok(summary)
}

/// Actualiza `summary` con los frames/discontinuidad ya aceptados por `SPSC_in` antes
/// de combinar `process_result` con `release_res`, evitando perder esa contabilidad si
/// `ReleaseBuffer` falla despues de `process_packet() == Ok(pushed)`.
pub(crate) fn record_drain_step(
    summary: &mut DrainSummary,
    is_discontinuity: bool,
    process_result: Result<usize, CaptureError>,
    release_res: Result<(), CaptureError>,
) -> Result<(), CaptureError> {
    if let Some(pushed) = process_result.as_ref().ok().copied() {
        summary.pushed_frames += pushed;
        summary.saw_discontinuity |= is_discontinuity;
    }
    select_drain_outcome(process_result, release_res)?;
    Ok(())
}

/// Combina el resultado de procesamiento y `ReleaseBuffer`.
///
/// Prioriza `DeviceDisconnected` (`AUDCLNT_E_DEVICE_INVALIDATED`) si `ReleaseBuffer`
/// reporta desconexion junto con otro error de procesamiento, para no ocultar la
/// notificacion de desconexion al supervisor (`DeviceService`).
pub(crate) fn select_drain_outcome(
    process_result: Result<usize, CaptureError>,
    release_res: Result<(), CaptureError>,
) -> Result<usize, CaptureError> {
    match (process_result, release_res) {
        (Ok(pushed), Ok(())) => Ok(pushed),
        (Err(_), Err(rel_err)) if rel_err.is_disconnect() => Err(rel_err),
        (Err(proc_err), _) => Err(proc_err),
        (Ok(_), Err(rel_err)) => Err(rel_err),
    }
}

pub(crate) fn map_win_error(operation: &str, err: &WinError) -> CaptureError {
    CaptureError::from_hresult(operation, err.code().0 as u32, err.message())
}

#[cfg(test)]
mod tests {
    use super::{record_drain_step, select_drain_outcome};
    use crate::realtime::capture::capture_thread::DrainSummary;
    use crate::realtime::capture::errors::{
        CaptureError, CaptureErrorKind, HRESULT_AUDCLNT_E_DEVICE_INVALIDATED,
        HRESULT_AUDCLNT_E_OUT_OF_ORDER,
    };

    #[test]
    fn record_drain_step_preserves_pushed_frames_when_release_buffer_fails() {
        let mut summary = DrainSummary::default();
        let disc_err = CaptureError::from_hresult(
            "IAudioCaptureClient::ReleaseBuffer",
            HRESULT_AUDCLNT_E_DEVICE_INVALIDATED,
            "",
        );
        let ooo_err = CaptureError::from_hresult(
            "IAudioCaptureClient::ReleaseBuffer",
            HRESULT_AUDCLNT_E_OUT_OF_ORDER,
            "",
        );
        let proc_err = CaptureError::new(
            CaptureErrorKind::BufferError,
            "process_packet",
            None,
            "error de conversion simulado",
        );

        // Paquete 1 valido: acumula 480 frames sin discontinuidad.
        assert!(record_drain_step(&mut summary, false, Ok(480), Ok(())).is_ok());
        assert_eq!(
            summary,
            DrainSummary {
                pushed_frames: 480,
                saw_discontinuity: false,
            }
        );

        // Paquete 2: `process_packet` publico 240 frames con discontinuidad y `ReleaseBuffer` falla.
        let err =
            record_drain_step(&mut summary, true, Ok(240), Err(disc_err.clone())).unwrap_err();
        assert_eq!(err.kind, CaptureErrorKind::DeviceDisconnected);
        assert_eq!(
            summary,
            DrainSummary {
                pushed_frames: 720,
                saw_discontinuity: true,
            }
        );

        // Paquete sin discontinuidad donde `ReleaseBuffer` devuelve OutOfOrder: conserva frames.
        let mut s_ooo = DrainSummary::default();
        let err_ooo = record_drain_step(&mut s_ooo, false, Ok(120), Err(ooo_err)).unwrap_err();
        assert_eq!(err_ooo.kind, CaptureErrorKind::OutOfOrder);
        assert_eq!(
            s_ooo,
            DrainSummary {
                pushed_frames: 120,
                saw_discontinuity: false,
            }
        );

        // Si `process_packet` fallo, NO contabiliza frames ni discontinuidad en `summary`.
        let mut s_err = DrainSummary::default();
        let err_proc =
            record_drain_step(&mut s_err, true, Err(proc_err.clone()), Ok(())).unwrap_err();
        assert_eq!(err_proc.kind, CaptureErrorKind::BufferError);
        assert_eq!(s_err, DrainSummary::default());

        let err_both =
            record_drain_step(&mut s_err, true, Err(proc_err), Err(disc_err)).unwrap_err();
        assert_eq!(err_both.kind, CaptureErrorKind::DeviceDisconnected);
        assert_eq!(s_err, DrainSummary::default());
    }

    #[test]
    fn select_drain_outcome_prioritizes_disconnect_from_release_buffer() {
        let proc_err = CaptureError::new(
            CaptureErrorKind::BufferError,
            "process_packet",
            None,
            "error de conversion simulado",
        );
        let disc_err = CaptureError::from_hresult(
            "IAudioCaptureClient::ReleaseBuffer",
            HRESULT_AUDCLNT_E_DEVICE_INVALIDATED,
            "",
        );
        let ooo_err = CaptureError::from_hresult(
            "IAudioCaptureClient::ReleaseBuffer",
            HRESULT_AUDCLNT_E_OUT_OF_ORDER,
            "",
        );

        assert_eq!(select_drain_outcome(Ok(64), Ok(())).unwrap(), 64);
        assert_eq!(
            select_drain_outcome(Err(proc_err.clone()), Err(disc_err))
                .unwrap_err()
                .kind,
            CaptureErrorKind::DeviceDisconnected
        );
        assert_eq!(
            select_drain_outcome(Err(proc_err.clone()), Err(ooo_err.clone()))
                .unwrap_err()
                .kind,
            CaptureErrorKind::BufferError
        );
        assert_eq!(
            select_drain_outcome(Err(proc_err), Ok(()))
                .unwrap_err()
                .kind,
            CaptureErrorKind::BufferError
        );
        assert_eq!(
            select_drain_outcome(Ok(64), Err(ooo_err)).unwrap_err().kind,
            CaptureErrorKind::OutOfOrder
        );
    }
}
