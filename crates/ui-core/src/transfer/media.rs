//! `yt-dlp` + `ffmpeg` integration.
//!
//! Hybrid handoff: `yt-dlp -J` resolves the page. If the chosen format is a
//! single progressive HTTP(S) file or a native HLS playlist, Ultra Instinct
//! downloads it itself across all adapters ([`Handoff::Http`] / [`Handoff::Hls`]).
//! Anything needing extractor logic (DASH merges, throttled/signed chunking,
//! fragments) is left to the `yt-dlp` subprocess ([`Handoff::YtDlp`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    c.kill_on_drop(true);
    c
}

/// Find `yt-dlp` / `ffmpeg` / `ffprobe`: app tools dir, then PATH, then winget locations.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let tools = ui_ipc::app_data_dir().join("tools").join(&exe);
    if tools.is_file() {
        return Some(tools);
    }
    if let Some(p) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&p) {
            let c = dir.join(&exe);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    // winget installs land here; a running app may have a PATH from before the install.
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let links = local.join("Microsoft").join("WinGet").join("Links").join(&exe);
    if links.is_file() {
        return Some(links);
    }
    let pkgs = local.join("Microsoft").join("WinGet").join("Packages");
    find_below(&pkgs, &exe, 4)
}

fn find_below(dir: &Path, exe: &str, depth: u32) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file() && p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(exe)) {
            return Some(p);
        }
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if depth == 0 {
        return None;
    }
    dirs.into_iter().find_map(|d| find_below(&d, exe, depth - 1))
}

/// `ffmpeg -c copy` remux of a video track, optionally with a separate audio track.
pub async fn ffmpeg_mux(ffmpeg: &Path, video: &Path, audio: Option<&Path>, out: &Path) -> anyhow::Result<()> {
    let mut c = command(ffmpeg);
    c.args(["-y", "-hide_banner", "-loglevel", "error", "-i"]).arg(video);
    if let Some(a) = audio {
        c.arg("-i").arg(a).args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        c.args(["-map", "0"]);
    }
    c.args(["-c", "copy"]);
    if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mov")) {
        c.args(["-movflags", "+faststart"]);
    }
    let o = c.arg(out).stdin(Stdio::null()).output().await.context("run ffmpeg")?;
    if !o.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoFormat {
    pub format_id: String,
    #[serde(default)]
    pub ext: String,
    pub format_note: Option<String>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub fps: Option<f64>,
    /// Total bitrate, kbit/s.
    pub tbr: Option<f64>,
    pub filesize: Option<u64>,
    pub filesize_approx: Option<u64>,
    pub protocol: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub http_headers: HashMap<String, String>,
}

