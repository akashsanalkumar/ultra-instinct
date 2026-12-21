//! SQLite persistence for the manager (all calls go through the single writer).

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Local};
use rusqlite::{OptionalExtension, params};
use ui_ipc::{AdapterSettings, CapPeriod, CategoryInfo, DownloadKind, DownloadStatus, DownloadView, QueueInfo, Schedule};

use super::Rec;
use crate::db::DbHandle;

pub(crate) fn default_categories() -> Vec<CategoryInfo> {
    let c = |id: &str, name: &str, exts: &str| CategoryInfo {
        id: id.into(),
        name: name.into(),
        extensions: exts.split_whitespace().map(String::from).collect(),
        save_dir: None,
    };
    vec![
        c("compressed", "Compressed", "zip rar 7z gz tgz bz2 xz tar zst iso img cab"),
        c("documents", "Documents", "pdf doc docx xls xlsx ppt pptx odt ods txt rtf epub csv md"),
        c("music", "Music", "mp3 flac wav aac m4a ogg opus wma alac"),
        c("programs", "Programs", "exe msi msix appx apk dmg pkg deb rpm appimage bat"),
        c("video", "Video", "mp4 mkv avi mov webm flv wmv m4v ts 3gp"),
        c("images", "Images", "jpg jpeg png gif webp bmp svg tif tiff heic avif"),
    ]
}

pub(crate) async fn seed_defaults(db: &DbHandle) -> anyhow::Result<()> {
    let cats = default_categories();
    db.call(move |c| {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
        if n == 0 {
            for (i, cat) in cats.iter().enumerate() {
                c.execute(
                    "INSERT INTO categories (id, name, extensions, save_dir, position) VALUES (?1, ?2, ?3, NULL, ?4)",
                    params![cat.id, cat.name, cat.extensions.join(" "), i as i64],
                )?;
            }
        }
        c.execute("INSERT OR IGNORE INTO queues (id, name, max_concurrent, position) VALUES ('main', 'Main', 3, 0)", [])?;
        Ok(())
    })
    .await
}

