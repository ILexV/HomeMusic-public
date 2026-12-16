use super::{endpoint_kind, Output};
use std::ffi::c_void;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::time::Duration;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows_core::{interface, IUnknown, IUnknown_Vtbl, GUID, HRESULT, PWSTR};

// MMDevice calls are synchronous and have no deadline. Keep one COM apartment
// for the polling worker's lifetime, without spawning more if a driver hangs.
type Reply = Sender<Option<Output>>;
thread_local! {
    static PROBE: Option<SyncSender<Reply>> = {
        let (tx, rx) = mpsc::sync_channel::<Reply>(1);
        std::thread::Builder::new().name("audio-endpoint".into()).spawn(move || unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() { return; }
            for reply in rx {
                let _ = reply.send(default_endpoint());
            }
            CoUninitialize();
        }).ok().map(|_| tx)
    };
}

pub(super) fn detect() -> Option<Output> {
    PROBE.with(|probe| {
        let (tx, rx) = mpsc::channel();
        probe.as_ref()?.try_send(tx).ok()?;
        rx.recv_timeout(Duration::from_millis(750)).ok()?
    })
}

// Vtable prefixes from mmdeviceapi.h and propsys.h. Only the default endpoint
// and its read-only properties are needed; no audio client is opened.
#[interface("a95664d2-9614-4f35-a746-de8db63617e6")]
unsafe trait IMMDeviceEnumerator: IUnknown {
    fn enum_audio_endpoints(&self, flow: i32, mask: u32, list: *mut *mut c_void) -> HRESULT;
    fn get_default_audio_endpoint(&self, flow: i32, role: i32, device: *mut Option<IMMDevice>) -> HRESULT;
}

#[interface("d666063f-1587-4e43-81f1-b948e807363f")]
unsafe trait IMMDevice: IUnknown {
    fn activate(&self, iid: *const GUID, ctx: u32, params: *const c_void, out: *mut *mut c_void) -> HRESULT;
    fn open_property_store(&self, mode: u32, store: *mut Option<IPropertyStore>) -> HRESULT;
    fn get_id(&self, id: *mut PWSTR) -> HRESULT;
}

#[interface("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99")]
unsafe trait IPropertyStore: IUnknown {
    fn get_count(&self, count: *mut u32) -> HRESULT;
    fn get_at(&self, index: u32, key: *mut PropertyKey) -> HRESULT;
    fn get_value(&self, key: *const PropertyKey, value: *mut PropVariant) -> HRESULT;
}

#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

// PROPVARIANT: 8-byte header and a union large enough for a counted array
// (ULONG, padding, pointer). Read only the arm indicated by the VARTYPE.
#[repr(C, align(8))]
struct PropVariant {
    vt: u16,
    reserved: [u16; 3],
    data: Data,
}

#[repr(C)]
union Data {
    number: u32,
    string: PWSTR,
    storage: [usize; 2],
}

#[link(name = "ole32")]
extern "system" {
    fn PropVariantClear(value: *mut PropVariant) -> HRESULT;
}

impl Drop for PropVariant {
    fn drop(&mut self) {
        unsafe { let _ = PropVariantClear(self); }
    }
}

unsafe fn property(store: &IPropertyStore, key: &PropertyKey) -> Option<PropVariant> {
    let mut value = std::mem::MaybeUninit::zeroed();
    if store.get_value(key, value.as_mut_ptr()).is_err() { return None; }
    Some(value.assume_init())
}

unsafe fn default_endpoint() -> Option<Output> {
    const ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const FRIENDLY_NAME: PropertyKey = PropertyKey {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14,
    };
    const FORM_FACTOR: PropertyKey = PropertyKey {
        fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e), pid: 0,
    };
    const VT_UI4: u16 = 19;
    const VT_LPWSTR: u16 = 31;

    let devices: IMMDeviceEnumerator = CoCreateInstance(&ENUMERATOR, None, CLSCTX_INPROC_SERVER).ok()?;
    let mut device = None;
    // eRender, eMultimedia: the same role as mpv's WASAPI output.
    if devices.get_default_audio_endpoint(0, 1, &mut device).is_err() { return None; }
    let device = device?;
    let mut ptr = PWSTR::null();
    if device.get_id(&mut ptr).is_err() || ptr.is_null() { return None; }
    let id = ptr.to_string();
    CoTaskMemFree(Some(ptr.0.cast()));
    let id = format!("wasapi:{}", id.ok()?);

    let mut store = None;
    let _ = device.open_property_store(0, &mut store); // STGM_READ
    let name = store.as_ref().and_then(|s| property(s, &FRIENDLY_NAME))
        .filter(|v| v.vt == VT_LPWSTR && !v.data.string.is_null())
        .and_then(|v| v.data.string.to_string().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Аудиовыход Windows".into());
    let form = store.as_ref().and_then(|s| property(s, &FORM_FACTOR))
        .filter(|v| v.vt == VT_UI4).map(|v| v.data.number);
    let kind = endpoint_kind(&name, form);
    Some(Output { id, name, kind })
}
