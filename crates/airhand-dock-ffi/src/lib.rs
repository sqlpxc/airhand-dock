//! C ABI of airhand-dock. The declarations live in `include/airhand_dock.h`; keep both in sync
//! (the layout checks below and the C test in CI catch struct drift).

#![allow(non_camel_case_types)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::time::Duration;

use airhand_dock::{
    BackendKind, Buttons, Camera, CameraConfig, Dock, DockOptions, Error, ErrorKind, GamepadState, Microphone,
    MicrophoneConfig, Plugged, VideoFormat, Xbox360,
};

pub const AHD_API_VERSION: u32 = 1;

const AHD_OK: i32 = 0;
const AHD_E_PANIC: i32 = -100;

const AHD_BACKEND_AUTO: u32 = 0;
const AHD_BACKEND_USBIP_WIN2: u32 = 1;
const AHD_BACKEND_VHCI_HCD: u32 = 2;
const AHD_BACKEND_EXPORT: u32 = 3;
const AHD_BACKEND_UINPUT: u32 = 4;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_error(message: impl Into<Vec<u8>>) {
    let mut bytes = message.into();
    bytes.retain(|&b| b != 0);
    LAST_ERROR.with(|e| *e.borrow_mut() = CString::new(bytes).ok());
}

fn fail(e: &Error) -> i32 {
    set_error(e.to_string());
    -i32::from(e.kind().code())
}

fn invalid(message: &str) -> i32 {
    set_error(message);
    -i32::from(ErrorKind::InvalidArgument.code())
}

/// Runs `f`, turning a panic into `AHD_E_PANIC` so it never unwinds into C.
fn guard(f: impl FnOnce() -> i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_) => {
            set_error("internal error (panic)");
            AHD_E_PANIC
        }
    }
}

/// Copies `s` into a caller buffer: truncated, NUL terminated; returns the full length with NUL.
///
/// # Safety
/// `buf` is null or valid for `len` bytes.
unsafe fn copy_out(s: &[u8], buf: *mut c_char, len: usize) -> usize {
    if !buf.is_null() && len > 0 {
        let n = s.len().min(len - 1);
        // SAFETY: the caller guarantees `buf` holds `len` bytes and `n < len`.
        unsafe {
            ptr::copy_nonoverlapping(s.as_ptr(), buf.cast::<u8>(), n);
            *buf.add(n) = 0;
        }
    }
    s.len() + 1
}

fn backend_kind(value: u32) -> Option<BackendKind> {
    Some(match value {
        AHD_BACKEND_AUTO => BackendKind::Auto,
        AHD_BACKEND_USBIP_WIN2 => BackendKind::UsbipWin2,
        AHD_BACKEND_VHCI_HCD => BackendKind::VhciHcd,
        AHD_BACKEND_EXPORT => BackendKind::Export,
        AHD_BACKEND_UINPUT => BackendKind::Uinput,
        _ => return None,
    })
}

fn backend_value(kind: BackendKind) -> u32 {
    match kind {
        BackendKind::UsbipWin2 => AHD_BACKEND_USBIP_WIN2,
        BackendKind::VhciHcd => AHD_BACKEND_VHCI_HCD,
        BackendKind::Export => AHD_BACKEND_EXPORT,
        BackendKind::Uinput => AHD_BACKEND_UINPUT,
        _ => AHD_BACKEND_AUTO,
    }
}

// ---- version, errors ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn ahd_version() -> *const c_char {
    static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr().cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn ahd_api_version() -> u32 {
    AHD_API_VERSION
}

/// # Safety
/// `buf` is null or valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_last_error(buf: *mut c_char, len: usize) -> usize {
    LAST_ERROR.with(|e| match &*e.borrow() {
        // SAFETY: forwarded from the caller.
        Some(message) => unsafe { copy_out(message.as_bytes(), buf, len) },
        None => 0,
    })
}

// ---- status ------------------------------------------------------------------------------------

#[repr(C)]
pub struct ahd_status {
    pub struct_size: u32,
    pub backend: u32,
    pub available: u8,
    /// Why it is not available: the AHD_E_* code negated (2 = backend unavailable); 0 if available
    pub reason: u8,
    pub reserved: [u8; 2],
    pub driver: [c_char; 128],
    pub problem: [c_char; 256],
}

fn fill(dst: &mut [c_char], s: &str) {
    let n = s.len().min(dst.len() - 1);
    for (d, &b) in dst.iter_mut().zip(&s.as_bytes()[..n]) {
        *d = b as c_char;
    }
    dst[n..].fill(0);
}

