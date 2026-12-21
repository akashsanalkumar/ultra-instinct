//! Download manager: persistence, queues, schedules, categories, adapter
//! settings + data caps, and running every download kind.
//!
//! The UI (Tauri) and the local IPC server both talk to one [`Manager`].

mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{Datelike, Local, Timelike};
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use ui_ipc::{
    AdapterSettings, AdapterView, AddDownloadRequest, CapPeriod, CategoryInfo, DownloadEvent, DownloadKind,
    DownloadStatus, DownloadView, ExtraSettings, FormatOption, LaneView, QueueInfo, ToolsStatus, TorrentPreview, VideoProbe,
};

use crate::db::DbHandle;
use crate::disk::Checksum;
use crate::net::{self, routed::Route};
use crate::scheduler::{self, Lane, Options, Progress, RateLimiter};
use crate::transfer::{hls, http::RequestSpec, media};

pub use store::period_keys;

// ---------------------------------------------------------------------------
// Torrent backend (implemented by ui-torrent in the app; keeps librqbit out of ui-core)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct TorrentStatus {
    pub total: u64,
    pub done: u64,
    pub download_bps: u64,
    pub peers: u32,
    pub finished: bool,
    pub error: Option<String>,
    pub name: Option<String>,
}

pub trait TorrentBackend: Send + Sync {
    fn preview(&self, url: String) -> BoxFuture<'static, anyhow::Result<TorrentPreview>>;
    /// Start (or re-attach to) a torrent; returns a backend id.
    fn start(&self, url: String, out_dir: PathBuf, only_files: Option<Vec<usize>>) -> BoxFuture<'static, anyhow::Result<usize>>;
    fn status(&self, id: usize) -> Option<TorrentStatus>;
    /// Stop and forget the torrent; data stays on disk unless `delete_files`.
    fn stop(&self, id: usize, delete_files: bool) -> BoxFuture<'static, anyhow::Result<()>>;
}

// ---------------------------------------------------------------------------

/// How downloads pick network adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    /// Multi-adapter when 2+ adapters are usable, else the OS default route.
    Auto,
    /// Always pin to each enabled adapter.
    Multi,
    /// Never pin: one lane through the OS default route (works behind kill-switch VPNs).
    System,
}

impl RoutingMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "multi" => Self::Multi,
            "system" => Self::System,
            _ => Self::Auto,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Multi => "multi",
            Self::System => "system",
        }
    }
}

pub type EventSink = Arc<dyn Fn(DownloadEvent) + Send + Sync>;

pub struct ManagerConfig {
    pub default_dir: PathBuf,
    pub tick: Duration,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
        Self { default_dir: home.unwrap_or_else(|| ".".into()).join("Downloads"), tick: Duration::from_secs(1) }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Rec {
    pub view: DownloadView,
    pub headers: Vec<(String, String)>,
    pub checksum: Option<String>,
    pub format: Option<String>,
    pub audio_url: Option<String>,
    pub only_files: Option<Vec<u32>>,
    pub mirrors: Vec<String>,
    pub position: i64,
}

struct Running {
    cancel: CancellationToken,
    lane_flags: HashMap<u32, Arc<AtomicBool>>,
    /// Pause (not cancel/remove) was requested.
    pausing: Arc<AtomicBool>,
}

struct AdapterRt {
    settings: AdapterSettings,
    /// Live bytes not yet flushed to the DB.
    pending: Arc<AtomicU64>,
    /// Bytes used this cap period (DB + flushed).
    used: u64,
    /// Remaining cap, shared by every running download on this adapter.
    cap_remaining: Option<Arc<AtomicU64>>,
}

struct State {
    downloads: HashMap<String, Rec>,
    running: HashMap<String, Running>,
    queues: HashMap<String, (QueueInfo, Arc<RateLimiter>)>,
    categories: Vec<CategoryInfo>,
    adapters: HashMap<String, AdapterRt>,
    routing: RoutingMode,
    default_dir: PathBuf,
    proxy: String,
    extras: ExtraSettings,
}

struct Inner {
    db: DbHandle,
    emit: EventSink,
    state: Mutex<State>,
    torrent: Option<Arc<dyn TorrentBackend>>,
    shutdown: CancellationToken,
}

#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Manager {
    pub async fn start(
        db: DbHandle,
        cfg: ManagerConfig,
        emit: EventSink,
        torrent: Option<Arc<dyn TorrentBackend>>,
    ) -> anyhow::Result<Self> {
        store::seed_defaults(&db).await?;
        let mut downloads = store::load_downloads(&db).await?;
        // Anything that was running when the app closed resumes automatically.
        for r in downloads.values_mut() {
            if matches!(r.view.status, DownloadStatus::Downloading | DownloadStatus::Probing) {
                r.view.status = DownloadStatus::Queued;
            }
            r.view.speed_bps = 0;
            r.view.lanes.clear();
        }
        let queues = store::load_queues(&db)
            .await?
            .into_iter()
            .map(|q| {
                let lim = Arc::new(RateLimiter::new(q.speed_limit_bps));
                (q.id.clone(), (q, lim))
            })
            .collect();
        let categories = store::load_categories(&db).await?;
        let settings = store::load_settings(&db).await?;
        let routing = RoutingMode::parse(settings.get("routing_mode").map(String::as_str).unwrap_or("auto"));
        let default_dir = settings.get("default_dir").map(PathBuf::from).unwrap_or(cfg.default_dir);
        let proxy = settings.get("proxy").cloned().unwrap_or_default();
        crate::net::proxy::set_global(crate::net::proxy::Proxy::parse(&proxy));
        let extras: ExtraSettings = settings.get("extras").and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        crate::net::hostlimit::set_limit(extras.per_host_limit);

        let mgr = Self {
            inner: Arc::new(Inner {
                db,
                emit,
                state: Mutex::new(State {
                    downloads,
                    running: HashMap::new(),
                    queues,
                    categories,
                    adapters: HashMap::new(),
                    routing,
                    default_dir,
                    proxy,
                    extras,
                }),
                torrent,
                shutdown: CancellationToken::new(),
            }),
        };
        mgr.refresh_adapters().await?;
        let m = mgr.clone();
        let tick = cfg.tick;
        tokio::spawn(async move { m.run_loop(tick).await });
        Ok(mgr)
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let running: Vec<CancellationToken> =
            self.inner.state.lock().unwrap().running.values().map(|r| r.cancel.clone()).collect();
        for c in running {
            c.cancel();
        }
        let _ = self.flush_usage().await;
        // Persist final progress (running downloads restart as queued next launch).
        let recs: Vec<Rec> = self.inner.state.lock().unwrap().downloads.values().cloned().collect();
        for r in recs {
            let _ = store::save_download(&self.inner.db, &r).await;
        }
    }

    // ---------------------------------------------------------------- queries

