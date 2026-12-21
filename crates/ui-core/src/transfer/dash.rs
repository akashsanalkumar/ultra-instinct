//! Native MPEG-DASH downloader. Segments are fetched across all lanes with the
//! same runner as HLS; single-file representations (`SegmentBase`) go through
//! the segmented HTTP engine. Video + audio are muxed with ffmpeg.
//! DRM (`ContentProtection`) and live (`type="dynamic"`) manifests are rejected.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use dash_mpd::{AdaptationSet, MPD, Period, Representation, SegmentTemplate};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::hls::{self, Seg};
use super::http::{HttpConn, RequestSpec};
use crate::scheduler::{self, Lane, Progress};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Video,
    Audio,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashTrack {
    /// `<period index>/<representation id>`.
    pub id: String,
    pub kind: TrackKind,
    pub bandwidth: u64,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub codecs: Option<String>,
    pub lang: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashInfo {
    pub tracks: Vec<DashTrack>,
    pub duration_secs: Option<f64>,
}

impl DashInfo {
    /// Highest-bandwidth video and audio track ids.
    pub fn best(&self) -> (Option<String>, Option<String>) {
        let pick = |k| self.tracks.iter().filter(|t| t.kind == k).max_by_key(|t| t.bandwidth).map(|t| t.id.clone());
        (pick(TrackKind::Video), pick(TrackKind::Audio))
    }
}

fn kind_of(a: &AdaptationSet, r: &Representation) -> TrackKind {
    let s = [&r.mimeType, &a.mimeType, &a.contentType, &r.contentType]
        .iter()
        .filter_map(|x| x.as_deref())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if s.contains("video") {
        TrackKind::Video
    } else if s.contains("audio") {
        TrackKind::Audio
    } else {
        TrackKind::Other
    }
}

async fn load(spec: &RequestSpec, lane: &Lane) -> anyhow::Result<(MPD, Url)> {
    let mut conn = HttpConn::new(lane.route.clone());
    let body = hls::fetch_bytes(&mut conn, spec, None).await?;
    let mpd = dash_mpd::parse(&String::from_utf8_lossy(&body)).map_err(|e| anyhow::anyhow!("invalid MPD: {e}"))?;
    if mpd.mpdtype.as_deref() == Some("dynamic") {
        bail!("live DASH stream: recording live streams is not supported yet");
    }
    Ok((mpd, spec.url.clone()))
}

pub async fn inspect(spec: &RequestSpec, lane: &Lane) -> anyhow::Result<DashInfo> {
    let (mpd, _) = load(spec, lane).await?;
    let mut tracks = Vec::new();
    for (pi, p) in mpd.periods.iter().enumerate() {
        for a in &p.adaptations {
            for r in &a.representations {
                tracks.push(DashTrack {
                    id: format!("{pi}/{}", r.id.clone().unwrap_or_default()),
                    kind: kind_of(a, r),
                    bandwidth: r.bandwidth.unwrap_or(0),
                    width: r.width.or(a.width),
                    height: r.height.or(a.height),
                    codecs: r.codecs.clone().or_else(|| a.codecs.clone()),
                    lang: a.lang.clone().or_else(|| r.lang.clone()),
                });
            }
        }
    }
    Ok(DashInfo { tracks, duration_secs: mpd.mediaPresentationDuration.map(|d| d.as_secs_f64()) })
}

/// Resolve the effective base URL through MPD -> Period -> AdaptationSet -> Representation.
fn base_url(mpd_url: &Url, mpd: &MPD, p: &Period, a: &AdaptationSet, r: &Representation) -> anyhow::Result<Url> {
    let mut u = mpd_url.clone();
    for b in [mpd.base_url.first(), p.BaseURL.first(), a.BaseURL.first(), r.BaseURL.first()].into_iter().flatten() {
        u = u.join(b.base.trim())?;
    }
    Ok(u)
}

/// Representation-level template fields override adaptation-level, which override period-level.
fn merged_template(p: &Period, a: &AdaptationSet, r: &Representation) -> Option<SegmentTemplate> {
    let layers: Vec<&SegmentTemplate> = [r.SegmentTemplate.as_ref(), a.SegmentTemplate.as_ref(), p.SegmentTemplate.as_ref()].into_iter().flatten().collect();
    let first = (*layers.first()?).clone();
    let mut t = first;
    for l in &layers[1..] {
        t.media = t.media.or_else(|| l.media.clone());
        t.initialization = t.initialization.or_else(|| l.initialization.clone());
        t.timescale = t.timescale.or(l.timescale);
        t.startNumber = t.startNumber.or(l.startNumber);
        t.duration = t.duration.or(l.duration);
        if t.SegmentTimeline.is_none() {
            t.SegmentTimeline = l.SegmentTimeline.clone();
        }
    }
    Some(t)
}

/// `$RepresentationID$`, `$Number%05d$`, `$Time$`, `$Bandwidth$`, `$$`.
fn fill(tpl: &str, rep_id: &str, number: u64, time: u64, bandwidth: u64) -> String {
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('$') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let token = &after[..j];
        let (name, fmt) = token.split_once('%').map(|(n, f)| (n, Some(f))).unwrap_or((token, None));
        let num = |v: u64| match fmt.and_then(|f| f.trim_start_matches('0').trim_end_matches('d').parse::<usize>().ok()) {
            Some(w) => format!("{v:0w$}"),
            None => v.to_string(),
        };
        match name {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(rep_id),
            "Number" => out.push_str(&num(number)),
            "Time" => out.push_str(&num(time)),
            "Bandwidth" => out.push_str(&num(bandwidth)),
            other => {
                out.push('$');
                out.push_str(other);
                out.push('$');
            }
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_range(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// What to fetch for one representation.
enum Plan {
    Segments { init: Option<Seg>, segs: Vec<Seg> },
    SingleFile(Url),
}

fn plan(mpd_url: &Url, mpd: &MPD, track_id: &str) -> anyhow::Result<Plan> {
    let (pi, rid) = track_id.split_once('/').context("bad track id")?;
    let p = mpd.periods.get(pi.parse::<usize>()?).context("unknown period")?;
    let (a, r) = p
        .adaptations
        .iter()
        .find_map(|a| a.representations.iter().find(|r| r.id.as_deref() == Some(rid)).map(|r| (a, r)))
        .context("unknown representation")?;
    if !a.ContentProtection.is_empty() || !r.ContentProtection.is_empty() {
        bail!("DRM-protected DASH stream (ContentProtection) cannot be downloaded");
    }
    let base = base_url(mpd_url, mpd, p, a, r)?;
    let seg = |u: Url, range: Option<(u64, u64)>| Seg { url: u, range, key: None };
    let rep_id = r.id.clone().unwrap_or_default();
    let bw = r.bandwidth.unwrap_or(0);

    if let Some(t) = merged_template(p, a, r) {
        let media = t.media.clone().context("SegmentTemplate without media")?;
        let timescale = t.timescale.unwrap_or(1).max(1);
        let start = t.startNumber.unwrap_or(1);
        let init = t.initialization.as_ref().map(|i| base.join(&fill(i, &rep_id, start, 0, bw))).transpose()?.map(|u| seg(u, None));
        let mut segs = Vec::new();
        if let Some(tl) = &t.SegmentTimeline {
            let period_end = p.duration.or(mpd.mediaPresentationDuration).map(|d| (d.as_secs_f64() * timescale as f64) as u64);
            let mut time = 0u64;
            let mut number = start;
            for (i, s) in tl.segments.iter().enumerate() {
                if let Some(t0) = s.t {
                    time = t0;
                }
                let repeats = match s.r {
                    Some(r) if r >= 0 => r as u64,
                    Some(_) => {
                        // r = -1: repeat until the next S or the period end.
                        let until = tl.segments.get(i + 1).and_then(|n| n.t).or(period_end).unwrap_or(time + s.d);
                        until.saturating_sub(time) / s.d.max(1) - 1
                    }
                    None => 0,
                };
                for _ in 0..=repeats {
                    segs.push(seg(base.join(&fill(&media, &rep_id, number, time, bw))?, None));
                    time += s.d;
                    number += 1;
                }
            }
        } else {
            let dur = t.duration.context("SegmentTemplate without duration or timeline")?;
            let total = p.duration.or(mpd.mediaPresentationDuration).context("MPD without duration")?.as_secs_f64();
            let count = (total * timescale as f64 / dur).ceil() as u64;
            for k in 0..count {
                segs.push(seg(base.join(&fill(&media, &rep_id, start + k, (k as f64 * dur) as u64, bw))?, None));
            }
        }
        return Ok(Plan::Segments { init, segs });
    }

    if let Some(l) = r.SegmentList.as_ref().or(a.SegmentList.as_ref()) {
        let init = l
            .Initialization
            .as_ref()
            .map(|i| -> anyhow::Result<Seg> {
                let u = match &i.sourceURL {
                    Some(s) => base.join(s)?,
                    None => base.clone(),
                };
                Ok(seg(u, i.range.as_deref().and_then(parse_range)))
            })
            .transpose()?;
        let segs = l
            .segment_urls
            .iter()
            .map(|s| -> anyhow::Result<Seg> {
                let u = match &s.media {
                    Some(m) => base.join(m)?,
                    None => base.clone(),
                };
                Ok(seg(u, s.mediaRange.as_deref().and_then(parse_range)))
            })
            .collect::<anyhow::Result<_>>()?;
        return Ok(Plan::Segments { init, segs });
    }

    // SegmentBase or bare BaseURL: one file per representation.
    Ok(Plan::SingleFile(base))
}

pub struct DashOutcome {
    pub path: PathBuf,
    pub size: u64,
}

/// Download the chosen video and/or audio representation and mux them into `dest`.
#[allow(clippy::too_many_arguments)]
pub async fn download(
    spec: RequestSpec,
    video: Option<String>,
    audio: Option<String>,
    dest: PathBuf,
    lanes: Vec<Lane>,
    ffmpeg: Option<PathBuf>,
    on_progress: impl Fn(Progress) + Send + Sync + Clone + 'static,
    cancel: CancellationToken,
) -> anyhow::Result<DashOutcome> {
    let lane0 = lanes.iter().find(|l| l.enabled.load(std::sync::atomic::Ordering::Relaxed)).context("no enabled adapters")?.clone();
    let (mpd, mpd_url) = load(&spec, &lane0).await?;
    let (video, audio) = match (video, audio) {
        (None, None) => {
            let info = inspect(&spec, &lane0).await?;
            info.best()
        }
        x => x,
    };
    let work = hls::work_dir_for(&dest, ".dash");
    std::fs::create_dir_all(&work)?;

    let mut outputs = Vec::new();
    for (prefix, id) in [("v", video), ("a", audio)] {
        let Some(id) = id else { continue };
        let out = match plan(&mpd_url, &mpd, &id)? {
            Plan::Segments { init, segs } => {
                let mut jobs = Vec::new();
                if let Some(i) = &init {
                    jobs.push((work.join(format!("{prefix}-init.seg")), i.clone()));
                }
                for (i, s) in segs.iter().enumerate() {
                    jobs.push((work.join(format!("{prefix}-{i:06}.seg")), s.clone()));
                }
                hls::run_segment_jobs(&spec, jobs.clone(), &lanes, on_progress.clone(), &cancel).await?;
                let out = work.join(format!("{prefix}.mp4"));
                concat(jobs.iter().map(|(p, _)| p.as_path()), &out)?;
                out
            }
            Plan::SingleFile(u) => {
                let out = work.join(format!("{prefix}.mp4"));
                let mut s = spec.with_url(u);
                s.headers = spec.headers.clone();
                let cb = on_progress.clone();
                scheduler::download(s, out.clone(), lanes.clone(), Default::default(), None, cb, cancel.clone()).await?;
                out
            }
        };
        outputs.push(out);
    }
    if outputs.is_empty() {
        bail!("no video or audio track selected");
    }

    if dest.exists() {
        std::fs::remove_file(&dest)?;
    }
    match (outputs.as_slice(), &ffmpeg) {
        ([only], None) => std::fs::rename(only, &dest)?,
        ([v], Some(ff)) => super::media::ffmpeg_mux(ff, v, None, &dest).await?,
        ([v, a], Some(ff)) => super::media::ffmpeg_mux(ff, v, Some(a), &dest).await?,
        _ => bail!("ffmpeg is required to merge DASH audio and video"),
    }
    let size = std::fs::metadata(&dest)?.len();
    let _ = std::fs::remove_dir_all(&work);
    Ok(DashOutcome { path: dest, size })
}

fn concat<'a>(parts: impl Iterator<Item = &'a Path>, out: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    for p in parts {
        f.write_all(&std::fs::read(p)?)?;
    }
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_templates() {
        assert_eq!(fill("seg-$RepresentationID$-$Number%05d$.m4s", "v1", 42, 0, 0), "seg-v1-00042.m4s");
        assert_eq!(fill("t$Time$_$Bandwidth$$$.mp4", "x", 0, 9000, 128000), "t9000_128000$.mp4");
    }

    #[test]
    fn expands_template_timeline_and_number() {
        let mpd = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT8S" minBufferTime="PT2S" profiles="urn:mpeg:dash:profile:isoff-live:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Time$.m4s">
        <SegmentTimeline><S t="0" d="2000" r="3"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="720p" bandwidth="2000000" width="1280" height="720"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4">
      <SegmentTemplate timescale="1" duration="2" startNumber="1" initialization="a/init.mp4" media="a/$Number$.m4s"/>
      <Representation id="aac" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let m = dash_mpd::parse(mpd).unwrap();
        let base = Url::parse("https://cdn.example.com/v/manifest.mpd").unwrap();
        let Plan::Segments { init, segs } = plan(&base, &m, "0/720p").unwrap() else { panic!() };
        assert_eq!(init.unwrap().url.as_str(), "https://cdn.example.com/v/720p/init.mp4");
        let names: Vec<_> = segs.iter().map(|s| s.url.path().to_string()).collect();
        assert_eq!(names, ["/v/720p/0.m4s", "/v/720p/2000.m4s", "/v/720p/4000.m4s", "/v/720p/6000.m4s"]);
        let Plan::Segments { segs, .. } = plan(&base, &m, "0/aac").unwrap() else { panic!() };
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[3].url.path(), "/v/a/4.m4s");
    }
}
