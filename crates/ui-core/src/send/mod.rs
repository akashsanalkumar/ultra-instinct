//! LAN send: move a file between two Ultra Instinct devices on the same network.
//!
//! * **Discovery:** mDNS (`_ultrainstinct._tcp`), plus adding a device by `ip:port`.
//! * **Encryption:** TLS 1.3 with a self-signed certificate per device. The sender
//!   pins the certificate fingerprint it discovered, so a device that answers with a
//!   different certificate is refused.
//! * **Consent:** the receiver asks before accepting a file. A sender that types the
//!   receiver's PIN is accepted without a prompt, but only a few wrong guesses are
//!   allowed per address before the PIN stops working for it.
//! * **Off by default:** nothing listens until the user turns on "Receive".
//!
//! Protocol (HTTPS): `GET /v1/info`, `POST /v1/offer` (JSON, waits for the user's
//! answer, returns a one-time token), `PUT /v1/upload/<token>` (raw file body).

mod tls;

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use ui_ipc::{IncomingOffer, SendDevice, SendDirection, SendEvent, SendSettings, SendStatus, SendTransfer};

pub use tls::Identity;

const SERVICE: &str = "_ultrainstinct._tcp.local.";
const DEFAULT_PORT: u16 = 53333;
const OFFER_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PENDING_OFFERS: usize = 8;
const MAX_CONNECTIONS: usize = 16;
const CHUNK: usize = 256 * 1024;
/// Wrong PINs allowed from one address before PIN auto-accept is disabled for it.
const PIN_ATTEMPTS: u32 = 3;
const PIN_LOCKOUT: Duration = Duration::from_secs(15 * 60);
const TOKEN_TTL: Duration = Duration::from_secs(300);

type Body = UnsyncBoxBody<Bytes, io::Error>;

#[derive(Debug, Serialize, Deserialize)]
struct OfferRequest {
    alias: String,
    file_name: String,
    size: u64,
    #[serde(default)]
    pin: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OfferResponse {
    accepted: bool,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InfoResponse {
    alias: String,
    /// The certificate fingerprint this device believes it has.
    id: String,
    version: String,
}

/// A transfer we agreed to receive, waiting for its `PUT`.
struct Expected {
    transfer_id: String,
    part: PathBuf,
    dest: PathBuf,
    size: u64,
    created: Instant,
}

struct Listener {
    cancel: CancellationToken,
    port: u16,
    advertised: Option<String>,
}

struct Inner {
    identity: Identity,
    emit: Arc<dyn Fn(SendEvent) + Send + Sync>,
    settings: Mutex<SendSettings>,
    folder: Mutex<PathBuf>,
    listener: Mutex<Option<Listener>>,
    daemon: Mutex<Option<mdns_sd::ServiceDaemon>>,
    scanning: Mutex<bool>,
    devices: Mutex<HashMap<String, SendDevice>>,
    /// mDNS instance name -> device id, so removals can find the device.
    names: Mutex<HashMap<String, String>>,
    pending: Mutex<HashMap<String, (IncomingOffer, oneshot::Sender<bool>)>>,
    tokens: Mutex<HashMap<String, Expected>>,
    transfers: Mutex<Vec<(i64, SendTransfer)>>,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    pin_failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    conn_limit: Semaphore,
}

#[derive(Clone)]
pub struct SendService {
    inner: Arc<Inner>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn clean_alias(s: &str) -> String {
    let a: String = s.chars().filter(|c| !c.is_control()).take(40).collect();
    let a = a.trim().to_string();
    if a.is_empty() { "Unknown device".into() } else { a }
}

/// A file name that is safe to create inside the receive folder.
fn safe_name(name: &str) -> String {
    let n = crate::scheduler::sanitize_file_name(name);
    let stem = n.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    if reserved { format!("_{n}") } else { n }
}

/// Lower is better: private LAN, then other routable, then link-local, then loopback.
fn address_rank(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => 3,
        IpAddr::V4(v4) if v4.is_link_local() => 2,
        IpAddr::V4(v4) if v4.is_private() => 0,
        _ => 1,
    }
}

fn same_secret(a: &str, b: &str) -> bool {
    let (ha, hb) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    ha.iter().zip(hb.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn json_response(status: StatusCode, v: &impl Serialize) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(serde_json::to_vec(v).unwrap_or_default())));
    *r.status_mut() = status;
    r.headers_mut().insert(hyper::header::CONTENT_TYPE, "application/json".parse().unwrap());
    r
}

fn text_response(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(msg.to_string())));
    *r.status_mut() = status;
    r
}

/// Removes an offer from the pending list when the request ends for any reason
/// (answered, timed out, or the sender hung up).
/// Whatever way an upload ends (done, failed, cancelled, connection dropped, Receive turned
/// off), a transfer still marked "receiving" becomes an error and its partial file is removed.
struct UploadGuard {
    inner: Arc<Inner>,
    id: String,
    part: PathBuf,
}
impl Drop for UploadGuard {
    fn drop(&mut self) {
        self.inner.cancels.lock().unwrap().remove(&self.id);
        let still_receiving = self.inner.transfers.lock().unwrap().iter().any(|(_, x)| x.id == self.id && x.status == "receiving");
        if still_receiving {
            let _ = std::fs::remove_file(&self.part);
            self.inner.fail_transfer(&self.id, "The transfer was interrupted");
        }
    }
}

struct PendingGuard<'a>(&'a Inner, String);
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

