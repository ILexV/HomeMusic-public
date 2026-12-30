use std::ffi::c_void;
use windows::Win32::Foundation::{E_POINTER, HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IServiceProvider, CLSCTX_LOCAL_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows_core::{interface, Interface, IUnknown, IUnknown_Vtbl, Result, GUID, HRESULT};

// Explorer has no public pin API. These are the vtable prefixes used by
// https://github.com/Ciantic/VirtualDesktopAccessor/blob/rust/src/interfaces.rs .
// Query these specific IIDs, not a build-dependent desktop manager or an app-wide pin.
#[interface("1841c6d7-4f9d-42c0-af41-8747538f10e5")]
unsafe trait IApplicationViewCollection: IUnknown {
    fn get_views(&self, views: *mut *mut c_void) -> HRESULT;
    fn get_views_by_zorder(&self, views: *mut *mut c_void) -> HRESULT;
    fn get_views_by_app_id(&self, id: *const u16, views: *mut *mut c_void) -> HRESULT;
    fn get_view_for_hwnd(&self, hwnd: HWND, view: *mut Option<IUnknown>) -> HRESULT;
}

#[interface("4ce81583-1e4c-4632-a621-07a53543148f")]
unsafe trait IVirtualDesktopPinnedApps: IUnknown {
    fn is_app_pinned(&self, id: *const u16, pinned: *mut i32) -> HRESULT;
    fn pin_app(&self, id: *const u16) -> HRESULT;
    fn unpin_app(&self, id: *const u16) -> HRESULT;
    fn is_view_pinned(&self, view: *mut c_void, pinned: *mut i32) -> HRESULT;
    fn pin_view(&self, view: *mut c_void) -> HRESULT;
    fn unpin_view(&self, view: *mut c_void) -> HRESULT;
}

/// Returns whether this call changed the pin on this window.
pub(crate) fn set_pinned(hwnd: isize, pin: bool) -> Result<bool> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if init != RPC_E_CHANGED_MODE { init.ok()?; }
        let result = change_pin(HWND(hwnd as _), pin);
        if init.is_ok() { CoUninitialize(); }
        result
    }
}

unsafe fn change_pin(hwnd: HWND, pin: bool) -> Result<bool> {
    const SHELL: GUID = GUID::from_u128(0xc2f03a33_21f5_47fa_b4bb_156362a2f239);
    const PINNED_APPS: GUID = GUID::from_u128(0xb5a399e7_1c87_46b8_88e9_fc5747b171bd);
    let shell: IServiceProvider = CoCreateInstance(&SHELL, None, CLSCTX_LOCAL_SERVER)?;
    let views: IApplicationViewCollection = shell.QueryService(&IApplicationViewCollection::IID)?;
    let pins: IVirtualDesktopPinnedApps = shell.QueryService(&PINNED_APPS)?;
    let mut view = None;
    views.get_view_for_hwnd(hwnd, &mut view).ok()?;
    let view = view.ok_or(E_POINTER)?;
    let mut pinned = 0;
    pins.is_view_pinned(view.as_raw(), &mut pinned).ok()?;
    if (pinned != 0) == pin { return Ok(false); }
    if pin { pins.pin_view(view.as_raw()) } else { pins.unpin_view(view.as_raw()) }.ok()?;
    Ok(true)
}
