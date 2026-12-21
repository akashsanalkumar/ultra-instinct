//! Multi-adapter segmented downloader.
//!
//! * A **lane** is one adapter (route) with up to N parallel streams.
//! * The file is split into blocks; streams pull blocks from a shared queue.
//! * When the queue is empty, an idle stream **steals** the back half of the
//!   active block with the most bytes left; a **stalled** block (no bytes for
//!   `stall_timeout`) is taken over entirely. This is hedging without
//!   downloading any byte twice: the victim stops at the new boundary.
//! * Lane failures: network errors -> backoff, 3 in a row -> `unreachable`
//!   (one probe stream keeps retrying); `429/503` -> honour `Retry-After` and
//!   lower that lane's stream ceiling; `401/403` on one lane while others work ->
//!   evict that lane from this download only (IP-locked URLs).
//! * Resume: progress is checkpointed to `<dest>.uipart.json`; data lives in
//!   `<dest>.uipart` until complete and verified, then is renamed to `<dest>`.

mod ranges;
pub mod rate;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::StatusCode;
use hyper::header;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use ranges::RangeSet;
pub use rate::RateLimiter;

use crate::disk::{self, Checksum, DiskWriter};
use crate::net::routed::Route;
use crate::transfer::http::{HttpConn, HttpError, RequestSpec, Response};

/// One adapter taking part in a download.
#[derive(Clone)]
pub struct Lane {
    pub route: Route,
    /// Maximum parallel streams on this adapter.
    pub streams: usize,
    /// Toggle mid-download (UI switch). Disabled lanes finish nothing new.
    pub enabled: Arc<AtomicBool>,
    /// Only help by stealing tails; never take fresh blocks (metered tethers).
    pub overflow_only: bool,
    /// Remaining data-cap bytes for this adapter (shared across downloads). `None` = uncapped.
    pub cap_remaining: Option<Arc<AtomicU64>>,
    /// Counts every byte received on this adapter (shared, for per-NIC usage metering).
    pub usage: Option<Arc<AtomicU64>>,
}

impl Lane {
    pub fn new(route: Route, streams: usize) -> Self {
        Self {
            route,
            streams: streams.max(1),
            enabled: Arc::new(AtomicBool::new(true)),
            overflow_only: false,
            cap_remaining: None,
            usage: None,
        }
    }
}

#[derive(Clone)]
pub struct Options {
    pub block_size: u64,
    /// Never split a block into pieces smaller than this.
    pub min_steal: u64,
    /// A stream with no bytes for this long is considered stalled.
    pub stall_timeout: Duration,
    /// Give up if no byte arrives on any lane for this long.
    pub give_up_after: Duration,
    pub limiter: Option<Arc<RateLimiter>>,
    pub checksum: Option<Checksum>,
    /// Max writes in flight to disk (each up to one network chunk). Bounds RAM; DiskWatch.
    pub disk_queue_chunks: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            block_size: 4 * 1024 * 1024,
            min_steal: 512 * 1024,
            stall_timeout: Duration::from_secs(8),
            give_up_after: Duration::from_secs(300),
            limiter: None,
            checksum: None,
            disk_queue_chunks: 256,
        }
    }
}