impl SendService {
    /// `identity_dir` keeps this device's certificate between runs.
    pub fn new(identity_dir: &Path, emit: impl Fn(SendEvent) + Send + Sync + 'static) -> anyhow::Result<Self> {
        let identity = Identity::load_or_create(identity_dir)?;
        Ok(Self {
            inner: Arc::new(Inner {
                identity,
                emit: Arc::new(emit),
                settings: Mutex::new(SendSettings::default()),
                folder: Mutex::new(PathBuf::new()),
                listener: Mutex::new(None),
                daemon: Mutex::new(None),
                scanning: Mutex::new(false),
                devices: Mutex::new(HashMap::new()),
                names: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                tokens: Mutex::new(HashMap::new()),
                transfers: Mutex::new(Vec::new()),
                cancels: Mutex::new(HashMap::new()),
                pin_failures: Mutex::new(HashMap::new()),
                conn_limit: Semaphore::new(MAX_CONNECTIONS),
            }),
        })
    }

    pub fn fingerprint(&self) -> String {
        self.inner.identity.fingerprint.clone()
    }

    // ------------------------------------------------------------ settings / listener

    /// Apply the user's settings: start or stop the receiver. `receive_dir` is where files go
    /// when the user hasn't chosen a folder. `advertise` publishes this device over mDNS.
    pub async fn apply_settings(&self, s: SendSettings, receive_dir: PathBuf, advertise: bool) -> anyhow::Result<()> {
        let folder = if s.folder.trim().is_empty() { receive_dir } else { PathBuf::from(s.folder.trim()) };
        *self.inner.folder.lock().unwrap() = folder;
        let enabled = s.enabled;
        let alias_changed = self.inner.settings.lock().unwrap().alias != s.alias;
        *self.inner.settings.lock().unwrap() = s;
        let running = self.inner.listener.lock().unwrap().is_some();
        match (enabled, running) {
            (true, false) => self.start_listener(advertise).await?,
            (false, true) => self.stop_listener(),
            // A new name must reach the network.
            (true, true) if alias_changed && advertise => {
                self.stop_listener();
                self.start_listener(advertise).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn start_listener(&self, advertise: bool) -> anyhow::Result<()> {
        let listener = match TcpListener::bind(("0.0.0.0", DEFAULT_PORT)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind(("0.0.0.0", 0)).await.context("open the receive port")?,
        };
        let port = listener.local_addr()?.port();
        let cancel = CancellationToken::new();
        let acceptor = self.inner.identity.acceptor()?;
        tokio::spawn(serve(self.inner.clone(), listener, acceptor, cancel.clone()));
        let advertised = if advertise { self.advertise(port) } else { None };
        *self.inner.listener.lock().unwrap() = Some(Listener { cancel, port, advertised });
        tracing::info!("LAN send listening on port {port}");
        Ok(())
    }

    fn stop_listener(&self) {
        if let Some(l) = self.inner.listener.lock().unwrap().take() {
            l.cancel.cancel();
            if let (Some(name), Some(d)) = (l.advertised, self.inner.daemon.lock().unwrap().as_ref()) {
                let _ = d.unregister(&name);
            }
        }
        // Offers waiting for an answer can no longer be answered.
        self.inner.pending.lock().unwrap().clear();
        self.inner.expire_tokens(true);
    }

    pub fn status(&self) -> SendStatus {
        let port = self.inner.listener.lock().unwrap().as_ref().map(|l| l.port);
        let addresses = match port {
            Some(p) => crate::net::list_adapters()
                .unwrap_or_default()
                .into_iter()
                .flat_map(|a| a.ipv4)
                .map(|ip| format!("{ip}:{p}"))
                .collect(),
            None => vec![],
        };
        SendStatus { listening: port.is_some(), port: port.unwrap_or(0) as u32, fingerprint: self.fingerprint(), addresses }
    }

    // ------------------------------------------------------------ discovery

    fn daemon(&self) -> anyhow::Result<mdns_sd::ServiceDaemon> {
        let mut g = self.inner.daemon.lock().unwrap();
        if g.is_none() {
            *g = Some(mdns_sd::ServiceDaemon::new().context("start network discovery")?);
        }
        Ok(g.as_ref().unwrap().clone())
    }

    fn advertise(&self, port: u16) -> Option<String> {
        let fp = &self.inner.identity.fingerprint;
        let alias = clean_alias(&self.inner.settings.lock().unwrap().alias);
        let instance = &fp[..16];
        let props = [("alias", alias.as_str()), ("fp", fp.as_str()), ("v", "1")];
        let info = mdns_sd::ServiceInfo::new(SERVICE, instance, &format!("ui-{instance}.local."), "", port, &props[..]).ok()?.enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        match self.daemon().and_then(|d| d.register(info).map_err(Into::into)) {
            Ok(()) => Some(fullname),
            Err(e) => {
                tracing::warn!("could not advertise on the network: {e:#}");
                None
            }
        }
    }

    /// Start or stop looking for other devices. Call with `true` while the Send screen is open.
    pub fn scan(&self, on: bool) -> anyhow::Result<()> {
        let mut scanning = self.inner.scanning.lock().unwrap();
        if *scanning == on {
            return Ok(());
        }
        let daemon = self.daemon()?;
        if on {
            let rx = daemon.browse(SERVICE).context("browse the network")?;
            let me = self.clone();
            std::thread::spawn(move || {
                while let Ok(ev) = rx.recv() {
                    me.on_mdns(ev);
                }
            });
        } else {
            let _ = daemon.stop_browse(SERVICE);
        }
        *scanning = on;
        Ok(())
    }

    fn on_mdns(&self, ev: mdns_sd::ServiceEvent) {
        match ev {
            mdns_sd::ServiceEvent::ServiceResolved(r) => {
                let (Some(fp), Some(alias)) = (r.get_property_val_str("fp"), r.get_property_val_str("alias")) else { return };
                if fp == self.inner.identity.fingerprint || fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
                    return;
                }
                // A device advertises every address it has: use a LAN one, never loopback if there is a choice.
                let mut ips: Vec<IpAddr> = r.get_addresses().iter().map(|a| a.to_ip_addr()).filter(|ip| ip.is_ipv4()).collect();
                ips.sort_by_key(|ip| address_rank(*ip));
                let Some(ip) = ips.first() else { return };
                tracing::info!("send: found {alias} at {ip}:{} ({} addresses)", r.get_port(), ips.len());
                let dev = SendDevice {
                    id: fp.to_ascii_lowercase(),
                    alias: clean_alias(alias),
                    address: format!("{ip}:{}", r.get_port()),
                    fingerprint: fp.to_ascii_lowercase(),
                };
                self.inner.names.lock().unwrap().insert(r.get_fullname().to_string(), dev.id.clone());
                self.inner.devices.lock().unwrap().insert(dev.id.clone(), dev);
                (self.inner.emit)(SendEvent::Devices);
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                if let Some(id) = self.inner.names.lock().unwrap().remove(&fullname) {
                    self.inner.devices.lock().unwrap().remove(&id);
                    (self.inner.emit)(SendEvent::Devices);
                }
            }
            _ => {}
        }
    }

    pub fn devices(&self) -> Vec<SendDevice> {
        let mut v: Vec<_> = self.inner.devices.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.alias.to_lowercase().cmp(&b.alias.to_lowercase()).then(a.id.cmp(&b.id)));
        v
    }

    /// Add a device by `ip:port` when discovery doesn't find it. The first connection
    /// trusts the certificate it sees: compare the fingerprint on both screens.
    pub async fn add_device(&self, address: &str) -> anyhow::Result<SendDevice> {
        let address = address.trim();
        if address.parse::<SocketAddr>().is_err() {
            bail!("type the address as ip:port, for example 192.168.1.20:53333");
        }
        let (mut sender, seen) = tls::connect(address, None).await.inspect_err(|e| tracing::warn!("send: could not connect to {address}: {e:#}"))?;
        let req = Request::get("/v1/info").header("host", "ultra-instinct").body(empty_body())?;
        let resp = tokio::time::timeout(Duration::from_secs(8), sender.send_request(req)).await.context("device did not answer")??;
        if !resp.status().is_success() {
            bail!("that device is not running Ultra Instinct send ({})", resp.status());
        }
        let bytes = resp.into_body().collect().await?.to_bytes();
        let info: InfoResponse = serde_json::from_slice(&bytes).context("unexpected answer from device")?;
        let fp = seen.lock().unwrap().clone().context("no certificate seen")?;
        if !info.id.eq_ignore_ascii_case(&fp) {
            bail!("the device's certificate does not match its identity");
        }
        let dev = SendDevice { id: fp.clone(), alias: clean_alias(&info.alias), address: address.to_string(), fingerprint: fp };
        self.inner.devices.lock().unwrap().insert(dev.id.clone(), dev.clone());
        (self.inner.emit)(SendEvent::Devices);
        Ok(dev)
    }

    // ------------------------------------------------------------ offers

    pub fn pending_offers(&self) -> Vec<IncomingOffer> {
        self.inner.pending.lock().unwrap().values().map(|(o, _)| o.clone()).collect()
    }

    /// Answer an incoming offer.
    pub fn respond(&self, offer_id: &str, accept: bool) -> anyhow::Result<()> {
        let (_, tx) = self.inner.pending.lock().unwrap().remove(offer_id).context("that request is no longer waiting")?;
        let _ = tx.send(accept);
        Ok(())
    }

    // ------------------------------------------------------------ transfers

    pub fn transfers(&self) -> Vec<SendTransfer> {
        let mut v: Vec<_> = self.inner.transfers.lock().unwrap().clone();
        v.sort_by_key(|(created, _)| std::cmp::Reverse(*created));
        v.into_iter().map(|(_, t)| t).collect()
    }

    pub fn clear_finished(&self) {
        self.inner.transfers.lock().unwrap().retain(|(_, t)| matches!(t.status.as_str(), "waiting" | "sending" | "receiving"));
    }

    /// Stop a transfer, sending or receiving.
    pub fn cancel(&self, transfer_id: &str) {
        // Accepted but the file hasn't started arriving: just forget the reservation.
        let waiting = {
            let mut tokens = self.inner.tokens.lock().unwrap();
            let key = tokens.iter().find(|(_, e)| e.transfer_id == transfer_id).map(|(k, _)| k.clone());
            key.and_then(|k| tokens.remove(&k))
        };
        if waiting.is_some() {
            self.inner.fail_transfer(transfer_id, "Cancelled");
            self.inner.cancels.lock().unwrap().remove(transfer_id);
            return;
        }
        if let Some(c) = self.inner.cancels.lock().unwrap().get(transfer_id) {
            c.cancel();
        }
    }

    fn put_transfer(&self, t: SendTransfer) {
        self.inner.put_transfer(t);
    }

    /// Send `path` to a discovered device. Returns the transfer id; progress arrives as events.
    pub async fn send_file(&self, device_id: &str, path: PathBuf, pin: Option<String>) -> anyhow::Result<String> {
        let dev = self.inner.devices.lock().unwrap().get(device_id).cloned().context("that device is no longer on the network")?;
        let meta = tokio::fs::metadata(&path).await.with_context(|| format!("read {}", path.display()))?;
        if !meta.is_file() {
            bail!("only files can be sent (not folders)");
        }
        let file_name = path.file_name().and_then(|n| n.to_str()).context("bad file name")?.to_string();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let t = SendTransfer {
            id: id.clone(),
            direction: SendDirection::Outgoing,
            peer: dev.alias.clone(),
            file_name,
            size: meta.len(),
            done: 0,
            status: "waiting".into(),
            error: None,
            path: Some(path.display().to_string()),
        };
        self.put_transfer(t.clone());
        let cancel = CancellationToken::new();
        self.inner.cancels.lock().unwrap().insert(id.clone(), cancel.clone());
        let me = self.clone();
        let alias = clean_alias(&self.inner.settings.lock().unwrap().alias);
        tokio::spawn(async move {
            let mut t = t;
            let result = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled")),
                r = me.run_send(&dev, &path, &alias, pin, &mut t) => r,
            };
            match result {
                Ok(()) => {
                    t.status = "done".into();
                    t.done = t.size;
                }
                Err(e) if t.status == "declined" => {
                    t.error = Some(format!("{e:#}"));
                }
                Err(e) => {
                    t.status = "error".into();
                    t.error = Some(format!("{e:#}"));
                }
            }
            me.put_transfer(t.clone());
            me.inner.cancels.lock().unwrap().remove(&t.id);
        });
        Ok(id)
    }