/// # Safety
/// `out` points at an `ahd_status` whose `struct_size` is set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_status_get(backend: u32, out: *mut ahd_status) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a valid pointer or null.
        let Some(out) = (unsafe { out.as_mut() }) else { return invalid("out is NULL") };
        if (out.struct_size as usize) < size_of::<ahd_status>() {
            return invalid("ahd_status.struct_size is too small");
        }
        let Some(kind) = backend_kind(backend) else { return invalid("unknown backend") };
        let status = Dock::status(kind);
        out.backend = backend_value(status.kind);
        out.available = u8::from(status.available);
        out.reason = status.reason.map_or(0, |r| r.code() as u8);
        fill(&mut out.driver, status.driver.as_deref().unwrap_or(""));
        fill(&mut out.problem, status.problem.as_deref().unwrap_or(""));
        AHD_OK
    })
}

// ---- dock --------------------------------------------------------------------------------------

#[repr(C)]
pub struct ahd_dock_options {
    pub struct_size: u32,
    pub backend: u32,
    pub attach_timeout_ms: u32,
    pub listen: *const c_char,
    pub low_latency: u8,
    pub restrict_importers: u8,
    pub max_devices: u8,
    pub reserved: u8,
}

/// The dock behind an `ahd_dock*`.
pub struct ahd_dock {
    dock: Dock,
}

/// # Safety
/// `options` is null or points at writable memory for an `ahd_dock_options`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_dock_options_init(options: *mut ahd_dock_options) {
    let d = DockOptions::default();
    // SAFETY: the caller passes a valid pointer or null.
    if let Some(o) = unsafe { options.as_mut() } {
        *o = ahd_dock_options {
            struct_size: size_of::<ahd_dock_options>() as u32,
            backend: AHD_BACKEND_AUTO,
            attach_timeout_ms: d.attach_timeout.as_millis() as u32,
            listen: ptr::null(),
            low_latency: u8::from(d.low_latency),
            restrict_importers: u8::from(d.restrict_importers),
            max_devices: d.max_devices,
            reserved: 0,
        };
    }
}

/// # Safety
/// `options` is null or valid (with `listen` null or a NUL-terminated string); `out` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_dock_open(options: *const ahd_dock_options, out: *mut *mut ahd_dock) -> i32 {
    guard(|| {
        if out.is_null() {
            return invalid("out is NULL");
        }
        let mut opts = DockOptions::default();
        // SAFETY: the caller passes a valid pointer or null.
        if let Some(o) = unsafe { options.as_ref() } {
            if (o.struct_size as usize) < size_of::<ahd_dock_options>() {
                return invalid("ahd_dock_options.struct_size is too small");
            }
            let Some(kind) = backend_kind(o.backend) else { return invalid("unknown backend") };
            opts = opts.backend(kind).low_latency(o.low_latency != 0).restrict_importers(o.restrict_importers != 0);
            if o.attach_timeout_ms != 0 {
                opts = opts.attach_timeout(Duration::from_millis(u64::from(o.attach_timeout_ms)));
            }
            if o.max_devices != 0 {
                opts = opts.max_devices(o.max_devices);
            }
            if !o.listen.is_null() {
                // SAFETY: the caller guarantees a NUL-terminated string.
                let listen = unsafe { CStr::from_ptr(o.listen) };
                match listen.to_str().ok().and_then(|s| s.parse().ok()) {
                    Some(addr) => opts = opts.listen(addr),
                    None => return invalid("listen is not an \"ip:port\" address"),
                }
            }
        }
        match Dock::with_options(opts) {
            Ok(dock) => {
                // SAFETY: checked non-null above.
                unsafe { *out = Box::into_raw(Box::new(ahd_dock { dock })) };
                AHD_OK
            }
            Err(e) => fail(&e),
        }
    })
}

/// # Safety
/// `dock` is null or a handle from `ahd_dock_open` that is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_dock_close(dock: *mut ahd_dock) {
    if !dock.is_null() {
        // SAFETY: the handle came from Box::into_raw in ahd_dock_open.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(dock) })));
    }
}

// ---- Xbox 360 ----------------------------------------------------------------------------------

/// `XINPUT_GAMEPAD`, the same memory layout as [`GamepadState`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ahd_x360_state {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ahd_x360_output {
    pub large_motor: u8,
    pub small_motor: u8,
    pub led: u8,
    pub player: u8,
}

