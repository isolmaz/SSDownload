//! What screen readers are told about a window beyond its own text, through `IAccPropServices`. It
//! stays with the window.

use super::*;
use windows_sys::core::GUID;
use windows_sys::Win32::System::{
    Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    },
    Variant::{VARIANT, VT_I4},
};
use windows_sys::Win32::UI::Accessibility::ROLE_SYSTEM_ALERT;

const CLSID_ACC_PROP_SERVICES: GUID = GUID::from_u128(0xb5f8350b_0548_48b1_a6ee_88bd00b4a5e7);
const IID_IACC_PROP_SERVICES: GUID = GUID::from_u128(0x6e26e776_04f0_495d_80e4_3330352e3169);
const PROPID_ACC_NAME: GUID = GUID::from_u128(0x608d3df8_8128_4aa7_a428_f55e49267291);
const PROPID_ACC_DESCRIPTION: GUID = GUID::from_u128(0x4d48dfe4_bd3f_491f_a648_492d6f20c588);
const PROPID_ACC_ROLE: GUID = GUID::from_u128(0xcb905ff2_7bd1_4c05_b3c8_e6c241364d70);

/// The service, with COM held open on this thread for as long as it is used: without that it lives
/// only while some other thread keeps COM open.
struct PropServices {
    services: *mut c_void,
    com: bool,
}

impl PropServices {
    unsafe fn create() -> Option<Self> {
        // Fails on a thread that runs COM in the other mode, which serves as well.
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0;
        let mut services: *mut c_void = null_mut();
        let created = CoCreateInstance(
            &CLSID_ACC_PROP_SERVICES,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IACC_PROP_SERVICES,
            &mut services,
        ) >= 0;
        if created && !services.is_null() {
            return Some(Self { services, com });
        }
        if com {
            CoUninitialize();
        }
        None
    }

    unsafe fn method(&self, index: usize) -> *const c_void {
        let vtable = *(self.services as *const *const *const c_void);
        *vtable.add(index)
    }
}

impl Drop for PropServices {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(self.method(2));
            release(self.services);
            if self.com {
                CoUninitialize();
            }
        }
    }
}

/// Gives each window the name beside it.
pub(super) unsafe fn set_accessible_names(names: &[(HWND, &str)]) {
    set_texts(PROPID_ACC_NAME, names);
}

/// Gives `window` a description, which a screen reader reads after its name.
pub(super) unsafe fn set_accessible_description(window: HWND, text: &str) {
    set_texts(PROPID_ACC_DESCRIPTION, &[(window, text)]);
}

/// Sets the text property `property` of each window to the text beside it.
unsafe fn set_texts(property: GUID, texts: &[(HWND, &str)]) {
    type SetHwndPropStr =
        unsafe extern "system" fn(*mut c_void, HWND, u32, u32, GUID, *const u16) -> i32;
    let Some(services) = PropServices::create() else {
        return;
    };
    let set: SetHwndPropStr = std::mem::transmute(services.method(7));
    for (window, text) in texts {
        set(
            services.services,
            *window,
            OBJID_CLIENT as u32,
            CHILDID_SELF,
            property,
            wide(text).as_ptr(),
        );
    }
}

/// Makes `window` an alert, which a screen reader reads out when `EVENT_SYSTEM_ALERT` names it.
pub(super) unsafe fn set_alert_role(window: HWND) {
    type SetHwndProp = unsafe extern "system" fn(*mut c_void, HWND, u32, u32, GUID, VARIANT) -> i32;
    let Some(services) = PropServices::create() else {
        return;
    };
    let set: SetHwndProp = std::mem::transmute(services.method(6));
    let mut role: VARIANT = zeroed();
    role.Anonymous.Anonymous.vt = VT_I4;
    role.Anonymous.Anonymous.Anonymous.lVal = ROLE_SYSTEM_ALERT as i32;
    set(
        services.services,
        window,
        OBJID_CLIENT as u32,
        CHILDID_SELF,
        PROPID_ACC_ROLE,
        role,
    );
}