/// What a download needs to know about the remote file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfo {
    /// URL after redirects; all block requests use it.
    pub final_url: String,
    pub total: Option<u64>,
    pub ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    /// From `Content-Disposition`, else the URL path.
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneState {
    Idle,
    Active,
    Backoff,
    Unreachable,
    Evicted,
    Disabled,
    CapReached,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneProgress {
    pub label: String,
    pub if_index: u32,
    pub state: LaneState,
    pub streams: usize,
    pub bytes: u64,
    pub speed_bps: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub total: Option<u64>,
    pub downloaded: u64,
    pub speed_bps: u64,
    pub lanes: Vec<LaneProgress>,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub path: PathBuf,
    pub size: u64,
    /// Bytes that were already on disk from a previous session.
    pub resumed_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("cancelled")]
    Cancelled,
    #[error("no enabled adapters")]
    NoLanes,
    #[error("server returned {0}")]
    Status(StatusCode),
    #[error("remote file changed (ETag/Last-Modified/size differ); restart required")]
    RemoteChanged,
    #[error("all adapters failed: {0}")]
    AllLanesFailed(String),
    #[error("checksum mismatch")]
    ChecksumMismatch,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Http(#[from] HttpError),
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

/// Ask the server for size / range support / validators, trying each enabled lane in turn.
pub async fn probe(spec: &RequestSpec, lanes: &[Lane]) -> Result<ProbeInfo, DownloadError> {
    let mut last: Option<DownloadError> = None;
    for lane in lanes.iter().filter(|l| l.enabled.load(Ordering::Relaxed)) {
        let mut conn = HttpConn::new(lane.route.clone());
        match conn.get(spec, Some((0, Some(0)))).await {
            Ok(resp) => return probe_from_response(resp, spec),
            Err(e) => last = Some(e.into()),
        }
    }
    Err(last.unwrap_or(DownloadError::NoLanes))
}

fn probe_from_response(resp: Response, spec: &RequestSpec) -> Result<ProbeInfo, DownloadError> {
    let (total, ranges) = match resp.status {
        StatusCode::PARTIAL_CONTENT => (resp.content_range_total(), true),
        StatusCode::OK => (resp.content_length(), false),
        s => return Err(DownloadError::Status(s)),
    };
    let file_name = resp
        .header(header::CONTENT_DISPOSITION)
        .and_then(file_name_from_disposition)
        .or_else(|| file_name_from_url(&resp.url))
        .or_else(|| file_name_from_url(&spec.url));
    Ok(ProbeInfo {
        final_url: resp.url.to_string(),
        total,
        ranges: ranges && total.is_some(),
        etag: resp.header(header::ETAG).map(str::to_string),
        last_modified: resp.header(header::LAST_MODIFIED).map(str::to_string),
        content_type: resp.header(header::CONTENT_TYPE).map(str::to_string),
        file_name,
    })
}

pub fn file_name_from_disposition(v: &str) -> Option<String> {
    // Prefer RFC 5987 filename*=UTF-8''..., then filename="...".
    for part in v.split(';').map(str::trim) {
        if let Some(rest) = part.strip_prefix("filename*=") {
            let enc = rest.splitn(3, '\'').nth(2).unwrap_or(rest);
            let decoded = percent_decode(enc);
            if !decoded.is_empty() {
                return Some(sanitize_file_name(&decoded));
            }
        }
    }
    for part in v.split(';').map(str::trim) {
        if let Some(rest) = part.strip_prefix("filename=") {
            let name = rest.trim_matches('"');
            if !name.is_empty() {
                return Some(sanitize_file_name(name));
            }
        }
    }
    None
}

fn file_name_from_url(url: &url::Url) -> Option<String> {
    let last = url.path_segments()?.next_back()?;
    let decoded = percent_decode(last);
    (!decoded.is_empty()).then(|| sanitize_file_name(&decoded))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Make a name safe for Windows: no path separators, reserved chars or trailing dots.
pub fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() { "download.bin".into() } else { cleaned }
}

// ---------------------------------------------------------------------------
// Resume state
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct ResumeState {
    url: String,
    total: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    done: Vec<(u64, u64)>,
}

pub fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".uipart");
    PathBuf::from(s)
}

fn state_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".uipart.json");
    PathBuf::from(s)
}

fn load_resume(dest: &Path, probe: &ProbeInfo) -> Option<RangeSet> {
    let st: ResumeState = serde_json::from_slice(&std::fs::read(state_path(dest)).ok()?).ok()?;
    let same = Some(st.total) == probe.total
        && (probe.etag.is_none() || st.etag == probe.etag)
        && (probe.last_modified.is_none() || st.last_modified == probe.last_modified);
    if !same || !part_path(dest).exists() {
        return None;
    }
    Some(RangeSet::from_vec(st.done))
}

fn save_resume(dest: &Path, probe: &ProbeInfo, done: &RangeSet) -> std::io::Result<()> {
    let st = ResumeState {
        url: probe.final_url.clone(),
        total: probe.total.unwrap_or(0),
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        done: done.to_vec(),
    };
    let path = state_path(dest);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&st)?)?;
    std::fs::rename(tmp, path)
}

/// Remove partial data and resume state for `dest`.
pub fn discard_partial(dest: &Path) {
    let _ = std::fs::remove_file(part_path(dest));
    let _ = std::fs::remove_file(state_path(dest));
}

// ---------------------------------------------------------------------------
// Runtime state
// ---------------------------------------------------------------------------

