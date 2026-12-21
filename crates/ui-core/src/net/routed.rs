//! `RoutedConnector`: TCP connections pinned to one network adapter.
//!
//! Windows uses the weak host model: binding a source IP alone does NOT stop the
//! packet leaving through the lowest-metric adapter. Every socket therefore gets
//! both `bind(local_ip)` and `IP_UNICAST_IF` / `IPV6_UNICAST_IF` (interface index)
//! before `connect()`. (Linux: `SO_BINDTODEVICE`; macOS: `IP_BOUND_IF`.)

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinSet;

/// Where a connection must leave the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// Human label for logs/UI ("Wi-Fi", "USB tether 2").
    pub label: String,
    /// Interface index used for `IP_UNICAST_IF`. 0 = do not pin (tests over loopback).
    pub if_index: u32,
    pub local_v4: Option<Ipv4Addr>,
    pub local_v6: Option<Ipv6Addr>,
}

impl Route {
    /// A route that only binds a local IPv4 address (used for loopback tests: 127.0.0.x).
    pub fn bind_only(label: impl Into<String>, ip: Ipv4Addr) -> Self {
        Self { label: label.into(), if_index: 0, local_v4: Some(ip), local_v6: None }
    }

    /// The OS default route (no binding at all).
    pub fn system_default() -> Self {
        Self { label: "System default".into(), if_index: 0, local_v4: None, local_v6: None }
    }

    /// Build a pinned route from a discovered adapter (first usable v4 / global v6 address).
    pub fn from_adapter(a: &ui_ipc::AdapterInfo) -> Self {
        let local_v4 = a
            .ipv4
            .iter()
            .filter_map(|s| s.parse::<Ipv4Addr>().ok())
            .find(|ip| !ip.is_loopback() && !ip.is_link_local());
        let local_v6 = a
            .ipv6
            .iter()
            .filter_map(|s| s.parse::<Ipv6Addr>().ok())
            .find(|ip| !ip.is_loopback() && !ip.is_unicast_link_local() && (ip.segments()[0] & 0xfe00) != 0xfc00);
        Self { label: a.friendly_name.clone(), if_index: a.if_index, local_v4, local_v6 }
    }

    fn unbound(&self) -> bool {
        self.local_v4.is_none() && self.local_v6.is_none()
    }

    fn supports(&self, addr: &SocketAddr) -> bool {
        self.unbound()
            || match addr {
                SocketAddr::V4(_) => self.local_v4.is_some(),
                SocketAddr::V6(_) => self.local_v6.is_some(),
            }
    }
}

/// Delay between Happy Eyeballs attempts (RFC 8305 recommends 250 ms).
const ATTEMPT_STAGGER: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve `host` and connect over `route`, racing addresses Happy-Eyeballs style.
pub async fn connect(route: &Route, host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    connect_addrs(route, &addrs).await
}

/// Connect to one of `addrs` over `route`.
pub async fn connect_addrs(route: &Route, addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let ordered = interleave(addrs.iter().copied().filter(|a| route.supports(a)).collect());
    if ordered.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("route '{}' has no address family matching {addrs:?}", route.label),
        ));
    }

    let mut set = JoinSet::new();
    let mut last_err = None;
    let mut pending = ordered.into_iter();
    loop {
        if let Some(addr) = pending.next() {
            let route = route.clone();
            set.spawn(async move { tokio::time::timeout(CONNECT_TIMEOUT, connect_one(&route, addr)).await });
        }
        if set.is_empty() {
            break;
        }
        // Wait for a result, or for the stagger delay before starting the next attempt.
        let has_more = pending.len() > 0;
        let next = if has_more {
            match tokio::time::timeout(ATTEMPT_STAGGER, set.join_next()).await {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            set.join_next().await
        };
        match next {
            Some(Ok(Ok(Ok(stream)))) => {
                set.abort_all();
                return Ok(stream);
            }
            Some(Ok(Ok(Err(e)))) => last_err = Some(e),
            Some(Ok(Err(_))) => last_err = Some(io::Error::new(io::ErrorKind::TimedOut, "connect timed out")),
            Some(Err(e)) => last_err = Some(io::Error::other(e)),
            None => break,
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("no address connected")))
}