    pub fn list(&self) -> Vec<DownloadView> {
        let st = self.inner.state.lock().unwrap();
        let mut v: Vec<_> = st.downloads.values().map(|r| r.view.clone()).collect();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        v
    }

    pub fn get(&self, id: &str) -> Option<DownloadView> {
        self.inner.state.lock().unwrap().downloads.get(id).map(|r| r.view.clone())
    }

    pub fn queues(&self) -> Vec<QueueInfo> {
        let st = self.inner.state.lock().unwrap();
        let mut q: Vec<_> = st.queues.values().map(|(q, _)| q.clone()).collect();
        q.sort_by(|a, b| (a.id != "main").cmp(&(b.id != "main")).then(a.name.cmp(&b.name)));
        q
    }

    pub fn categories(&self) -> Vec<CategoryInfo> {
        self.inner.state.lock().unwrap().categories.clone()
    }

    pub fn routing_mode(&self) -> RoutingMode {
        self.inner.state.lock().unwrap().routing
    }

    pub fn default_dir(&self) -> PathBuf {
        self.inner.state.lock().unwrap().default_dir.clone()
    }

    pub fn tools(&self) -> ToolsStatus {
        ToolsStatus {
            ytdlp: media::find_tool("yt-dlp").map(|p| p.display().to_string()),
            ffmpeg: media::find_tool("ffmpeg").map(|p| p.display().to_string()),
        }
    }

    // ---------------------------------------------------------------- settings

    pub async fn set_routing_mode(&self, mode: RoutingMode) -> anyhow::Result<()> {
        self.inner.state.lock().unwrap().routing = mode;
        store::set_setting(&self.inner.db, "routing_mode", mode.as_str()).await
    }

    pub fn proxy(&self) -> String {
        self.inner.state.lock().unwrap().proxy.clone()
    }

    /// `socks5://[user:pass@]host:port`, `http://host:port`, or empty for none.
    pub async fn set_proxy(&self, proxy: &str) -> anyhow::Result<()> {
        let proxy = proxy.trim();
        let parsed = crate::net::proxy::Proxy::parse(proxy);
        if !proxy.is_empty() && parsed.is_none() {
            bail!("proxy must look like socks5://host:port or http://host:port");
        }
        crate::net::proxy::set_global(parsed);
        self.inner.state.lock().unwrap().proxy = proxy.to_string();
        store::set_setting(&self.inner.db, "proxy", proxy).await
    }

    pub fn extras(&self) -> ExtraSettings {
        self.inner.state.lock().unwrap().extras.clone()
    }