struct LaneRt {
    cfg: Lane,
    bytes: AtomicU64,
    active: AtomicUsize,
    /// Current stream ceiling (lowered on 429/503).
    ceiling: AtomicUsize,
    net_failures: AtomicU32,
    auth_failures: AtomicU32,
    evicted: AtomicBool,
    unreachable: AtomicBool,
    backoff_until: Mutex<Option<Instant>>,
    last_error: Mutex<Option<String>>,
}

impl LaneRt {
    fn new(cfg: Lane) -> Self {
        let ceiling = cfg.streams;
        Self {
            cfg,
            bytes: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            ceiling: AtomicUsize::new(ceiling),
            net_failures: AtomicU32::new(0),
            auth_failures: AtomicU32::new(0),
            evicted: AtomicBool::new(false),
            unreachable: AtomicBool::new(false),
            backoff_until: Mutex::new(None),
            last_error: Mutex::new(None),
        }
    }

    fn cap_reached(&self) -> bool {
        self.cfg.cap_remaining.as_ref().is_some_and(|c| c.load(Ordering::Relaxed) == 0)
    }

    fn state(&self) -> LaneState {
        if self.evicted.load(Ordering::Relaxed) {
            LaneState::Evicted
        } else if !self.cfg.enabled.load(Ordering::Relaxed) {
            LaneState::Disabled
        } else if self.cap_reached() {
            LaneState::CapReached
        } else if self.unreachable.load(Ordering::Relaxed) {
            LaneState::Unreachable
        } else if self.backoff_until.lock().unwrap().is_some_and(|t| t > Instant::now()) {
            LaneState::Backoff
        } else if self.active.load(Ordering::Relaxed) > 0 {
            LaneState::Active
        } else {
            LaneState::Idle
        }
    }

    fn set_error(&self, e: impl ToString) {
        *self.last_error.lock().unwrap() = Some(e.to_string());
    }

    fn backoff(&self, d: Duration) {
        *self.backoff_until.lock().unwrap() = Some(Instant::now() + d);
    }

    fn on_success(&self) {
        self.net_failures.store(0, Ordering::Relaxed);
        self.auth_failures.store(0, Ordering::Relaxed);
        self.unreachable.store(false, Ordering::Relaxed);
    }

    fn on_network_failure(&self, e: impl ToString) {
        self.set_error(e);
        let n = self.net_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= 3 {
            self.unreachable.store(true, Ordering::Relaxed);
        }
        // Exponential backoff: 1, 2, 4, 8, 15 s.
        self.backoff(Duration::from_secs((1u64 << (n - 1).min(4)).min(15)));
    }
}

struct Active {
    start: u64,
    pos: u64,
    end: u64,
    last_progress: Instant,
}

struct Plan {
    pending: VecDeque<(u64, u64)>,
    active: HashMap<u64, Active>,
    done: RangeSet,
    next_id: u64,
}

struct Shared {
    spec: RequestSpec,
    probe: ProbeInfo,
    total: u64,
    opts: Options,
    lanes: Vec<LaneRt>,
    plan: Mutex<Plan>,
    writer: DiskWriter,
    cancel: CancellationToken,
    downloaded: AtomicU64,
    fatal: Mutex<Option<DownloadError>>,
}

impl Shared {
    fn fail(&self, e: DownloadError) {
        let mut f = self.fatal.lock().unwrap();
        if f.is_none() {
            *f = Some(e);
        }
        self.cancel.cancel();
    }

    fn all_lanes_evicted(&self) -> bool {
        self.lanes.iter().all(|l| l.evicted.load(Ordering::Relaxed))
    }

    fn healthy_other_lane(&self, me: usize) -> bool {
        self.lanes.iter().enumerate().any(|(i, l)| {
            i != me
                && !l.evicted.load(Ordering::Relaxed)
                && !l.unreachable.load(Ordering::Relaxed)
                && l.cfg.enabled.load(Ordering::Relaxed)
        })
    }
}

enum Take {
    Block { id: u64, start: u64, end: u64 },
    Wait,
    Finished,
}

impl Plan {
    fn complete(&self) -> bool {
        self.pending.is_empty() && self.active.is_empty()
    }

