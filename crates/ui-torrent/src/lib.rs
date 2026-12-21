//! BitTorrent / magnet engine on top of `librqbit`.
//!
//! Per-adapter peer binding: the session is created with `bind_device_name` =
//! a comma-separated list of interface indices (e.g. `"6,41"`). Our vendored
//! `librqbit-dualstack-sockets` implements this on Windows with
//! `IP_UNICAST_IF`, rotating across the list for each new socket, so outgoing
//! peer connections are spread across adapters. (Upstream returns
//! `BindDeviceNotSupported` on Windows.)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListenerMode, ListenerOptions, Session, SessionOptions,
    TorrentStatsState, api::TorrentIdOrHash,
};
use serde::{Deserialize, Serialize};

/// librqbit's session-local torrent id.
pub type TorrentId = usize;

/// Where a torrent comes from.
#[derive(Debug, Clone)]
pub enum TorrentSource {
    /// `magnet:?xt=...` or an `http(s)://` URL to a `.torrent`.
    Url(String),
    /// Raw `.torrent` file contents.
    Bytes(bytes::Bytes),
}

impl TorrentSource {
    fn to_add(&self) -> AddTorrent<'_> {
        match self {
            Self::Url(u) => AddTorrent::from_url(u.as_str()),
            Self::Bytes(b) => AddTorrent::from_bytes(b.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFile {
    pub index: usize,
    pub path: String,
    pub len: u64,
}

/// Metadata resolved before starting (for the file picker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentMeta {
    pub info_hash: String,
    pub name: Option<String>,
    pub files: Vec<TorrentFile>,
    pub total_len: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentProgress {
    pub id: TorrentId,
    pub name: Option<String>,
    pub state: String,
    pub total_bytes: u64,
    pub progress_bytes: u64,
    pub uploaded_bytes: u64,
    pub download_bps: u64,
    pub upload_bps: u64,
    pub live_peers: u32,
    pub finished: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EngineOptions {
    /// Interface indices to spread peer connections over. Empty = OS default routing.
    pub adapters: Vec<u32>,
    /// TCP listen address for incoming peers. `None` = don't listen (outgoing only).
    pub listen: Option<std::net::SocketAddr>,
    pub enable_dht: bool,
    pub enable_upnp: bool,
    /// Persist session state (resume torrents after restart) in this folder.
    pub persistence_dir: Option<PathBuf>,
    pub disable_trackers: bool,
}

pub struct TorrentEngine {
    session: Arc<Session>,
}

impl TorrentEngine {
    pub async fn new(default_out: &Path, opts: EngineOptions) -> anyhow::Result<Self> {
        let bind_device_name =
            (!opts.adapters.is_empty()).then(|| opts.adapters.iter().map(u32::to_string).collect::<Vec<_>>().join(","));
        let mut so = SessionOptions {
            bind_device_name,
            disable_trackers: opts.disable_trackers,
            disable_local_service_discovery: true,
            listen: opts.listen.map(|addr| ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: addr,
                enable_upnp_port_forwarding: opts.enable_upnp,
                ..Default::default()
            }),
            fastresume: opts.persistence_dir.is_some(),
            persistence: opts.persistence_dir.as_ref().map(|d| librqbit::SessionPersistenceConfig::Json {
                folder: Some(d.clone()),
            }),
            ..Default::default()
        };
        if !opts.enable_dht {
            so.dht = None;
        }
        let session = Session::new_with_opts(default_out.to_path_buf(), so).await.context("start torrent session")?;
        Ok(Self { session })
    }

    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.session.listen_addr()
    }

    /// Resolve metadata (for magnets this contacts peers/DHT) without downloading.
    pub async fn inspect(&self, src: &TorrentSource, timeout: Duration) -> anyhow::Result<TorrentMeta> {
        let fut = self.session.add_torrent(src.to_add(), Some(AddTorrentOptions { list_only: true, ..Default::default() }));
        let resp = tokio::time::timeout(timeout, fut).await.context("timed out resolving torrent metadata")??;
        let AddTorrentResponse::ListOnly(r) = resp else { bail!("unexpected response to list_only") };
        let files: Vec<TorrentFile> = r
            .info
            .iter_file_details()
            .enumerate()
            .map(|(index, f)| TorrentFile { index, path: f.filename.to_string(), len: f.len })
            .collect();
        Ok(TorrentMeta {
            info_hash: r.info_hash.as_string(),
            name: r.info.name().map(|n| n.to_string()),
            total_len: files.iter().map(|f| f.len).sum(),
            files,
        })
    }

    /// Start downloading. `only_files` = selected file indices (None = all).
    pub async fn add(
        &self,
        src: &TorrentSource,
        out_dir: Option<&Path>,
        only_files: Option<Vec<usize>>,
        initial_peers: Option<Vec<std::net::SocketAddr>>,
    ) -> anyhow::Result<TorrentId> {
        let opts = AddTorrentOptions {
            only_files,
            overwrite: true,
            output_folder: out_dir.map(|p| p.to_string_lossy().into_owned()),
            initial_peers,
            ..Default::default()
        };
        match self.session.add_torrent(src.to_add(), Some(opts)).await? {
            AddTorrentResponse::Added(id, _) | AddTorrentResponse::AlreadyManaged(id, _) => Ok(id),
            AddTorrentResponse::ListOnly(_) => bail!("torrent was added in list-only mode"),
        }
    }

    pub fn progress(&self, id: TorrentId) -> Option<TorrentProgress> {
        let h = self.session.get(TorrentIdOrHash::Id(id))?;
        let s = h.stats();
        let state = match &s.state {
            TorrentStatsState::Initializing { .. } => "initializing",
            TorrentStatsState::Live => "live",
            TorrentStatsState::Paused => "paused",
            _ => "error",
        };
        let (down, up, peers) = s
            .live
            .as_ref()
            .map(|l| (l.download_speed.as_bytes(), l.upload_speed.as_bytes(), l.snapshot.peer_stats.live))
            .unwrap_or((0, 0, 0));
        Some(TorrentProgress {
            id,
            name: h.name(),
            state: state.into(),
            total_bytes: s.total_bytes,
            progress_bytes: s.progress_bytes,
            uploaded_bytes: s.uploaded_bytes,
            download_bps: down,
            upload_bps: up,
            live_peers: peers,
            finished: s.finished,
            error: s.error.clone(),
        })
    }

    pub async fn pause(&self, id: TorrentId) -> anyhow::Result<()> {
        let h = self.session.get(TorrentIdOrHash::Id(id)).context("unknown torrent")?;
        self.session.pause(&h).await
    }

    pub async fn resume(&self, id: TorrentId) -> anyhow::Result<()> {
        let h = self.session.get(TorrentIdOrHash::Id(id)).context("unknown torrent")?;
        self.session.unpause(&h).await
    }

    pub async fn remove(&self, id: TorrentId, delete_files: bool) -> anyhow::Result<()> {
        self.session.delete(TorrentIdOrHash::Id(id), delete_files).await
    }

    /// Wait until the torrent finishes (or `timeout`).
    pub async fn wait_finished(&self, id: TorrentId, timeout: Duration) -> anyhow::Result<TorrentProgress> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let p = self.progress(id).context("torrent disappeared")?;
            if p.finished {
                return Ok(p);
            }
            if let Some(e) = &p.error {
                bail!("torrent error: {e}");
            }
            if tokio::time::Instant::now() > deadline {
                bail!("timed out at {}/{} bytes", p.progress_bytes, p.total_bytes);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Build a `.torrent` for a local file or folder (used by tests and "create torrent").
    pub async fn create_torrent(path: &Path) -> anyhow::Result<bytes::Bytes> {
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(4);
        let r = librqbit::create_torrent(path, librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(64 * 1024) }, &spawner)
            .await?;
        r.as_bytes()
    }
}
