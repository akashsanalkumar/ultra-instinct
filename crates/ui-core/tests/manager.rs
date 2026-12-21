//! Download manager end-to-end tests (local origin, OS routing).

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::A;
use ui_core::db::DbHandle;
use ui_core::manager::{Manager, ManagerConfig, RoutingMode};
use ui_ipc::{AddDownloadRequest, DownloadEvent, DownloadStatus, QueueInfo, Schedule};

struct Env {
    dir: PathBuf,
    mgr: Manager,
    events: Arc<Mutex<Vec<DownloadEvent>>>,
}

async fn env_at(dir: PathBuf) -> Env {
    let db = DbHandle::open(dir.join("t.db")).await.unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = events.clone();
    let mgr = Manager::start(
        db,
        ManagerConfig { default_dir: dir.join("dl"), tick: Duration::from_millis(100) },
        Arc::new(move |e| ev.lock().unwrap().push(e)),
        None,
    )
    .await
    .unwrap();
    mgr.set_routing_mode(RoutingMode::System).await.unwrap();
    mgr.set_default_dir(dir.join("dl")).await.unwrap();
    Env { dir, mgr, events }
}

async fn env() -> Env {
    env_at(std::env::temp_dir().join(format!("ui-mgr-{}", uuid::Uuid::new_v4()))).await
}