    /// Per-host limit, archive, video, sound and send settings.
    pub async fn set_extras(&self, mut e: ExtraSettings) -> anyhow::Result<()> {
        e.per_host_limit = e.per_host_limit.min(128);
        if !["off", "remove", "mark"].contains(&e.video.sponsorblock.as_str()) {
            bail!("SponsorBlock must be off, remove or mark");
        }
        if !["srt", "vtt", "ass"].contains(&e.video.subtitle_format.as_str()) {
            bail!("subtitle format must be srt, vtt or ass");
        }
        e.video.subtitle_langs = e.video.subtitle_langs.trim().to_string();
        if e.video.subtitle_langs.is_empty() {
            e.video.subtitle_langs = "en.*".into();
        }
        e.video.file_template = e.video.file_template.trim().to_string();
        if e.video.file_template.is_empty() {
            e.video.file_template = "%(title)s.%(ext)s".into();
        }
        if !e.video.file_template.contains("%(ext)s") {
            bail!("the file name template must contain %(ext)s");
        }
        // The template is joined onto the download folder: keep it inside.
        let t = &e.video.file_template;
        if t.contains("..") || t.starts_with(['/', '\\']) || t.contains(':') {
            bail!("the file name template must be a relative path inside the download folder");
        }
        e.video.cookies_from_browser = e.video.cookies_from_browser.trim().to_ascii_lowercase();
        if !e.video.cookies_from_browser.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("browser name for cookies must be letters only, like chrome or firefox");
        }
        e.archives.passwords.retain(|p| !p.is_empty());
        e.send.alias = e.send.alias.trim().chars().take(40).collect();
        if e.send.alias.is_empty() {
            e.send.alias = ExtraSettings::default().send.alias;
        }
        e.send.pin = e.send.pin.trim().to_string();
        crate::net::hostlimit::set_limit(e.per_host_limit);
        let json = serde_json::to_string(&e)?;
        self.inner.state.lock().unwrap().extras = e;
        store::set_setting(&self.inner.db, "extras", &json).await
    }

    // ---------------------------------------------------------------- site grabber

    /// Crawl a site over the first usable lane.
    pub async fn grab(
        &self,
        opts: crate::grabber::GrabOptions,
        on_progress: impl Fn(u32, u32) + Send + Sync + 'static,
        cancel: CancellationToken,
    ) -> anyhow::Result<crate::grabber::GrabResult> {
        let route = {
            let st = self.inner.state.lock().unwrap();
            build_lanes(&st).into_iter().next().map(|l| l.route).unwrap_or_else(Route::system_default)
        };
        crate::grabber::crawl(&opts, route, vec![], on_progress, cancel).await
    }

    pub async fn grab_projects(&self) -> anyhow::Result<Vec<crate::grabber::GrabProject>> {
        store::load_grab_projects(&self.inner.db).await
    }

    pub async fn save_grab_project(&self, mut p: crate::grabber::GrabProject) -> anyhow::Result<crate::grabber::GrabProject> {
        if p.id.is_empty() {
            p.id = uuid::Uuid::new_v4().simple().to_string();
        }
        p.updated_at = now_secs() as f64;
        store::save_grab_project(&self.inner.db, &p).await?;
        Ok(p)
    }

    pub async fn delete_grab_project(&self, id: &str) -> anyhow::Result<()> {
        store::delete_grab_project(&self.inner.db, id).await
    }

    pub async fn set_default_dir(&self, dir: PathBuf) -> anyhow::Result<()> {
        self.inner.state.lock().unwrap().default_dir = dir.clone();
        store::set_setting(&self.inner.db, "default_dir", &dir.to_string_lossy()).await
    }

    pub async fn save_queue(&self, q: QueueInfo) -> anyhow::Result<QueueInfo> {
        let mut q = q;
        if q.id.is_empty() {
            q.id = uuid::Uuid::new_v4().simple().to_string();
        }
        q.max_concurrent = q.max_concurrent.clamp(1, 32);
        store::save_queue(&self.inner.db, &q).await?;
        let mut st = self.inner.state.lock().unwrap();
        match st.queues.get_mut(&q.id) {
            Some((info, lim)) => {
                lim.set_rate(q.speed_limit_bps);
                *info = q.clone();
            }
            None => {
                st.queues.insert(q.id.clone(), (q.clone(), Arc::new(RateLimiter::new(q.speed_limit_bps))));
            }
        }
        Ok(q)
    }

    pub async fn delete_queue(&self, id: &str) -> anyhow::Result<()> {
        if id == "main" {
            bail!("the Main queue cannot be deleted");
        }
        store::delete_queue(&self.inner.db, id).await?;
        let moved: Vec<String> = {
            let mut st = self.inner.state.lock().unwrap();
            st.queues.remove(id);
            st.downloads
                .values_mut()
                .filter(|r| r.view.queue_id == id)
                .map(|r| {
                    r.view.queue_id = "main".into();
                    r.view.id.clone()
                })
                .collect()
        };
        for d in moved {
            self.persist_and_emit(&d).await;
        }
        Ok(())
    }

    pub async fn save_category(&self, c: CategoryInfo) -> anyhow::Result<CategoryInfo> {
        let mut c = c;
        if c.id.is_empty() {
            c.id = uuid::Uuid::new_v4().simple().to_string();
        }
        c.extensions = c.extensions.iter().map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
        store::save_category(&self.inner.db, &c).await?;
        let mut st = self.inner.state.lock().unwrap();
        match st.categories.iter_mut().find(|x| x.id == c.id) {
            Some(x) => *x = c.clone(),
            None => st.categories.push(c.clone()),
        }
        Ok(c)
    }

    pub async fn delete_category(&self, id: &str) -> anyhow::Result<()> {
        store::delete_category(&self.inner.db, id).await?;
        self.inner.state.lock().unwrap().categories.retain(|c| c.id != id);
        Ok(())
    }

    // ---------------------------------------------------------------- adapters

    /// Re-scan adapters and merge with saved settings.
    pub async fn refresh_adapters(&self) -> anyhow::Result<()> {
        let found = tokio::task::spawn_blocking(net::list_adapters).await??;
        let saved = store::load_adapter_settings(&self.inner.db).await?;
        let keys = period_keys(Local::now());
        let mut used_map = HashMap::new();
        for a in &found {
            let s = saved.get(&a.mac).cloned().unwrap_or_else(|| default_settings(&a.mac));
            let key = keys.for_period(s.cap_period);
            let used = store::usage(&self.inner.db, &a.mac, &key).await?;
            used_map.insert(a.mac.clone(), (s, used));
        }
        let mut st = self.inner.state.lock().unwrap();
        for (mac, (s, used)) in used_map {
            let rt = st.adapters.entry(mac.clone()).or_insert_with(|| AdapterRt {
                settings: s.clone(),
                pending: Arc::new(AtomicU64::new(0)),
                used,
                cap_remaining: None,
            });
            rt.settings = s;
            rt.used = used;
            let pending = rt.pending.load(Ordering::Relaxed);
            match (rt.settings.cap_bytes, &rt.cap_remaining) {
                (Some(cap), Some(r)) => r.store(cap.saturating_sub(used + pending), Ordering::Relaxed),
                (Some(cap), None) => rt.cap_remaining = Some(Arc::new(AtomicU64::new(cap.saturating_sub(used + pending)))),
                (None, _) => rt.cap_remaining = None,
            }
        }
        Ok(())
    }

    pub async fn adapters(&self) -> anyhow::Result<Vec<AdapterView>> {
        self.refresh_adapters().await?;
        let found = tokio::task::spawn_blocking(net::list_adapters).await??;
        let st = self.inner.state.lock().unwrap();
        // Shared subnet+gateway warning (two tethers on 192.168.42.x).
        let mut subnets: HashMap<String, Vec<String>> = HashMap::new();
        for a in found.iter().filter(|a| a.has_gateway) {
            for ip in &a.ipv4 {
                let net = ip.rsplit_once('.').map(|x| x.0).unwrap_or(ip).to_string();
                subnets.entry(net).or_default().push(a.friendly_name.clone());
            }
        }
        Ok(found
            .into_iter()
            .map(|a| {
                let rt = st.adapters.get(&a.mac);
                let settings = rt.map(|r| r.settings.clone()).unwrap_or_else(|| default_settings(&a.mac));
                let used = rt.map(|r| r.used + r.pending.load(Ordering::Relaxed)).unwrap_or(0);
                let warning = a.ipv4.iter().find_map(|ip| {
                    let net = ip.rsplit_once('.').map(|x| x.0).unwrap_or(ip);
                    let others: Vec<&String> =
                        subnets.get(net)?.iter().filter(|n| **n != a.friendly_name).collect();
                    (!others.is_empty() && a.has_gateway).then(|| {
                        format!(
                            "Shares subnet {net}.x with {}; traffic is pinned per adapter, but if speeds look identical the adapters may share one upstream.",
                            others.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                        )
                    })
                });
                AdapterView { info: a, settings, used_bytes: used, warning }
            })
            .collect())
    }

    pub async fn save_adapter_settings(&self, s: AdapterSettings) -> anyhow::Result<()> {
        let mut s = s;
        s.streams = s.streams.clamp(1, 32);
        store::save_adapter_settings(&self.inner.db, &s).await?;
        if let Some(rt) = self.inner.state.lock().unwrap().adapters.get_mut(&s.mac) {
            rt.settings = s.clone();
        }
        self.refresh_adapters().await
    }

    pub async fn reset_adapter_usage(&self, mac: &str) -> anyhow::Result<()> {
        store::reset_usage(&self.inner.db, mac).await?;
        if let Some(rt) = self.inner.state.lock().unwrap().adapters.get_mut(mac) {
            rt.pending.store(0, Ordering::Relaxed);
            rt.used = 0;
        }
        self.refresh_adapters().await
    }

    /// Toggle one adapter for one running download.
    pub fn set_lane_enabled(&self, id: &str, if_index: u32, enabled: bool) -> anyhow::Result<()> {
        let st = self.inner.state.lock().unwrap();
        let r = st.running.get(id).context("download is not running")?;
        r.lane_flags.get(&if_index).context("adapter is not part of this download")?.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    // ---------------------------------------------------------------- add / control

    pub async fn add(&self, req: AddDownloadRequest) -> anyhow::Result<DownloadView> {
        let url = req.url.trim().to_string();
        if url.is_empty() {
            bail!("empty URL");
        }
        let kind = req.kind.unwrap_or_else(|| DownloadKind::guess(&url));
        let scheme_ok = match kind {
            DownloadKind::Torrent => true,
            DownloadKind::Ftp => url.starts_with("ftp://") || url.starts_with("ftps://"),
            _ => url.starts_with("http://") || url.starts_with("https://"),
        };
        if !scheme_ok {
            bail!("unsupported URL scheme: {url}");
        }
        let mut headers = Vec::new();
        if let Some(r) = req.referer.as_deref().filter(|s| !s.is_empty()) {
            headers.push(("Referer".to_string(), r.to_string()));
        }
        if let Some(c) = req.cookies.as_deref().filter(|s| !s.is_empty()) {
            headers.push(("Cookie".to_string(), c.to_string()));
        }
        if let Some(ua) = req.user_agent.as_deref().filter(|s| !s.is_empty()) {
            headers.push(("User-Agent".to_string(), ua.to_string()));
        }
        if let Some(c) = &req.checksum
            && Checksum::parse(c).is_none() {
                bail!("checksum must be md5:<32 hex> or sha256:<64 hex>");
            }

        let (queue_id, file_name, category, save_dir) = {
            let st = self.inner.state.lock().unwrap();
            let queue_id = req.queue_id.clone().filter(|q| st.queues.contains_key(q)).unwrap_or_else(|| "main".into());
            let file_name = req
                .file_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .map(|s| scheduler::sanitize_file_name(&s))
                .unwrap_or_else(|| guess_name(&url, kind));
            let category = categorize(&st.categories, &file_name);
            let save_dir = req
                .save_dir
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| category_dir(&st, category).display().to_string());
            (queue_id, file_name, category.map(|c| c.name.clone()), save_dir)
        };

        let rec = Rec {
            view: DownloadView {
                id: uuid::Uuid::new_v4().simple().to_string(),
                kind,
                url,
                file_name,
                save_dir,
                total_bytes: None,
                downloaded_bytes: 0,
                status: if req.start_paused == Some(true) { DownloadStatus::Paused } else { DownloadStatus::Queued },
                speed_bps: 0,
                eta_secs: None,
                error: None,
                queue_id,
                category,
                lanes: vec![],
                created_at: now_secs(),
            },
            headers,
            checksum: req.checksum.clone(),
            format: req.format.clone(),
            audio_url: req.audio_url.clone(),
            only_files: req.only_files.clone(),
            mirrors: req.mirrors.clone().unwrap_or_default().into_iter().map(|m| m.trim().to_string()).filter(|m| m.starts_with("http")).collect(),
            position: now_secs(),
        };
        store::save_download(&self.inner.db, &rec).await?;
        let view = rec.view.clone();
        self.inner.state.lock().unwrap().downloads.insert(view.id.clone(), rec);
        (self.inner.emit)(DownloadEvent::Updated { download: view.clone() });
        self.kick();
        Ok(view)
    }

    pub async fn pause(&self, id: &str) -> anyhow::Result<()> {
        let running = {
            let mut st = self.inner.state.lock().unwrap();
            let r = st.downloads.get_mut(id).context("unknown download")?;
            if matches!(r.view.status, DownloadStatus::Completed) {
                return Ok(());
            }
            r.view.status = DownloadStatus::Paused;
            r.view.speed_bps = 0;
            st.running.get(id).map(|r| {
                r.pausing.store(true, Ordering::Relaxed);
                r.cancel.clone()
            })
        };
        if let Some(c) = running {
            c.cancel();
        }
        self.persist_and_emit(id).await;
        Ok(())
    }

    /// Resume a paused / failed download (puts it back in its queue).
    pub async fn resume(&self, id: &str) -> anyhow::Result<()> {
        {
            let mut st = self.inner.state.lock().unwrap();
            let r = st.downloads.get_mut(id).context("unknown download")?;
            if matches!(r.view.status, DownloadStatus::Paused | DownloadStatus::Error) {
                r.view.status = DownloadStatus::Queued;
                r.view.error = None;
            }
        }
        self.persist_and_emit(id).await;
        self.kick();
        Ok(())
    }

    pub async fn remove(&self, id: &str, delete_files: bool) -> anyhow::Result<()> {
        let (rec, running) = {
            let mut st = self.inner.state.lock().unwrap();
            let rec = st.downloads.remove(id).context("unknown download")?;
            (rec, st.running.remove(id))
        };
        if let Some(r) = running {
            r.cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await; // let writers release files
        }
        store::delete_download(&self.inner.db, id).await?;
        let dest = Path::new(&rec.view.save_dir).join(&rec.view.file_name);
        if delete_files {
            scheduler::discard_partial(&dest);
            let _ = std::fs::remove_dir_all({
                let mut s = dest.as_os_str().to_owned();
                s.push(".hls");
                PathBuf::from(s)
            });
            if rec.view.kind != DownloadKind::Torrent {
                let _ = std::fs::remove_file(&dest);
            }
        } else if rec.view.status != DownloadStatus::Completed {
            scheduler::discard_partial(&dest);
        }
        (self.inner.emit)(DownloadEvent::Removed { id: id.to_string() });
        Ok(())
    }

    pub async fn set_queue(&self, id: &str, queue_id: &str) -> anyhow::Result<()> {
        {
            let mut st = self.inner.state.lock().unwrap();
            if !st.queues.contains_key(queue_id) {
                bail!("unknown queue");
            }
            st.downloads.get_mut(id).context("unknown download")?.view.queue_id = queue_id.to_string();
        }
        self.persist_and_emit(id).await;
        self.kick();
        Ok(())
    }

    // ---------------------------------------------------------------- probes

    pub async fn probe_video(&self, url: &str, referer: Option<String>, cookies: Option<String>, user_agent: Option<String>) -> anyhow::Result<VideoProbe> {
        let ytdlp = media::find_tool("yt-dlp").context("yt-dlp is not installed (Settings → Tools)")?;
        let (mut opts, _guard) = ytdlp_opts(referer, cookies, user_agent, url)?;
        opts.cookies_from_browser = Some(self.extras().video.cookies_from_browser).filter(|b| !b.is_empty());
        let info = media::ytdlp_probe(&ytdlp, url, &opts).await?;
        let mut formats: Vec<FormatOption> = info
            .formats
            .iter()
            .filter(|f| f.has_video() || f.has_audio())
            .map(|f| FormatOption {
                id: f.format_id.clone(),
                label: format_label(f),
                ext: f.ext.clone(),
                size: f.size(),
                has_video: f.has_video(),
                has_audio: f.has_audio(),
                height: f.height.map(|h| h as u32),
            })
            .collect();
        formats.sort_by(|a, b| b.height.cmp(&a.height).then(b.size.cmp(&a.size)));
        Ok(VideoProbe {
            url: url.to_string(),
            title: info.title,
            thumbnail: info.thumbnail,
            duration_secs: info.duration.map(|d| d as u32),
            extractor: info.extractor,
            formats,
        })
    }

    pub async fn preview_torrent(&self, url: &str) -> anyhow::Result<TorrentPreview> {
        let backend = self.inner.torrent.clone().context("BitTorrent engine not available")?;
        backend.preview(url.to_string()).await
    }

    // ---------------------------------------------------------------- engine

    fn kick(&self) {
        let m = self.clone();
        tokio::spawn(async move { m.schedule_tick().await });
    }

    async fn run_loop(&self, tick: Duration) {
        let mut last_flush = Instant::now();
        let mut last_adapter_refresh = Instant::now();
        loop {
            tokio::select! {
                _ = self.inner.shutdown.cancelled() => return,
                _ = tokio::time::sleep(tick) => {}
            }
            self.schedule_tick().await;
            if last_flush.elapsed() > Duration::from_secs(5) {
                last_flush = Instant::now();
                let _ = self.flush_usage().await;
            }
            if last_adapter_refresh.elapsed() > Duration::from_secs(10) {
                last_adapter_refresh = Instant::now();
                let _ = self.refresh_adapters().await;
            }
        }
    }

    /// Start queued downloads where queues have room and schedules allow; stop
    /// downloads whose queue left its time window.
    async fn schedule_tick(&self) {
        let now = Local::now();
        let (weekday, minute) = (now.weekday().num_days_from_monday() as u8, now.hour() * 60 + now.minute());
        let mut to_start = Vec::new();
        let mut to_stop = Vec::new();
        {
            let st = self.inner.state.lock().unwrap();
            for (qid, (q, _)) in &st.queues {
                let allowed = q.schedule.allows(weekday, minute);
                let running: Vec<&String> = st
                    .running
                    .keys()
                    .filter(|id| st.downloads.get(*id).is_some_and(|r| &r.view.queue_id == qid))
                    .collect();
                if !allowed {
                    to_stop.extend(running.into_iter().cloned());
                    continue;
                }
                let mut free = (q.max_concurrent as usize).saturating_sub(running.len());
                let mut queued: Vec<&Rec> = st
                    .downloads
                    .values()
                    .filter(|r| &r.view.queue_id == qid && r.view.status == DownloadStatus::Queued && !st.running.contains_key(&r.view.id))
                    .collect();
                queued.sort_by_key(|r| (r.position, r.view.created_at));
                for r in queued {
                    if free == 0 {
                        break;
                    }
                    to_start.push(r.view.id.clone());
                    free -= 1;
                }
            }
        }
        for id in to_stop {
            // Outside the window: stop but keep it queued for the next window.
            let c = self.inner.state.lock().unwrap().running.get(&id).map(|r| r.cancel.clone());
            if let Some(c) = c {
                c.cancel();
            }
        }
        for id in to_start {
            self.start_download(&id);
        }
    }

    fn start_download(&self, id: &str) {
        let cancel = CancellationToken::new();
        let pausing = Arc::new(AtomicBool::new(false));
        let (rec, lanes, limiter) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.running.contains_key(id) {
                return;
            }
            let Some(rec) = st.downloads.get(id).cloned() else { return };
            let lanes = build_lanes(&st);
            let limiter = st.queues.get(&rec.view.queue_id).map(|(_, l)| l.clone());
            let lane_flags = lanes.iter().map(|l| (l.route.if_index, l.enabled.clone())).collect();
            st.running.insert(id.to_string(), Running { cancel: cancel.clone(), lane_flags, pausing: pausing.clone() });
            if let Some(r) = st.downloads.get_mut(id) {
                r.view.status = DownloadStatus::Probing;
                r.view.error = None;
            }
            (rec, lanes, limiter)
        };
        let m = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            m.persist_and_emit(&id).await;
            let result = m.run(rec, lanes, limiter, cancel.clone()).await;
            let paused = pausing.load(Ordering::Relaxed);
            {
                let mut st = m.inner.state.lock().unwrap();
                st.running.remove(&id);
                if let Some(r) = st.downloads.get_mut(&id) {
                    r.view.speed_bps = 0;
                    r.view.eta_secs = None;
                    match &result {
                        Ok(()) => {
                            r.view.status = DownloadStatus::Completed;
                            if let Some(t) = r.view.total_bytes {
                                r.view.downloaded_bytes = t;
                            }
                        }
                        Err(_) if paused => r.view.status = DownloadStatus::Paused,
                        // Cancelled by schedule window / shutdown: back to queue.
                        Err(_) if cancel.is_cancelled() => {
                            if r.view.status != DownloadStatus::Paused {
                                r.view.status = DownloadStatus::Queued;
                            }
                        }
                        Err(e) => {
                            r.view.status = DownloadStatus::Error;
                            r.view.error = Some(format!("{e:#}"));
                        }
                    }
                }
            }
            if result.is_ok() {
                let _ = store::mark_completed(&m.inner.db, &id, now_secs()).await;
            }
            m.persist_and_emit(&id).await;
            if result.is_ok() {
                m.post_process(&id);
            }
            m.kick();
        });
    }

    /// After a download finishes: extract it if it is an archive and the setting is on.
    fn post_process(&self, id: &str) {
        let (settings, rec) = {
            let st = self.inner.state.lock().unwrap();
            (st.extras.archives.clone(), st.downloads.get(id).cloned())
        };
        let Some(rec) = rec else { return };
        if !settings.auto_extract || rec.view.kind == DownloadKind::Torrent || !crate::archive::is_archive(&rec.view.file_name) {
            return;
        }
        let path = Path::new(&rec.view.save_dir).join(&rec.view.file_name);
        let m = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let p = path.clone();
            let passwords = settings.passwords.clone();
            let res = tokio::task::spawn_blocking(move || crate::archive::extract(&p, &passwords)).await;
            let note = match res {
                Ok(Ok(dir)) => {
                    tracing::info!("extracted {} to {}", path.display(), dir.display());
                    if settings.delete_after {
                        let _ = std::fs::remove_file(&path);
                    }
                    None
                }
                Ok(Err(e)) => Some(format!("Extraction failed: {e:#}")),
                Err(e) => Some(format!("Extraction failed: {e}")),
            };
            // The download itself succeeded: keep it completed and show the note.
            if let Some(r) = m.inner.state.lock().unwrap().downloads.get_mut(&id) {
                r.view.error = note;
            }
            m.persist_and_emit(&id).await;
        });
    }

    async fn run(&self, rec: Rec, lanes: Vec<Lane>, limiter: Option<Arc<RateLimiter>>, cancel: CancellationToken) -> anyhow::Result<()> {
        let id = rec.view.id.clone();
        let mut spec = RequestSpec::new(match rec.view.kind {
            DownloadKind::Torrent => url::Url::parse("http://torrent.invalid/").unwrap(),
            _ => url::Url::parse(&rec.view.url).context("invalid URL")?,
        });
        spec.headers = rec.headers.clone();
        spec.mirrors = rec.mirrors.iter().filter_map(|m| url::Url::parse(m).ok()).collect();
        let dir = PathBuf::from(&rec.view.save_dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;

        match rec.view.kind {
            DownloadKind::Http => self.run_http(&id, spec, &dir, rec, lanes, limiter, cancel).await,
            DownloadKind::Hls => {
                let dest = dir.join(&rec.view.file_name);
                let audio = rec.audio_url.as_deref().map(url::Url::parse).transpose()?;
                self.set_status(&id, DownloadStatus::Downloading);
                let m = self.clone();
                let pid = id.clone();
                hls::download(spec, audio, dest, lanes, media::find_tool("ffmpeg"), move |p| m.on_progress(&pid, p), cancel).await?;
                Ok(())
            }
            DownloadKind::Video => self.run_video(&id, &dir, rec, lanes, limiter, cancel).await,
            DownloadKind::Torrent => self.run_torrent(&id, &dir, rec, cancel).await,
            DownloadKind::Ftp => {
                let name = if crate::scheduler::part_path(&dir.join(&rec.view.file_name)).exists() {
                    rec.view.file_name.clone()
                } else {
                    unique_name(&dir, &rec.view.file_name)
                };
                self.rename(&id, &name);
                self.set_status(&id, DownloadStatus::Downloading);
                let m = self.clone();
                let pid = id.clone();
                crate::transfer::ftp::download(&spec.url, dir.join(&name), lanes, move |p| m.on_progress(&pid, p), cancel).await?;
                Ok(())
            }
            DownloadKind::Dash => {
                // format: "<video track id>|<audio track id>" (either may be empty); none = best.
                let (v, a) = match rec.format.as_deref().and_then(|f| f.split_once('|')) {
                    Some((v, a)) => ((!v.is_empty()).then(|| v.to_string()), (!a.is_empty()).then(|| a.to_string())),
                    None => (None, None),
                };
                self.set_status(&id, DownloadStatus::Downloading);
                let m = self.clone();
                let pid = id.clone();
                let dest = dir.join(&rec.view.file_name);
                crate::transfer::dash::download(spec, v, a, dest, lanes, media::find_tool("ffmpeg"), move |p| m.on_progress(&pid, p), cancel).await?;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_http(
        &self,
        id: &str,
        spec: RequestSpec,
        dir: &Path,
        rec: Rec,
        lanes: Vec<Lane>,
        limiter: Option<Arc<RateLimiter>>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let info = scheduler::probe(&spec, &lanes).await?;
        // Server-provided name wins over the URL guess unless the user typed one.
        let mut name = rec.view.file_name.clone();
        let partial_exists = scheduler::part_path(&dir.join(&name)).exists();
        if !partial_exists && name == guess_name(&rec.view.url, DownloadKind::Http) {
            if let Some(n) = &info.file_name {
                name = unique_name(dir, n);
            }
        } else if !partial_exists {
            name = unique_name(dir, &name);
        }
        {
            let mut st = self.inner.state.lock().unwrap();
            let cat = categorize(&st.categories, &name).map(|c| c.name.clone());
            if let Some(r) = st.downloads.get_mut(id) {
                r.view.file_name = name.clone();
                r.view.total_bytes = info.total;
                r.view.status = DownloadStatus::Downloading;
                if r.view.category.is_none() {
                    r.view.category = cat;
                }
            }
        }
        self.persist_and_emit(id).await;
        let opts = Options { limiter, checksum: rec.checksum.as_deref().and_then(Checksum::parse), ..Default::default() };
        let m = self.clone();
        let pid = id.to_string();
        scheduler::download(spec, dir.join(&name), lanes, opts, Some(info), move |p| m.on_progress(&pid, p), cancel).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_video(
        &self,
        id: &str,
        dir: &Path,
        rec: Rec,
        lanes: Vec<Lane>,
        limiter: Option<Arc<RateLimiter>>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let ytdlp = media::find_tool("yt-dlp").context("yt-dlp is not installed (Settings → Tools)")?;
        let ffmpeg = media::find_tool("ffmpeg");
        let header = |k: &str| rec.headers.iter().find(|(h, _)| h.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
        let (mut opts, _cookie_guard) = ytdlp_opts(header("Referer"), header("Cookie"), header("User-Agent"), &rec.view.url)?;
        let video = self.extras().video;
        opts.cookies_from_browser = Some(video.cookies_from_browser.clone()).filter(|b| !b.is_empty());
        // Resolve now: media URLs expire, so never reuse an old probe.
        let info = media::ytdlp_probe(&ytdlp, &rec.view.url, &opts).await?;
        let format = rec.format.clone().unwrap_or_else(|| "best".into());
        let title = scheduler::sanitize_file_name(&info.title);

        // Embedding, SponsorBlock etc. only work inside yt-dlp's own downloader.
        let handoff = if video.needs_ytdlp() { media::Handoff::YtDlp { format: media::ytdlp_format(&info, &format) } } else { media::handoff(&info, &format) };
        let sidecar_subs = video.write_subtitles && !video.embed_subtitles;
        let mut subs_stem = None;
        match handoff {
            media::Handoff::Http { url, headers, ext } => {
                let mut s = RequestSpec::new(url.parse()?);
                s.headers = headers;
                let name = unique_name(dir, &format!("{title}.{ext}"));
                subs_stem = Some(dir.join(name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name)));
                self.rename(id, &name);
                let info = scheduler::probe(&s, &lanes).await?;
                self.set_total(id, info.total);
                let opts = Options { limiter, ..Default::default() };
                let m = self.clone();
                let pid = id.to_string();
                scheduler::download(s, dir.join(&name), lanes, opts, Some(info), move |p| m.on_progress(&pid, p), cancel).await?;
            }
            media::Handoff::Hls { url, headers } => {
                let mut s = RequestSpec::new(url.parse()?);
                s.headers = headers;
                let ext = if ffmpeg.is_some() { "mp4" } else { "ts" };
                let name = unique_name(dir, &format!("{title}.{ext}"));
                subs_stem = Some(dir.join(name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name)));
                self.rename(id, &name);
                self.set_status(id, DownloadStatus::Downloading);
                let m = self.clone();
                let pid = id.to_string();
                hls::download(s, None, dir.join(&name), lanes, ffmpeg, move |p| m.on_progress(&pid, p), cancel).await?;
            }
            media::Handoff::YtDlp { format } => {
                self.rename(id, &format!("{title}.mp4"));
                self.set_status(id, DownloadStatus::Downloading);
                let m = self.clone();
                let pid = id.to_string();
                let started = Instant::now();
                let out = media::ytdlp_download(
                    &ytdlp,
                    ffmpeg.as_deref(),
                    &rec.view.url,
                    &format,
                    &dir.join(&video.file_template),
                    &opts,
                    &media::postprocess_args(&video),
                    move |p| {
                        m.on_progress(
                            &pid,
                            Progress {
                                total: p.total,
                                downloaded: p.downloaded,
                                speed_bps: if p.speed_bps > 0 { p.speed_bps } else { (p.downloaded as f64 / started.elapsed().as_secs_f64().max(0.1)) as u64 },
                                lanes: vec![],
                            },
                        )
                    },
                    cancel,
                )
                .await?;
                if let Some(n) = out.file_name() {
                    self.rename(id, &n.to_string_lossy());
                }
                if let Ok(md) = std::fs::metadata(&out) {
                    self.set_total(id, Some(md.len()));
                }
            }
        }
        // Subtitle files beside a natively-downloaded video (best effort: never fails the download).
        if let (true, Some(stem)) = (sidecar_subs, subs_stem)
            && let Err(e) = media::ytdlp_subtitles(&ytdlp, &rec.view.url, &stem, &video, &opts).await
        {
            tracing::warn!("subtitles: {e:#}");
        }
        Ok(())
    }

    async fn run_torrent(&self, id: &str, dir: &Path, rec: Rec, cancel: CancellationToken) -> anyhow::Result<()> {
        let backend = self.inner.torrent.clone().context("BitTorrent engine not available")?;
        let only = rec.only_files.as_ref().map(|v| v.iter().map(|&i| i as usize).collect());
        let tid = backend.start(rec.view.url.clone(), dir.to_path_buf(), only).await?;
        self.set_status(id, DownloadStatus::Downloading);
        let result = loop {
            tokio::select! {
                _ = cancel.cancelled() => break Err(anyhow::anyhow!("cancelled")),
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            let Some(s) = backend.status(tid) else { break Err(anyhow::anyhow!("torrent disappeared")) };
            {
                let mut st = self.inner.state.lock().unwrap();
                if let Some(r) = st.downloads.get_mut(id) {
                    if let Some(n) = &s.name {
                        r.view.file_name = n.clone();
                    }
                    r.view.total_bytes = Some(s.total);
                    r.view.downloaded_bytes = s.done;
                    r.view.speed_bps = s.download_bps;
                    r.view.eta_secs = eta(s.total, s.done, s.download_bps);
                    r.view.lanes = vec![LaneView {
                        label: format!("{} peers", s.peers),
                        if_index: 0,
                        state: "active".into(),
                        streams: s.peers,
                        bytes: s.done,
                        speed_bps: s.download_bps,
                        error: None,
                    }];
                }
            }
            self.emit(id);
            if let Some(e) = s.error {
                break Err(anyhow::anyhow!(e));
            }
            if s.finished {
                break Ok(());
            }
        };
        // Stop the session torrent either way; data stays on disk (resume re-checks it).
        let _ = backend.stop(tid, false).await;
        result
    }

    // ---------------------------------------------------------------- state helpers

    fn on_progress(&self, id: &str, p: Progress) {
        {
            let mut st = self.inner.state.lock().unwrap();
            let Some(r) = st.downloads.get_mut(id) else { return };
            if r.view.status == DownloadStatus::Probing {
                r.view.status = DownloadStatus::Downloading;
            }
            if p.total.is_some() {
                r.view.total_bytes = p.total;
            }
            r.view.downloaded_bytes = p.downloaded;
            r.view.speed_bps = p.speed_bps;
            r.view.eta_secs = r.view.total_bytes.and_then(|t| eta(t, p.downloaded, p.speed_bps));
            r.view.lanes = p
                .lanes
                .iter()
                .map(|l| LaneView {
                    label: l.label.clone(),
                    if_index: l.if_index,
                    state: serde_json::to_value(l.state).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
                    streams: l.streams as u32,
                    bytes: l.bytes,
                    speed_bps: l.speed_bps,
                    error: l.last_error.clone(),
                })
                .collect();
        }
        self.emit(id);
    }

    fn set_status(&self, id: &str, s: DownloadStatus) {
        if let Some(r) = self.inner.state.lock().unwrap().downloads.get_mut(id) {
            r.view.status = s;
        }
        self.emit(id);
    }

    fn set_total(&self, id: &str, total: Option<u64>) {
        if let Some(r) = self.inner.state.lock().unwrap().downloads.get_mut(id) {
            r.view.total_bytes = total;
        }
    }

    fn rename(&self, id: &str, name: &str) {
        if let Some(r) = self.inner.state.lock().unwrap().downloads.get_mut(id) {
            r.view.file_name = name.to_string();
        }
        self.emit(id);
    }

    fn emit(&self, id: &str) {
        if let Some(v) = self.get(id) {
            (self.inner.emit)(DownloadEvent::Updated { download: v });
        }
    }

    async fn persist_and_emit(&self, id: &str) {
        let rec = self.inner.state.lock().unwrap().downloads.get(id).cloned();
        if let Some(r) = rec {
            let _ = store::save_download(&self.inner.db, &r).await;
            (self.inner.emit)(DownloadEvent::Updated { download: r.view });
        }
    }

    /// Move live per-adapter byte counters into `network_usage` and refresh caps.
    async fn flush_usage(&self) -> anyhow::Result<()> {
        let pending: Vec<(String, u64)> = {
            let st = self.inner.state.lock().unwrap();
            st.adapters.iter().map(|(mac, rt)| (mac.clone(), rt.pending.swap(0, Ordering::Relaxed))).filter(|(_, b)| *b > 0).collect()
        };
        let keys = period_keys(Local::now());
        for (mac, bytes) in &pending {
            store::add_usage(&self.inner.db, mac, &keys, *bytes).await?;
        }
        // Persist running downloads' progress for crash safety.
        let running: Vec<Rec> = {
            let st = self.inner.state.lock().unwrap();
            st.running.keys().filter_map(|id| st.downloads.get(id).cloned()).collect()
        };
        for r in running {
            store::save_download(&self.inner.db, &r).await?;
        }
        self.refresh_adapters().await
    }
}

fn default_settings(mac: &str) -> AdapterSettings {
    AdapterSettings { mac: mac.to_string(), enabled: true, streams: 4, overflow_only: false, cap_bytes: None, cap_period: CapPeriod::Monthly }
}

/// Lanes for a new download according to routing mode and adapter settings.
fn build_lanes(st: &State) -> Vec<Lane> {
    let adapters: Vec<_> = net::list_adapters()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.has_gateway && !a.ipv4.is_empty())
        .collect();
    let usable: Vec<_> = adapters
        .iter()
        .filter(|a| st.adapters.get(&a.mac).is_none_or(|rt| rt.settings.enabled))
        .collect();
    let multi = match st.routing {
        RoutingMode::System => false,
        RoutingMode::Multi => !usable.is_empty(),
        RoutingMode::Auto => usable.len() >= 2,
    };
    if !multi {
        // One lane via the OS route, still metered against the primary adapter.
        let mut lane = Lane::new(Route::system_default(), 8);
        if let Some(rt) = usable.first().and_then(|a| st.adapters.get(&a.mac)) {
            lane.route.label = format!("{} (system route)", usable[0].friendly_name);
            lane.usage = Some(rt.pending.clone());
        }
        return vec![lane];
    }
    usable
        .into_iter()
        .map(|a| {
            let rt = st.adapters.get(&a.mac);
            let streams = rt.map(|r| r.settings.streams as usize).unwrap_or(4);
            let mut lane = Lane::new(Route::from_adapter(a), streams);
            if let Some(rt) = rt {
                lane.overflow_only = rt.settings.overflow_only;
                lane.usage = Some(rt.pending.clone());
                lane.cap_remaining = rt.cap_remaining.clone();
            }
            lane
        })
        .collect()
}

fn eta(total: u64, done: u64, speed: u64) -> Option<u64> {
    (speed > 0 && total >= done).then(|| (total - done) / speed)
}

pub(crate) fn guess_name(url: &str, kind: DownloadKind) -> String {
    if url.starts_with("magnet:") {
        // dn= display name if present.
        if let Some(dn) = url.split(['?', '&']).find_map(|p| p.strip_prefix("dn=")) {
            let decoded = url::form_urlencoded::parse(format!("x={dn}").as_bytes()).next().map(|(_, v)| v.into_owned());
            if let Some(n) = decoded.filter(|s| !s.is_empty()) {
                return scheduler::sanitize_file_name(&n);
            }
        }
        return "torrent".into();
    }
    let parsed = url::Url::parse(url).ok();
    let last = parsed
        .as_ref()
        .and_then(|u| u.path_segments().and_then(|mut s| s.next_back().map(String::from)))
        .filter(|s| !s.is_empty());
    let host = parsed.as_ref().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| "download".into());
    match kind {
        DownloadKind::Hls | DownloadKind::Dash => {
            let base = last.as_deref().and_then(|l| l.rsplit_once('.').map(|(b, _)| b.to_string())).unwrap_or_else(|| "stream".into());
            let base = if base == "index" || base == "master" || base == "playlist" { host } else { base };
            scheduler::sanitize_file_name(&format!("{base}.mp4"))
        }
        DownloadKind::Video => scheduler::sanitize_file_name(&format!("{host} video.mp4")),
        _ => last.map(|l| {
            let d = url::form_urlencoded::parse(format!("x={l}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or(l);
            scheduler::sanitize_file_name(&d)
        })
        .unwrap_or_else(|| "download.bin".into()),
    }
}

fn categorize<'a>(cats: &'a [CategoryInfo], name: &str) -> Option<&'a CategoryInfo> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    cats.iter().find(|c| c.extensions.contains(&ext))
}

fn category_dir(st: &State, cat: Option<&CategoryInfo>) -> PathBuf {
    match cat {
        Some(c) => c.save_dir.as_ref().map(PathBuf::from).unwrap_or_else(|| st.default_dir.join(&c.name)),
        None => st.default_dir.clone(),
    }
}

/// `name`, or `name (1)`, `name (2)`... if a file (or partial) already exists.
pub(crate) fn unique_name(dir: &Path, name: &str) -> String {
    let taken = |n: &str| dir.join(n).exists() || scheduler::part_path(&dir.join(n)).exists();
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (1..10_000).map(|i| format!("{stem} ({i}){ext}")).find(|n| !taken(n)).unwrap_or_else(|| name.to_string())
}

fn format_label(f: &media::VideoFormat) -> String {
    let mut parts = Vec::new();
    match (f.has_video(), f.has_audio()) {
        (true, true) => parts.push(format!("{}p", f.height.unwrap_or(0))),
        (true, false) => parts.push(format!("{}p video only", f.height.unwrap_or(0))),
        (false, true) => parts.push("audio only".into()),
        _ => {}
    }
    if let Some(fps) = f.fps.filter(|f| *f > 30.0) {
        parts.push(format!("{fps:.0}fps"));
    }
    if let Some(n) = &f.format_note {
        parts.push(n.clone());
    }
    parts.push(f.ext.clone());
    parts.join(" · ")
}

/// yt-dlp options; a browser `Cookie` header is written to a temporary Netscape cookies file.
fn ytdlp_opts(
    referer: Option<String>,
    cookies: Option<String>,
    user_agent: Option<String>,
    url: &str,
) -> anyhow::Result<(media::YtdlpOptions, Option<TempFile>)> {
    let mut o = media::YtdlpOptions { referer, user_agent, cookies_file: None, cookies_from_browser: None };
    let mut guard = None;
    if let Some(c) = cookies.filter(|c| !c.is_empty()) {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
        let domain = format!(".{}", host.trim_start_matches("www."));
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for kv in c.split(';') {
            if let Some((k, v)) = kv.trim().split_once('=') {
                text.push_str(&format!("{domain}\tTRUE\t/\tTRUE\t0\t{}\t{}\n", k.trim(), v.trim()));
            }
        }
        let path = std::env::temp_dir().join(format!("ui-cookies-{}.txt", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, text)?;
        o.cookies_file = Some(path.clone());
        guard = Some(TempFile(path));
    }
    Ok((o, guard))
}

/// Deletes the file when dropped (cookies must not linger on disk).
pub(crate) struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_categories() {
        assert_eq!(guess_name("https://x.com/a/My%20File.zip?x=1", DownloadKind::Http), "My File.zip");
        assert_eq!(guess_name("magnet:?xt=urn:btih:abc&dn=Ubuntu+24.04", DownloadKind::Torrent), "Ubuntu 24.04");
        assert_eq!(guess_name("https://cdn.x.com/v/master.m3u8", DownloadKind::Hls), "cdn.x.com.mp4");
        let cats = store::default_categories();
        assert_eq!(categorize(&cats, "a.ZIP").map(|c| c.name.as_str()), Some("Compressed"));
        assert_eq!(categorize(&cats, "song.mp3").map(|c| c.name.as_str()), Some("Music"));
        assert!(categorize(&cats, "noext").is_none());
    }

    #[test]
    fn video_extras_choose_the_downloader() {
        let mut v = ui_ipc::VideoSettings::default();
        assert!(!v.needs_ytdlp(), "defaults keep the fast native engine");
        assert!(media::postprocess_args(&v).is_empty());
        v.write_subtitles = true; // sidecar subtitles keep the native engine
        assert!(!v.needs_ytdlp());
        v.sponsorblock = "remove".into();
        v.embed_thumbnail = true;
        assert!(v.needs_ytdlp());
        let a = media::postprocess_args(&v);
        assert!(a.windows(2).any(|w| w == ["--sponsorblock-remove", "all"]));
        assert!(a.contains(&"--embed-thumbnail".to_string()));
        v.embed_subtitles = true;
        v.auto_subtitles = true;
        let a = media::postprocess_args(&v);
        assert!(a.contains(&"--embed-subs".to_string()) && a.contains(&"--write-auto-subs".to_string()));
    }

    #[test]
    fn unique_names() {
        let dir = std::env::temp_dir().join(format!("ui-uniq-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.zip"), b"").unwrap();
        std::fs::write(dir.join("a (1).zip"), b"").unwrap();
        assert_eq!(unique_name(&dir, "a.zip"), "a (2).zip");
        assert_eq!(unique_name(&dir, "b.zip"), "b.zip");
        let _ = std::fs::remove_dir_all(dir);
    }
}