    fn take(&mut self, lane: usize, overflow_only: bool, opts: &Options) -> Take {
        if self.complete() {
            return Take::Finished;
        }
        if overflow_only {
            // Overflow lanes only help in the tail: never while fresh blocks are queued.
            if !self.pending.is_empty() {
                return Take::Wait;
            }
        } else if let Some((start, end)) = self.pending.pop_front() {
            return Take::Block { id: self.insert(start, end, lane), start, end };
        }
        // Steal: a stalled block is taken whole; otherwise split the biggest remainder.
        let now = Instant::now();
        let stalled = self
            .active
            .iter()
            .filter(|(_, a)| a.end > a.pos && now.duration_since(a.last_progress) > opts.stall_timeout)
            .max_by_key(|(_, a)| a.end - a.pos)
            .map(|(id, _)| *id);
        if let Some(id) = stalled {
            let a = self.active.get_mut(&id).unwrap();
            let (start, end) = (a.pos, a.end);
            a.end = a.pos; // victim stops at its current position
            return Take::Block { id: self.insert(start, end, lane), start, end };
        }
        let victim = self
            .active
            .iter()
            .filter(|(_, a)| a.end.saturating_sub(a.pos) >= 2 * opts.min_steal)
            .max_by_key(|(_, a)| a.end - a.pos)
            .map(|(id, _)| *id);
        if let Some(id) = victim {
            let a = self.active.get_mut(&id).unwrap();
            let mid = a.pos + (a.end - a.pos) / 2;
            let (start, end) = (mid, a.end);
            a.end = mid;
            return Take::Block { id: self.insert(start, end, lane), start, end };
        }
        Take::Wait
    }

    fn insert(&mut self, start: u64, end: u64, _lane: usize) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.active.insert(id, Active { start, pos: start, end, last_progress: Instant::now() });
        id
    }

    /// Return the unfinished remainder of block `id` to the queue.
    fn give_back(&mut self, id: u64) {
        if let Some(a) = self.active.remove(&id)
            && a.pos < a.end {
                self.pending.push_front((a.pos, a.end));
            }
    }
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

/// Download `spec` to `dest` over `lanes`. `on_progress` is called ~4x/second.
pub async fn download(
    spec: RequestSpec,
    dest: PathBuf,
    lanes: Vec<Lane>,
    opts: Options,
    probe_info: Option<ProbeInfo>,
    on_progress: impl Fn(Progress) + Send + Sync + 'static,
    cancel: CancellationToken,
) -> Result<Outcome, DownloadError> {
    if lanes.is_empty() {
        return Err(DownloadError::NoLanes);
    }
    let probe_info = match probe_info {
        Some(p) => p,
        None => probe(&spec, &lanes).await?,
    };
    let mut spec = spec;
    spec.url = url::Url::parse(&probe_info.final_url).unwrap_or(spec.url);

    let part = part_path(&dest);
    let (total, resumed) = match (probe_info.ranges, probe_info.total) {
        (true, Some(total)) => {
            let done = load_resume(&dest, &probe_info).unwrap_or_default();
            (Some(total), done)
        }
        _ => (probe_info.total, RangeSet::default()),
    };
    if resumed.is_empty() {
        discard_partial(&dest);
    }
    let resumed_bytes = resumed.len();
    let file = disk::create_sparse(&part, total)?;
    let writer = DiskWriter::spawn(file, opts.disk_queue_chunks);

    let Some(total) = total.filter(|_| probe_info.ranges) else {
        // No range support (or unknown size): one stream, one lane, no resume.
        let res = single_stream(&spec, &lanes, &writer, &cancel, &on_progress, probe_info.total).await;
        writer.flush().await?;
        let size = res?;
        return finish(&dest, &part, size, probe_info.total, &opts, 0).await;
    };

    let mut pending = VecDeque::new();
    for (s, e) in resumed.gaps(total) {
        let mut at = s;
        while at < e {
            let end = (at + opts.block_size).min(e);
            pending.push_back((at, end));
            at = end;
        }
    }

    let shared = Arc::new(Shared {
        spec,
        probe: probe_info,
        total,
        opts: opts.clone(),
        lanes: lanes.into_iter().map(LaneRt::new).collect(),
        plan: Mutex::new(Plan { pending, active: HashMap::new(), done: resumed, next_id: 0 }),
        writer,
        cancel: cancel.child_token(),
        downloaded: AtomicU64::new(resumed_bytes),
        fatal: Mutex::new(None),
    });

    let mut workers = tokio::task::JoinSet::new();
    for (li, lane) in shared.lanes.iter().enumerate() {
        for si in 0..lane.cfg.streams {
            let sh = shared.clone();
            workers.spawn(async move { worker(sh, li, si).await });
        }
    }
    let on_progress: Arc<dyn Fn(Progress) + Send + Sync> = Arc::new(on_progress);
    let reporter = tokio::spawn(reporter(shared.clone(), dest.clone(), on_progress.clone()));

    while workers.join_next().await.is_some() {}
    reporter.abort();
    shared.writer.flush().await?;
    // Always emit a final snapshot: a fast download may finish before the first tick.
    on_progress(snapshot(&shared, &vec![0.0; shared.lanes.len()]));

    let complete = shared.plan.lock().unwrap().complete();
    {
        let plan = shared.plan.lock().unwrap();
        save_resume(&dest, &shared.probe, &plan.done)?;
    }
    if let Some(e) = shared.fatal.lock().unwrap().take() {
        return Err(e);
    }
    if !complete {
        return Err(if cancel.is_cancelled() { DownloadError::Cancelled } else { DownloadError::AllLanesFailed("incomplete".into()) });
    }
    finish(&dest, &part, total, Some(total), &opts, resumed_bytes).await
}

