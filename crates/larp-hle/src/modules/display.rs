//! The display and what the system shell does for a title: HDR mode, screen
//! timeout deferrals, launching URIs, screenshots.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, NOT_SUPPORTED, Object, add_ref, missing, put, text,
};

/// HDR mode; asked for with this interface id since 2020.
pub const HDR_PROVIDER: Guid = Guid::new(
    0x03f0_fe74,
    0xfdd9,
    0x4e5c,
    [0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5],
);
pub const HDR_IID: Guid = Guid::new(
    0x35f0_7670,
    0x706e,
    0x4bfb,
    [0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3],
);
/// Launching URIs and screen timeout deferrals; the interface id is the
/// provider's.
pub const SHELL: Guid = Guid::new(
    0x1b33_9674,
    0x328d,
    0x4283,
    [0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39],
);
/// Screenshots and clips.
pub const CAPTURE_PROVIDER: Guid = Guid::new(
    0xa4f1_aee2,
    0x4bf1,
    0x4485,
    [0xb0, 0x08, 0xa7, 0xc2, 0x6d, 0x52, 0xac, 0x27],
);
/// As the title (2026) asks for it; it calls 0x28 (take a
/// screenshot) with the public API's arguments.
pub const CAPTURE_IID_2026: Guid = Guid::new(
    0x22e6_72d7,
    0xb4e3,
    0x406c,
    [0xbd, 0x50, 0x8f, 0x0d, 0x25, 0x23, 0x6f, 0x9e],
);

pub static HDR_OBJECT: Object = Object::new("hdr", &HDR_VTABLE);
pub static SHELL_OBJECT: Object = Object::new("shell", &SHELL_VTABLE);
pub static CAPTURE_OBJECT: Object = Object::new("capture", &CAPTURE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (HDR_PROVIDER, HDR_IID, &HDR_OBJECT),
    (SHELL, SHELL, &SHELL_OBJECT),
    (CAPTURE_PROVIDER, CAPTURE_IID_2026, &CAPTURE_OBJECT),
];

type This = *const Object;

/// 1: enabled (HDR10 when `hdr = on` / `LARP_HDR=1` and the Windows display is in HDR),
/// 2: disabled (SDR).
extern "system" fn try_enable_hdr(_: This, preference: u32, info: *mut c_void) -> u32 {
    if let Some([min, max, max_full]) = larp_gpu::hdr::display_info() {
        if !info.is_null() {
            // XDisplayHdrModeInfo: { f32 minToneMapLuminance, maxToneMapLuminance, maxFullFrameToneMapLuminance }
            // SAFETY: title-provided out struct of 3 f32s.
            unsafe {
                info.cast::<[f32; 3]>().write([min, max, max_full]);
            }
        }
        tracing::info!(preference, min, max, max_full, "HDR mode: enabled (HDR10)");
        return 1;
    }
    tracing::debug!(preference, "HDR mode: disabled (SDR presentation)");
    2
}

/// Nothing launches URIs for the title: no store, browser or console app
/// exists here, and the console's are online services.
extern "system" fn launch_uri(_: This, _user: *const c_void, uri: *const c_char) -> HRESULT {
    tracing::debug!(uri = text(uri).unwrap_or_default(), "URI: not launched");
    NOT_SUPPORTED
}

/// A deferral keeps the host display on, as on the console, through a
/// power request; the handle is that request.
extern "system" fn acquire_deferral(_: This, out: *mut *mut c_void) -> HRESULT {
    use windows_sys::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    };
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
    };
    if out.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    let mut reason: Vec<u16> = "Title display deferral\0".encode_utf16().collect();
    let mut context = REASON_CONTEXT {
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        ..Default::default()
    };
    context.Reason.SimpleReasonString = reason.as_mut_ptr();
    // SAFETY: a valid context; the string is copied by the call.
    let request = unsafe { PowerCreateRequest(&context) };
    if request as isize == -1 {
        return last_error();
    }
    // SAFETY: the request we just created.
    if unsafe { PowerSetRequest(request, PowerRequestDisplayRequired) } == 0 {
        let hr = last_error();
        // SAFETY: as above; not handed out.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(request) };
        return hr;
    }
    put(out, request)
}

extern "system" fn close_deferral(_: This, handle: *mut c_void) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Power::{PowerClearRequest, PowerRequestDisplayRequired};
    if !handle.is_null() {
        // SAFETY: a request from `acquire_deferral`.
        unsafe {
            PowerClearRequest(handle, PowerRequestDisplayRequired);
            CloseHandle(handle);
        }
    }
}

