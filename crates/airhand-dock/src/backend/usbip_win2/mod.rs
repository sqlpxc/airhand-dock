//! Windows: devices are served on loopback and attached by usbip-win2's kernel driver.
//!
//! Plugging a device exports it on the in-process USB/IP server, then asks the driver to attach
//! `127.0.0.1:<port>/<busid>`; the driver connects back, imports the device and plugs it into its
//! virtual host controller, where Windows enumerates it like real hardware.

// Platform-independent so its tests run everywhere.
#[cfg(any(windows, test))]
pub(crate) mod layout;
#[cfg(windows)]
mod owner;
#[cfg(windows)]
mod usbip_exe;
#[cfg(windows)]
mod vhci;

#[cfg(windows)]
pub(crate) use imp::{UsbipWin2, probe};

#[cfg(windows)]
mod imp {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::layout::Location;
    use super::vhci::Vhci;
    use super::{owner, usbip_exe};
    use crate::backend::{Attached, Backend, BackendKind, BackendStatus};
    use crate::dock::DockOptions;
    use crate::error::{Error, ErrorKind, Result};
    use crate::usb::AnyDevice;
    use crate::usbip::DeviceId;
    use crate::usbip::link::StartFrame;
    use crate::usbip::server::{Admission, Server};

    const HOST: &str = "127.0.0.1";
    /// The loopback ports the server tries first. A fixed range lets a later process recognize
    /// (and clean up) imports left behind by one that crashed. Outside the dynamic port range and
    /// clear of the standard USB/IP port 3240.
    const PORTS: std::ops::Range<u16> = 47240..47256;
    /// How long PnP may take to remove a plugged-out device before its port is reused.
    const DETACH_SETTLE: Duration = Duration::from_secs(2);

    enum Driver {
        Ioctl(Arc<Vhci>),
        /// Unknown IOCTL layout: drive `usbip.exe` instead.
        Exe(PathBuf),
    }

    pub(crate) struct UsbipWin2 {
        driver: Driver,
        server: Server,
        refusals: Arc<AtomicU64>,
        low_latency: bool,
        attach_timeout: Duration,
    }

    /// Side-effect-free availability check.
    pub(crate) fn probe() -> BackendStatus {
        let kind = BackendKind::UsbipWin2;
        match Vhci::open() {
            Ok(vhci) => BackendStatus::available(kind, format!("usbip-win2 ({} request layout)", vhci.layout_name())),
            Err(e) if e.kind() == ErrorKind::DriverIncompatible => match usbip_exe::find() {
                Some(exe) => BackendStatus::available(kind, format!("usbip-win2 through {}", exe.display())),
                None => BackendStatus::unavailable(kind, e.kind(), format!("{e}, and usbip.exe was not found")),
            },
            Err(e) => BackendStatus::unavailable(kind, e.kind(), e.to_string()),
        }
    }

    impl UsbipWin2 {
        pub(crate) fn new(options: &DockOptions) -> Result<Self> {
            let driver = match Vhci::open() {
                Ok(vhci) => Driver::Ioctl(Arc::new(vhci)),
                Err(e) if e.kind() == ErrorKind::DriverIncompatible => match usbip_exe::find() {
                    Some(exe) => {
                        log::warn!("{e}; falling back to {}", exe.display());
                        Driver::Exe(exe)
                    }
                    None => return Err(e),
                },
                Err(e) => return Err(e),
            };

            let refusals = Arc::new(AtomicU64::new(0));
            let admission = if options.restrict_importers {
                let refusals = refusals.clone();
                Admission::Only(Box::new(move |stream| {
                    let ok = owner::is_kernel_peer(stream);
                    if !ok {
                        refusals.fetch_add(1, Ordering::Relaxed);
                    }
                    ok
                }))
            } else {
                Admission::Any
            };
            // Re-attach attempts the driver keeps for an earlier server on this port reach us with a
            // bus id we do not export; cancel them by their exact location.
            let on_unknown = match &driver {
                Driver::Ioctl(vhci) => {
                    let vhci = vhci.clone();
                    Some(Box::new(move |busid: &str, server: SocketAddr| {
                        let n = vhci.stop_attempts(&location(server.port(), busid));
                        log::debug!("cancelled {n} stale re-attach attempt(s) for {busid}");
                    }) as Box<dyn Fn(&str, SocketAddr) + Send + Sync>)
                }
                Driver::Exe(_) => None,
            };
            let addrs: Vec<SocketAddr> = match options.listen {
                Some(addr) => vec![addr],
                None => PORTS.chain([0]).map(|p| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, p))).collect(),
            };
            let server = Server::bind(&addrs, admission, on_unknown)
                .map_err(|e| Error::io("cannot start the loopback USB/IP server", e))?;