    async fn run_send(&self, dev: &SendDevice, path: &Path, alias: &str, pin: Option<String>, t: &mut SendTransfer) -> anyhow::Result<()> {
        let (mut sender, _) = tls::connect(&dev.address, Some(dev.fingerprint.clone())).await?;
        let offer = OfferRequest { alias: alias.to_string(), file_name: t.file_name.clone(), size: t.size, pin: pin.filter(|p| !p.is_empty()) };
        let req = Request::post("/v1/offer")
            .header("host", "ultra-instinct")
            .header("content-type", "application/json")
            .body(full_body(serde_json::to_vec(&offer)?))?;
        // The receiver may wait for a person to click, so this can take a while.
        let resp = tokio::time::timeout(OFFER_TIMEOUT + Duration::from_secs(10), sender.send_request(req)).await.context("no answer from the other device")??;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        if status == StatusCode::TOO_MANY_REQUESTS {
            bail!("the other device has too many requests waiting");
        }
        if !status.is_success() {
            bail!("the other device refused: {}", String::from_utf8_lossy(&bytes).trim());
        }
        let answer: OfferResponse = serde_json::from_slice(&bytes).context("unexpected answer from device")?;
        let Some(token) = answer.token.filter(|_| answer.accepted) else {
            t.status = "declined".into();
            bail!("{} declined the file", dev.alias);
        };

        t.status = "sending".into();
        self.put_transfer(t.clone());
        let file = tokio::fs::File::open(path).await.with_context(|| format!("open {}", path.display()))?;
        let progress = Arc::new(AtomicU64::new(0));
        let body = file_body(file, progress.clone());
        let req = Request::put(format!("/v1/upload/{token}"))
            .header("host", "ultra-instinct")
            .header("content-length", t.size.to_string())
            .body(body)?;
        // Aborts when this future is dropped (cancelled), otherwise the task would keep
        // reporting "sending" forever and overwrite the Cancelled state.
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let reporter = {
            let me = self.clone();
            let mut snap = t.clone();
            let progress = progress.clone();
            AbortOnDrop(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    snap.done = progress.load(Ordering::Relaxed);
                    me.put_transfer(snap.clone());
                }
            }))
        };
        let resp = sender.send_request(req).await;
        drop(reporter);
        let resp = resp.context("upload interrupted")?;
        if !resp.status().is_success() {
            let msg = resp.into_body().collect().await.map(|b| String::from_utf8_lossy(&b.to_bytes()).trim().to_string()).unwrap_or_default();
            bail!("the other device rejected the file: {msg}");
        }
        Ok(())
    }
}

