//! Native HLS downloader: segments are spread across all lanes (adapters).
//!
//! * Master playlists expose variants (quality) + alternative audio renditions.
//! * Media playlists: AES-128 (key fetched once per URI; IV explicit or media
//!   sequence), `EXT-X-BYTERANGE`, fMP4 init segments (`EXT-X-MAP`).
//! * Segments land decrypted in `<dest>.hls/` (atomic tmp+rename), so an
//!   interrupted download resumes by skipping finished segments.
//! * Output: concatenated MPEG-TS/fMP4; remuxed/muxed with ffmpeg when the
//!   destination is `.mp4`/`.mkv` or a separate audio rendition was chosen.
//! * Live playlists (no `EXT-X-ENDLIST`) are rejected; recording live streams is post-v1.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Context, bail};
use m3u8_rs::{KeyMethod, Playlist};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::http::{HttpConn, RequestSpec};
use crate::scheduler::{Lane, LaneProgress, LaneState, Progress};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsVariant {
    pub url: String,
    pub bandwidth: u64,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsAudio {
    pub url: String,
    pub group: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsInfo {
    /// Empty when the URL is already a media playlist.
    pub variants: Vec<HlsVariant>,
    pub audio: Vec<HlsAudio>,
}

impl HlsInfo {
    /// Highest-bandwidth variant and its default audio rendition, if any.
    pub fn best(&self) -> Option<(&HlsVariant, Option<&HlsAudio>)> {
        let v = self.variants.iter().max_by_key(|v| v.bandwidth)?;
        let a = v.audio_group.as_ref().and_then(|g| {
            let group: Vec<_> = self.audio.iter().filter(|a| &a.group == g).collect();
            group.iter().find(|a| a.default).or(group.first()).copied()
        });
        Some((v, a))
    }
}

pub(crate) async fn fetch_bytes(conn: &mut HttpConn, spec: &RequestSpec, range: Option<(u64, Option<u64>)>) -> anyhow::Result<Vec<u8>> {
    let mut r = conn.get(spec, range).await?;
    if !r.status.is_success() {
        bail!("{} returned {}", spec.url, r.status);
    }
    let mut out = Vec::new();
    while let Some(c) = tokio::time::timeout(Duration::from_secs(20), r.chunk()).await.context("segment stalled")?? {
        out.extend_from_slice(&c);
    }
    if let Some((start, Some(end))) = range
        && r.status == hyper::StatusCode::OK {
            // Server ignored the byte range: cut the slice ourselves.
            let (s, e) = (start as usize, (end + 1) as usize);
            if e > out.len() {
                bail!("byte range beyond resource");
            }
            out = out[s..e].to_vec();
        }
    Ok(out)
}

pub(crate) fn with_url(base: &RequestSpec, url: Url) -> RequestSpec {
    base.with_url(url)
}

/// Read a master or media playlist and list its choices.
pub async fn inspect(spec: &RequestSpec, lane: &Lane) -> anyhow::Result<HlsInfo> {
    let mut conn = HttpConn::new(lane.route.clone());
    let body = fetch_bytes(&mut conn, spec, None).await?;
    match m3u8_rs::parse_playlist_res(&body).map_err(|e| anyhow::anyhow!("invalid playlist: {e:?}"))? {
        Playlist::MediaPlaylist(_) => Ok(HlsInfo { variants: vec![], audio: vec![] }),
        Playlist::MasterPlaylist(m) => {
            let base = &spec.url;
            let variants = m
                .variants
                .iter()
                .filter(|v| !v.is_i_frame)
                .filter_map(|v| {
                    Some(HlsVariant {
                        url: base.join(&v.uri).ok()?.to_string(),
                        bandwidth: v.bandwidth,
                        width: v.resolution.map(|r| r.width),
                        height: v.resolution.map(|r| r.height),
                        frame_rate: v.frame_rate,
                        codecs: v.codecs.clone(),
                        audio_group: v.audio.clone(),
                    })
                })
                .collect();
            let audio = m
                .alternatives
                .iter()
                .filter(|a| a.media_type == m3u8_rs::AlternativeMediaType::Audio)
                .filter_map(|a| {
                    Some(HlsAudio {
                        url: base.join(a.uri.as_ref()?).ok()?.to_string(),
                        group: a.group_id.clone(),
                        name: a.name.clone(),
                        language: a.language.clone(),
                        default: a.default,
                    })
                })
                .collect();
            Ok(HlsInfo { variants, audio })
        }
    }
}

/// One segment to fetch.
#[derive(Debug, Clone)]
pub(crate) struct Seg {
    pub url: Url,
    pub range: Option<(u64, u64)>, // inclusive
    pub key: Option<(Url, [u8; 16])>, // (key URL, IV)
}

struct Track {
    init: Option<Seg>,
    segs: Vec<Seg>,
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    let v = hex::decode(format!("{h:0>32}")).ok()?;
    v.try_into().ok()
}

async fn load_track(conn: &mut HttpConn, spec: &RequestSpec) -> anyhow::Result<Track> {
    let body = fetch_bytes(conn, spec, None).await?;
    let pl = match m3u8_rs::parse_playlist_res(&body).map_err(|e| anyhow::anyhow!("invalid playlist: {e:?}"))? {
        Playlist::MediaPlaylist(p) => p,
        Playlist::MasterPlaylist(_) => bail!("expected a media playlist, got a master playlist (pick a variant)"),
    };
    if !pl.end_list {
        bail!("live HLS stream (no EXT-X-ENDLIST): recording live streams is not supported yet");
    }
    let base = &spec.url;
    // m3u8-rs drops `METHOD=NONE`, making "encryption off" look like "inherit key".
    let clear = clear_segments(&body);
    let mut key: Option<(Url, Option<[u8; 16]>)> = None;
    let mut init = None;
    let mut segs = Vec::with_capacity(pl.segments.len());
    let mut next_offset = 0u64;
    for (i, s) in pl.segments.iter().enumerate() {
        if clear.get(i).copied().unwrap_or(false) {
            key = None;
        }
        if let Some(k) = &s.key {
            key = match &k.method {
                KeyMethod::None => None,
                KeyMethod::AES128 => {
                    let uri = k.uri.as_ref().context("AES-128 key without URI")?;
                    Some((base.join(uri)?, k.iv.as_deref().and_then(parse_iv)))
                }
                other => bail!("unsupported HLS encryption {other:?} (SAMPLE-AES/DRM)"),
            };
        }
        if let (Some(m), None) = (&s.map, &init) {
            let range = m.byte_range.as_ref().map(|b| {
                let off = b.offset.unwrap_or(0);
                (off, off + b.length - 1)
            });
            init = Some(Seg { url: base.join(&m.uri)?, range, key: None });
        }
        let range = s.byte_range.as_ref().map(|b| {
            let off = b.offset.unwrap_or(next_offset);
            next_offset = off + b.length;
            (off, off + b.length - 1)
        });
        let seq = pl.media_sequence + i as u64;
        let seg_key = key.as_ref().map(|(u, iv)| {
            let iv = iv.unwrap_or_else(|| {
                let mut b = [0u8; 16];
                b[8..].copy_from_slice(&seq.to_be_bytes());
                b
            });
            (u.clone(), iv)
        });
        segs.push(Seg { url: base.join(&s.uri)?, range, key: seg_key });
    }
    if segs.is_empty() {
        bail!("playlist has no segments");
    }
    Ok(Track { init, segs })
}

/// For each segment: was the most recent `EXT-X-KEY` before it `METHOD=NONE`?
fn clear_segments(body: &[u8]) -> Vec<bool> {
    let text = String::from_utf8_lossy(body);
    let mut none_active = false;
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            none_active = attrs.split(',').any(|a| a.trim().eq_ignore_ascii_case("METHOD=NONE"));
        } else if !line.is_empty() && !line.starts_with('#') {
            out.push(none_active);
        }
    }
    out
}

