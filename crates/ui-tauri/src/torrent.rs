//! `TorrentBackend` for the manager, backed by `ui-torrent` (librqbit).
//!
//! The librqbit session (DHT, listener) starts lazily on first torrent use. Its
//! adapter list is re-checked whenever a torrent starts: if the usable adapters
//! changed and no torrent is running, the session is rebuilt with the new list.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use tokio::sync::Mutex;
use ui_core::manager::{TorrentBackend, TorrentStatus};
use ui_ipc::{TorrentFileView, TorrentPreview};
use ui_torrent::{EngineOptions, TorrentEngine, TorrentSource};

type AdapterFn = Box<dyn Fn() -> Vec<u32> + Send + Sync>;

struct Inner {
    engine: Mutex<Option<(Vec<u32>, Arc<TorrentEngine>)>>,
    /// Snapshot readable from sync code (`status`).
    current: StdMutex<Option<Arc<TorrentEngine>>>,
    active: StdMutex<HashSet<usize>>,
    out: PathBuf,
    adapters: AdapterFn,
}

impl Inner {
    async fn engine(&self) -> anyhow::Result<Arc<TorrentEngine>> {
        let mut guard = self.engine.lock().await;
        let wanted = (self.adapters)();
        if let Some((have, e)) = guard.as_ref()
            && (*have == wanted || !self.active.lock().unwrap().is_empty()) {
                return Ok(e.clone());
            }
        let opts = EngineOptions {
            adapters: wanted.clone(),
            listen: Some("0.0.0.0:0".parse().unwrap()),
            enable_dht: true,
            enable_upnp: false,
            persistence_dir: None,
            disable_trackers: false,
        };
        let e = Arc::new(TorrentEngine::new(&self.out, opts).await?);
        *guard = Some((wanted, e.clone()));
        *self.current.lock().unwrap() = Some(e.clone());
        Ok(e)
    }
}

#[derive(Clone)]
pub struct Backend(Arc<Inner>);

impl Backend {
    /// `adapters` returns the interface indices to spread peers over (empty = OS routing).
    pub fn new(out: PathBuf, adapters: impl Fn() -> Vec<u32> + Send + Sync + 'static) -> Self {
        Self(Arc::new(Inner {
            engine: Mutex::new(None),
            current: StdMutex::new(None),
            active: StdMutex::new(HashSet::new()),
            out,
            adapters: Box::new(adapters),
        }))
    }
}

fn source(url: &str) -> anyhow::Result<TorrentSource> {
    // Local .torrent files (e.g. opened from Explorer) are read; everything else is a URL/magnet.
    let p = std::path::Path::new(url);
    if !url.contains("://") && !url.starts_with("magnet:") && p.is_file() {
        return Ok(TorrentSource::Bytes(std::fs::read(p)?.into()));
    }
    Ok(TorrentSource::Url(url.to_string()))
}

impl TorrentBackend for Backend {
    fn preview(&self, url: String) -> BoxFuture<'static, anyhow::Result<TorrentPreview>> {
        let inner = self.0.clone();
        async move {
            let meta = inner.engine().await?.inspect(&source(&url)?, Duration::from_secs(90)).await?;
            Ok(TorrentPreview {
                name: meta.name,
                info_hash: meta.info_hash,
                total_len: meta.total_len,
                files: meta.files.into_iter().map(|f| TorrentFileView { index: f.index as u32, path: f.path, len: f.len }).collect(),
            })
        }
        .boxed()
    }

    fn start(&self, url: String, out_dir: PathBuf, only_files: Option<Vec<usize>>) -> BoxFuture<'static, anyhow::Result<usize>> {
        let inner = self.0.clone();
        async move {
            let id = inner.engine().await?.add(&source(&url)?, Some(&out_dir), only_files, None).await?;
            inner.active.lock().unwrap().insert(id);
            Ok(id)
        }
        .boxed()
    }

    fn status(&self, id: usize) -> Option<TorrentStatus> {
        let e = self.0.current.lock().unwrap().clone()?;
        let p = e.progress(id)?;
        Some(TorrentStatus {
            total: p.total_bytes,
            done: p.progress_bytes,
            download_bps: p.download_bps,
            peers: p.live_peers,
            finished: p.finished,
            error: p.error,
            name: p.name,
        })
    }

    fn stop(&self, id: usize, delete_files: bool) -> BoxFuture<'static, anyhow::Result<()>> {
        let inner = self.0.clone();
        async move {
            inner.active.lock().unwrap().remove(&id);
            let e = inner.current.lock().unwrap().clone();
            match e {
                Some(e) => e.remove(id, delete_files).await,
                None => Ok(()),
            }
        }
        .boxed()
    }
}
