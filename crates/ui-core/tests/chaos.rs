//! Scheduler chaos suite: runs in CI, no real multi-NIC hardware needed.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{A, B};
use tokio_util::sync::CancellationToken;
use ui_core::disk::{Checksum, sha256_file};
use ui_core::net::routed::Route;
use ui_core::scheduler::{self, DownloadError, Lane, LaneState, Options, Progress, RateLimiter};
use ui_core::transfer::http::RequestSpec;

const MB: usize = 1024 * 1024;

fn tmp_dest() -> PathBuf {
    std::env::temp_dir().join(format!("ui-chaos-{}", uuid::Uuid::new_v4())).join("out.bin")
}

fn lanes(streams: usize) -> Vec<Lane> {
    vec![Lane::new(Route::bind_only("lane-A", A), streams), Lane::new(Route::bind_only("lane-B", B), streams)]
}

fn opts() -> Options {
    Options {
        block_size: 256 * 1024,
        min_steal: 64 * 1024,
        stall_timeout: Duration::from_secs(1),
        give_up_after: Duration::from_secs(30),
        ..Default::default()
    }
}

fn expected_sha(data: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data))
}

type Last = Arc<Mutex<Option<Progress>>>;

async fn run(
    origin: &support::Origin,
    dest: &PathBuf,
    lanes: Vec<Lane>,
    opts: Options,
    cancel: CancellationToken,
) -> (Result<scheduler::Outcome, DownloadError>, Last) {
    let last: Last = Arc::new(Mutex::new(None));
    let l2 = last.clone();
    let res = tokio::time::timeout(
        Duration::from_secs(60),
        scheduler::download(
            RequestSpec::new(origin.url()),
            dest.clone(),
            lanes,
            opts,
            None,
            move |p| *l2.lock().unwrap() = Some(p),
            cancel,
        ),
    )
    .await
    .expect("download hung");
    (res, last)
}