pub type ahd_x360_output_fn = Option<unsafe extern "C" fn(user: *mut c_void, output: *const ahd_x360_output)>;

/// The pad behind an `ahd_x360*`.
pub struct ahd_x360 {
    pad: Xbox360,
    plugged: Plugged,
    busid: String,
}

const _: () = {
    assert!(size_of::<ahd_x360_state>() == 12);
    assert!(size_of::<GamepadState>() == size_of::<ahd_x360_state>());
    assert!(size_of::<ahd_x360_output>() == 4);
    assert!(size_of::<ahd_status>() == 12 + 128 + 256);
};

fn output_of(o: &airhand_dock::Xbox360Output) -> ahd_x360_output {
    ahd_x360_output {
        large_motor: o.large_motor,
        small_motor: o.small_motor,
        led: o.led,
        player: o.player().unwrap_or(0),
    }
}

/// # Safety
/// `dock` is a live handle, `serial` null or a NUL-terminated string, `out` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_plug(dock: *mut ahd_dock, serial: *const c_char, out: *mut *mut ahd_x360) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a live handle or null.
        let Some(dock) = (unsafe { dock.as_ref() }) else { return invalid("dock is NULL") };
        if out.is_null() {
            return invalid("out is NULL");
        }
        let pad = if serial.is_null() {
            Xbox360::new()
        } else {
            // SAFETY: the caller guarantees a NUL-terminated string.
            let serial = unsafe { CStr::from_ptr(serial) }.to_bytes();
            if serial.is_empty() || serial.len() > 126 || !serial.iter().all(u8::is_ascii_alphanumeric) {
                return invalid("serial must be 1-126 ASCII letters and digits");
            }
            Xbox360::with_serial(std::str::from_utf8(serial).unwrap_or_default())
        };
        match dock.dock.plug(&pad) {
            Ok(plugged) => {
                let busid = plugged.busid();
                // SAFETY: checked non-null above.
                unsafe { *out = Box::into_raw(Box::new(ahd_x360 { pad, plugged, busid })) };
                AHD_OK
            }
            Err(e) => fail(&e),
        }
    })
}

/// # Safety
/// `pad` is a live handle and `state` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_set_state(pad: *mut ahd_x360, state: *const ahd_x360_state) -> i32 {
    guard(|| {
        // SAFETY: the caller passes valid pointers or null.
        let (Some(pad), Some(s)) = (unsafe { pad.as_ref() }, unsafe { state.as_ref() }) else {
            return invalid("pad or state is NULL");
        };
        pad.pad.set_state(&GamepadState {
            buttons: Buttons(s.buttons),
            left_trigger: s.left_trigger,
            right_trigger: s.right_trigger,
            left_x: s.left_x,
            left_y: s.left_y,
            right_x: s.right_x,
            right_y: s.right_y,
        });
        AHD_OK
    })
}

/// # Safety
/// `pad` is a live handle and `out` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_get_output(pad: *const ahd_x360, out: *mut ahd_x360_output) -> i32 {
    guard(|| {
        // SAFETY: the caller passes valid pointers or null.
        let (Some(pad), Some(out)) = (unsafe { pad.as_ref() }, unsafe { out.as_mut() }) else {
            return invalid("pad or out is NULL");
        };
        *out = output_of(&pad.pad.output());
        AHD_OK
    })
}

/// The caller's user pointer, carried to the callback thread.
struct UserData(*mut c_void);
// SAFETY: the C API documents that the callback runs on an internal thread; the caller owns
// whatever thread safety the user data needs.
unsafe impl Send for UserData {}

/// # Safety
/// `pad` is a live handle; `f` (if set) is safe to call from another thread with `user`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_set_output_callback(
    pad: *mut ahd_x360,
    f: ahd_x360_output_fn,
    user: *mut c_void,
) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a live handle or null.
        let Some(pad) = (unsafe { pad.as_ref() }) else { return invalid("pad is NULL") };
        match f {
            None => pad.pad.clear_on_output(),
            Some(f) => {
                let user = UserData(user);
                pad.pad.on_output(move |o| {
                    let out = output_of(o);
                    let user = &user;
                    // SAFETY: the caller vouched for `f` and `user`; `out` lives through the call.
                    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { f(user.0, &out) }));
                });
            }
        }
        AHD_OK
    })
}

/// # Safety
/// `pad` is a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_is_connected(pad: *const ahd_x360) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a live handle or null.
        let Some(pad) = (unsafe { pad.as_ref() }) else { return invalid("pad is NULL") };
        i32::from(pad.plugged.is_connected())
    })
}

