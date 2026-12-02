//! Export only: devices are offered on a USB/IP server and attached by whoever connects, e.g.
//! `sudo usbip attach -r <host> -b <busid>` on Linux, or usbip-win2 on another machine.

use std::net::{Ipv4Addr, SocketAddr};

use crate::backend::{Attached, Backend, BackendKind};
use crate::dock::DockOptions;
use crate::error::{Error, Result};
use crate::usb::AnyDevice;
use crate::usbip::DeviceId;
use crate::usbip::server::{Admission, Server};

/// The standard USB/IP port.
pub(crate) const DEFAULT_PORT: u16 = 3240;

pub(crate) struct Export {
    server: Server,
}

impl Export {
    pub(crate) fn new(options: &DockOptions) -> Result<Self> {
        let addr = options.listen.unwrap_or(SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)));
        let server = Server::bind(&[addr], Admission::Any, None)
            .map_err(|e| Error::io(format!("cannot listen on {addr}"), e))?;
        log::info!("exporting devices on {}", server.local_addr());
        Ok(Self { server })
    }
}

impl Backend for Export {
    fn kind(&self) -> BackendKind {
        BackendKind::Export
    }

    fn attach(&self, id: DeviceId, device: &AnyDevice) -> Result<Attached> {
        self.server.export(id, device.clone());
        Ok(Attached { port: None, address: Some(self.server.local_addr()) })
    }

    fn detach(&self, id: DeviceId, device: &AnyDevice, _attached: &Attached) {
        self.server.unexport(id, device);
        device.0.link.kick();
    }
}
