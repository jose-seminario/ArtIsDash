use crate::realtime::devices::format::{
    DefaultRole, DeviceError, DeviceState, DiscoveredEndpoint, FieldSource, MixFormatInfo,
    RawWaveFormat, SharedPeriodCapabilities, WAVE_FORMAT_EXTENSIBLE_TAG,
};
use crate::realtime::types::EndpointDirection;
use std::collections::HashMap;
use std::ffi::c_void;
use windows::core::{Error as WinError, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, IAudioClient,
    IAudioClient3, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATEMASK_ALL, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;

/// Guardia RAII para el apartamento COM del hilo supervisor (`COINIT_MULTITHREADED`).
///
/// Solo llama a `CoUninitialize()` si `CoInitializeEx` devolvio exito (`S_OK` / `S_FALSE`).
/// No es `Send`: pertenece exclusivamente al hilo donde se creo.
pub struct ComApartmentGuard {
    should_uninit: bool,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl ComApartmentGuard {
    pub fn init_mta() -> Result<Self, DeviceError> {
        // SAFETY: `CoInitializeEx` con `COINIT_MULTITHREADED` inicializa el apartamento COM
        // para el hilo actual. Solo desinicializaremos si la llamada devuelve exito.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
                _not_send: std::marker::PhantomData,
            })
        } else {
            Err(map_hresult("CoInitializeEx(MTA)", hr.0 as u32))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: emparejado 1:1 con `CoInitializeEx` exitoso en el mismo hilo.
            unsafe { CoUninitialize() };
        }
    }
}

pub(crate) struct CoTaskMemGuard(pub(crate) *mut c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: el puntero fue asignado por COM (`CoTaskMemAlloc`, ej. `GetMixFormat`
            // o `GetId`) y se libera exactamente una vez al salir del ambito.
            unsafe { CoTaskMemFree(Some(self.0)) };
        }
    }
}

/// Crea una instancia de `IMMDeviceEnumerator` en el apartamento COM del hilo actual.
pub fn create_enumerator() -> Result<IMMDeviceEnumerator, DeviceError> {
    // SAFETY: COM ya debe estar inicializado por `ComApartmentGuard` en este hilo.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| map_win_error("CoCreateInstance(MMDeviceEnumerator)", &e))
}

/// Enumera dispositivos de reproduccion y captura usando un enumerador COM existente.
/// **Nunca abre streams** (no llama `IAudioClient::Initialize` ni `InitializeSharedAudioStream`).
pub fn enumerate_all_endpoints(
    enumerator: &IMMDeviceEnumerator,
) -> Result<Vec<DiscoveredEndpoint>, DeviceError> {
    let default_map = collect_default_roles(enumerator);
    let mask = DEVICE_STATE(DEVICE_STATEMASK_ALL);
    // SAFETY: `EnumAudioEndpoints` devuelve una coleccion COM valida sobre el enumerador vivo.
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, mask) }
        .map_err(|e| map_win_error("EnumAudioEndpoints(eRender)", &e))?;
    let mut results = Vec::new();
    collect_from_collection(
        &collection,
        EndpointDirection::Render,
        &default_map,
        &mut results,
    )?;

    // SAFETY: misma consulta de solo lectura para endpoints de captura.
    let cap_collection = unsafe { enumerator.EnumAudioEndpoints(eCapture, mask) }
        .map_err(|e| map_win_error("EnumAudioEndpoints(eCapture)", &e))?;
    collect_from_collection(
        &cap_collection,
        EndpointDirection::Capture,
        &default_map,
        &mut results,
    )?;

    Ok(results)
}

fn collect_default_roles(
    enumerator: &IMMDeviceEnumerator,
) -> HashMap<(EndpointDirection, String), Vec<DefaultRole>> {
    let mut map: HashMap<(EndpointDirection, String), Vec<DefaultRole>> = HashMap::new();
    let flows = [
        (EndpointDirection::Render, eRender),
        (EndpointDirection::Capture, eCapture),
    ];
    let roles = [
        (DefaultRole::Console, eConsole),
        (DefaultRole::Multimedia, eMultimedia),
        (DefaultRole::Communications, eCommunications),
    ];
    for (dir, flow) in flows {
        for (role, win_role) in roles {
            // SAFETY: llamada de solo lectura sobre el enumerador COM valido.
            if let Ok(device) = unsafe { enumerator.GetDefaultAudioEndpoint(flow, win_role) } {
                if let Ok(id) = read_device_id(&device) {
                    map.entry((dir, id)).or_default().push(role);
                }
            }
        }
    }
    map
}

fn collect_from_collection(
    collection: &windows::Win32::Media::Audio::IMMDeviceCollection,
    fallback_dir: EndpointDirection,
    default_map: &HashMap<(EndpointDirection, String), Vec<DefaultRole>>,
    out: &mut Vec<DiscoveredEndpoint>,
) -> Result<(), DeviceError> {
    // SAFETY: `GetCount` lee el numero de elementos de la coleccion COM valida.
    let count = unsafe { collection.GetCount() }
        .map_err(|e| map_win_error("IMMDeviceCollection::GetCount", &e))?;

    for idx in 0..count {
        // SAFETY: `idx < count` garantizado por el rango del bucle.
        let device = match unsafe { collection.Item(idx) } {
            Ok(d) => d,
            Err(_) => continue,
        };
        if let Ok(ep) = inspect_device(&device, fallback_dir, default_map) {
            out.push(ep);
        }
    }
    Ok(())
}