pub(crate) async fn load_settings(db: &DbHandle) -> anyhow::Result<HashMap<String, String>> {
    db.call(|c| {
        let mut s = c.prepare("SELECT key, value FROM settings")?;
        let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .await
}

pub(crate) async fn set_setting(db: &DbHandle, key: &str, value: &str) -> anyhow::Result<()> {
    let (k, v) = (key.to_string(), value.to_string());
    db.call(move |c| {
        c.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![k, v],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn load_downloads(db: &DbHandle) -> anyhow::Result<HashMap<String, Rec>> {
    db.call(|c| {
        let mut s = c.prepare(
            "SELECT id, kind, url, file_name, save_dir, total_bytes, downloaded_bytes, status, queue_id, category,
                    headers_json, checksum, format, audio_url, only_files_json, error, position, created_at, mirrors_json
             FROM downloads",
        )?;
        let rows = s.query_map([], |r| {
            let headers: String = r.get(10)?;
            let only: Option<String> = r.get(14)?;
            Ok(Rec {
                view: DownloadView {
                    id: r.get(0)?,
                    kind: DownloadKind::parse(&r.get::<_, String>(1)?),
                    url: r.get(2)?,
                    file_name: r.get(3)?,
                    save_dir: r.get(4)?,
                    total_bytes: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
                    downloaded_bytes: r.get::<_, i64>(6)?.max(0) as u64,
                    status: DownloadStatus::parse(&r.get::<_, String>(7)?),
                    speed_bps: 0,
                    eta_secs: None,
                    error: r.get(15)?,
                    queue_id: r.get(8)?,
                    category: r.get(9)?,
                    lanes: vec![],
                    created_at: r.get(17)?,
                },
                headers: serde_json::from_str(&headers).unwrap_or_default(),
                checksum: r.get(11)?,
                format: r.get(12)?,
                audio_url: r.get(13)?,
                only_files: only.and_then(|o| serde_json::from_str(&o).ok()),
                mirrors: r.get::<_, Option<String>>(18)?.and_then(|m| serde_json::from_str(&m).ok()).unwrap_or_default(),
                position: r.get(16)?,
            })
        })?;
        let mut out = HashMap::new();
        for rec in rows {
            let rec = rec?;
            out.insert(rec.view.id.clone(), rec);
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn save_download(db: &DbHandle, r: &Rec) -> anyhow::Result<()> {
    let r = r.clone();
    db.call(move |c| {
        let v = &r.view;
        c.execute(
            "INSERT INTO downloads (id, kind, url, file_name, save_dir, total_bytes, downloaded_bytes, status, queue_id,
                category, headers_json, checksum, format, audio_url, only_files_json, error, position, created_at, mirrors_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
             ON CONFLICT(id) DO UPDATE SET
                file_name = excluded.file_name, save_dir = excluded.save_dir, total_bytes = excluded.total_bytes,
                downloaded_bytes = excluded.downloaded_bytes, status = excluded.status, queue_id = excluded.queue_id,
                category = excluded.category, error = excluded.error, position = excluded.position",
            params![
                v.id,
                v.kind.as_str(),
                v.url,
                v.file_name,
                v.save_dir,
                v.total_bytes.map(|t| t as i64),
                v.downloaded_bytes as i64,
                v.status.as_str(),
                v.queue_id,
                v.category,
                serde_json::to_string(&r.headers)?,
                r.checksum,
                r.format,
                r.audio_url,
                r.only_files.as_ref().map(serde_json::to_string).transpose()?,
                v.error,
                r.position,
                v.created_at,
                serde_json::to_string(&r.mirrors)?,
            ],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn mark_completed(db: &DbHandle, id: &str, at: i64) -> anyhow::Result<()> {
    let id = id.to_string();
    db.call(move |c| Ok(c.execute("UPDATE downloads SET completed_at = ?2 WHERE id = ?1", params![id, at]).map(|_| ())?))
        .await
}

pub(crate) async fn delete_download(db: &DbHandle, id: &str) -> anyhow::Result<()> {
    let id = id.to_string();
    db.call(move |c| Ok(c.execute("DELETE FROM downloads WHERE id = ?1", [id]).map(|_| ())?)).await
}

pub(crate) async fn load_queues(db: &DbHandle) -> anyhow::Result<Vec<QueueInfo>> {
    db.call(|c| {
        let mut s = c.prepare("SELECT id, name, max_concurrent, speed_limit, schedule_json FROM queues ORDER BY position")?;
        let rows = s.query_map([], |r| {
            let sched: String = r.get(4)?;
            Ok(QueueInfo {
                id: r.get(0)?,
                name: r.get(1)?,
                max_concurrent: r.get::<_, i64>(2)?.max(1) as u32,
                speed_limit_bps: r.get::<_, i64>(3)?.max(0) as u64,
                schedule: serde_json::from_str::<Schedule>(&sched).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .await
}

pub(crate) async fn save_queue(db: &DbHandle, q: &QueueInfo) -> anyhow::Result<()> {
    let q = q.clone();
    db.call(move |c| {
        c.execute(
            "INSERT INTO queues (id, name, max_concurrent, speed_limit, schedule_json) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, max_concurrent = excluded.max_concurrent,
                speed_limit = excluded.speed_limit, schedule_json = excluded.schedule_json",
            params![q.id, q.name, q.max_concurrent as i64, q.speed_limit_bps as i64, serde_json::to_string(&q.schedule)?],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn delete_queue(db: &DbHandle, id: &str) -> anyhow::Result<()> {
    let id = id.to_string();
    db.call(move |c| {
        c.execute("UPDATE downloads SET queue_id = 'main' WHERE queue_id = ?1", [&id])?;
        c.execute("DELETE FROM queues WHERE id = ?1", [&id])?;
        Ok(())
    })
    .await
}

pub(crate) async fn load_categories(db: &DbHandle) -> anyhow::Result<Vec<CategoryInfo>> {
    db.call(|c| {
        let mut s = c.prepare("SELECT id, name, extensions, save_dir FROM categories ORDER BY position, name")?;
        let rows = s.query_map([], |r| {
            Ok(CategoryInfo {
                id: r.get(0)?,
                name: r.get(1)?,
                extensions: r.get::<_, String>(2)?.split_whitespace().map(String::from).collect(),
                save_dir: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .await
}

pub(crate) async fn save_category(db: &DbHandle, cat: &CategoryInfo) -> anyhow::Result<()> {
    let cat = cat.clone();
    db.call(move |c| {
        c.execute(
            "INSERT INTO categories (id, name, extensions, save_dir) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, extensions = excluded.extensions, save_dir = excluded.save_dir",
            params![cat.id, cat.name, cat.extensions.join(" "), cat.save_dir],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn delete_category(db: &DbHandle, id: &str) -> anyhow::Result<()> {
    let id = id.to_string();
    db.call(move |c| Ok(c.execute("DELETE FROM categories WHERE id = ?1", [id]).map(|_| ())?)).await
}

pub(crate) async fn load_adapter_settings(db: &DbHandle) -> anyhow::Result<HashMap<String, AdapterSettings>> {
    db.call(|c| {
        let mut s = c.prepare("SELECT mac, enabled, streams, overflow_only, cap_bytes, cap_period FROM adapters")?;
        let rows = s.query_map([], |r| {
            Ok(AdapterSettings {
                mac: r.get(0)?,
                enabled: r.get::<_, i64>(1)? != 0,
                streams: r.get::<_, i64>(2)?.max(1) as u32,
                overflow_only: r.get::<_, i64>(3)? != 0,
                cap_bytes: r.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                cap_period: CapPeriod::parse(&r.get::<_, String>(5)?),
            })
        })?;
        let mut out = HashMap::new();
        for s in rows {
            let s = s?;
            out.insert(s.mac.clone(), s);
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn save_adapter_settings(db: &DbHandle, s: &AdapterSettings) -> anyhow::Result<()> {
    let s = s.clone();
    db.call(move |c| {
        c.execute(
            "INSERT INTO adapters (mac, friendly_name, enabled, streams, overflow_only, cap_bytes, cap_period)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(mac) DO UPDATE SET enabled = excluded.enabled, streams = excluded.streams,
                overflow_only = excluded.overflow_only, cap_bytes = excluded.cap_bytes, cap_period = excluded.cap_period",
            params![s.mac, s.enabled as i64, s.streams as i64, s.overflow_only as i64, s.cap_bytes.map(|b| b as i64), s.cap_period.as_str()],
        )?;
        Ok(())
    })
    .await
}

/// Usage-period keys for "now": `d:2026-12-13`, `w:2026-W50`, `m:2026-12`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodKeys {
    pub daily: String,
    pub weekly: String,
    pub monthly: String,
}

impl PeriodKeys {
    pub fn for_period(&self, p: CapPeriod) -> String {
        match p {
            CapPeriod::Daily => self.daily.clone(),
            CapPeriod::Weekly => self.weekly.clone(),
            CapPeriod::Monthly => self.monthly.clone(),
        }
    }
}

pub fn period_keys(now: DateTime<Local>) -> PeriodKeys {
    let w = now.iso_week();
    PeriodKeys {
        daily: format!("d:{}", now.format("%Y-%m-%d")),
        weekly: format!("w:{}-W{:02}", w.year(), w.week()),
        monthly: format!("m:{}", now.format("%Y-%m")),
    }
}

pub(crate) async fn add_usage(db: &DbHandle, mac: &str, keys: &PeriodKeys, bytes: u64) -> anyhow::Result<()> {
    let mac = mac.to_string();
    let keys = keys.clone();
    db.call(move |c| {
        for k in [&keys.daily, &keys.weekly, &keys.monthly] {
            c.execute(
                "INSERT INTO network_usage (mac, period_key, bytes_used) VALUES (?1, ?2, ?3)
                 ON CONFLICT(mac, period_key) DO UPDATE SET bytes_used = bytes_used + excluded.bytes_used",
                params![mac, k, bytes as i64],
            )?;
        }
        Ok(())
    })
    .await
}

pub(crate) async fn usage(db: &DbHandle, mac: &str, key: &str) -> anyhow::Result<u64> {
    let (mac, key) = (mac.to_string(), key.to_string());
    db.call(move |c| {
        let v: Option<i64> = c
            .query_row("SELECT bytes_used FROM network_usage WHERE mac = ?1 AND period_key = ?2", params![mac, key], |r| r.get(0))
            .optional()?;
        Ok(v.unwrap_or(0).max(0) as u64)
    })
    .await
}

pub(crate) async fn reset_usage(db: &DbHandle, mac: &str) -> anyhow::Result<()> {
    let mac = mac.to_string();
    db.call(move |c| Ok(c.execute("DELETE FROM network_usage WHERE mac = ?1", [mac]).map(|_| ())?)).await
}

pub(crate) async fn load_grab_projects(db: &DbHandle) -> anyhow::Result<Vec<crate::grabber::GrabProject>> {
    db.call(|c| {
        let mut s = c.prepare("SELECT id, name, options_json, result_json, updated_at FROM grabber_projects ORDER BY updated_at DESC")?;
        let rows = s.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, i64>(4)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, opts, res, at) = row?;
            out.push(crate::grabber::GrabProject {
                id,
                name,
                options: serde_json::from_str(&opts).unwrap_or_default(),
                result: res.and_then(|r| serde_json::from_str(&r).ok()),
                updated_at: at as f64,
            });
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn save_grab_project(db: &DbHandle, p: &crate::grabber::GrabProject) -> anyhow::Result<()> {
    let p = p.clone();
    db.call(move |c| {
        c.execute(
            "INSERT INTO grabber_projects (id, name, options_json, result_json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, options_json = excluded.options_json,
                result_json = excluded.result_json, updated_at = excluded.updated_at",
            params![p.id, p.name, serde_json::to_string(&p.options)?, p.result.as_ref().map(serde_json::to_string).transpose()?, p.updated_at as i64],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn delete_grab_project(db: &DbHandle, id: &str) -> anyhow::Result<()> {
    let id = id.to_string();
    db.call(move |c| Ok(c.execute("DELETE FROM grabber_projects WHERE id = ?1", [id]).map(|_| ())?)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn period_keys_format() {
        let t = Local.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap();
        let k = period_keys(t);
        assert_eq!(k.daily, "d:2026-12-13");
        assert_eq!(k.weekly, "w:2026-W50");
        assert_eq!(k.monthly, "m:2026-12");
    }
}