impl VideoFormat {
    pub fn has_video(&self) -> bool {
        self.vcodec.as_deref().is_some_and(|c| c != "none")
    }
    pub fn has_audio(&self) -> bool {
        self.acodec.as_deref().is_some_and(|c| c != "none")
    }
    pub fn size(&self) -> Option<u64> {
        self.filesize.or(self.filesize_approx)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoInfo {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub extractor: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub webpage_url: Option<String>,
    #[serde(default)]
    pub formats: Vec<VideoFormat>,
    /// Formats yt-dlp would pick for "best" (e.g. "137+140").
    pub format_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct YtdlpOptions {
    /// Netscape cookies.txt exported from the browser.
    pub cookies_file: Option<PathBuf>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
}

impl YtdlpOptions {
    fn apply(&self, c: &mut Command) {
        if let Some(f) = &self.cookies_file {
            c.arg("--cookies").arg(f);
        }
        if let Some(ua) = &self.user_agent {
            c.args(["--user-agent", ua]);
        }
        if let Some(r) = &self.referer {
            c.args(["--referer", r]);
        }
    }
}

pub async fn ytdlp_probe(ytdlp: &Path, url: &str, opts: &YtdlpOptions) -> anyhow::Result<VideoInfo> {
    let mut c = command(ytdlp);
    c.args(["-J", "--no-playlist", "--no-warnings"]);
    opts.apply(&mut c);
    let o = c.arg(url).stdin(Stdio::null()).output().await.context("run yt-dlp")?;
    if !o.status.success() {
        bail!("yt-dlp: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    serde_json::from_slice(&o.stdout).context("parse yt-dlp JSON")
}

/// How a chosen format should be downloaded.
#[derive(Debug, Clone, PartialEq)]
pub enum Handoff {
    /// Progressive file: native multi-adapter HTTP engine.
    Http { url: String, headers: Vec<(String, String)>, ext: String },
    /// HLS playlist: native multi-adapter HLS engine.
    Hls { url: String, headers: Vec<(String, String)> },
    /// Needs yt-dlp itself (merge of separate streams, DASH, fragments...).
    YtDlp { format: String },
}

/// Decide the handoff for `format` ("best", a single id, or "v+a").
pub fn handoff(info: &VideoInfo, format: &str) -> Handoff {
    let id = if format == "best" { info.format_id.clone().unwrap_or_default() } else { format.to_string() };
    if id.contains('+') || id.is_empty() {
        return Handoff::YtDlp { format: if format == "best" { "bv*+ba/b".into() } else { format.into() } };
    }
    let Some(f) = info.formats.iter().find(|f| f.format_id == id) else {
        return Handoff::YtDlp { format: id };
    };
    let headers: Vec<(String, String)> = f.http_headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    match (f.protocol.as_deref(), &f.url) {
        (Some("https" | "http"), Some(u)) if f.has_video() == f.has_audio() || !f.has_video() => {
            Handoff::Http { url: u.clone(), headers, ext: f.ext.clone() }
        }
        (Some("m3u8_native" | "m3u8"), Some(u)) => Handoff::Hls { url: u.clone(), headers },
        _ => Handoff::YtDlp { format: id },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct YtProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed_bps: u64,
}

const PROGRESS_TAG: &str = "UIPROG";

/// Parse our `--progress-template` line.
pub fn parse_progress(line: &str) -> Option<YtProgress> {
    let rest = line.trim().strip_prefix(PROGRESS_TAG)?.trim();
    let mut it = rest.split_whitespace();
    let num = |s: Option<&str>| s.and_then(|v| v.parse::<f64>().ok()).map(|v| v as u64);
    let downloaded = num(it.next())?;
    let total = num(it.next());
    let estimate = num(it.next());
    let speed = num(it.next()).unwrap_or(0);
    Some(YtProgress { downloaded, total: total.or(estimate), speed_bps: speed })
}

/// Run yt-dlp; returns the final file path. `out_template` e.g. `C:\dl\%(title)s.%(ext)s`.
pub async fn ytdlp_download(
    ytdlp: &Path,
    ffmpeg: Option<&Path>,
    url: &str,
    format: &str,
    out_template: &Path,
    opts: &YtdlpOptions,
    on_progress: impl Fn(YtProgress),
    cancel: CancellationToken,
) -> anyhow::Result<PathBuf> {
    let mut c = command(ytdlp);
    // `--print` implies `--quiet`; `--progress` keeps progress lines coming.
    c.args(["--no-playlist", "--newline", "--progress", "--no-warnings", "--windows-filenames", "-f", format]);
    c.args([
        "--progress-template",
        &format!(
            "download:{PROGRESS_TAG} %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s"
        ),
    ]);
    c.args(["--print", "after_move:UIFILE %(filepath)s"]);
    if let Some(f) = ffmpeg {
        c.arg("--ffmpeg-location").arg(f);
    }
    opts.apply(&mut c);
    c.arg("-o").arg(out_template).arg(url);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().context("start yt-dlp")?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    // In quiet mode yt-dlp may print progress on stderr: forward those lines too.
    let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<YtProgress>();
    let err_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut tail = Vec::new();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(p) = parse_progress(&l) {
                let _ = prog_tx.send(p);
                continue;
            }
            tail.push(l);
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
        tail.join("\n")
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut final_path = None;
    loop {
        let line = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                bail!("cancelled");
            }
            Some(p) = prog_rx.recv() => {
                on_progress(p);
                continue;
            }
            l = lines.next_line() => l?,
        };
        let Some(line) = line else { break };
        if let Some(p) = parse_progress(&line) {
            on_progress(p);
        } else if let Some(p) = line.trim().strip_prefix("UIFILE ") {
            final_path = Some(PathBuf::from(p));
        }
    }
    let status = child.wait().await?;
    let err = err_task.await.unwrap_or_default();
    while let Ok(p) = prog_rx.try_recv() {
        on_progress(p);
    }
    if !status.success() {
        bail!("yt-dlp failed: {}", err.trim());
    }
    final_path.context("yt-dlp finished without reporting the output file")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> VideoInfo {
        serde_json::from_str(
            r#"{"id":"x","title":"T","format_id":"137+140","formats":[
              {"format_id":"18","ext":"mp4","vcodec":"avc1","acodec":"mp4a","protocol":"https","url":"https://cdn/18.mp4","http_headers":{"User-Agent":"UA"}},
              {"format_id":"137","ext":"mp4","vcodec":"avc1","acodec":"none","protocol":"https","url":"https://cdn/137"},
              {"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a","protocol":"https","url":"https://cdn/140"},
              {"format_id":"hls-720","ext":"mp4","vcodec":"avc1","acodec":"mp4a","protocol":"m3u8_native","url":"https://cdn/720.m3u8"},
              {"format_id":"dash-1","ext":"mp4","vcodec":"avc1","acodec":"none","protocol":"http_dash_segments"}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn chooses_native_engine_when_possible() {
        let i = info();
        assert!(matches!(handoff(&i, "18"), Handoff::Http { ref url, .. } if url == "https://cdn/18.mp4"));
        assert!(matches!(handoff(&i, "140"), Handoff::Http { .. }), "audio-only file is progressive");
        assert!(matches!(handoff(&i, "hls-720"), Handoff::Hls { .. }));
        assert_eq!(handoff(&i, "best"), Handoff::YtDlp { format: "bv*+ba/b".into() });
        assert_eq!(handoff(&i, "137"), Handoff::YtDlp { format: "137".into() }, "video-only needs a merge");
        assert_eq!(handoff(&i, "dash-1"), Handoff::YtDlp { format: "dash-1".into() });
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("UIPROG 1024 4096 NA 512.5"),
            Some(YtProgress { downloaded: 1024, total: Some(4096), speed_bps: 512 })
        );
        assert_eq!(
            parse_progress("UIPROG 10 NA 2000.0 NA"),
            Some(YtProgress { downloaded: 10, total: Some(2000), speed_bps: 0 })
        );
        assert_eq!(parse_progress("[download] 5%"), None);
    }
}
