//! Client of usbip-win2's virtual host controller (`usbip2_ude`): attach, detach, list, and cancel
//! re-attach attempts through its device interface IOCTLs. See [`layout`](super::layout) for how
//! the request layout of the installed release is found.

use std::ffi::c_void;
use std::io;
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
    CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_DEVICE_NOT_CONNECTED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_INVALID_USER_BUFFER, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::core::GUID;

use super::layout::{self, FAMILIES, Family, Layout, Location, PLUGIN_PORT_AT, PLUGOUT_SIZE, SIZE_FIELD};
use crate::error::{Error, ErrorKind, Result};

/// `GUID_DEVINTERFACE_USBIP_VHCI` (named `GUID_DEVINTERFACE_USB_HOST_CONTROLLER` before 0.9.8.1).
const INTERFACE: GUID = GUID::from_u128(0xB4030C06_DC5F_4FCC_87EB_E5515A0935C0);

/// `CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_READ_DATA | FILE_WRITE_DATA)`.
const fn ctl_code(function: u32) -> u32 {
    (0x22 << 16) | (0x3 << 14) | (function << 2)
}
const PLUGIN_HARDWARE: u32 = ctl_code(0x800);
const PLUGOUT_HARDWARE: u32 = ctl_code(0x801);
const GET_IMPORTED_DEVICES: u32 = ctl_code(0x802);
const STOP_ATTACH_ATTEMPTS: u32 = ctl_code(0x805);
/// One attempt, no background retries when it fails (0.9.7.5+; `plugin_hardware_internal` in
/// 0.9.7.5 had the same meaning).
const PLUGIN_HARDWARE_ONCE: u32 = ctl_code(0x806);

/// The host controller has at most 255 ports; room for all of them keeps the device list from
/// failing for lack of space (which would look like a layout mismatch).
const MAX_ROWS: usize = 256;
/// Quick requests (list, detach, stop) never take long; a hung one must not hang the caller.
const QUICK_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors the driver gives for a request whose size is not its own `sizeof`.
fn is_size_mismatch(code: u32) -> bool {
    code == ERROR_INVALID_USER_BUFFER || code == ERROR_INSUFFICIENT_BUFFER
}

#[derive(Debug)]
pub(crate) enum IoctlError {
    Os(u32),
    TimedOut,
}

impl IoctlError {
    fn code(&self) -> Option<u32> {
        match self {
            Self::Os(c) => Some(*c),
            Self::TimedOut => None,
        }
    }

    fn into_error(self, what: &str) -> Error {
        match self {
            Self::Os(code) => {
                Error::io(what.to_owned(), io::Error::from_raw_os_error(code as i32)).with_kind(ErrorKind::AttachFailed)
            }
            Self::TimedOut => Error::new(ErrorKind::Timeout, format!("{what}: timed out")),
        }
    }
}

