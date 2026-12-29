//! Keep the application alive across replacement of the Tailscale interface.
//! Linux binds sockets to an interface index. The same name on a new index
//! requires a new socket, even when the tailnet IPv4 address stays the same.

use axum::Router;
use socket2::{Domain, Socket, Type};
use std::{io, net::SocketAddr, time::Duration};
use tokio::{net::TcpListener, time::sleep};

const POLL: Duration = Duration::from_secs(3);
#[cfg(target_os = "linux")]
const DEVICE: &[u8] = b"tailscale0";

/// The shared address range used by Tailscale, 100.64.0.0/10.
pub fn is_tailnet(ip: std::net::Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64..=127, _, _])
}

pub struct Listener {
    socket: Socket,
    addr: SocketAddr,
    backlog: i32,
}

impl Listener {
    pub fn bind(addr: SocketAddr, backlog: i32) -> io::Result<Self> {
        if !matches!(addr, SocketAddr::V4(v) if is_tailnet(*v.ip()) && v.port() != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a tailnet IPv4 address and nonzero port",
            ));
        }
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        bind_device(&socket)?;
        socket.bind(&addr.into())?;
        socket.listen(backlog)?;
        Ok(Self {
            socket,
            addr,
            backlog,
        })
    }

    pub async fn serve(mut self, router: Router) -> io::Result<()> {
        let (addr, backlog) = (self.addr, self.backlog);
        loop {
            let listener = TcpListener::from_std(self.socket.try_clone()?.into())?;
            tokio::select! {
                result = axum::serve(listener, router.clone().into_make_service_with_connect_info::<SocketAddr>()) => return result,
                () = wait_for_replacement(&self.socket) => {}
            }
            // Drop both descriptors before trying the same address. Keep the
            // queue, device leases and application tasks outside this loop.
            drop(self);
            eprintln!("tailnet interface changed, reopening {addr}");
            let mut attempts = 0u32;
            self = loop {
                match Self::bind(addr, backlog) {
                    Ok(bound) => break bound,
                    Err(error) => {
                        if attempts.is_multiple_of(20) {
                            eprintln!("waiting for the tailnet listener at {addr}: {error}");
                        }
                        attempts = attempts.saturating_add(1);
                        sleep(POLL).await;
                    }
                }
            };
            eprintln!("tailnet listener restored at {addr}");
        }
    }
}

#[cfg(target_os = "linux")]
fn bind_device(socket: &Socket) -> io::Result<()> {
    socket.bind_device(Some(DEVICE))
}

#[cfg(not(target_os = "linux"))]
fn bind_device(_: &Socket) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "tailnet services require Linux",
    ))
}

#[cfg(target_os = "linux")]
async fn wait_for_replacement(socket: &Socket) {
    loop {
        sleep(POLL).await;
        if !matches!(socket.device(), Ok(Some(name)) if name == DEVICE) {
            return;
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn wait_for_replacement(_: &Socket) {
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_other_networks_and_ephemeral_ports() {
        for addr in [
            "127.0.0.1:8000",
            "0.0.0.0:8000",
            "100.63.255.255:8000",
            "100.128.0.0:8000",
            "[::1]:8000",
            "100.80.0.1:0",
        ] {
            assert!(
                matches!(Listener::bind(addr.parse().unwrap(),1), Err(e) if e.kind()==io::ErrorKind::InvalidInput)
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn no_unbound_fallback() {
        assert!(
            matches!(Listener::bind("100.64.0.1:8000".parse().unwrap(),1), Err(e) if e.kind()==io::ErrorKind::Unsupported)
        );
    }
}