async fn wait_status(mgr: &Manager, id: &str, want: DownloadStatus, secs: u64) -> ui_ipc::DownloadView {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let v = mgr.get(id).unwrap();
        if v.status == want {
            return v;
        }
        assert!(v.status != DownloadStatus::Error || want == DownloadStatus::Error, "download failed: {:?}", v.error);
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {want:?}, at {:?}", v.status);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_file_categorizes_and_persists() {
    let o = support::start(3 * 1024 * 1024, true).await;
    let e = env().await;
    let url = format!("http://{}/file.bin", o.addr);
    let v = e.mgr.add(AddDownloadRequest { url: url.clone(), file_name: Some("setup.zip".into()), ..Default::default() }).await.unwrap();
    assert_eq!(v.category.as_deref(), Some("Compressed"));
    assert!(v.save_dir.ends_with("Compressed"), "{}", v.save_dir);

    let done = wait_status(&e.mgr, &v.id, DownloadStatus::Completed, 30).await;
    assert_eq!(done.downloaded_bytes, 3 * 1024 * 1024);
    let path = PathBuf::from(&done.save_dir).join(&done.file_name);
    assert_eq!(std::fs::read(&path).unwrap(), *o.data);
    assert!(e.events.lock().unwrap().iter().any(|ev| matches!(ev, DownloadEvent::Updated { download } if download.status == DownloadStatus::Downloading)));

    // Restart on the same DB: the completed download is still listed.
    e.mgr.shutdown().await;
    let e2 = env_at(e.dir.clone()).await;
    let list = e2.mgr.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, DownloadStatus::Completed);
    e2.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_concurrency_is_respected() {
    let o = support::start(1024 * 1024, true).await;
    o.chaos.throttle.lock().unwrap().insert(A.into(), 2_000_000);
    let e = env().await;
    let mut q = e.mgr.queues().into_iter().find(|q| q.id == "main").unwrap();
    q.max_concurrent = 1;
    e.mgr.save_queue(q).await.unwrap();

    let mut ids = Vec::new();
    for i in 0..3 {
        let v = e
            .mgr
            .add(AddDownloadRequest { url: format!("http://{}/file.bin", o.addr), file_name: Some(format!("f{i}.bin")), ..Default::default() })
            .await
            .unwrap();
        ids.push(v.id);
    }
    let mut max_running = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    loop {
        let list = e.mgr.list();
        let running = list.iter().filter(|d| matches!(d.status, DownloadStatus::Downloading | DownloadStatus::Probing)).count();
        max_running = max_running.max(running);
        if list.iter().all(|d| d.status == DownloadStatus::Completed) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "queue did not finish: {list:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(max_running, 1, "max_concurrent=1 must serialize downloads");
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume_mid_download() {
    let o = support::start(4 * 1024 * 1024, true).await;
    o.chaos.throttle.lock().unwrap().insert(A.into(), 100_000);
    let e = env().await;
    let v = e.mgr.add(AddDownloadRequest::url(format!("http://{}/file.bin", o.addr))).await.unwrap();
    wait_status(&e.mgr, &v.id, DownloadStatus::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    e.mgr.pause(&v.id).await.unwrap();
    let paused = wait_status(&e.mgr, &v.id, DownloadStatus::Paused, 10).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(paused.downloaded_bytes > 0);

    o.chaos.throttle.lock().unwrap().clear();
    e.mgr.resume(&v.id).await.unwrap();
    let done = wait_status(&e.mgr, &v.id, DownloadStatus::Completed, 30).await;
    let path = PathBuf::from(&done.save_dir).join(&done.file_name);
    assert_eq!(std::fs::read(&path).unwrap(), *o.data, "resumed file must be exact");
    // Resume must not have re-downloaded everything.
    let served: usize = o.chaos.log.lock().unwrap().len();
    assert!(served > 2);
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_schedule_window_keeps_downloads_queued() {
    let o = support::start(256 * 1024, true).await;
    let e = env().await;
    // A window that is never open: 1-minute window on a day list that excludes every day.
    let night = e
        .mgr
        .save_queue(QueueInfo {
            id: String::new(),
            name: "Never".into(),
            max_concurrent: 2,
            speed_limit_bps: 0,
            schedule: Schedule { enabled: true, start_minute: 0, end_minute: 1, days: vec![9] },
        })
        .await
        .unwrap();
    let v = e
        .mgr
        .add(AddDownloadRequest { url: format!("http://{}/file.bin", o.addr), queue_id: Some(night.id.clone()), ..Default::default() })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(e.mgr.get(&v.id).unwrap().status, DownloadStatus::Queued);

    // Moving it to Main (no schedule) starts it.
    e.mgr.set_queue(&v.id, "main").await.unwrap();
    wait_status(&e.mgr, &v.id, DownloadStatus::Completed, 20).await;
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_with_files_deletes_everything() {
    let o = support::start(512 * 1024, true).await;
    let e = env().await;
    let v = e.mgr.add(AddDownloadRequest::url(format!("http://{}/file.bin", o.addr))).await.unwrap();
    let done = wait_status(&e.mgr, &v.id, DownloadStatus::Completed, 20).await;
    let path = PathBuf::from(&done.save_dir).join(&done.file_name);
    assert!(path.exists());
    e.mgr.remove(&v.id, true).await.unwrap();
    assert!(!path.exists());
    assert!(e.mgr.get(&v.id).is_none());
    assert!(e.events.lock().unwrap().iter().any(|ev| matches!(ev, DownloadEvent::Removed { id } if *id == v.id)));
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_bad_input() {
    let e = env().await;
    assert!(e.mgr.add(AddDownloadRequest::url("gopher://x/y")).await.is_err());
    assert!(e.mgr.add(AddDownloadRequest { url: "https://x/y".into(), checksum: Some("sha256:nothex".into()), ..Default::default() }).await.is_err());
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn ftp_download_through_manager() {
    let data = Arc::new(support::payload(3 * 1024 * 1024));
    let port = support::ftp_server(data.clone(), Arc::new(Mutex::new(Vec::new()))).await;
    let e = env().await;
    let v = e.mgr.add(AddDownloadRequest::url(format!("ftp://127.0.0.1:{port}/pub/data.bin"))).await.unwrap();
    assert_eq!(v.kind, ui_ipc::DownloadKind::Ftp);
    let done = wait_status(&e.mgr, &v.id, DownloadStatus::Completed, 30).await;
    assert_eq!(done.file_name, "data.bin");
    assert!(std::fs::read(PathBuf::from(&done.save_dir).join(&done.file_name)).unwrap() == *data);
    e.mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&e.dir);
}