async fn finish(
    dest: &Path,
    part: &Path,
    size: u64,
    expected: Option<u64>,
    opts: &Options,
    resumed_bytes: u64,
) -> Result<Outcome, DownloadError> {
    if let Some(exp) = expected
        && size != exp {
            return Err(DownloadError::AllLanesFailed(format!("size {size} != expected {exp}")));
        }
    if let Some(sum) = opts.checksum.clone() {
        let p = part.to_path_buf();
        let ok = tokio::task::spawn_blocking(move || sum.verify(&p)).await.map_err(std::io::Error::other)??;
        if !ok {
            discard_partial(dest);
            return Err(DownloadError::ChecksumMismatch);
        }
    }
    if dest.exists() {
        std::fs::remove_file(dest)?;
    }
    std::fs::rename(part, dest)?;
    let _ = std::fs::remove_file(state_path(dest));
    Ok(Outcome { path: dest.to_path_buf(), size, resumed_bytes })
}

async fn single_stream(
    spec: &RequestSpec,
    lanes: &[Lane],
    writer: &DiskWriter,
    cancel: &CancellationToken,
    on_progress: &(impl Fn(Progress) + Send + Sync),
    total: Option<u64>,
) -> Result<u64, DownloadError> {
    let lane = lanes.iter().find(|l| l.enabled.load(Ordering::Relaxed)).ok_or(DownloadError::NoLanes)?;
    let mut conn = HttpConn::new(lane.route.clone());
    let mut resp = conn.get(spec, None).await?;
    if !resp.status.is_success() {
        return Err(DownloadError::Status(resp.status));
    }
    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut pos = 0u64;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(DownloadError::Cancelled),
            c = resp.chunk() => c?,
        };
        let Some(data) = chunk else { break };
        let n = data.len() as u64;
        writer.write(pos, data).await?;
        pos += n;
        if let Some(u) = &lane.usage {
            u.fetch_add(n, Ordering::Relaxed);
        }
        if last_report.elapsed() > Duration::from_millis(250) {
            last_report = Instant::now();
            let speed = (pos as f64 / started.elapsed().as_secs_f64().max(0.001)) as u64;
            on_progress(Progress {
                total,
                downloaded: pos,
                speed_bps: speed,
                lanes: vec![LaneProgress {
                    label: lane.route.label.clone(),
                    if_index: lane.route.if_index,
                    state: LaneState::Active,
                    streams: 1,
                    bytes: pos,
                    speed_bps: speed,
                    last_error: None,
                }],
            });
        }
    }
    Ok(pos)
}