fn decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut Vec<u8>) -> anyhow::Result<()> {
    let n = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(data)
        .map_err(|_| anyhow::anyhow!("AES-128 decryption failed (wrong key/IV)"))?
        .len();
    data.truncate(n);
    Ok(())
}

pub struct HlsOutcome {
    pub path: PathBuf,
    pub size: u64,
    pub segments: usize,
    pub muxed_with_ffmpeg: bool,
}

/// Download a media playlist (`video_url`) and optional separate audio playlist.
#[allow(clippy::too_many_arguments)]
pub async fn download(
    spec: RequestSpec,
    audio: Option<Url>,
    dest: PathBuf,
    lanes: Vec<Lane>,
    ffmpeg: Option<PathBuf>,
    on_progress: impl Fn(Progress) + Send + Sync + 'static,
    cancel: CancellationToken,
) -> anyhow::Result<HlsOutcome> {
    let lane0 = lanes.iter().find(|l| l.enabled.load(Ordering::Relaxed)).context("no enabled adapters")?;
    let mut conn = HttpConn::new(lane0.route.clone());
    let video = load_track(&mut conn, &spec).await?;
    let audio_track = match &audio {
        Some(u) => Some(load_track(&mut conn, &with_url(&spec, u.clone())).await?),
        None => None,
    };

    let work = work_dir(&dest);
    std::fs::create_dir_all(&work)?;
    let mut jobs: Vec<(PathBuf, Seg)> = Vec::new();
    let mut push_track = |t: &Track, prefix: &str| {
        if let Some(i) = &t.init {
            jobs.push((work.join(format!("{prefix}-init.seg")), i.clone()));
        }
        for (i, s) in t.segs.iter().enumerate() {
            jobs.push((work.join(format!("{prefix}-{i:06}.seg")), s.clone()));
        }
    };
    push_track(&video, "v");
    if let Some(a) = &audio_track {
        push_track(a, "a");
    }

    let total_segments = jobs.len();
    run_segment_jobs(&spec, jobs.clone(), &lanes, on_progress, &cancel).await?;

    // Assemble tracks.
    let concat = |prefix: &str, t: &Track, out: &Path| -> std::io::Result<u64> {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
        let mut n = 0;
        if t.init.is_some() {
            let b = std::fs::read(work.join(format!("{prefix}-init.seg")))?;
            n += b.len() as u64;
            f.write_all(&b)?;
        }
        for i in 0..t.segs.len() {
            let b = std::fs::read(work.join(format!("{prefix}-{i:06}.seg")))?;
            n += b.len() as u64;
            f.write_all(&b)?;
        }
        f.flush()?;
        Ok(n)
    };
    let vext = if video.init.is_some() { "mp4" } else { "ts" };
    let v_out = work.join(format!("video.{vext}"));
    concat("v", &video, &v_out)?;
    let a_out = match &audio_track {
        Some(a) => {
            let ext = if a.init.is_some() { "mp4" } else { "ts" };
            let p = work.join(format!("audio.{ext}"));
            concat("a", a, &p)?;
            Some(p)
        }
        None => None,
    };

    let dest_ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let wants_remux = a_out.is_some() || (dest_ext != vext && matches!(dest_ext.as_str(), "mp4" | "mkv" | "mov" | "ts"));
    let muxed = if wants_remux {
        let ffmpeg = ffmpeg.context("ffmpeg is required to mux audio+video / change container, but was not found")?;
        super::media::ffmpeg_mux(&ffmpeg, &v_out, a_out.as_deref(), &dest).await?;
        true
    } else {
        if dest.exists() {
            std::fs::remove_file(&dest)?;
        }
        std::fs::rename(&v_out, &dest)?;
        false
    };
    let size = std::fs::metadata(&dest)?.len();
    let _ = std::fs::remove_dir_all(&work);
    Ok(HlsOutcome { path: dest, size, segments: total_segments, muxed_with_ffmpeg: muxed })
}

