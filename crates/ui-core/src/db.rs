//! Single-writer SQLite actor (WAL mode).
//!
//! One dedicated thread owns the connection; everything else sends closures over a
//! channel. Network and scheduler tasks never block on SQLite.

use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot};

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Cheap-to-clone handle to the writer thread.
#[derive(Clone)]
pub struct DbHandle {
    tx: mpsc::Sender<Job>,
    path: PathBuf,
}

/// Bump when adding a migration below.
pub const SCHEMA_VERSION: u32 = 3;

impl DbHandle {
    pub async fn open(db_path: PathBuf) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let (tx, mut rx) = mpsc::channel::<Job>(1024);
        let (init_tx, init_rx) = oneshot::channel::<anyhow::Result<()>>();
        let path = db_path.clone();
        std::thread::Builder::new()
            .name("ui-sqlite-writer".into())
            .spawn(move || {
                let mut conn = match init_connection(&path) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                while let Some(job) = rx.blocking_recv() {
                    job(&mut conn);
                }
            })
            .context("spawn sqlite writer thread")?;
        init_rx.await.context("sqlite writer exited during init")??;
        Ok(Self { tx, path: db_path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `f` on the writer thread and return its result.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let (reply, rx) = oneshot::channel();
        let job: Job = Box::new(move |c| {
            let _ = reply.send(f(c));
        });
        self.tx.send(job).await.map_err(|_| anyhow::anyhow!("sqlite writer closed"))?;
        rx.await.map_err(|_| anyhow::anyhow!("sqlite writer dropped reply"))?
    }

    /// Wait for every queued job to finish (call before exit).
    pub async fn shutdown(&self) {
        let _ = self.call(|c| Ok(c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?)).await;
    }
}

fn init_connection(path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("open sqlite db {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    let version: u32 = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    migrate(&conn, version)?;
    Ok(conn)
}

fn migrate(conn: &Connection, from: u32) -> anyhow::Result<()> {
    if from < 2 {
        // v1 was the Phase 0 scaffold (never shipped): rebuild with the full schema.
        conn.execute_batch(
            "DROP TABLE IF EXISTS downloads;
             DROP TABLE IF EXISTS categories;
             DROP TABLE IF EXISTS queues;
             DROP TABLE IF EXISTS network_usage;

             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

             CREATE TABLE queues (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 max_concurrent INTEGER NOT NULL DEFAULT 3,
                 speed_limit INTEGER NOT NULL DEFAULT 0,
                 schedule_json TEXT NOT NULL DEFAULT '{}',
                 position INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE categories (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 extensions TEXT NOT NULL,
                 save_dir TEXT,
                 position INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE downloads (
                 id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 url TEXT NOT NULL,
                 file_name TEXT NOT NULL,
                 save_dir TEXT NOT NULL,
                 total_bytes INTEGER,
                 downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL,
                 queue_id TEXT NOT NULL DEFAULT 'main',
                 category TEXT,
                 headers_json TEXT NOT NULL DEFAULT '[]',
                 checksum TEXT,
                 format TEXT,
                 audio_url TEXT,
                 only_files_json TEXT,
                 error TEXT,
                 position INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 completed_at INTEGER
             );
             CREATE INDEX downloads_status ON downloads(status);

             CREATE TABLE adapters (
                 mac TEXT PRIMARY KEY,
                 friendly_name TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 streams INTEGER NOT NULL DEFAULT 4,
                 overflow_only INTEGER NOT NULL DEFAULT 0,
                 cap_bytes INTEGER,
                 cap_period TEXT NOT NULL DEFAULT 'monthly'
             );

             CREATE TABLE network_usage (
                 mac TEXT NOT NULL,
                 period_key TEXT NOT NULL,
                 bytes_used INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (mac, period_key)
             );

             INSERT OR IGNORE INTO queues (id, name, max_concurrent, position) VALUES ('main', 'Main', 3, 0);",
        )?;
    }
    if from < 3 {
        conn.execute_batch(
            "ALTER TABLE downloads ADD COLUMN mirrors_json TEXT;
             CREATE TABLE IF NOT EXISTS grabber_projects (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 options_json TEXT NOT NULL,
                 result_json TEXT,
                 updated_at INTEGER NOT NULL
             );",
        )?;
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wal_mode_schema_and_persistence() {
        let dir = std::env::temp_dir().join(format!("ui-core-db-{}", uuid::Uuid::new_v4()));
        let path = dir.join("t.db");

        let db = DbHandle::open(path.clone()).await.unwrap();
        db.call(|c| Ok(c.execute("INSERT INTO settings (key, value) VALUES ('k', 'v')", [])?)).await.unwrap();
        db.shutdown().await;
        drop(db);

        let db = DbHandle::open(path.clone()).await.unwrap();
        let v: String = db.call(|c| Ok(c.query_row("SELECT value FROM settings WHERE key='k'", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(v, "v");
        let (mode, ver, queues): (String, String, i64) = db
            .call(|c| {
                Ok((
                    c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
                    c.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM queues", [], |r| r.get(0))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(ver, SCHEMA_VERSION.to_string());
        assert_eq!(queues, 1, "default Main queue");
        db.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