impl Inner {
    fn put_transfer(&self, t: SendTransfer) {
        {
            let mut all = self.transfers.lock().unwrap();
            if let Some(slot) = all.iter_mut().find(|(_, x)| x.id == t.id) {
                slot.1 = t.clone();
            } else {
                all.push((now_secs(), t.clone()));
                // Keep the list short: drop the oldest finished entries.
                if all.len() > 60
                    && let Some(i) = all.iter().position(|(_, x)| !matches!(x.status.as_str(), "waiting" | "sending" | "receiving"))
                {
                    all.remove(i);
                }
            }
        }
        (self.emit)(SendEvent::Transfer { transfer: t });
    }

    /// Mark a still-active transfer as failed.
    fn fail_transfer(&self, id: &str, msg: &str) {
        let t = self.transfers.lock().unwrap().iter().find(|(_, x)| x.id == id).map(|(_, x)| x.clone());
        if let Some(mut t) = t
            && matches!(t.status.as_str(), "waiting" | "receiving" | "sending")
        {
            t.status = "error".into();
            t.error = Some(msg.to_string());
            self.put_transfer(t);
        }
    }

    /// Drop reservations whose file never arrived (all of them, or just the old ones).
    fn expire_tokens(&self, all: bool) {
        let expired: Vec<Expected> = {
            let mut tokens = self.tokens.lock().unwrap();
            let keys: Vec<String> = tokens.iter().filter(|(_, e)| all || e.created.elapsed() >= TOKEN_TTL).map(|(k, _)| k.clone()).collect();
            keys.into_iter().filter_map(|k| tokens.remove(&k)).collect()
        };
        for e in expired {
            self.fail_transfer(&e.transfer_id, if all { "Receiving was turned off" } else { "The sender never sent the file" });
            self.cancels.lock().unwrap().remove(&e.transfer_id);
        }
    }

    fn pin_allowed(&self, ip: IpAddr) -> bool {
        let mut m = self.pin_failures.lock().unwrap();
        match m.get(&ip) {
            Some((n, at)) if *n >= PIN_ATTEMPTS => {
                if at.elapsed() > PIN_LOCKOUT {
                    m.remove(&ip);
                    true
                } else {
                    false
                }
            }
            _ => true,
        }
    }

    fn pin_failed(&self, ip: IpAddr) {
        let mut m = self.pin_failures.lock().unwrap();
        let e = m.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
    }
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

fn empty_body() -> Body {
    full_body(Vec::new())
}

fn full_body(data: Vec<u8>) -> Body {
    Full::new(Bytes::from(data)).map_err(|never| match never {}).boxed_unsync()
}

fn file_body(file: tokio::fs::File, progress: Arc<AtomicU64>) -> Body {
    let stream = futures_util::stream::unfold((file, progress), |(mut f, p)| async move {
        let mut buf = vec![0u8; CHUNK];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                p.fetch_add(n as u64, Ordering::Relaxed);
                Some((Ok::<_, io::Error>(Frame::data(Bytes::from(buf))), (f, p)))
            }
            Err(e) => Some((Err(e), (f, p))),
        }
    });
    StreamBody::new(stream).boxed_unsync()
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