/// IPv6 first, then alternate families (RFC 8305 §4).
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (mut v6, mut v4): (Vec<_>, Vec<_>) = addrs.into_iter().partition(SocketAddr::is_ipv6);
    v6.reverse();
    v4.reverse();
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    while !v6.is_empty() || !v4.is_empty() {
        out.extend(v6.pop());
        out.extend(v4.pop());
    }
    out
}

async fn connect_one(route: &Route, addr: SocketAddr) -> io::Result<TcpStream> {
    let socket = routed_socket(route, &addr)?;
    let socket = TcpSocket::from_std_stream(socket.into());
    socket.connect(addr).await.map_err(explain)
}

/// WSAEACCES on a bound/pinned socket almost always means a VPN kill switch or a
/// firewall (WFP filter) forbids leaving through that adapter.
fn explain(e: io::Error) -> io::Error {
    if e.raw_os_error() == Some(10013) {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "blocked by a VPN kill switch or firewall (WSAEACCES): traffic may only leave through the VPN tunnel",
        )
    } else {
        e
    }
}

/// Create a non-blocking TCP socket bound and pinned to `route` for `addr`'s family.
pub fn routed_socket(route: &Route, addr: &SocketAddr) -> io::Result<Socket> {
    let domain = if addr.is_ipv6() { Domain::IPV6 } else { Domain::IPV4 };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    socket.set_tcp_nodelay(true)?;
    // Large receive buffer: high-BDP links (tethers have long RTTs) need it for full speed.
    let _ = socket.set_recv_buffer_size(4 * 1024 * 1024);

    let local: Option<IpAddr> = match addr {
        SocketAddr::V4(_) => route.local_v4.map(IpAddr::V4),
        SocketAddr::V6(_) => route.local_v6.map(IpAddr::V6),
    };
    if let Some(ip) = local {
        socket.bind(&SocketAddr::new(ip, 0).into())?;
    }
    if route.if_index != 0 {
        pin_interface(&socket, route.if_index, addr.is_ipv6())?;
    }
    Ok(socket)
}

#[cfg(windows)]
fn pin_interface(socket: &Socket, if_index: u32, ipv6: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET_ERROR, WSAGetLastError, setsockopt,
    };

    // IPv4 takes the index in network byte order; IPv6 in host byte order (MS docs).
    let (level, name, value) = if ipv6 {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, if_index)
    } else {
        (IPPROTO_IP, IP_UNICAST_IF, if_index.to_be())
    };
    // SAFETY: valid socket handle; `value` is a 4-byte DWORD as the option requires.
    let rc = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            level,
            name,
            (&value as *const u32).cast(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

/// Linux (`SO_BINDTODEVICE`) / macOS (`IP_BOUND_IF`) arrive with those ports.
#[cfg(not(windows))]
fn pin_interface(_socket: &Socket, _if_index: u32, _ipv6: bool) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "interface pinning not implemented on this OS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaves_v6_first() {
        let a: Vec<SocketAddr> = ["1.1.1.1:80", "[::1]:80", "2.2.2.2:80", "[::2]:80", "3.3.3.3:80"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let got: Vec<String> = interleave(a).iter().map(|a| a.to_string()).collect();
        assert_eq!(got, ["[::1]:80", "1.1.1.1:80", "[::2]:80", "2.2.2.2:80", "3.3.3.3:80"]);
    }

    #[tokio::test]
    async fn binds_requested_source_ip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for src in [Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 0, 0, 2)] {
            let route = Route::bind_only("t", src);
            let (client, accepted) = { let addrs = [addr]; tokio::join!(connect_addrs(&route, &addrs), listener.accept()) };
            client.unwrap();
            assert_eq!(accepted.unwrap().1.ip(), IpAddr::V4(src));
        }
    }

    #[tokio::test]
    async fn pins_to_loopback_interface_index() {
        // Loopback is interface 1 on Windows; pinning must not break a loopback connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let route = Route { label: "lo".into(), if_index: 1, local_v4: Some(Ipv4Addr::LOCALHOST), local_v6: None };
        let (client, accepted) = { let addrs = [addr]; tokio::join!(connect_addrs(&route, &addrs), listener.accept()) };
        client.unwrap();
        accepted.unwrap();
    }
}