fn inspect_device(
    device: &IMMDevice,
    fallback_dir: EndpointDirection,
    default_map: &HashMap<(EndpointDirection, String), Vec<DefaultRole>>,
) -> Result<DiscoveredEndpoint, DeviceError> {
    let id = read_device_id(device)?;
    let direction = query_direction(device).unwrap_or(fallback_dir);

    // SAFETY: `GetState` lee el estado actual del endpoint valido.
    let state = unsafe { device.GetState() }
        .map(|s| DeviceState::from_raw(s.0))
        .unwrap_or(DeviceState::Unknown(0));

    let (name, name_source) = read_friendly_name(device, &id);
    let default_roles = default_map
        .get(&(direction, id.clone()))
        .cloned()
        .unwrap_or_default();

    let (mix_format, mix_format_source, mix_format_error, shared_periods) =
        if state == DeviceState::Active {
            query_mix_and_periods(device)
        } else {
            (
                None,
                FieldSource::Unavailable,
                None,
                SharedPeriodCapabilities::unavailable(
                    "endpoint no activo; capacidades de periodo no consultadas",
                ),
            )
        };

    Ok(DiscoveredEndpoint {
        id,
        name,
        name_source,
        direction,
        state,
        default_roles,
        mix_format,
        mix_format_source,
        mix_format_error,
        shared_periods,
    })
}

pub(crate) fn read_device_id(device: &IMMDevice) -> Result<String, DeviceError> {
    // SAFETY: `GetId` devuelve un `PWSTR` asignado con `CoTaskMemAlloc` que se libera con `CoTaskMemGuard`.
    let raw_id: PWSTR =
        unsafe { device.GetId() }.map_err(|e| map_win_error("IMMDevice::GetId", &e))?;
    let _guard = CoTaskMemGuard(raw_id.0.cast());
    if raw_id.is_null() {
        return Err(DeviceError::InvalidFormat(
            "IMMDevice::GetId devolvio null".into(),
        ));
    }
    // SAFETY: el puntero es no nulo y terminado en NUL segun contrato COM de `IMMDevice::GetId`.
    unsafe { raw_id.to_string() }
        .map_err(|e| DeviceError::InvalidFormat(format!("ID UTF-16 invalido: {e}")))
}

pub(crate) fn query_direction(device: &IMMDevice) -> Option<EndpointDirection> {
    let ep: IMMEndpoint = windows::core::Interface::cast(device).ok()?;
    // SAFETY: `GetDataFlow` solo lee la direccion del endpoint COM valido.
    let flow: EDataFlow = unsafe { ep.GetDataFlow() }.ok()?;
    match flow {
        x if x == eRender => Some(EndpointDirection::Render),
        x if x == eCapture => Some(EndpointDirection::Capture),
        _ => None,
    }
}

fn read_friendly_name(device: &IMMDevice, fallback_id: &str) -> (String, FieldSource) {
    // SAFETY: apertura de solo lectura de la tienda de propiedades del endpoint.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return (fallback_id.to_string(), FieldSource::QueryError);
    };
    // SAFETY: `GetValue` lee `PKEY_Device_FriendlyName`; `PROPVARIANT` libera memoria en `Drop`.
    let Ok(prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return (fallback_id.to_string(), FieldSource::QueryError);
    };
    // SAFETY: se comprueba `vt() == VT_LPWSTR` antes de leer el campo de la union `pwszVal`.
    unsafe {
        if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
            let pw = prop.Anonymous.Anonymous.Anonymous.pwszVal;
            if !pw.is_null() {
                if let Ok(text) = pw.to_string() {
                    if !text.trim().is_empty() {
                        return (text, FieldSource::DirectApi);
                    }
                }
            }
        }
    }
    (fallback_id.to_string(), FieldSource::Unavailable)
}