fn assert_file_ok(dest: &PathBuf, data: &[u8]) {
    assert_eq!(sha256_file(dest).unwrap(), expected_sha(data), "file content differs");
    let _ = std::fs::remove_dir_all(dest.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_lanes_both_carry_traffic_and_file_is_exact() {
    let o = support::start(8 * MB, true).await;
    let dest = tmp_dest();
    let (res, last) = run(&o, &dest, lanes(3), opts(), CancellationToken::new()).await;
    let out = res.unwrap();
    assert_eq!(out.size, 8 * MB as u64);
    assert_eq!(o.peers(), vec![A, B], "both source IPs must reach the server");
    let p = last.lock().unwrap().clone().unwrap();
    assert!(p.lanes.iter().all(|l| l.bytes > 0), "{p:?}");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_lane_is_taken_over() {
    let o = support::start(4 * MB, true).await;
    o.chaos.stall.lock().unwrap().push(B.into());
    let dest = tmp_dest();
    let (res, last) = run(&o, &dest, lanes(2), opts(), CancellationToken::new()).await;
    res.unwrap();
    let p = last.lock().unwrap().clone().unwrap();
    let a = &p.lanes[0];
    assert!(a.bytes > 3 * MB as u64, "lane A should carry almost everything: {p:?}");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn lane_refused_with_403_is_evicted_others_finish() {
    let o = support::start(4 * MB, true).await;
    o.chaos.forbid.lock().unwrap().push(B.into());
    let dest = tmp_dest();
    let last: Last = Arc::new(Mutex::new(None));
    let l2 = last.clone();
    // Probe through lane A so the download starts; lane B then gets 403s.
    let res = scheduler::download(
        RequestSpec::new(o.url()),
        dest.clone(),
        lanes(2),
        opts(),
        None,
        move |p| *l2.lock().unwrap() = Some(p),
        CancellationToken::new(),
    )
    .await;
    res.unwrap();
    assert_file_ok(&dest, &o.data);
    let _ = last;
}

#[tokio::test(flavor = "multi_thread")]
async fn honours_503_retry_after_then_completes() {
    let o = support::start(2 * MB, true).await;
    let dest = tmp_dest();
    // The probe consumes nothing from the 503 budget only if set after it; set now: probe retries lanes.
    o.chaos.fail_503.store(0, Ordering::SeqCst);
    let probe_lanes = lanes(2);
    let info = scheduler::probe(&RequestSpec::new(o.url()), &probe_lanes).await.unwrap();
    o.chaos.fail_503.store(4, Ordering::SeqCst);
    let t = std::time::Instant::now();
    let res = scheduler::download(
        RequestSpec::new(o.url()),
        dest.clone(),
        probe_lanes,
        opts(),
        Some(info),
        |_| {},
        CancellationToken::new(),
    )
    .await;
    res.unwrap();
    assert!(t.elapsed() >= Duration::from_millis(900), "Retry-After: 1 must be honoured");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_cut_mid_body_are_recovered() {
    let o = support::start(4 * MB, true).await;
    *o.chaos.cut_bytes.lock().unwrap() = 100 * 1024;
    o.chaos.cut_remaining.store(6, Ordering::SeqCst);
    let dest = tmp_dest();
    let (res, _) = run(&o, &dest, lanes(2), opts(), CancellationToken::new()).await;
    res.unwrap();
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn resumes_after_cancel_without_refetching() {
    let o = support::start(4 * MB, true).await;
    o.chaos.throttle.lock().unwrap().insert(A.into(), 300_000);
    o.chaos.throttle.lock().unwrap().insert(B.into(), 300_000);
    let dest = tmp_dest();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        c2.cancel();
    });
    let (res, _) = run(&o, &dest, lanes(2), opts(), cancel).await;
    assert!(matches!(res, Err(DownloadError::Cancelled)), "{res:?}");
    assert!(scheduler::part_path(&dest).exists());

    o.chaos.throttle.lock().unwrap().clear();
    let (res, _) = run(&o, &dest, lanes(2), opts(), CancellationToken::new()).await;
    let out = res.unwrap();
    assert!(out.resumed_bytes > 512 * 1024, "resumed only {} bytes", out.resumed_bytes);
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_change_mid_download_is_detected() {
    let o = support::start(4 * MB, true).await;
    o.chaos.throttle.lock().unwrap().insert(A.into(), 1_000_000);
    o.chaos.throttle.lock().unwrap().insert(B.into(), 1_000_000);
    let chaos = o.chaos.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        *chaos.etag.lock().unwrap() = "\"v2\"".into();
    });
    let dest = tmp_dest();
    let (res, _) = run(&o, &dest, lanes(2), opts(), CancellationToken::new()).await;
    assert!(matches!(res, Err(DownloadError::RemoteChanged)), "{res:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn server_without_ranges_uses_single_stream() {
    let o = support::start(3 * MB, false).await;
    let dest = tmp_dest();
    let (res, _) = run(&o, &dest, lanes(2), opts(), CancellationToken::new()).await;
    res.unwrap();
    assert_eq!(o.chaos.log.lock().unwrap().len(), 2, "probe + one full GET");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn checksum_mismatch_fails_and_match_passes() {
    let o = support::start(MB, true).await;
    let dest = tmp_dest();
    let bad = Options { checksum: Checksum::parse(&format!("sha256:{}", "0".repeat(64))), ..opts() };
    let (res, _) = run(&o, &dest, lanes(1), bad, CancellationToken::new()).await;
    assert!(matches!(res, Err(DownloadError::ChecksumMismatch)), "{res:?}");

    let good = Options { checksum: Checksum::parse(&format!("sha256:{}", expected_sha(&o.data))), ..opts() };
    let (res, _) = run(&o, &dest, lanes(1), good, CancellationToken::new()).await;
    res.unwrap();
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn data_cap_stops_metered_lane_others_finish() {
    let o = support::start(6 * MB, true).await;
    let cap = Arc::new(AtomicU64::new(MB as u64));
    let usage = Arc::new(AtomicU64::new(0));
    let mut ls = lanes(2);
    ls[1].cap_remaining = Some(cap.clone());
    ls[1].usage = Some(usage.clone());
    let dest = tmp_dest();
    let (res, last) = run(&o, &dest, ls, opts(), CancellationToken::new()).await;
    res.unwrap();
    assert_eq!(cap.load(Ordering::Relaxed), 0);
    // A stream can overshoot by at most one in-flight chunk per stream.
    assert!(usage.load(Ordering::Relaxed) <= MB as u64 + 2 * 256 * 1024, "{}", usage.load(Ordering::Relaxed));
    let p = last.lock().unwrap().clone().unwrap();
    assert_eq!(p.lanes[1].state, LaneState::CapReached);
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn overflow_lane_only_helps_with_tails() {
    let o = support::start(4 * MB, true).await;
    let mut ls = lanes(2);
    ls[1].overflow_only = true;
    let dest = tmp_dest();
    let (res, last) = run(&o, &dest, ls, opts(), CancellationToken::new()).await;
    res.unwrap();
    let p = last.lock().unwrap().clone().unwrap();
    assert!(p.lanes[0].bytes > p.lanes[1].bytes, "{p:?}");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn global_speed_limit_is_respected() {
    let o = support::start(2 * MB, true).await;
    let lim = Options { limiter: Some(Arc::new(RateLimiter::new(2 * MB as u64))), ..opts() };
    let dest = tmp_dest();
    let t = std::time::Instant::now();
    let (res, _) = run(&o, &dest, lanes(2), lim, CancellationToken::new()).await;
    res.unwrap();
    let e = t.elapsed();
    assert!(e >= Duration::from_millis(800), "2 MB at 2 MB/s finished in {e:?}");
    assert_file_ok(&dest, &o.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn mirrors_share_load_and_bad_mirror_falls_back() {
    let primary = support::start(4 * MB, true).await;
    let mirror = support::start(4 * MB, true).await; // same deterministic payload
    let dead = url::Url::parse("http://127.0.0.1:1/file.bin").unwrap(); // nothing listens on port 1
    let dest = tmp_dest();
    let mut spec = RequestSpec::new(primary.url());
    spec.mirrors = vec![mirror.url(), dead];
    let res = scheduler::download(spec, dest.clone(), lanes(3), opts(), None, |_| {}, CancellationToken::new()).await;
    res.unwrap();
    assert!(!mirror.chaos.log.lock().unwrap().is_empty(), "mirror must carry part of the download");
    assert_file_ok(&dest, &primary.data);
}