async fn serve(inner: Arc<Inner>, listener: TcpListener, acceptor: tokio_rustls::TlsAcceptor, cancel: CancellationToken) {
    loop {
        let (tcp, peer) = tokio::select! {
            _ = cancel.cancelled() => return,
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(_) => continue,
            },
        };
        let Ok(permit) = inner.conn_limit.try_acquire() else { continue };
        permit.forget();
        let (inner, acceptor, cancel) = (inner.clone(), acceptor.clone(), cancel.clone());
        tokio::spawn(async move {
            let _ = handle_connection(inner.clone(), tcp, peer, acceptor, cancel).await;
            inner.conn_limit.add_permits(1);
        });
    }
}

async fn handle_connection(inner: Arc<Inner>, tcp: TcpStream, peer: SocketAddr, acceptor: tokio_rustls::TlsAcceptor, cancel: CancellationToken) -> anyhow::Result<()> {
    let tls = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await.context("TLS handshake timed out")??;
    let service = hyper::service::service_fn(move |req| {
        let inner = inner.clone();
        async move { Ok::<_, Infallible>(route(inner, peer, req).await) }
    });
    let conn = hyper::server::conn::http1::Builder::new().timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(15)).serve_connection(TokioIo::new(tls), service);
    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        r = conn => r.map_err(Into::into),
    }
}

