//! Site Grabber: crawl a site breadth-first and collect downloadable file links.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::net::routed::Route;
use crate::transfer::http::{HttpConn, RequestSpec};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type)]
pub struct GrabOptions {
    pub root: String,
    /// 0 = only the root page.
    pub max_depth: u32,
    pub same_host: bool,
    /// Only collect / follow URLs matching this regex (empty = all).
    pub include: String,
    /// Never collect / follow URLs matching this regex.
    pub exclude: String,
    /// File extensions to collect (lower-case, no dot). Empty = any non-page link.
    pub extensions: Vec<String>,
    pub max_pages: u32,
}

impl Default for GrabOptions {
    fn default() -> Self {
        Self { root: String::new(), max_depth: 2, same_host: true, include: String::new(), exclude: String::new(), extensions: vec![], max_pages: 300 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
pub struct GrabbedFile {
    pub url: String,
    pub ext: String,
    /// Page the link was found on (sent as Referer).
    pub found_on: String,
    pub depth: u32,
}

/// A saved crawl: its settings and last result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type)]
pub struct GrabProject {
    pub id: String,
    pub name: String,
    pub options: GrabOptions,
    pub result: Option<GrabResult>,
    /// Unix seconds.
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
pub struct GrabResult {
    pub pages_crawled: u32,
    pub files: Vec<GrabbedFile>,
    pub errors: Vec<String>,
}

const PAGE_EXTS: &[&str] = &["", "html", "htm", "xhtml", "php", "asp", "aspx", "jsp", "cgi", "shtml"];
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;

fn ext_of(u: &Url) -> String {
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, e)) if !e.is_empty() && e.len() <= 8 => e.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Every href/src attribute value in an HTML document (quoted or bare).
pub fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    for attr in ["href=", "src="] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(attr) {
            let start = from + i + attr.len();
            from = start;
            // Must be an attribute (preceded by whitespace), not e.g. "data-href=".
            if !html[..start - attr.len()].ends_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let rest = &html[start..];
            let value = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
                _ => rest.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or(""),
            };
            let v = value.trim().replace("&amp;", "&");
            if v.is_empty() || v.starts_with('#') || v.starts_with("javascript:") || v.starts_with("mailto:") || v.starts_with("data:") {
                continue;
            }
            if let Ok(mut u) = base.join(&v) {
                u.set_fragment(None);
                if matches!(u.scheme(), "http" | "https" | "ftp" | "magnet") {
                    out.push(u);
                }
            }
        }
    }
    out
}

/// Crawl and return file links. `on_progress(pages, files)` is called after each page.
pub async fn crawl(
    opts: &GrabOptions,
    route: Route,
    headers: Vec<(String, String)>,
    on_progress: impl Fn(u32, u32) + Send + Sync + 'static,
    cancel: CancellationToken,
) -> anyhow::Result<GrabResult> {
    let root = Url::parse(opts.root.trim()).context("invalid start URL")?;
    let include = (!opts.include.trim().is_empty()).then(|| Regex::new(opts.include.trim())).transpose().context("bad include pattern")?;
    let exclude = (!opts.exclude.trim().is_empty()).then(|| Regex::new(opts.exclude.trim())).transpose().context("bad exclude pattern")?;
    let exts: HashSet<String> = opts.extensions.iter().map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
    let host = root.host_str().unwrap_or("").to_string();
    let allowed = |u: &Url| {
        let s = u.as_str();
        (!opts.same_host || u.host_str() == Some(host.as_str()) || u.scheme() == "magnet")
            && exclude.as_ref().is_none_or(|r| !r.is_match(s))
    };

    let mut seen: HashSet<String> = HashSet::from([root.to_string()]);
    let mut queue = VecDeque::from([(root.clone(), 0u32)]);
    let mut files = Vec::new();
    let mut file_seen = HashSet::new();
    let mut errors = Vec::new();
    let pages = Arc::new(AtomicUsize::new(0));
    let mut conn = HttpConn::new(route);

    while let Some((page, depth)) = queue.pop_front() {
        if cancel.is_cancelled() || pages.load(Ordering::Relaxed) as u32 >= opts.max_pages {
            break;
        }
        let mut spec = RequestSpec::new(page.clone());
        spec.headers = headers.clone();
        let body = match fetch_html(&mut conn, &spec).await {
            Ok(Some(b)) => b,
            Ok(None) => continue, // not HTML
            Err(e) => {
                errors.push(format!("{page}: {e}"));
                conn.reset();
                continue;
            }
        };
        pages.fetch_add(1, Ordering::Relaxed);
        for link in extract_links(&body, &page) {
            if !allowed(&link) {
                continue;
            }
            let ext = ext_of(&link);
            let is_page = link.scheme().starts_with("http") && PAGE_EXTS.contains(&ext.as_str());
            if is_page {
                if depth < opts.max_depth && seen.insert(link.to_string()) {
                    queue.push_back((link, depth + 1));
                }
                continue;
            }
            let wanted = if exts.is_empty() { true } else { exts.contains(&ext) };
            if wanted && include.as_ref().is_none_or(|r| r.is_match(link.as_str())) && file_seen.insert(link.to_string()) {
                files.push(GrabbedFile { url: link.to_string(), ext, found_on: page.to_string(), depth });
            }
        }
        on_progress(pages.load(Ordering::Relaxed) as u32, files.len() as u32);
    }
    Ok(GrabResult { pages_crawled: pages.load(Ordering::Relaxed) as u32, files, errors })
}

async fn fetch_html(conn: &mut HttpConn, spec: &RequestSpec) -> anyhow::Result<Option<String>> {
    let mut r = conn.get(spec, None).await?;
    if !r.status.is_success() {
        anyhow::bail!("HTTP {}", r.status);
    }
    let ct = r.header(hyper::header::CONTENT_TYPE).unwrap_or("").to_ascii_lowercase();
    if !ct.is_empty() && !ct.contains("html") {
        conn.reset();
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(c) = tokio::time::timeout(std::time::Duration::from_secs(20), r.chunk()).await.context("page stalled")?? {
        body.extend_from_slice(&c);
        if body.len() > MAX_PAGE_BYTES {
            conn.reset();
            break;
        }
    }
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_links() {
        let base = Url::parse("https://x.com/dir/page.html").unwrap();
        let html = r##"<a href="a.zip">A</a> <a href='/b.pdf'>B</a> <img src=c.png> <a data-href="no.zip"> <a href="#top"> <a href="https://y.com/d.iso?x=1&amp;y=2#f">"##;
        let got: Vec<String> = extract_links(html, &base).into_iter().map(|u| u.to_string()).collect();
        assert!(got.contains(&"https://x.com/dir/a.zip".into()));
        assert!(got.contains(&"https://x.com/b.pdf".into()));
        assert!(got.contains(&"https://x.com/dir/c.png".into()));
        assert!(got.contains(&"https://y.com/d.iso?x=1&y=2".into()));
        assert!(!got.iter().any(|u| u.contains("no.zip")));
    }
}