/// # Safety
/// `pad` is a live handle; `buf` null or valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_busid(pad: *const ahd_x360, buf: *mut c_char, len: usize) -> usize {
    // SAFETY: the caller passes a live handle or null.
    match unsafe { pad.as_ref() } {
        // SAFETY: forwarded from the caller.
        Some(pad) => unsafe { copy_out(pad.busid.as_bytes(), buf, len) },
        None => 0,
    }
}

/// # Safety
/// `pad` is null or a handle from `ahd_x360_plug` that is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_x360_unplug(pad: *mut ahd_x360) {
    if pad.is_null() {
        return;
    }
    // SAFETY: the handle came from Box::into_raw in ahd_x360_plug.
    let pad = unsafe { Box::from_raw(pad) };
    let _ = catch_unwind(AssertUnwindSafe(move || {
        // The callback is not called for the unplug itself, nor after this returns.
        pad.pad.clear_on_output();
        drop(pad);
    }));
}

// ---- Microphone --------------------------------------------------------------------------------

#[repr(C)]
pub struct ahd_mic_options {
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub reserved: [u8; 3],
    pub buffer_ms: u32,
    pub product: *const c_char,
    pub serial: *const c_char,
}

#[repr(C)]
pub struct ahd_mic_status {
    pub struct_size: u32,
    pub queued: u32,
    pub capacity: u32,
    pub streaming: u8,
    pub connected: u8,
    pub muted: u8,
    pub reserved: u8,
    pub volume_db: f32,
}

/// The microphone behind an `ahd_mic*`.
pub struct ahd_mic {
    mic: Microphone,
    plugged: Plugged,
    busid: String,
    channels: usize,
}

/// # Safety
/// `options` is null or points at writable memory for an `ahd_mic_options`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_options_init(options: *mut ahd_mic_options) {
    let d = MicrophoneConfig::default();
    // SAFETY: the caller passes a valid pointer or null.
    if let Some(o) = unsafe { options.as_mut() } {
        *o = ahd_mic_options {
            struct_size: size_of::<ahd_mic_options>() as u32,
            sample_rate: d.sample_rate,
            channels: d.channels,
            reserved: [0; 3],
            buffer_ms: d.buffer.as_millis() as u32,
            product: ptr::null(),
            serial: ptr::null(),
        };
    }
}

/// A string option: `None` for null, an error message for invalid UTF-8.
///
/// # Safety
/// `s` is null or a NUL-terminated string.
unsafe fn opt_str<'a>(s: *const c_char, what: &str) -> Result<Option<&'a str>, String> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller guarantees a NUL-terminated string.
    unsafe { CStr::from_ptr(s) }.to_str().map(Some).map_err(|_| format!("{what} is not UTF-8"))
}

/// # Safety
/// `dock` is a live handle; `options` null or valid (strings null or NUL terminated); `out` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_plug(
    dock: *mut ahd_dock,
    options: *const ahd_mic_options,
    out: *mut *mut ahd_mic,
) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a live handle or null.
        let Some(dock) = (unsafe { dock.as_ref() }) else { return invalid("dock is NULL") };
        if out.is_null() {
            return invalid("out is NULL");
        }
        let mut config = MicrophoneConfig::default();
        // SAFETY: the caller passes a valid pointer or null.
        if let Some(o) = unsafe { options.as_ref() } {
            if (o.struct_size as usize) < size_of::<ahd_mic_options>() {
                return invalid("ahd_mic_options.struct_size is too small");
            }
            if o.sample_rate != 0 {
                config = config.sample_rate(o.sample_rate);
            }
            if o.channels != 0 {
                config = config.channels(o.channels);
            }
            if o.buffer_ms != 0 {
                config = config.buffer(Duration::from_millis(u64::from(o.buffer_ms)));
            }
            // SAFETY: forwarded from the caller.
            match unsafe { (opt_str(o.product, "product"), opt_str(o.serial, "serial")) } {
                (Ok(product), Ok(serial)) => {
                    if let Some(p) = product {
                        config = config.product(p);
                    }
                    if let Some(s) = serial {
                        config = config.serial(s);
                    }
                }
                (Err(e), _) | (_, Err(e)) => return invalid(&e),
            }
        }
        let channels = usize::from(config.channels);
        let mic = match Microphone::with_config(config) {
            Ok(m) => m,
            Err(e) => return fail(&e),
        };
        match dock.dock.plug(&mic) {
            Ok(plugged) => {
                let busid = plugged.busid();
                // SAFETY: checked non-null above.
                unsafe { *out = Box::into_raw(Box::new(ahd_mic { mic, plugged, busid, channels })) };
                AHD_OK
            }
            Err(e) => fail(&e),
        }
    })
}