async fn route(inner: Arc<Inner>, peer: SocketAddr, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let path = req.uri().path().to_string();
    match (req.method(), path.as_str()) {
        (&Method::GET, "/v1/info") => {
            let alias = clean_alias(&inner.settings.lock().unwrap().alias);
            json_response(StatusCode::OK, &InfoResponse { alias, id: inner.identity.fingerprint.clone(), version: "1".into() })
        }
        (&Method::POST, "/v1/offer") => offer(inner, peer, req).await,
        (&Method::PUT, p) if p.starts_with("/v1/upload/") => upload(inner, p["/v1/upload/".len()..].to_string(), req).await,
        _ => text_response(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn offer(inner: Arc<Inner>, peer: SocketAddr, req: Request<Incoming>) -> Response<Full<Bytes>> {
    // Offers are tiny JSON documents.
    let body = match http_body_util::Limited::new(req.into_body(), 8 * 1024).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return text_response(StatusCode::PAYLOAD_TOO_LARGE, "offer too large"),
    };
    let Ok(o) = serde_json::from_slice::<OfferRequest>(&body) else { return text_response(StatusCode::BAD_REQUEST, "bad offer") };
    if !inner.settings.lock().unwrap().enabled {
        return text_response(StatusCode::FORBIDDEN, "this device is not receiving");
    }
    let file_name = safe_name(&o.file_name);
    let alias = clean_alias(&o.alias);

    // Expire stale tokens, then make room.
    inner.expire_tokens(false);

    // PIN: correct and not locked out -> accept without asking.
    let my_pin = inner.settings.lock().unwrap().pin.clone();
    let mut auto = false;
    if !my_pin.is_empty()
        && let Some(given) = o.pin.as_deref().filter(|p| !p.is_empty())
        && inner.pin_allowed(peer.ip())
    {
        if same_secret(given, &my_pin) {
            auto = true;
        } else {
            inner.pin_failed(peer.ip());
        }
    }

    let accepted = if auto {
        true
    } else {
        let offer_id = uuid::Uuid::new_v4().simple().to_string();
        let offer = IncomingOffer {
            id: offer_id.clone(),
            from_alias: alias.clone(),
            from_address: peer.ip().to_string(),
            file_name: file_name.clone(),
            size: o.size,
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut p = inner.pending.lock().unwrap();
            // One question at a time per sender, and a global cap, so nobody can bury the user in prompts.
            if p.len() >= MAX_PENDING_OFFERS || p.values().any(|(x, _)| x.from_address == offer.from_address) {
                return text_response(StatusCode::TOO_MANY_REQUESTS, "too many requests waiting");
            }
            p.insert(offer_id.clone(), (offer.clone(), tx));
        }
        let _guard = PendingGuard(&inner, offer_id);
        (inner.emit)(SendEvent::Offer { offer });
        matches!(tokio::time::timeout(OFFER_TIMEOUT, rx).await, Ok(Ok(true)))
    };
    if !accepted {
        return json_response(StatusCode::OK, &OfferResponse { accepted: false, token: None });
    }

    // Reserve the destination.
    let folder = inner.folder.lock().unwrap().clone();
    if let Err(e) = tokio::fs::create_dir_all(&folder).await {
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("cannot create receive folder: {e}"));
    }
    let name = crate::manager::unique_name(&folder, &file_name);
    let dest = folder.join(&name);
    let part = folder.join(format!("{name}.uipart"));
    let transfer_id = uuid::Uuid::new_v4().simple().to_string();
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    inner.cancels.lock().unwrap().insert(transfer_id.clone(), CancellationToken::new());
    inner.tokens.lock().unwrap().insert(token.clone(), Expected { transfer_id: transfer_id.clone(), part, dest: dest.clone(), size: o.size, created: Instant::now() });
    inner.put_transfer(SendTransfer {
        id: transfer_id,
        direction: SendDirection::Incoming,
        peer: alias,
        file_name: name,
        size: o.size,
        done: 0,
        status: "receiving".into(),
        error: None,
        path: Some(dest.display().to_string()),
    });
    json_response(StatusCode::OK, &OfferResponse { accepted: true, token: Some(token) })
}

async fn upload(inner: Arc<Inner>, token: String, req: Request<Incoming>) -> Response<Full<Bytes>> {
    // Single use: a token can't be replayed.
    let Some(exp) = inner.tokens.lock().unwrap().remove(&token) else { return text_response(StatusCode::FORBIDDEN, "unknown or expired token") };
    let mut t = inner.transfers.lock().unwrap().iter().find(|(_, x)| x.id == exp.transfer_id).map(|(_, x)| x.clone());
    let Some(mut t) = t.take() else { return text_response(StatusCode::GONE, "transfer was cleared") };
    let fail = |inner: &Inner, mut t: SendTransfer, part: &Path, msg: String| {
        let _ = std::fs::remove_file(part);
        t.status = "error".into();
        t.error = Some(msg.clone());
        inner.put_transfer(t);
        text_response(StatusCode::BAD_REQUEST, &msg)
    };

    let cancel = inner.cancels.lock().unwrap().get(&exp.transfer_id).cloned().unwrap_or_default();
    let _guard = UploadGuard { inner: inner.clone(), id: exp.transfer_id.clone(), part: exp.part.clone() };
    let mut file = match tokio::fs::File::create(&exp.part).await {
        Ok(f) => f,
        Err(e) => return fail(&inner, t, &exp.part, format!("cannot write the file: {e}")),
    };
    let mut body = req.into_body();
    let mut done = 0u64;
    let mut last = Instant::now();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => {
                drop(file);
                return fail(&inner, t, &exp.part, "Cancelled".into());
            }
            n = body.frame() => n,
        };
        let frame = match next {
            None => break,
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                drop(file);
                return fail(&inner, t, &exp.part, format!("connection lost: {e}"));
            }
        };
        let Ok(data) = frame.into_data() else { continue };
        done += data.len() as u64;
        if done > exp.size {
            drop(file);
            return fail(&inner, t, &exp.part, "the sender sent more data than it announced".into());
        }
        if let Err(e) = file.write_all(&data).await {
            drop(file);
            return fail(&inner, t, &exp.part, format!("disk write failed: {e}"));
        }
        if last.elapsed() > Duration::from_millis(250) {
            last = Instant::now();
            t.done = done;
            inner.put_transfer(t.clone());
        }
    }
    if let Err(e) = file.flush().await {
        drop(file);
        return fail(&inner, t, &exp.part, format!("disk write failed: {e}"));
    }
    drop(file);
    if done != exp.size {
        return fail(&inner, t, &exp.part, format!("incomplete: got {done} of {} bytes", exp.size));
    }
    if let Err(e) = tokio::fs::rename(&exp.part, &exp.dest).await {
        return fail(&inner, t, &exp.part, format!("cannot save the file: {e}"));
    }
    t.status = "done".into();
    t.done = done;
    inner.put_transfer(t);
    text_response(StatusCode::OK, "ok")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ui-send-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A receiver listening on loopback, with a log of the events it emitted.
    struct Node {
        svc: SendService,
        events: Arc<Mutex<Vec<SendEvent>>>,
        recv_dir: PathBuf,
    }

    impl Node {
        async fn new(tag: &str, enabled: bool, pin: &str) -> Node {
            let events: Arc<Mutex<Vec<SendEvent>>> = Default::default();
            let ev = events.clone();
            let svc = SendService::new(&tmp(&format!("{tag}-id")), move |e| ev.lock().unwrap().push(e)).unwrap();
            let recv_dir = tmp(&format!("{tag}-recv"));
            let s = SendSettings { enabled, alias: format!("Node-{tag}"), pin: pin.into(), folder: recv_dir.display().to_string() };
            svc.apply_settings(s, recv_dir.clone(), false).await.unwrap();
            Node { svc, events, recv_dir }
        }

        fn address(&self) -> String {
            format!("127.0.0.1:{}", self.svc.status().port)
        }

        /// Answer every incoming offer with `accept` (what a person clicking would do).
        fn auto_answer(&self, accept: bool) {
            let (svc, events) = (self.svc.clone(), self.events.clone());
            tokio::spawn(async move {
                let mut answered = 0;
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let offers: Vec<IncomingOffer> = events
                        .lock()
                        .unwrap()
                        .iter()
                        .filter_map(|e| if let SendEvent::Offer { offer } = e { Some(offer.clone()) } else { None })
                        .collect();
                    while answered < offers.len() {
                        let _ = svc.respond(&offers[answered].id, accept);
                        answered += 1;
                    }
                }
            });
        }

        fn offers_seen(&self) -> usize {
            self.events.lock().unwrap().iter().filter(|e| matches!(e, SendEvent::Offer { .. })).count()
        }
    }

    async fn wait_status(svc: &SendService, id: &str, want: &str) -> SendTransfer {
        for _ in 0..500 {
            if let Some(t) = svc.transfers().into_iter().find(|t| t.id == id)
                && t.status == want
            {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("transfer {id} never reached {want}: {:?}", svc.transfers());
    }

    fn make_file(dir: &Path, name: &str, len: usize) -> (PathBuf, Vec<u8>) {
        // Deterministic, non-repeating-ish content.
        let data: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let p = dir.join(name);
        std::fs::write(&p, &data).unwrap();
        (p, data)
    }

    #[tokio::test]
    async fn pin_accepts_without_a_prompt_and_file_arrives_intact() {
        let rx = Node::new("a", true, "482913").await;
        let tx = Node::new("b", false, "").await;
        let dev = tx.svc.add_device(&rx.address()).await.unwrap();
        assert_eq!(dev.fingerprint, rx.svc.fingerprint(), "the sender learned the receiver's real identity");
        assert_eq!(dev.alias, "Node-a");

        let (path, data) = make_file(&tmp("src"), "big.bin", 5 * 1024 * 1024 + 123);
        let id = tx.svc.send_file(&dev.id, path, Some("482913".into())).await.unwrap();
        let done = wait_status(&tx.svc, &id, "done").await;
        assert_eq!(done.done, data.len() as u64);
        assert_eq!(rx.offers_seen(), 0, "a correct PIN is accepted without asking");
        let got = std::fs::read(rx.recv_dir.join("big.bin")).unwrap();
        assert_eq!(Sha256::digest(&got), Sha256::digest(&data), "received bytes must match");
        assert!(!rx.recv_dir.join("big.bin.uipart").exists(), "no partial file left behind");
    }

    #[tokio::test]
    async fn without_a_pin_the_receiver_is_asked_and_can_decline() {
        let rx = Node::new("c", true, "").await;
        let tx = Node::new("d", false, "").await;
        let dev = tx.svc.add_device(&rx.address()).await.unwrap();
        let (path, data) = make_file(&tmp("src2"), "note.txt", 4096);

        rx.auto_answer(true);
        let id = tx.svc.send_file(&dev.id, path.clone(), None).await.unwrap();
        wait_status(&tx.svc, &id, "done").await;
        assert_eq!(rx.offers_seen(), 1);
        assert_eq!(std::fs::read(rx.recv_dir.join("note.txt")).unwrap(), data);

        // Same name again: never overwrite what is already there.
        let id = tx.svc.send_file(&dev.id, path.clone(), None).await.unwrap();
        wait_status(&tx.svc, &id, "done").await;
        assert!(rx.recv_dir.join("note (1).txt").exists());

        // A receiver that says no gets nothing written.
        let rx2 = Node::new("e", true, "").await;
        let dev2 = tx.svc.add_device(&rx2.address()).await.unwrap();
        rx2.auto_answer(false);
        let id = tx.svc.send_file(&dev2.id, path, None).await.unwrap();
        let t = wait_status(&tx.svc, &id, "declined").await;
        assert!(t.error.unwrap().contains("declined"));
        assert_eq!(std::fs::read_dir(&rx2.recv_dir).map(|d| d.count()).unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn a_device_with_a_different_certificate_is_refused() {
        let real = Node::new("f", true, "1234").await;
        let imposter = Node::new("g", true, "1234").await;
        let tx = Node::new("h", false, "").await;
        // Pretend discovery told us `real`'s fingerprint, but the address is the imposter's.
        tx.svc.inner.devices.lock().unwrap().insert(
            "x".into(),
            SendDevice { id: "x".into(), alias: "Real".into(), address: imposter.address(), fingerprint: real.svc.fingerprint() },
        );
        let (path, _) = make_file(&tmp("src3"), "s.bin", 1024);
        let id = tx.svc.send_file("x", path, Some("1234".into())).await.unwrap();
        let t = wait_status(&tx.svc, &id, "error").await;
        assert!(t.error.unwrap().to_lowercase().contains("secure connection"), "pinned certificate must not match");
        assert_eq!(std::fs::read_dir(&imposter.recv_dir).map(|d| d.count()).unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn repeated_wrong_pins_turn_auto_accept_off() {
        let rx = Node::new("i", true, "909090").await;
        let tx = Node::new("j", false, "").await;
        let dev = tx.svc.add_device(&rx.address()).await.unwrap();
        let (path, _) = make_file(&tmp("src4"), "p.bin", 2048);
        rx.auto_answer(false);
        for _ in 0..PIN_ATTEMPTS {
            let id = tx.svc.send_file(&dev.id, path.clone(), Some("000000".into())).await.unwrap();
            wait_status(&tx.svc, &id, "declined").await;
        }
        assert_eq!(rx.offers_seen(), PIN_ATTEMPTS as usize, "wrong PINs fall back to asking the user");
        // Now even the right PIN must go through the prompt (and gets declined by our auto-answer).
        let id = tx.svc.send_file(&dev.id, path, Some("909090".into())).await.unwrap();
        wait_status(&tx.svc, &id, "declined").await;
        assert_eq!(rx.offers_seen(), PIN_ATTEMPTS as usize + 1, "locked out: the correct PIN no longer skips the prompt");
    }

    #[tokio::test]
    async fn uploads_are_checked_against_the_announced_size_and_token() {
        let rx = Node::new("k", true, "777777").await;
        // Announce 10 bytes, then send 20.
        let (mut s, _) = tls::connect(&rx.address(), None).await.unwrap();
        let offer = OfferRequest { alias: "Liar".into(), file_name: "../../evil.txt".into(), size: 10, pin: Some("777777".into()) };
        let req = Request::post("/v1/offer").header("host", "x").body(full_body(serde_json::to_vec(&offer).unwrap())).unwrap();
        let resp = s.send_request(req).await.unwrap();
        let ans: OfferResponse = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let token = ans.token.unwrap();
        let req = Request::put(format!("/v1/upload/{token}")).header("host", "x").body(full_body(vec![7u8; 20])).unwrap();
        let resp = s.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "more data than announced is rejected");
        assert!(!rx.recv_dir.join("evil.txt").exists());
        assert_eq!(std::fs::read_dir(&rx.recv_dir).unwrap().count(), 0, "name stays inside the receive folder and nothing partial remains");

        // The token was single-use, and unknown tokens are refused.
        let (mut s, _) = tls::connect(&rx.address(), None).await.unwrap();
        for t in [token.as_str(), "bogus"] {
            let req = Request::put(format!("/v1/upload/{t}")).header("host", "x").body(full_body(vec![1u8; 10])).unwrap();
            assert_eq!(s.send_request(req).await.unwrap().status(), StatusCode::FORBIDDEN);
        }
    }

    /// Start an upload that never finishes: returns the incoming transfer id and the open request.
    async fn stalled_upload(rx: &Node, size: u64) -> (String, tokio::task::JoinHandle<Option<StatusCode>>) {
        let (mut s, _) = tls::connect(&rx.address(), None).await.unwrap();
        let offer = OfferRequest { alias: "Slow".into(), file_name: "slow.bin".into(), size, pin: Some("5555".into()) };
        let req = Request::post("/v1/offer").header("host", "x").body(full_body(serde_json::to_vec(&offer).unwrap())).unwrap();
        let resp = s.send_request(req).await.unwrap();
        let ans: OfferResponse = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let token = ans.token.unwrap();
        let (tx, mut chan) = tokio::sync::mpsc::channel::<Bytes>(4);
        tx.send(Bytes::from(vec![1u8; 1000])).await.unwrap();
        let stream = futures_util::stream::poll_fn(move |cx| chan.poll_recv(cx).map(|o| o.map(|b| Ok::<_, io::Error>(Frame::data(b)))));
        let req = Request::put(format!("/v1/upload/{token}")).header("host", "x").body(StreamBody::new(stream).boxed_unsync()).unwrap();
        let task = tokio::spawn(async move {
            let _keep_open = tx; // never finishes the body
            s.send_request(req).await.ok().map(|r| r.status())
        });
        for _ in 0..200 {
            if let Some(t) = rx.svc.transfers().into_iter().find(|t| t.direction == SendDirection::Incoming && t.status == "receiving" && t.done > 0) {
                return (t.id, task);
            }
            // `done` only updates every 250 ms; the part file existing is enough to know it started.
            if std::fs::read_dir(&rx.recv_dir).map(|d| d.count()).unwrap_or(0) > 0
                && let Some(t) = rx.svc.transfers().into_iter().find(|t| t.direction == SendDirection::Incoming && t.status == "receiving")
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
                return (t.id, task);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("upload never started");
    }

    #[tokio::test]
    async fn cancelling_an_incoming_transfer_stops_it_and_cleans_up() {
        let rx = Node::new("o", true, "5555").await;
        let (id, task) = stalled_upload(&rx, 10_000).await;
        rx.svc.cancel(&id);
        let t = wait_status(&rx.svc, &id, "error").await;
        assert_eq!(t.error.as_deref(), Some("Cancelled"));
        let status = tokio::time::timeout(Duration::from_secs(5), task).await.expect("the sender's request must end").unwrap();
        assert_eq!(status, Some(StatusCode::BAD_REQUEST));
        assert_eq!(std::fs::read_dir(&rx.recv_dir).unwrap().count(), 0, "partial file removed");
    }

    #[tokio::test]
    async fn turning_receive_off_stops_transfers_in_flight() {
        let rx = Node::new("p", true, "5555").await;
        let (id, _task) = stalled_upload(&rx, 10_000).await;
        rx.svc.apply_settings(SendSettings { enabled: false, ..Default::default() }, rx.recv_dir.clone(), false).await.unwrap();
        let t = wait_status(&rx.svc, &id, "error").await;
        assert!(t.error.unwrap().contains("interrupted"));
        assert_eq!(std::fs::read_dir(&rx.recv_dir).unwrap().count(), 0, "partial file removed");

        // An accepted offer whose file never started is also closed out and can be cancelled.
        let rx = Node::new("q", true, "5555").await;
        let (mut s, _) = tls::connect(&rx.address(), None).await.unwrap();
        let offer = OfferRequest { alias: "Idle".into(), file_name: "idle.bin".into(), size: 5, pin: Some("5555".into()) };
        let req = Request::post("/v1/offer").header("host", "x").body(full_body(serde_json::to_vec(&offer).unwrap())).unwrap();
        s.send_request(req).await.unwrap().into_body().collect().await.unwrap();
        let id = rx.svc.transfers().into_iter().find(|t| t.status == "receiving").unwrap().id;
        rx.svc.cancel(&id);
        assert_eq!(wait_status(&rx.svc, &id, "error").await.error.as_deref(), Some("Cancelled"));
    }

    #[tokio::test]
    async fn turning_receive_off_closes_the_port() {
        let rx = Node::new("l", true, "").await;
        let addr = rx.address();
        assert!(rx.svc.status().listening);
        rx.svc.apply_settings(SendSettings { enabled: false, ..Default::default() }, rx.recv_dir.clone(), false).await.unwrap();
        assert!(!rx.svc.status().listening);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(tls::connect(&addr, None).await.is_err(), "nothing should be listening any more");
    }

    /// Needs a real network with multicast, so it is opt-in:
    /// `cargo test -p ui-core --lib mdns_discovery -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn mdns_discovery_finds_an_advertising_device() {
        let rx = Node::new("m", true, "").await;
        // Re-apply with advertising on (Node::new keeps it off for the loopback tests).
        let s = SendSettings { enabled: false, alias: "Node-m".into(), pin: String::new(), folder: rx.recv_dir.display().to_string() };
        rx.svc.apply_settings(s.clone(), rx.recv_dir.clone(), true).await.unwrap();
        rx.svc.apply_settings(SendSettings { enabled: true, ..s }, rx.recv_dir.clone(), true).await.unwrap();
        let tx = Node::new("n", false, "").await;
        tx.svc.scan(true).unwrap();
        let mut found = None;
        for _ in 0..200 {
            if let Some(d) = tx.svc.devices().into_iter().find(|d| d.alias == "Node-m") {
                found = Some(d);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let d = found.expect("the advertising device should appear within 20 s");
        println!("discovered {} at {} fp {}", d.alias, d.address, d.fingerprint);
        assert_eq!(d.fingerprint, rx.svc.fingerprint());
        tx.svc.scan(false).unwrap();
    }

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("../../evil.txt"), "evil.txt");
        assert_eq!(safe_name("C:\\Windows\\x.dll"), "x.dll");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com1"), "_com1");
        assert_eq!(safe_name("ok.txt"), "ok.txt");
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(address_rank(ip("192.168.1.5")) < address_rank(ip("8.8.8.8")));
        assert!(address_rank(ip("8.8.8.8")) < address_rank(ip("169.254.1.1")));
        assert!(address_rank(ip("169.254.1.1")) < address_rank(ip("127.0.0.1")));
        assert!(same_secret("abc", "abc") && !same_secret("abc", "abd") && !same_secret("abc", "abcd"));
    }
}