/// Path of the host controller's device interface, `None` when usbip-win2 is not installed.
pub(crate) fn interface_path() -> Option<Vec<u16>> {
    loop {
        let mut len = 0u32;
        // SAFETY: plain out-parameter call.
        let cr = unsafe {
            CM_Get_Device_Interface_List_SizeW(&mut len, &INTERFACE, null(), CM_GET_DEVICE_INTERFACE_LIST_PRESENT)
        };
        if cr != CR_SUCCESS || len <= 1 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: `buf` holds `len` UTF-16 units, as the call is told.
        let cr = unsafe {
            CM_Get_Device_Interface_ListW(
                &INTERFACE,
                null(),
                buf.as_mut_ptr(),
                len,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        match cr {
            CR_SUCCESS => {
                // A multi-string: the first path, NUL terminated.
                let end = buf.iter().position(|&c| c == 0)?;
                if end == 0 {
                    return None;
                }
                buf.truncate(end + 1);
                return Some(buf);
            }
            // An interface arrived between the two calls.
            CR_BUFFER_SMALL => continue,
            _ => return None,
        }
    }
}

/// An open handle to the host controller, with its request layout.
pub(crate) struct Vhci {
    handle: HANDLE,
    family: Family,
    /// Index into `family.layouts` of the attach layout known to work.
    plugin: AtomicUsize,
    /// Same for `stop_attach_attempts`.
    stop: AtomicUsize,
    /// `PLUGIN_HARDWARE_ONCE` exists (0.9.7.5+).
    once: AtomicBool,
    /// `STOP_ATTACH_ATTEMPTS` exists (0.9.7.5+).
    can_stop: AtomicBool,
}

// SAFETY: the handle is a kernel object handle; every use goes through thread-safe system calls.
unsafe impl Send for Vhci {}
// SAFETY: as above, `&Vhci` only issues independent overlapped IOCTLs.
unsafe impl Sync for Vhci {}

impl Drop for Vhci {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `open` and is closed once.
        unsafe { CloseHandle(self.handle) };
    }
}

impl Vhci {
    /// Opens the host controller and finds its request layout.
    pub(crate) fn open() -> Result<Self> {
        let path = interface_path().ok_or_else(|| {
            Error::new(
                ErrorKind::BackendUnavailable,
                "usbip-win2 is not installed (its virtual host controller was not found); \
                 install it from https://github.com/vadimgrn/usbip-win2/releases",
            )
        })?;
        // SAFETY: `path` is NUL terminated; the other arguments are plain values.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(Error::io("cannot open usbip-win2's host controller", io::Error::last_os_error())
                .with_kind(ErrorKind::BackendUnavailable));
        }
        let mut vhci = Self {
            handle,
            family: FAMILIES[0],
            plugin: AtomicUsize::new(0),
            stop: AtomicUsize::new(0),
            once: AtomicBool::new(true),
            can_stop: AtomicBool::new(true),
        };
        for family in FAMILIES {
            vhci.family = family;
            if vhci.list().is_ok() {
                log::debug!("usbip-win2 speaks the {} request layout", vhci.layout_name());
                return Ok(vhci);
            }
        }
        Err(Error::new(
            ErrorKind::DriverIncompatible,
            "the installed usbip-win2 uses a request layout this build does not know",
        ))
    }

    /// Releases whose layout the driver accepted (a family until an attach narrowed it down).
    pub(crate) fn layout_name(&self) -> String {
        let layouts = self.family.layouts;
        if layouts.len() == 1 || self.plugin.load(Ordering::Relaxed) != 0 {
            return layouts[self.plugin.load(Ordering::Relaxed)].name.to_owned();
        }
        layouts.iter().map(|l| l.name).collect::<Vec<_>>().join(" or ")
    }

    /// Whether the driver's companion filter answers class drivers' `QueryBusTime` with the
    /// interrupt time in milliseconds, which only 0.9.8.1 does (the others count calls from 0; see
    /// `StartFrame` in the link). Until an attach has narrowed the family down, its first release
    /// is assumed.
    pub(crate) fn bus_time_is_interrupt_time(&self) -> bool {
        self.family.layouts[self.plugin.load(Ordering::Relaxed)] == layout::V0_9_8_1
    }

    /// The imported devices: (port, location).
    pub(crate) fn imported(&self) -> Result<Vec<(i32, Location)>> {
        self.list().map_err(|e| e.into_error("listing usbip-win2's devices"))
    }

    fn list(&self) -> std::result::Result<Vec<(i32, Location)>, IoctlError> {
        let mut buf = vec![0u8; SIZE_FIELD + MAX_ROWS * self.family.row_size];
        buf[..4].copy_from_slice(&(self.family.list_size() as u32).to_le_bytes());
        let n = self.ioctl(GET_IMPORTED_DEVICES, &mut buf, SIZE_FIELD, QUICK_TIMEOUT)?;
        if n < SIZE_FIELD || (n - SIZE_FIELD) % self.family.row_size != 0 {
            return Err(IoctlError::Os(ERROR_INVALID_USER_BUFFER));
        }
        Ok(layout::parse_rows(&self.family, &buf[..n]))
    }

    /// Attaches the device exported at `location`. Blocks until the driver has connected, imported
    /// it and plugged it in; returns the hub port.
    pub(crate) fn attach(&self, location: &Location, low_latency: bool, timeout: Duration) -> Result<i32> {
        let layouts = self.family.layouts;
        let mut index = self.plugin.load(Ordering::Relaxed);
        loop {
            let layout: &Layout = &layouts[index];
            let mut buf = layout::plugin_request(layout, location, low_latency);
            let code = if self.once.load(Ordering::Relaxed) { PLUGIN_HARDWARE_ONCE } else { PLUGIN_HARDWARE };
            let len = buf.len();
            match self.ioctl(code, &mut buf, len, timeout) {
                Ok(n) if n >= PLUGIN_PORT_AT + 4 => {
                    self.plugin.store(index, Ordering::Relaxed);
                    let port = i32::from_le_bytes(buf[PLUGIN_PORT_AT..PLUGIN_PORT_AT + 4].try_into().unwrap());
                    if port <= 0 {
                        return Err(Error::new(ErrorKind::AttachFailed, format!("usbip-win2 returned port {port}")));
                    }
                    return Ok(port);
                }
                Ok(n) => {
                    return Err(Error::new(ErrorKind::AttachFailed, format!("usbip-win2 returned {n} bytes")));
                }
                Err(IoctlError::Os(ERROR_INVALID_FUNCTION)) if code == PLUGIN_HARDWARE_ONCE => {
                    // Before 0.9.7.5: plain attach, which has no retry loop in those releases either.
                    self.once.store(false, Ordering::Relaxed);
                    self.can_stop.store(false, Ordering::Relaxed);
                }
                Err(e) if e.code().is_some_and(is_size_mismatch) && index + 1 < layouts.len() => index += 1,
                Err(e) => return Err(e.into_error("usbip-win2 could not attach the device")),
            }
        }
    }

    /// Plugs out the device on `port`. A port that is already empty is not an error.
    pub(crate) fn detach(&self, port: i32) -> Result<()> {
        let mut buf = [0u8; PLUGOUT_SIZE];
        buf[..4].copy_from_slice(&(PLUGOUT_SIZE as u32).to_le_bytes());
        buf[4..].copy_from_slice(&port.to_le_bytes());
        match self.ioctl(PLUGOUT_HARDWARE, &mut buf, PLUGOUT_SIZE, QUICK_TIMEOUT) {
            Ok(_) => Ok(()),
            Err(IoctlError::Os(ERROR_DEVICE_NOT_CONNECTED | ERROR_INVALID_PARAMETER)) => Ok(()),
            Err(e) => Err(e.into_error("usbip-win2 could not detach the device")),
        }
    }

    /// Cancels the driver's background re-attach attempts for exactly `location` (it starts them
    /// when a connection drops without a plug-out). Returns how many were cancelled.
    pub(crate) fn stop_attempts(&self, location: &Location) -> usize {
        if !self.can_stop.load(Ordering::Relaxed) {
            return 0;
        }
        let layouts = self.family.layouts;
        let mut index = self.stop.load(Ordering::Relaxed);
        loop {
            let layout = &layouts[index];
            let mut buf = layout::stop_request(layout, location);
            let len = buf.len();
            match self.ioctl(STOP_ATTACH_ATTEMPTS, &mut buf, len, QUICK_TIMEOUT) {
                Ok(_) => {
                    self.stop.store(index, Ordering::Relaxed);
                    // `count` sits right after `size` in the newest layout, after the location before.
                    let at = if layout.stop_location == SIZE_FIELD + 4 { SIZE_FIELD } else { layout.stop_size - 4 };
                    return i32::from_le_bytes(buf[at..at + 4].try_into().unwrap()).max(0) as usize;
                }
                Err(IoctlError::Os(ERROR_INVALID_FUNCTION)) => {
                    self.can_stop.store(false, Ordering::Relaxed);
                    return 0;
                }
                Err(e) if e.code().is_some_and(is_size_mismatch) && index + 1 < layouts.len() => index += 1,
                Err(e) => {
                    log::debug!("STOP_ATTACH_ATTEMPTS failed: {e:?}");
                    return 0;
                }
            }
        }
    }

    /// Issues an IOCTL with `buf` as input (`input_len` bytes) and output (all of it); returns the
    /// bytes the driver wrote. The buffer the kernel uses is owned here, so a request that does
    /// not finish even after being cancelled can be abandoned safely.
    fn ioctl(
        &self,
        code: u32,
        buf: &mut [u8],
        input_len: usize,
        timeout: Duration,
    ) -> std::result::Result<usize, IoctlError> {
        struct Pending {
            overlapped: OVERLAPPED,
            buf: Vec<u8>,
        }
        // SAFETY: OVERLAPPED is plain data; all zero is its documented initial state.
        let mut pending = Box::new(Pending { overlapped: unsafe { zeroed() }, buf: buf.to_vec() });
        // SAFETY: manual-reset, initially unsignalled, unnamed event.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            // SAFETY: reads the calling thread's last error.
            return Err(IoctlError::Os(unsafe { GetLastError() }));
        }
        pending.overlapped.hEvent = event;
        let len = pending.buf.len() as u32;
        let data = pending.buf.as_mut_ptr().cast::<c_void>();
        // SAFETY: `pending` (buffer and OVERLAPPED) stays alive until the request completes, or is
        // leaked below if it never does.
        let ok = unsafe {
            DeviceIoControl(self.handle, code, data, input_len as u32, data, len, null_mut(), &mut pending.overlapped)
        };
        // SAFETY: reads the calling thread's last error.
        if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            // SAFETY: reads the calling thread's last error, then closes our event.
            let code = unsafe { GetLastError() };
            // SAFETY: the event was created above and is not used again.
            unsafe { CloseHandle(event) };
            return Err(IoctlError::Os(code));
        }

        let wait = |ms: u32| -> bool {
            // SAFETY: waiting on our own event.
            unsafe { WaitForSingleObject(event, ms) == WAIT_OBJECT_0 }
        };
        let mut timed_out = false;
        if !wait(timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32) {
            timed_out = true;
            // SAFETY: cancels only this request.
            unsafe { CancelIoEx(self.handle, &pending.overlapped) };
            if !wait(QUICK_TIMEOUT.as_millis() as u32) {
                log::warn!("usbip-win2 request {code:#x} ignored cancellation; abandoning it");
                // The kernel may still write the buffer and signal the event: keep both alive.
                Box::leak(pending);
                return Err(IoctlError::TimedOut);
            }
        }
        let mut n = 0u32;
        // SAFETY: the request has completed; this only reads its result.
        let ok = unsafe { GetOverlappedResult(self.handle, &pending.overlapped, &mut n, 0) };
        // SAFETY: reads the calling thread's last error.
        let err = unsafe { GetLastError() };
        // SAFETY: the request is complete; the event is not used again.
        unsafe { CloseHandle(event) };
        if ok == 0 {
            return Err(if timed_out && err == ERROR_OPERATION_ABORTED {
                IoctlError::TimedOut
            } else {
                IoctlError::Os(err)
            });
        }
        let n = (n as usize).min(buf.len());
        buf[..n].copy_from_slice(&pending.buf[..n]);
        Ok(n)
    }
}