async fn worker(sh: Arc<Shared>, li: usize, si: usize) {
    let lane = &sh.lanes[li];
    let mut conn = HttpConn::new(lane.cfg.route.clone());
    // Mirrors: streams start spread across all URLs; a failing mirror sends the stream back to the primary.
    let urls: Vec<url::Url> = std::iter::once(sh.spec.url.clone()).chain(sh.spec.mirrors.iter().cloned()).collect();
    let mut mirror = (li + si) % urls.len();
    let mut spec = sh.spec.with_url(urls[mirror].clone());
    loop {
        if sh.cancel.is_cancelled() {
            return;
        }
        // Gate: lane availability, ceiling, backoff, unreachable (only stream 0 probes).
        let wait = lane.evicted.load(Ordering::Relaxed)
            || !lane.cfg.enabled.load(Ordering::Relaxed)
            || lane.cap_reached()
            || si >= lane.ceiling.load(Ordering::Relaxed)
            || (lane.unreachable.load(Ordering::Relaxed) && si != 0)
            || lane.backoff_until.lock().unwrap().is_some_and(|t| t > Instant::now());
        if wait {
            if lane.evicted.load(Ordering::Relaxed) {
                return;
            }
            if sh.plan.lock().unwrap().complete() {
                return;
            }
            sleep_or_cancel(&sh.cancel, Duration::from_millis(200)).await;
            continue;
        }

        // Per-host connection limit: at the limit, release our idle connection and wait.
        let Some(host_permit) = crate::net::hostlimit::try_acquire(&spec.url) else {
            conn.reset();
            sleep_or_cancel(&sh.cancel, Duration::from_millis(150)).await;
            continue;
        };
        let take = sh.plan.lock().unwrap().take(li, lane.cfg.overflow_only, &sh.opts);
        let (id, start, end) = match take {
            Take::Finished => return,
            Take::Wait => {
                drop(host_permit);
                sleep_or_cancel(&sh.cancel, Duration::from_millis(100)).await;
                continue;
            }
            Take::Block { id, start, end } => (id, start, end),
        };

        lane.active.fetch_add(1, Ordering::Relaxed);
        let result = fetch_block(&sh, &spec, li, &mut conn, id, start, end).await;
        lane.active.fetch_sub(1, Ordering::Relaxed);
        drop(host_permit);

        match result {
            Ok(()) => lane.on_success(),
            Err(BlockError::Fatal(e)) => {
                sh.plan.lock().unwrap().give_back(id);
                sh.fail(e);
                return;
            }
            Err(BlockError::Lane(_)) if mirror != 0 => {
                // Blame the mirror, not the adapter.
                sh.plan.lock().unwrap().give_back(id);
                conn.reset();
                mirror = 0;
                spec = sh.spec.with_url(urls[0].clone());
            }
            Err(BlockError::Lane(kind)) => {
                sh.plan.lock().unwrap().give_back(id);
                conn.reset();
                match kind {
                    LaneFault::Network(msg) => lane.on_network_failure(msg),
                    LaneFault::Throttled(retry) => {
                        lane.set_error("server throttled (429/503)");
                        let c = lane.ceiling.load(Ordering::Relaxed);
                        if c > 1 {
                            lane.ceiling.store(c - 1, Ordering::Relaxed);
                        }
                        lane.backoff(retry);
                    }
                    LaneFault::Denied(status) => {
                        lane.set_error(format!("server refused this adapter ({status})"));
                        let n = lane.auth_failures.fetch_add(1, Ordering::Relaxed) + 1;
                        if sh.healthy_other_lane(li) {
                            if n >= 2 {
                                tracing::warn!("evicting lane {} after {status}", lane.cfg.route.label);
                                lane.evicted.store(true, Ordering::Relaxed);
                                if sh.all_lanes_evicted() {
                                    sh.fail(DownloadError::Status(status));
                                }
                                return;
                            }
                            lane.backoff(Duration::from_secs(1));
                        } else if n >= 3 {
                            sh.fail(DownloadError::Status(status));
                            return;
                        } else {
                            lane.backoff(Duration::from_secs(1));
                        }
                    }
                }
            }
        }
    }
}

enum LaneFault {
    Network(String),
    Throttled(Duration),
    Denied(StatusCode),
}

enum BlockError {
    Lane(LaneFault),
    Fatal(DownloadError),
}