pub(crate) fn work_dir_for(dest: &Path, ext: &str) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}

fn work_dir(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".hls");
    PathBuf::from(s)
}

/// Fetch every (path, segment) job across all lanes; skips files that already exist (resume).
pub(crate) async fn run_segment_jobs(
    spec: &RequestSpec,
    jobs: Vec<(PathBuf, Seg)>,
    lanes: &[Lane],
    on_progress: impl Fn(Progress) + Send + Sync + 'static,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let total = jobs.len();
    let queue: VecDeque<(PathBuf, Seg, u32)> =
        jobs.into_iter().filter(|(p, _)| !p.exists()).map(|(p, s)| (p, s, 0)).collect();
    let already = total - queue.len();

    struct St {
        queue: Mutex<VecDeque<(PathBuf, Seg, u32)>>,
        keys: Mutex<HashMap<Url, [u8; 16]>>,
        done: AtomicUsize,
        in_flight: AtomicUsize,
        bytes: AtomicU64,
        lane_bytes: Vec<AtomicU64>,
        fatal: Mutex<Option<anyhow::Error>>,
        cancel: CancellationToken,
    }
    let st = Arc::new(St {
        queue: Mutex::new(queue),
        keys: Mutex::new(HashMap::new()),
        done: AtomicUsize::new(already),
        in_flight: AtomicUsize::new(0),
        bytes: AtomicU64::new(0),
        lane_bytes: lanes.iter().map(|_| AtomicU64::new(0)).collect(),
        fatal: Mutex::new(None),
        cancel: cancel.child_token(),
    });
    const MAX_ATTEMPTS: u32 = 8;

    let mut set = tokio::task::JoinSet::new();
    for (li, lane) in lanes.iter().enumerate() {
        if !lane.enabled.load(Ordering::Relaxed) {
            continue;
        }
        for _ in 0..lane.streams {
            let st = st.clone();
            let lane = lane.clone();
            let base = spec.clone();
            set.spawn(async move {
                let mut conn = HttpConn::new(lane.route.clone());
                let mut fails = 0u32;
                loop {
                    if st.cancel.is_cancelled() {
                        return;
                    }
                    let job = {
                        let mut q = st.queue.lock().unwrap();
                        let j = q.pop_front();
                        if j.is_some() {
                            st.in_flight.fetch_add(1, Ordering::SeqCst);
                        }
                        j
                    };
                    let Some((path, seg, attempts)) = job else {
                        if st.in_flight.load(Ordering::SeqCst) == 0 {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let res: anyhow::Result<u64> = async {
                        let range = seg.range.map(|(a, b)| (a, Some(b)));
                        let mut data = fetch_bytes(&mut conn, &with_url(&base, seg.url.clone()), range).await?;
                        if let Some((key_url, iv)) = &seg.key {
                            let cached = st.keys.lock().unwrap().get(key_url).copied();
                            let key = match cached {
                                Some(k) => k,
                                None => {
                                    let k = fetch_bytes(&mut conn, &with_url(&base, key_url.clone()), None).await?;
                                    let k: [u8; 16] = k.try_into().map_err(|_| anyhow::anyhow!("AES key is not 16 bytes"))?;
                                    st.keys.lock().unwrap().insert(key_url.clone(), k);
                                    k
                                }
                            };
                            decrypt(&key, iv, &mut data)?;
                        }
                        let tmp = path.with_extension("tmp");
                        tokio::fs::write(&tmp, &data).await?;
                        tokio::fs::rename(&tmp, &path).await?;
                        Ok(data.len() as u64)
                    }
                    .await;
                    match res {
                        Ok(n) => {
                            fails = 0;
                            st.bytes.fetch_add(n, Ordering::Relaxed);
                            st.lane_bytes[li].fetch_add(n, Ordering::Relaxed);
                            if let Some(u) = &lane.usage {
                                u.fetch_add(n, Ordering::Relaxed);
                            }
                            st.done.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => {
                            conn.reset();
                            fails += 1;
                            if attempts + 1 >= MAX_ATTEMPTS {
                                *st.fatal.lock().unwrap() = Some(e.context(format!("segment {}", seg.url)));
                                st.cancel.cancel();
                            } else {
                                st.queue.lock().unwrap().push_back((path, seg, attempts + 1));
                            }
                            // Back off this worker; other lanes keep pulling.
                            tokio::time::sleep(Duration::from_millis(250 * u64::from(fails.min(8)))).await;
                        }
                    }
                    st.in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    }

    let reporter = {
        let st = st.clone();
        let labels: Vec<_> = lanes.iter().map(|l| (l.route.label.clone(), l.route.if_index)).collect();
        tokio::spawn(async move {
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let done = st.done.load(Ordering::SeqCst);
                let bytes = st.bytes.load(Ordering::Relaxed);
                let secs = started.elapsed().as_secs_f64().max(0.001);
                let fetched = done - already;
                // Estimate total size from the average segment size so far.
                let est = (fetched > 0).then(|| bytes / fetched as u64 * (total - already) as u64);
                on_progress(Progress {
                    total: est,
                    downloaded: bytes,
                    speed_bps: (bytes as f64 / secs) as u64,
                    lanes: labels
                        .iter()
                        .enumerate()
                        .map(|(i, (label, idx))| {
                            let b = st.lane_bytes[i].load(Ordering::Relaxed);
                            LaneProgress {
                                label: label.clone(),
                                if_index: *idx,
                                state: LaneState::Active,
                                streams: 0,
                                bytes: b,
                                speed_bps: (b as f64 / secs) as u64,
                                last_error: None,
                            }
                        })
                        .collect(),
                });
            }
        })
    };

    while set.join_next().await.is_some() {}
    reporter.abort();
    if let Some(e) = st.fatal.lock().unwrap().take() {
        return Err(e);
    }
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let done = st.done.load(Ordering::SeqCst);
    if done != total {
        bail!("only {done}/{total} segments downloaded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_method_none() {
        let p = b"#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"k\"
#EXTINF:1,
a.ts
#EXTINF:1,
b.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:1,
c.ts
";
        assert_eq!(clear_segments(p), vec![false, false, true]);
    }

    #[test]
    fn parses_iv_with_and_without_prefix() {
        assert_eq!(parse_iv("0x00000000000000000000000000000001").unwrap()[15], 1);
        assert_eq!(parse_iv("ff").unwrap()[15], 0xff);
    }
}
