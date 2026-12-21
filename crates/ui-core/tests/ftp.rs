//! FTP engine against a minimal in-process FTP server (two simulated adapters).

mod support;

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use support::{A, B};
use tokio_util::sync::CancellationToken;
use ui_core::net::routed::Route;
use ui_core::scheduler::Lane;
use ui_core::transfer::ftp;

#[tokio::test(flavor = "multi_thread")]
async fn segmented_ftp_over_two_adapters() {
    let data = Arc::new(support::payload(20 * 1024 * 1024 + 123));
    let peers = Arc::new(Mutex::new(Vec::new()));
    let port = support::ftp_server(data.clone(), peers.clone()).await;
    let dir = std::env::temp_dir().join(format!("ui-ftp-{}", uuid::Uuid::new_v4()));
    let dest = dir.join("file.bin");
    let lanes = vec![Lane::new(Route::bind_only("A", A), 2), Lane::new(Route::bind_only("B", B), 2)];
    let url = url::Url::parse(&format!("ftp://127.0.0.1:{port}/file.bin")).unwrap();
    let out = ftp::download(&url, dest.clone(), lanes, |_| {}, CancellationToken::new()).await.unwrap();
    assert_eq!(out.size, data.len() as u64);
    assert!(std::fs::read(&dest).unwrap() == *data, "FTP file differs");
    let mut p = peers.lock().unwrap().clone();
    p.sort();
    p.dedup();
    assert_eq!(p, vec![IpAddr::from(A), IpAddr::from(B)]);
    let _ = std::fs::remove_dir_all(dir);
}