async fn fetch_block(
    sh: &Shared,
    spec: &RequestSpec,
    li: usize,
    conn: &mut HttpConn,
    id: u64,
    start: u64,
    end: u64,
) -> Result<(), BlockError> {
    let lane = &sh.lanes[li];
    let on_mirror = spec.url != sh.spec.url;
    let resp = tokio::select! {
        _ = sh.cancel.cancelled() => return Ok(()),
        r = conn.get(spec, Some((start, Some(end - 1)))) => r,
    };
    let mut resp = match resp {
        Ok(r) => r,
        Err(e) if e.is_network() => return Err(BlockError::Lane(LaneFault::Network(e.to_string()))),
        Err(e) => return Err(BlockError::Fatal(e.into())),
    };

    match resp.status {
        StatusCode::PARTIAL_CONTENT => {
            if resp.content_range_start() != Some(start) {
                return Err(BlockError::Lane(LaneFault::Network("server returned wrong range".into())));
            }
            if resp.content_range_total().is_some_and(|t| t != sh.total) {
                if on_mirror {
                    return Err(BlockError::Lane(LaneFault::Network("mirror serves a different file size".into())));
                }
                return Err(BlockError::Fatal(DownloadError::RemoteChanged));
            }
            let etag = resp.header(header::ETAG);
            if let (false, Some(a), Some(b)) = (on_mirror, etag, sh.probe.etag.as_deref())
                && a != b {
                    return Err(BlockError::Fatal(DownloadError::RemoteChanged));
                }
        }
        // Server ignored Range on this adapter: only acceptable for a block starting at 0.
        StatusCode::OK if start == 0 => {}
        StatusCode::OK => return Err(BlockError::Lane(LaneFault::Network("server ignored Range".into()))),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let retry = resp.retry_after().unwrap_or(Duration::from_secs(5));
            return Err(BlockError::Lane(LaneFault::Throttled(retry)));
        }
        s @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => return Err(BlockError::Lane(LaneFault::Denied(s))),
        s if s.is_server_error() => return Err(BlockError::Lane(LaneFault::Network(format!("server error {s}")))),
        s if on_mirror => return Err(BlockError::Lane(LaneFault::Network(format!("mirror returned {s}")))),
        s => return Err(BlockError::Fatal(DownloadError::Status(s))),
    }

    loop {
        let next = tokio::select! {
            _ = sh.cancel.cancelled() => return Ok(()),
            r = tokio::time::timeout(sh.opts.stall_timeout, resp.chunk()) => r,
        };
        let data = match next {
            Err(_) => return Err(BlockError::Lane(LaneFault::Network("stalled".into()))),
            Ok(Err(e)) => return Err(BlockError::Lane(LaneFault::Network(e.to_string()))),
            Ok(Ok(None)) => {
                // Body ended. Fine if our (possibly shortened) block is complete.
                let mut plan = sh.plan.lock().unwrap();
                let a = plan.active.get(&id).expect("own block");
                if a.pos >= a.end {
                    let a = plan.active.remove(&id).unwrap();
                    let _ = a.start;
                    return Ok(());
                }
                drop(plan);
                return Err(BlockError::Lane(LaneFault::Network("connection closed early".into())));
            }
            Ok(Ok(Some(d))) => d,
        };

        if let Some(l) = &sh.opts.limiter {
            l.acquire(data.len() as u64).await;
        }

        // Claim the bytes we are allowed to write (a stealer may have moved our end).
        let (offset, allowed, finished) = {
            let mut plan = sh.plan.lock().unwrap();
            let a = plan.active.get_mut(&id).expect("own block");
            let allowed = (data.len() as u64).min(a.end.saturating_sub(a.pos));
            let offset = a.pos;
            a.pos += allowed;
            if allowed > 0 {
                a.last_progress = Instant::now();
            }
            let finished = a.pos >= a.end;
            if allowed > 0 {
                plan.done.insert(offset, offset + allowed);
            }
            if finished {
                plan.active.remove(&id);
            }
            (offset, allowed, finished)
        };

        if allowed > 0 {
            if let Err(e) = sh.writer.write(offset, data.slice(..allowed as usize)).await {
                return Err(BlockError::Fatal(e.into()));
            }
            lane.bytes.fetch_add(allowed, Ordering::Relaxed);
            sh.downloaded.fetch_add(allowed, Ordering::Relaxed);
            if let Some(u) = &lane.cfg.usage {
                u.fetch_add(allowed, Ordering::Relaxed);
            }
            if let Some(cap) = &lane.cfg.cap_remaining {
                let _ = cap.try_update(Ordering::Relaxed, Ordering::Relaxed, |c| Some(c.saturating_sub(allowed)));
            }
        }

        if finished {
            // If we were cut short the response still has bytes: the connection can't be reused.
            if offset + allowed < end || (data.len() as u64) > allowed {
                conn.reset();
            }
            // Out of cap: stop taking more work on this lane.
            return Ok(());
        }
    }
}

async fn sleep_or_cancel(cancel: &CancellationToken, d: Duration) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = tokio::time::sleep(d) => {}
    }
}

