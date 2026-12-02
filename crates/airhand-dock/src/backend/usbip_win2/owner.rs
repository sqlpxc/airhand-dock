//! Which process owns the other end of a loopback TCP connection.
//!
//! usbip-win2 opens its connection from a kernel work item, which runs in the System process
//! (PID 4); no user-mode program can own a socket there. Admitting only connections owned by
//! PID 4 keeps local programs from importing (and reading) the devices this process serves.

use std::net::{SocketAddr, SocketAddrV4, TcpStream};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;

/// PID of the System process.
pub(crate) const SYSTEM_PID: u32 = 4;

/// Whether the client end of `stream` (accepted by this process) belongs to the kernel.
pub(crate) fn is_kernel_peer(stream: &TcpStream) -> bool {
    match (stream.peer_addr(), stream.local_addr()) {
        (Ok(peer), Ok(local)) => owner_of(peer, local) == Some(SYSTEM_PID),
        _ => false,
    }
}

/// PID owning the established IPv4 connection whose local end is `client` and remote end `server`.
pub(crate) fn owner_of(client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let (SocketAddr::V4(client), SocketAddr::V4(server)) = (client, server) else {
        return None;
    };
    // The table holds addresses as in_addr (network order in memory) and ports in network order
    // in the low 16 bits.
    let addr = |a: &SocketAddrV4| u32::from_ne_bytes(a.ip().octets());
    let port = |a: &SocketAddrV4| u32::from(a.port().to_be());
    let want = (addr(&client), port(&client), addr(&server), port(&server));

    // Connections come and go while the table is read: a miss is retried a couple of times.
    for _ in 0..3 {
        let found = read_table().into_iter().flatten().find_map(|r| {
            let key = (r.dwLocalAddr, r.dwLocalPort & 0xFFFF, r.dwRemoteAddr, r.dwRemotePort & 0xFFFF);
            (r.dwState == MIB_TCP_STATE_ESTAB as u32 && key == want).then_some(r.dwOwningPid)
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

fn read_table() -> Option<Vec<MIB_TCPROW_OWNER_PID>> {
    // MIB_TCPTABLE_OWNER_PID: DWORD dwNumEntries, then the rows (six DWORDs each).
    const ROW_WORDS: usize = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
    let mut size = 0u32;
    let mut buf: Vec<u32> = Vec::new();
    for _ in 0..8 {
        // SAFETY: `buf` holds at least `size` bytes.
        let err = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        match err {
            NO_ERROR => {
                let count = *buf.first()? as usize;
                return Some(
                    buf.get(1..)?
                        .chunks_exact(ROW_WORDS)
                        .take(count)
                        .map(|w| MIB_TCPROW_OWNER_PID {
                            dwState: w[0],
                            dwLocalAddr: w[1],
                            dwLocalPort: w[2],
                            dwRemoteAddr: w[3],
                            dwRemotePort: w[4],
                            dwOwningPid: w[5],
                        })
                        .collect(),
                );
            }
            ERROR_INSUFFICIENT_BUFFER => {
                // Room for connections opened between this call and the next.
                size += 64 * size_of::<MIB_TCPROW_OWNER_PID>() as u32;
                buf = vec![0u32; (size as usize).div_ceil(4)];
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn finds_the_owner_of_a_loopback_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let owner = owner_of(accepted.peer_addr().unwrap(), accepted.local_addr().unwrap());
        assert_eq!(owner, Some(std::process::id()));
        assert!(!is_kernel_peer(&accepted));
        drop(client);
    }
}