/// # Safety
/// `mic` is a live handle; `samples` holds `frames` times the channel count values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_write(mic: *mut ahd_mic, samples: *const i16, frames: usize) -> i32 {
    guard(|| {
        // SAFETY: the caller passes a live handle or null.
        let Some(mic) = (unsafe { mic.as_ref() }) else { return invalid("mic is NULL") };
        if frames == 0 {
            return 0;
        }
        if samples.is_null() {
            return invalid("samples is NULL");
        }
        let Some(len) = frames.checked_mul(mic.channels) else { return invalid("too many frames") };
        // SAFETY: the caller guarantees `frames * channels` samples.
        let samples = unsafe { std::slice::from_raw_parts(samples, len) };
        mic.mic.write(samples).min(i32::MAX as usize) as i32
    })
}

/// # Safety
/// `mic` is a live handle and `out` valid with `struct_size` set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_get_status(mic: *const ahd_mic, out: *mut ahd_mic_status) -> i32 {
    guard(|| {
        // SAFETY: the caller passes valid pointers or null.
        let (Some(mic), Some(out)) = (unsafe { mic.as_ref() }, unsafe { out.as_mut() }) else {
            return invalid("mic or out is NULL");
        };
        if (out.struct_size as usize) < size_of::<ahd_mic_status>() {
            return invalid("ahd_mic_status.struct_size is too small");
        }
        let controls = mic.mic.controls();
        out.queued = mic.mic.queued() as u32;
        out.capacity = mic.mic.capacity() as u32;
        out.streaming = u8::from(mic.mic.is_streaming());
        out.connected = u8::from(mic.plugged.is_connected());
        out.muted = u8::from(controls.muted);
        out.reserved = 0;
        out.volume_db = controls.volume_db;
        AHD_OK
    })
}

/// # Safety
/// `mic` is a live handle; `buf` null or valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_busid(mic: *const ahd_mic, buf: *mut c_char, len: usize) -> usize {
    // SAFETY: the caller passes a live handle or null.
    match unsafe { mic.as_ref() } {
        // SAFETY: forwarded from the caller.
        Some(mic) => unsafe { copy_out(mic.busid.as_bytes(), buf, len) },
        None => 0,
    }
}

/// # Safety
/// `mic` is null or a handle from `ahd_mic_plug` that is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_mic_unplug(mic: *mut ahd_mic) {
    if !mic.is_null() {
        // SAFETY: the handle came from Box::into_raw in ahd_mic_plug.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(mic) })));
    }
}

const _: () = {
    assert!(size_of::<ahd_mic_status>() == 20);
};

// ---- Camera ------------------------------------------------------------------------------------

#[repr(C)]
pub struct ahd_camera_options {
    pub struct_size: u32,
    pub format: u32,
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub product: *const c_char,
    pub serial: *const c_char,
}

#[repr(C)]
pub struct ahd_camera_status {
    pub struct_size: u32,
    pub max_frame_bytes: u32,
    pub streaming: u8,
    pub connected: u8,
    pub reserved: [u8; 2],
}

const _: () = {
    assert!(size_of::<ahd_camera_status>() == 12);
    assert!(size_of::<ahd_camera_options>() == 16 + 2 * size_of::<*const c_char>());
};

pub struct ahd_camera {
    camera: Camera,
    plugged: Plugged,
    busid: String,
}

/// # Safety
/// `options` is null or writable for one `ahd_camera_options`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_options_init(options: *mut ahd_camera_options) {
    if !options.is_null() {
        let c = CameraConfig::default();
        let defaults = ahd_camera_options {
            struct_size: size_of::<ahd_camera_options>() as u32,
            format: 0,
            width: c.width,
            height: c.height,
            fps: c.fps,
            product: ptr::null(),
            serial: ptr::null(),
        };
        // SAFETY: the caller supplies writable memory, checked non-null.
        unsafe { options.write(defaults) };
    }
}

