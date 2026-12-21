//! Live yt-dlp smoke test (network + yt-dlp required): `cargo test -p ui-core --test ytdlp_live -- --ignored`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use ui_core::transfer::media::{self, Handoff, YtdlpOptions};


const URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw"; // "Me at the zoo", 19 s

#[tokio::test]
#[ignore]
async fn probe_and_download_short_video() {
    let ytdlp = media::find_tool("yt-dlp").expect("yt-dlp not installed");
    let ffmpeg = media::find_tool("ffmpeg");
    let info = media::ytdlp_probe(&ytdlp, URL, &YtdlpOptions::default()).await.unwrap();
    println!("title={} formats={} best={:?}", info.title, info.formats.len(), info.format_id);
    assert!(!info.formats.is_empty());
    println!("handoff(best) = {:?}", media::handoff(&info, "best"));

    // Smallest progressive audio-only format (YouTube no longer serves muxed formats).
    let small = info
        .formats
        .iter()
        .filter(|f| f.has_audio() && !f.has_video() && f.protocol.as_deref() == Some("https"))
        .min_by_key(|f| f.size().unwrap_or(u64::MAX))
        .expect("an audio-only https format");
    println!("chosen {} {} {:?} -> {:?}", small.format_id, small.ext, small.protocol, media::handoff(&info, &small.format_id));

    let dir = std::env::temp_dir().join(format!("ui-ytdlp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let last = Arc::new(AtomicU64::new(0));
    let l2 = last.clone();
    let path = media::ytdlp_download(
        &ytdlp,
        ffmpeg.as_deref(),
        URL,
        &small.format_id,
        &dir.join("%(title)s.%(ext)s"),
        &YtdlpOptions::default(),
        &[],
        move |p| l2.store(p.downloaded, Ordering::Relaxed),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let size = std::fs::metadata(&path).unwrap().len();
    println!("downloaded {} ({size} bytes), last progress {}", path.display(), last.load(Ordering::Relaxed));
    assert!(size > 50_000);
    assert!(last.load(Ordering::Relaxed) > 0, "progress lines must be parsed");

    // Hybrid handoff: same format through Ultra Instinct's native engine.
    let Handoff::Http { url, headers, ext } = media::handoff(&info, &small.format_id) else {
        panic!("audio-only https format should hand off to the native engine");
    };
    let mut spec = ui_core::transfer::http::RequestSpec::new(url.parse().unwrap());
    spec.headers = headers;
    let lanes = vec![ui_core::scheduler::Lane::new(ui_core::net::routed::Route::system_default(), 4)];
    let native = dir.join(format!("native.{ext}"));
    let out = ui_core::scheduler::download(spec, native.clone(), lanes, Default::default(), None, |_| {}, CancellationToken::new())
        .await
        .unwrap();
    println!("native engine: {} bytes", out.size);
    assert_eq!(
        ui_core::disk::sha256_file(&native).unwrap(),
        ui_core::disk::sha256_file(&path).unwrap(),
        "native download must equal yt-dlp's"
    );
    let _ = std::fs::remove_dir_all(dir);
}
