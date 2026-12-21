//! SOCKS5 / HTTP CONNECT proxies, tunnelled over an adapter-pinned socket so
//! proxied downloads still bond across adapters.

use std::io;
use std::sync::RwLock;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

use super::routed::{self, Route};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Socks5,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
}

impl Proxy {
    /// `socks5://[user:pass@]host:port` or `http://[user:pass@]host:port`.
    pub fn parse(s: &str) -> Option<Self> {
        let u = Url::parse(s.trim()).ok()?;
        let kind = match u.scheme() {
            "socks5" | "socks5h" => ProxyKind::Socks5,
            "http" => ProxyKind::Http,
            _ => return None,
        };
        let auth = (!u.username().is_empty()).then(|| (u.username().to_string(), u.password().unwrap_or("").to_string()));
        Some(Self { kind, host: u.host_str()?.to_string(), port: u.port().unwrap_or(if kind == ProxyKind::Socks5 { 1080 } else { 8080 }), auth })
    }
}

static GLOBAL: RwLock<Option<Proxy>> = RwLock::new(None);

/// Set (or clear) the proxy used by every new connection.
pub fn set_global(p: Option<Proxy>) {
    *GLOBAL.write().unwrap() = p;
}

pub fn global() -> Option<Proxy> {
    GLOBAL.read().unwrap().clone()
}

/// Connect to `host:port` over `route`, through the global proxy if one is set.
pub async fn connect(route: &Route, host: &str, port: u16) -> io::Result<TcpStream> {
    match global() {
        None => routed::connect(route, host, port).await,
        Some(p) => {
            let mut s = routed::connect(route, &p.host, p.port).await?;
            match p.kind {
                ProxyKind::Socks5 => socks5(&mut s, &p, host, port).await?,
                ProxyKind::Http => http_connect(&mut s, &p, host, port).await?,
            }
            Ok(s)
        }
    }
}

fn perr(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionRefused, format!("proxy: {}", m.into()))
}

async fn socks5(s: &mut TcpStream, p: &Proxy, host: &str, port: u16) -> io::Result<()> {
    let methods: &[u8] = if p.auth.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    s.write_all(methods).await?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await?;
    match r[1] {
        0 => {}
        2 => {
            let (u, pw) = p.auth.clone().ok_or_else(|| perr("server wants a login"))?;
            let mut m = vec![1, u.len() as u8];
            m.extend(u.as_bytes());
            m.push(pw.len() as u8);
            m.extend(pw.as_bytes());
            s.write_all(&m).await?;
            s.read_exact(&mut r).await?;
            if r[1] != 0 {
                return Err(perr("login rejected"));
            }
        }
        _ => return Err(perr("no acceptable auth method")),
    }
    // Domain name: the proxy resolves it (no DNS leak).
    let mut req = vec![5, 1, 0, 3, host.len() as u8];
    req.extend(host.as_bytes());
    req.extend(port.to_be_bytes());
    s.write_all(&req).await?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[1] != 0 {
        return Err(perr(format!("connect failed (code {})", head[1])));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            l[0] as usize
        }
        _ => return Err(perr("bad reply")),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest).await?;
    Ok(())
}

async fn http_connect(s: &mut TcpStream, p: &Proxy, host: &str, port: u16) -> io::Result<()> {
    use base64_lite::encode;
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if let Some((u, pw)) = &p.auth {
        req.push_str(&format!("Proxy-Authorization: Basic {}\r\n", encode(format!("{u}:{pw}").as_bytes())));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).await? == 0 || buf.len() > 16 * 1024 {
            return Err(perr("connection closed during CONNECT"));
        }
        buf.push(b[0]);
    }
    let status = String::from_utf8_lossy(&buf);
    let line = status.lines().next().unwrap_or("");
    if !line.split_whitespace().nth(1).is_some_and(|c| c.starts_with('2')) {
        return Err(perr(line.to_string()));
    }
    Ok(())
}

mod base64_lite {
    pub fn encode(input: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in input.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_and_encodes() {
        let p = Proxy::parse("socks5://u:p@127.0.0.1:9050").unwrap();
        assert_eq!((p.kind, p.port, p.auth), (ProxyKind::Socks5, 9050, Some(("u".into(), "p".into()))));
        assert_eq!(Proxy::parse("http://proxy:3128").unwrap().kind, ProxyKind::Http);
        assert!(Proxy::parse("ftp://x").is_none());
        assert_eq!(base64_lite::encode(b"user:pass"), "dXNlcjpwYXNz");
    }

    /// Minimal SOCKS5 server (no auth) that tunnels to a target, to test the client end to end.
    #[tokio::test]
    async fn socks5_tunnel_reaches_target() {
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tport = target.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut c, _) = target.accept().await.unwrap();
            c.write_all(b"hello").await.unwrap();
        });
        let socks = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sport = socks.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut c, _) = socks.accept().await.unwrap();
            let mut g = [0u8; 3];
            c.read_exact(&mut g).await.unwrap();
            c.write_all(&[5, 0]).await.unwrap();
            let mut h = [0u8; 5];
            c.read_exact(&mut h).await.unwrap();
            let mut name = vec![0u8; h[4] as usize + 2];
            c.read_exact(&mut name).await.unwrap();
            let port = u16::from_be_bytes([name[name.len() - 2], name[name.len() - 1]]);
            let mut up = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await.unwrap();
            tokio::io::copy_bidirectional(&mut c, &mut up).await.ok();
        });
        let route = Route::bind_only("t", Ipv4Addr::LOCALHOST);
        let mut s = TcpStream::connect(("127.0.0.1", sport)).await.unwrap();
        let p = Proxy { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: sport, auth: None };
        socks5(&mut s, &p, "localhost", tport).await.unwrap();
        let _ = route;
        let mut got = [0u8; 5];
        s.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }
}