/// # Safety
/// `dock` is live, `options` null or valid (strings null or NUL terminated), `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_plug(
    dock: *mut ahd_dock,
    options: *const ahd_camera_options,
    out: *mut *mut ahd_camera,
) -> i32 {
    guard(|| {
        // SAFETY: the caller supplies a live handle or null.
        let Some(dock) = (unsafe { dock.as_ref() }) else { return invalid("dock is NULL") };
        if out.is_null() {
            return invalid("out is NULL");
        }
        let mut config = CameraConfig::default();
        // SAFETY: the caller supplies valid options or null.
        if let Some(o) = unsafe { options.as_ref() } {
            if (o.struct_size as usize) < size_of::<ahd_camera_options>() {
                return invalid("ahd_camera_options.struct_size is too small");
            }
            config.format = match o.format {
                0 => VideoFormat::Mjpeg,
                1 => VideoFormat::Nv12,
                2 => VideoFormat::Yuy2,
                _ => return invalid("unknown camera format"),
            };
            if o.width != 0 {
                config.width = o.width;
            }
            if o.height != 0 {
                config.height = o.height;
            }
            if o.fps != 0 {
                config.fps = o.fps;
            }
            // SAFETY: both strings are null or NUL terminated by the caller.
            match unsafe { (opt_str(o.product, "product"), opt_str(o.serial, "serial")) } {
                (Ok(product), Ok(serial)) => {
                    if let Some(name) = product {
                        config.product = name.into();
                    }
                    config.serial = serial.map(str::to_owned);
                }
                (Err(e), _) | (_, Err(e)) => return invalid(&e),
            }
        }
        let camera = match Camera::with_config(config) {
            Ok(c) => c,
            Err(e) => return fail(&e),
        };
        match dock.dock.plug(&camera) {
            Ok(plugged) => {
                let busid = plugged.busid();
                // SAFETY: the caller supplies a writable pointer, checked non-null above.
                unsafe { *out = Box::into_raw(Box::new(ahd_camera { camera, plugged, busid })) };
                AHD_OK
            }
            Err(e) => fail(&e),
        }
    })
}

/// # Safety
/// `camera` is live; `data` holds `bytes` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_write(camera: *mut ahd_camera, data: *const u8, bytes: usize) -> i32 {
    guard(|| {
        // SAFETY: the caller supplies a live handle or null.
        let Some(c) = (unsafe { camera.as_ref() }) else { return invalid("camera is NULL") };
        if data.is_null() || bytes == 0 || bytes > c.camera.config().max_frame_bytes() {
            return invalid("null, empty or oversized camera frame");
        }
        // SAFETY: the caller supplies `bytes` readable bytes; the length is bounded above.
        let frame = unsafe { std::slice::from_raw_parts(data, bytes) };
        c.camera.write(frame).map_or_else(|e| fail(&e), |()| AHD_OK)
    })
}

/// # Safety
/// `camera` is a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_clear(camera: *mut ahd_camera) -> i32 {
    guard(|| {
        // SAFETY: the caller supplies a live handle or null.
        let Some(c) = (unsafe { camera.as_ref() }) else { return invalid("camera is NULL") };
        c.camera.clear();
        AHD_OK
    })
}

/// # Safety
/// `camera` is live and `out` valid with `struct_size` set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_get_status(camera: *const ahd_camera, out: *mut ahd_camera_status) -> i32 {
    guard(|| {
        // SAFETY: the caller supplies valid pointers or null.
        let (Some(c), Some(out)) = (unsafe { camera.as_ref() }, unsafe { out.as_mut() }) else {
            return invalid("camera or out is NULL");
        };
        if (out.struct_size as usize) < size_of::<ahd_camera_status>() {
            return invalid("ahd_camera_status.struct_size is too small");
        }
        out.max_frame_bytes = c.camera.config().max_frame_bytes() as u32;
        out.streaming = u8::from(c.camera.is_streaming());
        out.connected = u8::from(c.plugged.is_connected());
        out.reserved = [0; 2];
        AHD_OK
    })
}

/// # Safety
/// `camera` is live; `buf` null or writable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_busid(camera: *const ahd_camera, buf: *mut c_char, len: usize) -> usize {
    // SAFETY: the caller supplies a live handle or null.
    match unsafe { camera.as_ref() } {
        // SAFETY: forwarded from the caller.
        Some(c) => unsafe { copy_out(c.busid.as_bytes(), buf, len) },
        None => 0,
    }
}

/// # Safety
/// `camera` is null or a handle from `ahd_camera_plug` not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ahd_camera_unplug(camera: *mut ahd_camera) {
    if !camera.is_null() {
        // SAFETY: the handle came from Box::into_raw in ahd_camera_plug.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(camera) })));
    }
}
