//! HLS engine tests against a local origin (two simulated adapters).

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use axum::Router;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use support::{A, B};
use tokio_util::sync::CancellationToken;
use ui_core::net::routed::Route;
use ui_core::scheduler::Lane;
use ui_core::transfer::{hls, http::RequestSpec, media};

type Files = Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>;

async fn serve(dir_files: Files) -> (SocketAddr, Arc<Mutex<Vec<std::net::IpAddr>>>) {
    let peers = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/{*path}", get(file))
        .with_state((dir_files, peers.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    (addr, peers)
}

async fn file(
    State((files, peers)): State<(Files, Arc<Mutex<Vec<std::net::IpAddr>>>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(path): Path<String>,
) -> Result<Vec<u8>, StatusCode> {
    peers.lock().unwrap().push(peer.ip());
    files.lock().unwrap().get(&path).cloned().ok_or(StatusCode::NOT_FOUND)
}

fn lanes() -> Vec<Lane> {
    vec![Lane::new(Route::bind_only("A", A), 2), Lane::new(Route::bind_only("B", B), 2)]
}

fn tmp() -> PathBuf {
    std::env::temp_dir().join(format!("ui-hls-{}", uuid::Uuid::new_v4()))
}

#[tokio::test(flavor = "multi_thread")]
async fn clear_and_aes128_segments_reassemble_exactly() {
    let key = [7u8; 16];
    let explicit_iv = [9u8; 16];
    let mut files = std::collections::HashMap::new();
    let mut expected = Vec::new();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n");
    for i in 0..8u64 {
        let plain: Vec<u8> = support::payload(50_000 + i as usize * 1_000).into_iter().map(|b| b ^ i as u8).collect();
        expected.extend_from_slice(&plain);
        let body = match i {
            0..=2 => plain,
            3 => {
                playlist.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x09090909090909090909090909090909\n");
                cbc::Encryptor::<aes::Aes128>::new(&key.into(), &explicit_iv.into()).encrypt_padded_vec_mut::<Pkcs7>(&plain)
            }
            4 => {
                // Implicit IV = media sequence number.
                playlist.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n");
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&(100 + i).to_be_bytes());
                cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(&plain)
            }
            5..=6 => {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&(100 + i).to_be_bytes());
                cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(&plain)
            }
            _ => {
                playlist.push_str("#EXT-X-KEY:METHOD=NONE\n");
                plain
            }
        };
        playlist.push_str(&format!("#EXTINF:2.0,\nseg{i}.ts\n"));
        files.insert(format!("v/seg{i}.ts"), body);
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    files.insert("v/media.m3u8".into(), playlist.into_bytes());
    files.insert("v/key.bin".into(), key.to_vec());
    files.insert(
        "master.m3u8".into(),
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow/media.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\nv/media.m3u8\n"
            .to_vec(),
    );
    let (addr, peers) = serve(Arc::new(Mutex::new(files))).await;

    let master = RequestSpec::new(format!("http://{addr}/master.m3u8").parse().unwrap());
    let info = hls::inspect(&master, &lanes()[0]).await.unwrap();
    assert_eq!(info.variants.len(), 2);
    let (best, audio) = info.best().unwrap();
    assert_eq!(best.height, Some(720));
    assert!(audio.is_none());

    let dir = tmp();
    let dest = dir.join("out.ts");
    let out = hls::download(
        RequestSpec::new(best.url.parse().unwrap()),
        None,
        dest.clone(),
        lanes(),
        None,
        |_| {},
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(out.segments, 8);
    assert!(!out.muxed_with_ffmpeg);
    assert!(std::fs::read(&dest).unwrap() == expected, "reassembled stream differs");
    let mut p = peers.lock().unwrap().clone();
    p.sort();
    p.dedup();
    assert_eq!(p, vec![std::net::IpAddr::from(A), std::net::IpAddr::from(B)], "segments must use both adapters");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_live_playlists() {
    let mut files = std::collections::HashMap::new();
    files.insert("live.m3u8".into(), b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\na.ts\n".to_vec());
    let (addr, _) = serve(Arc::new(Mutex::new(files))).await;
    let dir = tmp();
    let err = hls::download(
        RequestSpec::new(format!("http://{addr}/live.m3u8").parse().unwrap()),
        None,
        dir.join("x.ts"),
        lanes(),
        None,
        |_| {},
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("live"), "{err}");
}

/// Real media: ffmpeg encodes an AES-128 HLS stream, we download + remux it to MP4,
/// ffprobe checks the result. Skipped when ffmpeg isn't installed.
#[tokio::test(flavor = "multi_thread")]
async fn real_ffmpeg_encrypted_hls_to_mp4() {
    let (Some(ffmpeg), Some(ffprobe)) = (media::find_tool("ffmpeg"), media::find_tool("ffprobe")) else {
        eprintln!("ffmpeg not found; skipping");
        return;
    };
    let src = tmp();
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("enc.key"), [3u8; 16]).unwrap();
    std::fs::write(
        src.join("keyinfo.txt"),
        format!("enc.key\n{}\n00000000000000000000000000000042\n", src.join("enc.key").display()),
    )
    .unwrap();
    let status = tokio::process::Command::new(&ffmpeg)
        .current_dir(&src)
        .args([
            "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=6:size=320x240:rate=25",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-c:v", "libx264", "-g", "25", "-c:a", "aac",
            "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", "-hls_playlist_type", "vod",
            "-hls_key_info_file", "keyinfo.txt", "index.m3u8",
        ])
        .status()
        .await
        .unwrap();
    assert!(status.success(), "ffmpeg failed to create test stream");

    let mut files = std::collections::HashMap::new();
    for e in std::fs::read_dir(&src).unwrap().flatten() {
        files.insert(e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap());
    }
    let (addr, _) = serve(Arc::new(Mutex::new(files))).await;

    let dest = src.join("out").join("video.mp4");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let out = hls::download(
        RequestSpec::new(format!("http://{addr}/index.m3u8").parse().unwrap()),
        None,
        dest.clone(),
        lanes(),
        Some(ffmpeg),
        |_| {},
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(out.muxed_with_ffmpeg);
    assert!(out.segments >= 6);

    let probe = tokio::process::Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration:stream=codec_type", "-of", "default=nw=1"])
        .arg(&dest)
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&probe.stdout);
    assert!(text.contains("codec_type=video") && text.contains("codec_type=audio"), "{text}");
    let dur: f64 = text.lines().find_map(|l| l.strip_prefix("duration=")).unwrap().parse().unwrap();
    assert!((dur - 6.0).abs() < 0.5, "duration {dur}");
    let _ = std::fs::remove_dir_all(src);
}

/// Real DASH: ffmpeg writes a SegmentTemplate/SegmentTimeline manifest with separate
/// video + audio; we download both across two adapters and mux. Skipped without ffmpeg.
#[tokio::test(flavor = "multi_thread")]
async fn real_ffmpeg_dash_to_mp4() {
    use ui_core::transfer::dash;
    let (Some(ffmpeg), Some(ffprobe)) = (media::find_tool("ffmpeg"), media::find_tool("ffprobe")) else {
        eprintln!("ffmpeg not found; skipping");
        return;
    };
    let src = tmp();
    std::fs::create_dir_all(&src).unwrap();
    let status = tokio::process::Command::new(&ffmpeg)
        .current_dir(&src)
        .args([
            "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=6:size=320x240:rate=25",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-g", "25",
            "-c:a", "aac", "-f", "dash", "-seg_duration", "1", "-use_timeline", "1", "-use_template", "1", "manifest.mpd",
        ])
        .status()
        .await
        .unwrap();
    assert!(status.success(), "ffmpeg failed to create DASH stream");
    let mut files = std::collections::HashMap::new();
    for e in std::fs::read_dir(&src).unwrap().flatten() {
        files.insert(e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap());
    }
    let (addr, peers) = serve(Arc::new(Mutex::new(files))).await;
    let spec = RequestSpec::new(format!("http://{addr}/manifest.mpd").parse().unwrap());
    let info = dash::inspect(&spec, &lanes()[0]).await.unwrap();
    let (v, a) = info.best();
    assert!(v.is_some() && a.is_some(), "{info:?}");

    let dest = src.join("out").join("video.mp4");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    dash::download(spec, v, a, dest.clone(), lanes(), Some(ffmpeg), |_| {}, CancellationToken::new()).await.unwrap();
    let probe = tokio::process::Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration:stream=codec_type", "-of", "default=nw=1"])
        .arg(&dest)
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&probe.stdout);
    assert!(text.contains("codec_type=video") && text.contains("codec_type=audio"), "{text}");
    let dur: f64 = text.lines().find_map(|l| l.strip_prefix("duration=")).unwrap().parse().unwrap();
    assert!((dur - 6.0).abs() < 0.6, "duration {dur}");
    let mut p = peers.lock().unwrap().clone();
    p.sort();
    p.dedup();
    assert_eq!(p.len(), 2, "both adapters used");
    let _ = std::fs::remove_dir_all(src);
}