fn query_mix_and_periods(
    device: &IMMDevice,
) -> (
    Option<MixFormatInfo>,
    FieldSource,
    Option<String>,
    SharedPeriodCapabilities,
) {
    // SAFETY: activacion de `IAudioClient` solo para consulta (`GetMixFormat`).
    // NO se llama `Initialize`.
    let client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Activate(IAudioClient): 0x{:08X}", e.code().0 as u32);
            return (
                None,
                FieldSource::QueryError,
                Some(msg.clone()),
                SharedPeriodCapabilities::query_error(msg),
            );
        }
    };

    // SAFETY: `GetMixFormat` devuelve un puntero `WAVEFORMATEX*` asignado con `CoTaskMemAlloc`.
    let raw_ptr = match unsafe { client.GetMixFormat() } {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("GetMixFormat: 0x{:08X}", e.code().0 as u32);
            return (
                None,
                FieldSource::QueryError,
                Some(msg.clone()),
                SharedPeriodCapabilities::query_error(msg),
            );
        }
    };
    let _fmt_guard = CoTaskMemGuard(raw_ptr.cast());
    if raw_ptr.is_null() {
        return (
            None,
            FieldSource::QueryError,
            Some("GetMixFormat devolvio puntero nulo".into()),
            SharedPeriodCapabilities::unavailable("sin formato de mezcla valido"),
        );
    }

    let mix_result = parse_waveformat_ptr(raw_ptr);
    let (mix_format, mix_source, mix_err) = match mix_result {
        Ok(info) => (Some(info), FieldSource::DirectApi, None),
        Err(err) => (None, FieldSource::QueryError, Some(err.to_string())),
    };

    // Consultar `IAudioClient3` solo si la interfaz esta disponible.
    let periods = if mix_format.is_some() {
        query_shared_periods(device, raw_ptr)
    } else {
        SharedPeriodCapabilities::unavailable("formato de mezcla invalido o no soportado")
    };

    (mix_format, mix_source, mix_err, periods)
}

pub(crate) fn parse_waveformat_ptr(ptr: *const WAVEFORMATEX) -> Result<MixFormatInfo, DeviceError> {
    if ptr.is_null() {
        return Err(DeviceError::InvalidFormat(
            "puntero WAVEFORMATEX nulo".into(),
        ));
    }
    // SAFETY: `ptr` fue verificado no nulo y proviene de `IAudioClient::GetMixFormat()`.
    // Usamos `read_unaligned` porque los buffers de formato COM pueden no estar alineados.
    let base: WAVEFORMATEX = unsafe { std::ptr::read_unaligned(ptr) };
    let (valid_bits, channel_mask, subformat_guid) =
        if base.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG && base.cbSize >= 22 {
            // SAFETY: verificado `wFormatTag == WAVE_FORMAT_EXTENSIBLE` y `cbSize >= 22`.
            let ext: WAVEFORMATEXTENSIBLE =
                unsafe { std::ptr::read_unaligned(ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
            let valid = unsafe { ext.Samples.wValidBitsPerSample };
            let mut sub = [0_u8; 16];
            sub[0..4].copy_from_slice(&ext.SubFormat.data1.to_le_bytes());
            sub[4..6].copy_from_slice(&ext.SubFormat.data2.to_le_bytes());
            sub[6..8].copy_from_slice(&ext.SubFormat.data3.to_le_bytes());
            sub[8..16].copy_from_slice(&ext.SubFormat.data4);
            (Some(valid), Some(ext.dwChannelMask), Some(sub))
        } else {
            (None, None, None)
        };

    MixFormatInfo::from_raw(RawWaveFormat {
        format_tag: base.wFormatTag,
        channels: base.nChannels,
        sample_rate: base.nSamplesPerSec,
        avg_bytes_per_sec: base.nAvgBytesPerSec,
        block_align: base.nBlockAlign,
        bits_per_sample: base.wBitsPerSample,
        cb_size: base.cbSize,
        valid_bits_per_sample: valid_bits,
        channel_mask,
        subformat_guid,
    })
}

fn query_shared_periods(
    device: &IMMDevice,
    mix_ptr: *const WAVEFORMATEX,
) -> SharedPeriodCapabilities {
    // SAFETY: consulta opcional de `IAudioClient3`. NO se llama `InitializeSharedAudioStream`.
    let client3: IAudioClient3 = match unsafe { device.Activate(CLSCTX_ALL, None) } {
        Ok(c) => c,
        Err(_) => {
            return SharedPeriodCapabilities::unavailable(
                "IAudioClient3 no disponible para este endpoint",
            );
        }
    };

    let mut default_period = 0_u32;
    let mut fundamental_period = 0_u32;
    let mut min_period = 0_u32;
    let mut max_period = 0_u32;

    // SAFETY: `mix_ptr` es valido y las cuatro salidas apuntan a `u32` en el stack.
    let res = unsafe {
        client3.GetSharedModeEnginePeriod(
            mix_ptr,
            &mut default_period,
            &mut fundamental_period,
            &mut min_period,
            &mut max_period,
        )
    };
    match res {
        Ok(()) => SharedPeriodCapabilities {
            source: FieldSource::DirectApi,
            default_period_frames: Some(default_period),
            fundamental_period_frames: Some(fundamental_period),
            min_period_frames: Some(min_period),
            max_period_frames: Some(max_period),
            note: None,
        },
        Err(e) => SharedPeriodCapabilities::query_error(format!(
            "GetSharedModeEnginePeriod: 0x{:08X}",
            e.code().0 as u32
        )),
    }
}

fn map_win_error(operation: &str, err: &WinError) -> DeviceError {
    DeviceError::from_hresult(operation, err.code().0 as u32, err.message())
}

fn map_hresult(operation: &str, code: u32) -> DeviceError {
    DeviceError::from_hresult(operation, code, format!("HRESULT 0x{code:08X}"))
}
