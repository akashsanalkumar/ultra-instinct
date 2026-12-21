//! Chaos origin server for scheduler tests.
//!
//! Two "adapters" are simulated by binding client sockets to 127.0.0.1 and
//! 127.0.0.2; the server sees them as different peers and can misbehave per peer.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
#[allow(unused_imports)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use bytes::Bytes;

pub const A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
pub const B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

#[derive(Default)]
pub struct Chaos {
    pub ranges: bool,
    pub etag: Mutex<String>,
    /// Bytes/second per peer.
    pub throttle: Mutex<HashMap<IpAddr, u64>>,
    /// Peers that get 64 KiB and then silence forever.
    pub stall: Mutex<Vec<IpAddr>>,
    /// Peers that always get 403.
    pub forbid: Mutex<Vec<IpAddr>>,
    /// Next N requests are cut after `cut_bytes`.
    pub cut_remaining: AtomicU32,
    pub cut_bytes: Mutex<u64>,
    /// Next N requests get 503 + Retry-After: 1.
    pub fail_503: AtomicU32,
    /// (peer, start) for every data request served.
    pub log: Mutex<Vec<(IpAddr, u64)>>,
}

pub struct Origin {
    pub addr: SocketAddr,
    pub data: Arc<Vec<u8>>,
    pub chaos: Arc<Chaos>,
}

impl Origin {
    pub fn url(&self) -> url::Url {
        url::Url::parse(&format!("http://{}/file.bin", self.addr)).unwrap()
    }

    pub fn peers(&self) -> Vec<IpAddr> {
        let mut p: Vec<IpAddr> = self.chaos.log.lock().unwrap().iter().map(|(ip, _)| *ip).collect();
        p.sort();
        p.dedup();
        p
    }
}

/// Deterministic, non-repeating-ish payload so misplaced blocks change the hash.
pub fn payload(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

pub async fn start(len: usize, ranges: bool) -> Origin {
    let data = Arc::new(payload(len));
    let chaos = Arc::new(Chaos { ranges, etag: Mutex::new("\"v1\"".into()), ..Default::default() });
    let state = (data.clone(), chaos.clone());
    let app = Router::new().route("/file.bin", get(serve)).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    Origin { addr, data, chaos }
}

fn parse_range(h: &HeaderMap, len: u64) -> Option<(u64, u64)> {
    let v = h.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    let start: u64 = a.parse().ok()?;
    let end: u64 = if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) };
    (start <= end).then_some((start, end))
}

async fn serve(
    State((data, chaos)): State<(Arc<Vec<u8>>, Arc<Chaos>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let ip = peer.ip();
    let len = data.len() as u64;
    let etag = chaos.etag.lock().unwrap().clone();

    if chaos.forbid.lock().unwrap().contains(&ip) {
        return status(StatusCode::FORBIDDEN);
    }
    if chaos.fail_503.load(Ordering::SeqCst) > 0 {
        chaos.fail_503.fetch_sub(1, Ordering::SeqCst);
        let mut r = status(StatusCode::SERVICE_UNAVAILABLE);
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return r;
    }

    let (code, start, end) = match (chaos.ranges, parse_range(&headers, len)) {
        (true, Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e),
        _ => (StatusCode::OK, 0, len - 1),
    };
    chaos.log.lock().unwrap().push((ip, start));

    let throttle = chaos.throttle.lock().unwrap().get(&ip).copied();
    let stall = chaos.stall.lock().unwrap().contains(&ip);
    let cut_at = if chaos.cut_remaining.load(Ordering::SeqCst) > 0 {
        chaos.cut_remaining.fetch_sub(1, Ordering::SeqCst);
        Some(*chaos.cut_bytes.lock().unwrap())
    } else {
        None
    };

    const CHUNK: u64 = 64 * 1024;
    let body_stream = futures_util::stream::unfold(start, move |pos| {
        let data = data.clone();
        async move {
            if pos > end {
                return None;
            }
            let sent = pos - start;
            if stall && sent >= CHUNK {
                std::future::pending::<()>().await;
            }
            if let Some(c) = cut_at
                && sent >= c {
                    return Some((Err(std::io::Error::other("cut")), end + 1));
                }
            let n = CHUNK.min(end + 1 - pos);
            if let Some(bps) = throttle {
                tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
            }
            let chunk = Bytes::copy_from_slice(&data[pos as usize..(pos + n) as usize]);
            Some((Ok::<_, std::io::Error>(chunk), pos + n))
        }
    });

    let mut r = Response::new(Body::from_stream(body_stream));
    *r.status_mut() = code;
    let h = r.headers_mut();
    h.insert(header::CONTENT_LENGTH, (end - start + 1).into());
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    if chaos.ranges {
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if code == StatusCode::PARTIAL_CONTENT {
        h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")).unwrap());
    }
    r
}

fn status(code: StatusCode) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = code;
    r
}

/// Minimal FTP server (USER/PASS/TYPE/SIZE/EPSV/REST/RETR) serving `data`; records peer IPs.
pub async fn ftp_server(data: Arc<Vec<u8>>, peers: Arc<Mutex<Vec<IpAddr>>>) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (s, peer) = l.accept().await.unwrap();
            peers.lock().unwrap().push(peer.ip());
            let data = data.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = tokio::io::BufReader::new(r);
                w.write_all(b"220 test\r\n").await.unwrap();
                let mut rest = 0u64;
                let mut pasv: Option<tokio::net::TcpListener> = None;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let cmd = line.trim().to_string();
                    let verb = cmd.split(' ').next().unwrap_or("").to_ascii_uppercase();
                    let out = match verb.as_str() {
                        "USER" => "331 pass please\r\n".to_string(),
                        "PASS" => "230 ok\r\n".into(),
                        "TYPE" => "200 binary\r\n".into(),
                        "SIZE" => format!("213 {}\r\n", data.len()),
                        "EPSV" => {
                            let p = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                            let port = p.local_addr().unwrap().port();
                            pasv = Some(p);
                            format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                        }
                        "REST" => {
                            rest = cmd[5..].trim().parse().unwrap();
                            "350 ok\r\n".into()
                        }
                        "RETR" => {
                            w.write_all(b"150 sending\r\n").await.unwrap();
                            let (mut d, _) = pasv.take().unwrap().accept().await.unwrap();
                            // Client may close early (segment done): ignore write errors.
                            let _ = d.write_all(&data[rest as usize..]).await;
                            drop(d);
                            rest = 0;
                            "226 done\r\n".into()
                        }
                        "QUIT" => return,
                        _ => "502 no\r\n".into(),
                    };
                    if w.write_all(out.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

