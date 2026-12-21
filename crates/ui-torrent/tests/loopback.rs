//! Seed a torrent from one session and download it with another over loopback:
//! no internet, trackers or DHT involved.

use std::net::SocketAddr;
use std::time::Duration;

use ui_torrent::{EngineOptions, TorrentEngine, TorrentSource};

#[tokio::test(flavor = "multi_thread")]
async fn seed_and_leech_over_loopback_with_file_selection() {
    seed_and_leech(vec![]).await;
}

/// Exercises the vendored Windows BindDevice patch (IP_UNICAST_IF, rotating list):
/// Windows loopback is interface index 1.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn leech_with_pinned_adapter_list() {
    seed_and_leech(vec![1, 1]).await;
}

async fn seed_and_leech(adapters: Vec<u32>) {
    let root = std::env::temp_dir().join(format!("ui-torrent-{}", uuid::Uuid::new_v4()));
    let seed_dir = root.join("seed").join("pack");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    std::fs::write(seed_dir.join("big.bin"), &big).unwrap();
    std::fs::write(seed_dir.join("skip.txt"), b"not wanted").unwrap();
    let torrent = TorrentSource::Bytes(TorrentEngine::create_torrent(&seed_dir).await.unwrap());

    let seeder = TorrentEngine::new(
        &root.join("seed"),
        EngineOptions { listen: Some("127.0.0.1:0".parse().unwrap()), disable_trackers: true, ..Default::default() },
    )
    .await
    .unwrap();
    let sid = seeder.add(&torrent, Some(&seed_dir), None, None).await.unwrap();
    let s = seeder.wait_finished(sid, Duration::from_secs(30)).await.unwrap();
    assert!(s.finished, "seeder must verify existing data");
    let seed_addr: SocketAddr = seeder.listen_addr().expect("seeder listening");

    let leecher = TorrentEngine::new(&root.join("leech"), EngineOptions { adapters, disable_trackers: true, ..Default::default() })
        .await
        .unwrap();
    let meta = leecher.inspect(&torrent, Duration::from_secs(10)).await.unwrap();
    let big_idx = meta.files.iter().find(|f| f.path.ends_with("big.bin")).unwrap().index;
    assert_eq!(meta.files.len(), 2);

    let lid = leecher
        .add(&torrent, Some(&root.join("leech")), Some(vec![big_idx]), Some(vec![seed_addr]))
        .await
        .unwrap();
    let done = leecher.wait_finished(lid, Duration::from_secs(60)).await.unwrap();
    assert!(done.finished);

    let got = std::fs::read(root.join("leech").join("big.bin")).unwrap();
    assert_eq!(got.len(), big.len());
    assert!(got == big, "downloaded bytes differ");
    let _ = std::fs::remove_dir_all(root);
}