fn snapshot(sh: &Shared, speeds: &[f64]) -> Progress {
    let lanes: Vec<LaneProgress> = sh
        .lanes
        .iter()
        .zip(speeds)
        .map(|(l, s)| LaneProgress {
            label: l.cfg.route.label.clone(),
            if_index: l.cfg.route.if_index,
            state: l.state(),
            streams: l.active.load(Ordering::Relaxed),
            bytes: l.bytes.load(Ordering::Relaxed),
            speed_bps: *s as u64,
            last_error: l.last_error.lock().unwrap().clone(),
        })
        .collect();
    Progress {
        total: Some(sh.total),
        downloaded: sh.downloaded.load(Ordering::Relaxed),
        speed_bps: speeds.iter().sum::<f64>() as u64,
        lanes,
    }
}

async fn reporter(sh: Arc<Shared>, dest: PathBuf, on_progress: Arc<dyn Fn(Progress) + Send + Sync>) {
    let tick = Duration::from_millis(250);
    let mut last_bytes: Vec<u64> = vec![0; sh.lanes.len()];
    let mut speeds: Vec<f64> = vec![0.0; sh.lanes.len()];
    let mut last_progress_at = Instant::now();
    let mut last_total = sh.downloaded.load(Ordering::Relaxed);
    let mut last_checkpoint = Instant::now();
    loop {
        tokio::time::sleep(tick).await;
        for (i, l) in sh.lanes.iter().enumerate() {
            let b = l.bytes.load(Ordering::Relaxed);
            let inst = (b - last_bytes[i]) as f64 / tick.as_secs_f64();
            last_bytes[i] = b;
            speeds[i] = speeds[i] * 0.7 + inst * 0.3; // EMA smooths per-tick jitter
        }
        let p = snapshot(&sh, &speeds);
        let downloaded = p.downloaded;
        on_progress(p);

        if downloaded != last_total {
            last_total = downloaded;
            last_progress_at = Instant::now();
        } else if last_progress_at.elapsed() > sh.opts.give_up_after {
            let msg = sh
                .lanes
                .iter()
                .filter_map(|l| l.last_error.lock().unwrap().clone().map(|e| format!("{}: {e}", l.cfg.route.label)))
                .collect::<Vec<_>>()
                .join("; ");
            sh.fail(DownloadError::AllLanesFailed(if msg.is_empty() { "no progress".into() } else { msg }));
            return;
        }

        // Checkpoint resume state only after the data is really on disk.
        if last_checkpoint.elapsed() > Duration::from_secs(3) {
            last_checkpoint = Instant::now();
            let done = sh.plan.lock().unwrap().done.clone();
            if sh.writer.flush().await.is_ok() {
                let _ = save_resume(&dest, &sh.probe, &done);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_disposition() {
        assert_eq!(file_name_from_disposition(r#"attachment; filename="a b.zip""#).as_deref(), Some("a b.zip"));
        assert_eq!(
            file_name_from_disposition("attachment; filename=x.bin; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf").as_deref(),
            Some("résumé.pdf")
        );
        assert_eq!(sanitize_file_name("..\\evil:name?.exe."), "evil_name_.exe");
    }

    #[test]
    fn steals_half_of_biggest_block_then_whole_stalled_block() {
        let opts = Options { min_steal: 10, stall_timeout: Duration::from_millis(0), ..Default::default() };
        let mut plan = Plan { pending: VecDeque::new(), active: HashMap::new(), done: RangeSet::default(), next_id: 0 };
        let a = plan.insert(0, 100, 0);
        plan.active.get_mut(&a).unwrap().pos = 20;
        // stall_timeout 0 => block counts as stalled => whole remainder is taken.
        match plan.take(1, false, &opts) {
            Take::Block { start, end, .. } => assert_eq!((start, end), (20, 100)),
            _ => panic!("expected steal"),
        }
        assert_eq!(plan.active[&a].end, 20);

        let opts = Options { min_steal: 10, stall_timeout: Duration::from_secs(60), ..Default::default() };
        let mut plan = Plan { pending: VecDeque::new(), active: HashMap::new(), done: RangeSet::default(), next_id: 0 };
        let a = plan.insert(0, 100, 0);
        plan.active.get_mut(&a).unwrap().pos = 20;
        match plan.take(1, false, &opts) {
            Take::Block { start, end, .. } => assert_eq!((start, end), (60, 100)),
            _ => panic!("expected split"),
        }
        assert_eq!(plan.active[&a].end, 60);
    }
}
