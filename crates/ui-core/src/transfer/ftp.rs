//! FTP / explicit FTPS downloader, segmented across adapters.
//!
//! Each stream owns a control connection pinned to its adapter; data sockets
//! (EPSV, falling back to PASV) are pinned to the same adapter. Segments use
//! `REST <offset>` + `RETR`, reading only the bytes of that segment.
//! `ftps://` = explicit TLS (`AUTH TLS`, `PROT P`).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::disk::{self, DiskWriter};
use crate::net::routed::{self, Route};
use crate::scheduler::{Lane, LaneProgress, LaneState, Progress, RangeSet};

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

const TIMEOUT: Duration = Duration::from_secs(20);
const SEGMENT: u64 = 8 * 1024 * 1024;
/// FTP servers commonly cap connections per client; keep total streams modest.
const MAX_STREAMS_PER_LANE: usize = 2;

#[derive(Debug, Clone)]
pub struct FtpTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub path: String,
    pub tls: bool,
}

impl FtpTarget {
    pub fn parse(u: &Url) -> anyhow::Result<Self> {
        let tls = match u.scheme() {
            "ftp" => false,
            "ftps" => true,
            s => bail!("not an FTP URL: {s}"),
        };
        let dec = |s: &str| url::form_urlencoded::parse(format!("x={s}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default();
        Ok(Self {
            host: u.host_str().context("FTP URL without host")?.to_string(),
            port: u.port().unwrap_or(21),
            user: if u.username().is_empty() { "anonymous".into() } else { dec(u.username()) },
            pass: u.password().map(dec).unwrap_or_else(|| "anonymous@".into()),
            path: dec(u.path()),
            tls,
        })
    }
}

fn tls_connector() -> tokio_rustls::TlsConnector {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

/// Read one (possibly multi-line) reply.
async fn reply<S: AsyncRead + Unpin>(r: &mut BufReader<S>) -> anyhow::Result<(u32, String)> {
    let mut first = String::new();
    tokio::time::timeout(TIMEOUT, r.read_line(&mut first)).await.context("FTP reply timeout")??;
    if first.len() < 4 {
        bail!("connection closed by FTP server");
    }
    let code: u32 = first[..3].parse().context("bad FTP reply")?;
    let mut text = first[4..].trim_end().to_string();
    if first.as_bytes()[3] == b'-' {
        loop {
            let mut l = String::new();
            tokio::time::timeout(TIMEOUT, r.read_line(&mut l)).await.context("FTP reply timeout")??;
            if l.is_empty() {
                bail!("connection closed mid-reply");
            }
            if l.starts_with(&format!("{code} ")) {
                break;
            }
            text.push('\n');
            text.push_str(l.trim_end());
        }
    }
    Ok((code, text))
}

async fn cmd<S: AsyncRead + AsyncWrite + Unpin>(r: &mut BufReader<S>, line: &str) -> anyhow::Result<(u32, String)> {
    r.get_mut().write_all(format!("{line}\r\n").as_bytes()).await?;
    r.get_mut().flush().await?;
    reply(r).await
}

fn expect(got: (u32, String), ok: &[u32], what: &str) -> anyhow::Result<String> {
    if ok.contains(&got.0) {
        Ok(got.1)
    } else {
        bail!("FTP {what} failed: {} {}", got.0, got.1)
    }
}

/// A logged-in control connection.
pub struct Session {
    ctrl: BufReader<Box<dyn Io>>,
    target: FtpTarget,
    route: Route,
    tls: Option<tokio_rustls::TlsConnector>,
}

impl Session {
    pub async fn open(route: &Route, t: &FtpTarget) -> anyhow::Result<Self> {
        let tcp = routed::connect(route, &t.host, t.port).await.with_context(|| format!("connect via {}", route.label))?;
        let mut plain = BufReader::new(tcp);
        expect(reply(&mut plain).await?, &[220], "greeting")?;
        let (ctrl, tls): (Box<dyn Io>, _) = if t.tls {
            expect(cmd(&mut plain, "AUTH TLS").await?, &[234], "AUTH TLS")?;
            let tcp = plain.into_inner();
            let conn = tls_connector();
            let name = rustls::pki_types::ServerName::try_from(t.host.clone())?;
            (Box::new(conn.connect(name, tcp).await?), Some(conn))
        } else {
            (Box::new(plain.into_inner()), None)
        };
        let mut s = Self { ctrl: BufReader::new(ctrl), target: t.clone(), route: route.clone(), tls };
        if s.tls.is_some() {
            expect(cmd(&mut s.ctrl, "PBSZ 0").await?, &[200], "PBSZ")?;
            expect(cmd(&mut s.ctrl, "PROT P").await?, &[200], "PROT P")?;
        }
        let user = cmd(&mut s.ctrl, &format!("USER {}", t.user)).await?;
        if user.0 == 331 {
            expect(cmd(&mut s.ctrl, &format!("PASS {}", t.pass)).await?, &[230, 202], "login")?;
        } else {
            expect(user, &[230], "login")?;
        }
        expect(cmd(&mut s.ctrl, "TYPE I").await?, &[200], "TYPE I")?;
        Ok(s)
    }

    pub async fn size(&mut self) -> anyhow::Result<Option<u64>> {
        let r = cmd(&mut self.ctrl, &format!("SIZE {}", self.target.path)).await?;
        Ok((r.0 == 213).then(|| r.1.trim().parse().ok()).flatten())
    }

    async fn data(&mut self) -> anyhow::Result<Box<dyn Io>> {
        let host = self.target.host.clone();
        let port = match cmd(&mut self.ctrl, "EPSV").await? {
            (229, text) => {
                // "Entering Extended Passive Mode (|||6446|)"
                let inner = text.split('(').nth(1).and_then(|x| x.split(')').next()).context("bad EPSV reply")?;
                inner.trim_matches('|').parse::<u16>().context("bad EPSV port")?
            }
            _ => {
                let text = expect(cmd(&mut self.ctrl, "PASV").await?, &[227], "PASV")?;
                let nums: Vec<u16> = text
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|x| !x.is_empty())
                    .filter_map(|x| x.parse().ok())
                    .collect();
                let n = nums.len();
                if n < 6 {
                    bail!("bad PASV reply: {text}");
                }
                // Use the control host, not the advertised IP (broken behind NAT).
                nums[n - 2] * 256 + nums[n - 1]
            }
        };
        let tcp = routed::connect(&self.route, &host, port).await?;
        Ok(match &self.tls {
            Some(c) => Box::new(c.connect(rustls::pki_types::ServerName::try_from(host)?, tcp).await?),
            None => Box::new(tcp),
        })
    }

    /// Start a transfer at `offset`; returns the data stream.
    async fn retr(&mut self, offset: u64) -> anyhow::Result<Box<dyn Io>> {
        let data = self.data().await?;
        if offset > 0 {
            expect(cmd(&mut self.ctrl, &format!("REST {offset}")).await?, &[350], "REST (server cannot resume)")?;
        }
        expect(cmd(&mut self.ctrl, &format!("RETR {}", self.target.path)).await?, &[125, 150], "RETR")?;
        Ok(data)
    }

    async fn finish_transfer(&mut self) -> anyhow::Result<()> {
        expect(reply(&mut self.ctrl).await?, &[226, 250, 426, 451], "transfer end")?;
        Ok(())
    }
}

pub struct FtpOutcome {
    pub path: PathBuf,
    pub size: u64,
}

/// Download `url` to `dest` across `lanes`.
pub async fn download(
    url: &Url,
    dest: PathBuf,
    lanes: Vec<Lane>,
    on_progress: impl Fn(Progress) + Send + Sync + 'static,
    cancel: CancellationToken,
) -> anyhow::Result<FtpOutcome> {
    let target = FtpTarget::parse(url)?;
    let lane0 = lanes.iter().find(|l| l.enabled.load(Ordering::Relaxed)).context("no enabled adapters")?.clone();
    let mut probe = Session::open(&lane0.route, &target).await?;
    let total = probe.size().await?;
    let part = crate::scheduler::part_path(&dest);

    let Some(total) = total else {
        // No SIZE support: single sequential stream.
        let writer = DiskWriter::spawn(disk::create_sparse(&part, None)?, 64);
        let mut data = probe.retr(0).await?;
        let mut pos = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = tokio::select! {
                _ = cancel.cancelled() => bail!("cancelled"),
                n = data.read(&mut buf) => n?,
            };
            if n == 0 {
                break;
            }
            writer.write(pos, Bytes::copy_from_slice(&buf[..n])).await?;
            pos += n as u64;
            on_progress(Progress { total: None, downloaded: pos, speed_bps: 0, lanes: vec![] });
        }
        writer.flush().await?;
        drop(probe);
        if dest.exists() {
            std::fs::remove_file(&dest)?;
        }
        std::fs::rename(&part, &dest)?;
        return Ok(FtpOutcome { path: dest, size: pos });
    };
    drop(probe);

    let state = state_path(&dest);
    let done = load_state(&state, url, total).filter(|_| part.exists()).unwrap_or_default();
    if done.is_empty() {
        let _ = std::fs::remove_file(&part);
    }
    let writer = DiskWriter::spawn(disk::create_sparse(&part, Some(total))?, 128);
    let mut queue = VecDeque::new();
    for (s, e) in done.gaps(total) {
        let mut at = s;
        while at < e {
            let end = (at + SEGMENT).min(e);
            queue.push_back((at, end));
            at = end;
        }
    }

    struct St {
        queue: Mutex<VecDeque<(u64, u64)>>,
        done: Mutex<RangeSet>,
        in_flight: AtomicU64,
        downloaded: AtomicU64,
        lane_bytes: Vec<AtomicU64>,
        lane_err: Vec<Mutex<Option<String>>>,
        failed: AtomicBool,
        error: Mutex<Option<String>>,
    }
    let st = Arc::new(St {
        downloaded: AtomicU64::new(done.len()),
        queue: Mutex::new(queue),
        done: Mutex::new(done),
        in_flight: AtomicU64::new(0),
        lane_bytes: lanes.iter().map(|_| AtomicU64::new(0)).collect(),
        lane_err: lanes.iter().map(|_| Mutex::new(None)).collect(),
        failed: AtomicBool::new(false),
        error: Mutex::new(None),
    });

    let mut set = tokio::task::JoinSet::new();
    for (li, lane) in lanes.iter().enumerate().filter(|(_, l)| l.enabled.load(Ordering::Relaxed)) {
        for _ in 0..lane.streams.min(MAX_STREAMS_PER_LANE) {
            let (st, lane, target, writer, cancel) = (st.clone(), lane.clone(), target.clone(), writer.clone(), cancel.clone());
            set.spawn(async move {
                let mut session: Option<Session> = None;
                let mut failures = 0u32;
                loop {
                    if cancel.is_cancelled() || st.failed.load(Ordering::Relaxed) || !lane.enabled.load(Ordering::Relaxed) {
                        return;
                    }
                    let job = {
                        let mut q = st.queue.lock().unwrap();
                        let j = q.pop_front();
                        if j.is_some() {
                            st.in_flight.fetch_add(1, Ordering::SeqCst);
                        }
                        j
                    };
                    let Some((start, end)) = job else {
                        if st.in_flight.load(Ordering::SeqCst) == 0 {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    };
                    let res: anyhow::Result<u64> = async {
                        if session.is_none() {
                            session = Some(Session::open(&lane.route, &target).await?);
                        }
                        let s = session.as_mut().unwrap();
                        let mut data = s.retr(start).await?;
                        let mut pos = start;
                        let mut buf = vec![0u8; 256 * 1024];
                        while pos < end {
                            let want = ((end - pos) as usize).min(buf.len());
                            let n = tokio::select! {
                                _ = cancel.cancelled() => bail!("cancelled"),
                                r = tokio::time::timeout(TIMEOUT, data.read(&mut buf[..want])) => r.context("data stalled")??,
                            };
                            if n == 0 {
                                break;
                            }
                            writer.write(pos, Bytes::copy_from_slice(&buf[..n])).await?;
                            st.done.lock().unwrap().insert(pos, pos + n as u64);
                            pos += n as u64;
                            st.downloaded.fetch_add(n as u64, Ordering::Relaxed);
                            st.lane_bytes[li].fetch_add(n as u64, Ordering::Relaxed);
                            if let Some(u) = &lane.usage {
                                u.fetch_add(n as u64, Ordering::Relaxed);
                            }
                        }
                        drop(data);
                        if pos < end {
                            // Server closed early: requeue the rest.
                            st.queue.lock().unwrap().push_front((pos, end));
                        }
                        // Stopping mid-file makes most servers answer 426; reuse is unreliable, so reconnect.
                        if end < total || s.finish_transfer().await.is_err() {
                            session = None;
                        }
                        Ok(pos - start)
                    }
                    .await;
                    st.in_flight.fetch_sub(1, Ordering::SeqCst);
                    match res {
                        Ok(_) => failures = 0,
                        Err(e) => {
                            session = None;
                            failures += 1;
                            *st.lane_err[li].lock().unwrap() = Some(e.to_string());
                            let done_part = st.done.lock().unwrap().clone();
                            // Requeue whatever of this segment is still missing.
                            for g in done_part.gaps(total).into_iter().filter(|(a, b)| *a < end && *b > start) {
                                st.queue.lock().unwrap().push_back((g.0.max(start), g.1.min(end)));
                            }
                            if failures >= 6 {
                                *st.error.lock().unwrap() = Some(e.to_string());
                                // Only fatal if no other lane can continue.
                                if st.lane_err.iter().all(|x| x.lock().unwrap().is_some()) {
                                    st.failed.store(true, Ordering::Relaxed);
                                }
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(500 * failures as u64)).await;
                        }
                    }
                }
            });
        }
    }

    let reporter = {
        let (st, labels, url, state) = (
            st.clone(),
            lanes.iter().map(|l| (l.route.label.clone(), l.route.if_index)).collect::<Vec<_>>(),
            url.clone(),
            state.clone(),
        );
        let writer = writer.clone();
        tokio::spawn(async move {
            let t0 = Instant::now();
            let mut last = Vec::new();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let secs = t0.elapsed().as_secs_f64().max(0.25);
                let bytes: Vec<u64> = st.lane_bytes.iter().map(|b| b.load(Ordering::Relaxed)).collect();
                on_progress(Progress {
                    total: Some(total),
                    downloaded: st.downloaded.load(Ordering::Relaxed),
                    speed_bps: (bytes.iter().sum::<u64>() as f64 / secs) as u64,
                    lanes: labels
                        .iter()
                        .enumerate()
                        .map(|(i, (l, idx))| LaneProgress {
                            label: l.clone(),
                            if_index: *idx,
                            state: LaneState::Active,
                            streams: 0,
                            bytes: bytes[i],
                            speed_bps: (bytes[i] as f64 / secs) as u64,
                            last_error: st.lane_err[i].lock().unwrap().clone(),
                        })
                        .collect(),
                });
                if last != bytes && writer.flush().await.is_ok() {
                    save_state(&state, &url, total, &st.done.lock().unwrap());
                    last = bytes;
                }
            }
        })
    };

    while set.join_next().await.is_some() {}
    reporter.abort();
    writer.flush().await?;
    let done = st.done.lock().unwrap().clone();
    save_state(&state, url, total, &done);
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    if done.len() != total {
        bail!("FTP download incomplete: {}", st.error.lock().unwrap().clone().unwrap_or_else(|| "all streams failed".into()));
    }
    drop(writer);
    if dest.exists() {
        std::fs::remove_file(&dest)?;
    }
    std::fs::rename(&part, &dest)?;
    let _ = std::fs::remove_file(&state);
    Ok(FtpOutcome { path: dest, size: total })
}

fn state_path(dest: &std::path::Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".uipart.json");
    PathBuf::from(s)
}

fn load_state(p: &std::path::Path, url: &Url, total: u64) -> Option<RangeSet> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
    if v["url"] != url.as_str() || v["total"] != total {
        return None;
    }
    Some(RangeSet::from_vec(serde_json::from_value(v["done"].clone()).ok()?))
}

fn save_state(p: &std::path::Path, url: &Url, total: u64, done: &RangeSet) {
    let v = serde_json::json!({ "url": url.as_str(), "total": total, "done": done.to_vec() });
    let _ = std::fs::write(p, serde_json::to_vec(&v).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ftp_urls() {
        let t = FtpTarget::parse(&Url::parse("ftps://bob:p%40ss@files.example.com:2121/pub/a%20b.iso").unwrap()).unwrap();
        assert_eq!((t.user.as_str(), t.pass.as_str(), t.port, t.tls), ("bob", "p@ss", 2121, true));
        assert_eq!(t.path, "/pub/a b.iso");
        let a = FtpTarget::parse(&Url::parse("ftp://ftp.example.com/x").unwrap()).unwrap();
        assert_eq!(a.user, "anonymous");
    }
}