fn last_error() -> HRESULT {
    // SAFETY: no preconditions.
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    (0x8007_0000 | (code & 0xffff)) as i32
}

// XAppCaptureTakeScreenshotResult, from Microsoft's GDK native interop:
// https://github.com/microsoft/XBOX-GDK-dotnet/blob/fccd82187d24384f166a0a843b2a9f9043eafc1e/src/GDK.Net/Interop/NativeTypes.Capture.cs
#[repr(C)]
struct ScreenshotResult {
    local_id: [u8; 250],
    format_flags: u16,
}

const _: () = {
    assert!(std::mem::size_of::<ScreenshotResult>() == 252);
    assert!(std::mem::align_of::<ScreenshotResult>() == 2);
    assert!(std::mem::offset_of!(ScreenshotResult, format_flags) == 250);
};

fn screenshot(result: *mut ScreenshotResult, take: impl FnOnce() -> Result<String, larp_gpu::capture::photo::PhotoError>) -> HRESULT {
    use larp_gpu::capture::photo::PhotoError;
    if result.is_null() {
        return 0x8000_4003_u32 as i32; // E_POINTER
    }
    if !result.is_aligned() {
        return 0x8007_0057_u32 as i32; // E_INVALIDARG
    }
    let id = match take() {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(?e, "photo studio: screenshot failed");
            return match e {
                PhotoError::Unsupported => NOT_SUPPORTED,
                PhotoError::Busy => 0x8007_00AA_u32 as i32, // ERROR_BUSY
                PhotoError::Timeout => 0x8007_05B4_u32 as i32, // ERROR_TIMEOUT
                PhotoError::Stopping => 0x8007_045B_u32 as i32, // ERROR_SHUTDOWN_IN_PROGRESS
                PhotoError::Device | PhotoError::Output => 0x8000_4005_u32 as i32, // E_FAIL
            };
        }
    };
    let mut output = ScreenshotResult { local_id: [0; 250], format_flags: 1 }; // SDR
    if id.is_empty() || id.len() >= output.local_id.len() || !id.is_ascii() || id.contains('\0') {
        return 0x8000_4005_u32 as i32;
    }
    output.local_id[..id.len()].copy_from_slice(id.as_bytes());
    // SAFETY: slot 0x28 has the public call shape; the enabled experiment
    // writes precisely the GDK out struct, and only after a committed PNG.
    unsafe { result.write(output) };
    0
}

extern "system" fn take_screenshot(_: This, _user: *const c_void, result: *mut c_void) -> HRESULT {
    screenshot(result.cast(), larp_gpu::capture::photo::take)
}

#[cfg(test)]
mod photo_tests {
    use super::*;
    use larp_gpu::capture::photo::PhotoError;

    #[test]
    fn result_matches_gdk_out_storage_and_failed_calls_leave_it_untouched() {
        assert_ne!(screenshot(std::ptr::null_mut(), || unreachable!()), 0);
        #[repr(align(2))]
        struct Storage([u8; 256]);
        let mut storage = Storage([0xA5; 256]);
        let output = storage.0[2..].as_mut_ptr().cast::<ScreenshotResult>();
        assert_ne!(screenshot(storage.0[1..].as_mut_ptr().cast(), || unreachable!()), 0);
        assert_ne!(screenshot(output, || Err(PhotoError::Timeout)), 0);
        assert_ne!(screenshot(output, || Ok("x".repeat(250))), 0);
        assert_eq!(storage.0, [0xA5; 256]);
        assert_eq!(screenshot(output, || Ok("photo".into())), 0);
        assert_eq!(&storage.0[..8], b"\xa5\xa5photo\0");
        assert!(storage.0[8..252].iter().all(|&b| b == 0));
        assert_eq!(&storage.0[252..], &[1, 0, 0xA5, 0xA5]);
    }
}

static HDR_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),
    try_enable_hdr as *const (), // 0x20
]);

static SHELL_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    launch_uri as *const (),       // 0x18
    acquire_deferral as *const (), // 0x20
    close_deferral as *const (),   // 0x28
]);

static CAPTURE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),    // 0x18 diagnostic screenshot
    missing::<4> as *const (),    // 0x20 diagnostic clip
    take_screenshot as *const (), // 0x28
]);