            let backend = Self {
                driver,
                server,
                refusals,
                low_latency: options.low_latency,
                attach_timeout: options.attach_timeout,
            };
            backend.server.set_start_frame(backend.start_frame());
            backend.sweep();
            Ok(backend)
        }

        fn port(&self) -> u16 {
            self.server.local_addr().port()
        }

        /// The start frames isochronous replies need for the installed release (see [`StartFrame`]):
        /// the server's, so every device served to this driver uses it.
        fn start_frame(&self) -> StartFrame {
            match &self.driver {
                Driver::Ioctl(vhci) if vhci.bus_time_is_interrupt_time() => StartFrame::InterruptTime,
                _ => StartFrame::Zero,
            }
        }

        /// Plugs out devices a crashed process left attached to a server in our port range that is
        /// gone now. Servers that still answer belong to another live process and are left alone.
        fn sweep(&self) {
            let Driver::Ioctl(vhci) = &self.driver else { return };
            let Ok(rows) = vhci.imported() else { return };
            for (port, loc) in rows {
                let Ok(service) = loc.service.parse::<u16>() else { continue };
                if loc.host != HOST
                    || !PORTS.contains(&service)
                    || service == self.port()
                    || DeviceId::parse(loc.busid.as_bytes()).is_none()
                {
                    continue;
                }
                let server = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, service));
                if TcpStream::connect_timeout(&server, Duration::from_millis(200)).is_ok() {
                    continue;
                }
                log::info!("plugging out stale device {}:{}/{} on port {port}", loc.host, loc.service, loc.busid);
                if let Err(e) = vhci.detach(port) {
                    log::warn!("{e}");
                }
                vhci.stop_attempts(&loc);
            }
        }
    }

    fn location(port: u16, busid: &str) -> Location {
        Location { host: HOST.into(), service: port.to_string(), busid: busid.into() }
    }

    impl Backend for UsbipWin2 {
        fn kind(&self) -> BackendKind {
            BackendKind::UsbipWin2
        }

        fn attach(&self, id: DeviceId, device: &AnyDevice) -> Result<Attached> {
            let loc = location(self.port(), &id.to_string());
            self.server.export(id, device.clone());
            let refused = self.refusals.load(Ordering::Relaxed);
            let result = match &self.driver {
                Driver::Ioctl(vhci) => vhci.attach(&loc, self.low_latency, self.attach_timeout),
                Driver::Exe(exe) => usbip_exe::attach(exe, &loc, self.attach_timeout),
            };
            match result {
                Ok(port) => {
                    // The first attach may have told the family's releases apart. Streams start
                    // well after enumeration, so this is in time for the first isochronous reply.
                    self.server.set_start_frame(self.start_frame());
                    Ok(Attached { port: Some(port as u32), address: Some(self.server.local_addr()) })
                }
                Err(e) => {
                    self.server.unexport(id, device);
                    device.0.link.kick();
                    if self.refusals.load(Ordering::Relaxed) != refused {
                        return Err(Error::new(
                            ErrorKind::AttachFailed,
                            format!(
                                "{e} (the import was refused because the connection did not come from \
                                 the kernel; set DockOptions::restrict_importers to false to allow it)"
                            ),
                        ));
                    }
                    Err(e)
                }
            }
        }

        fn detach(&self, id: DeviceId, device: &AnyDevice, attached: &Attached) {
            let loc = location(self.port(), &id.to_string());
            match &self.driver {
                Driver::Ioctl(vhci) => {
                    // Find the device by its location: the port a reconnect put it on may differ,
                    // and a port number alone may name another program's device by now.
                    let port = match vhci.imported() {
                        Ok(rows) => rows.into_iter().find(|(_, l)| *l == loc).map(|(p, _)| p),
                        Err(_) => attached.port.map(|p| p as i32),
                    };
                    if let Some(port) = port {
                        if let Err(e) = vhci.detach(port) {
                            log::warn!("{e}");
                        }
                        // PnP removes the device asynchronously; let it finish before the slot is reused.
                        let deadline = Instant::now() + DETACH_SETTLE;
                        while Instant::now() < deadline
                            && vhci.imported().is_ok_and(|rows| rows.iter().any(|(_, l)| *l == loc))
                        {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    vhci.stop_attempts(&loc);
                }
                Driver::Exe(exe) => {
                    if let Some(port) = attached.port {
                        if let Err(e) = usbip_exe::detach(exe, port as i32, self.attach_timeout) {
                            log::warn!("{e}");
                        }
                    }
                }
            }
            self.server.unexport(id, device);
            device.0.link.kick();
        }
    }
}
