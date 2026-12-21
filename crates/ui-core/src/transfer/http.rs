//! Minimal HTTP/1.1 client over `RoutedConnector` sockets.
//!
//! Each scheduler worker owns one [`HttpConn`] (one keep-alive connection pinned
//! to its adapter). hyper's pooled client can't be used: its connector would hide
//! which adapter a pooled socket belongs to.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use url::Url;

use crate::net::routed::Route;

pub const DEFAULT_USER_AGENT: &str = concat!("UltraInstinct/", env!("CARGO_PKG_VERSION"));
const MAX_REDIRECTS: usize = 10;
const RESPONSE_HEAD_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("connect via {route}: {source}")]
    Connect { route: String, source: std::io::Error },
    #[error("TLS: {0}")]
    Tls(std::io::Error),
    #[error("HTTP: {0}")]
    Http(#[from] hyper::Error),
    #[error("timed out waiting for response")]
    Timeout,
    #[error("bad URL: {0}")]
    Url(String),
    #[error("too many redirects")]
    Redirects,
}

impl HttpError {
    /// Network-level failure (adapter/route problem) as opposed to a server answer.
    pub fn is_network(&self) -> bool {
        matches!(self, Self::Connect { .. } | Self::Tls(_) | Self::Http(_) | Self::Timeout)
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // ring avoids aws-lc's CMake/NASM build requirement on Windows.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("rustls protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    })
    .clone()
}

/// Request description, reusable across retries and lanes.
#[derive(Debug, Clone)]
pub struct RequestSpec {
    pub url: Url,
    /// Extra headers (Cookie, Referer, User-Agent, Origin...).
    pub headers: Vec<(String, String)>,
    /// Alternative URLs serving the same file; streams are spread across them.
    pub mirrors: Vec<Url>,
}

impl RequestSpec {
    pub fn new(url: Url) -> Self {
        Self { url, headers: Vec::new(), mirrors: Vec::new() }
    }

    /// Same request against another URL.
    pub fn with_url(&self, url: Url) -> Self {
        Self { url, headers: self.headers.clone(), mirrors: Vec::new() }
    }
}

/// Response head + streaming body.
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// URL after redirects.
    pub url: Url,
    pub body: Incoming,
}

impl Response {
    pub fn header(&self, name: impl header::AsHeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// Next body chunk, `None` at end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, HttpError> {
        loop {
            match self.body.frame().await {
                None => return Ok(None),
                Some(Err(e)) => return Err(e.into()),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty() {
                            return Ok(Some(data));
                        }
                }
            }
        }
    }

    /// Total size from `Content-Range: bytes a-b/total`.
    pub fn content_range_total(&self) -> Option<u64> {
        self.header(header::CONTENT_RANGE)?.rsplit('/').next()?.trim().parse().ok()
    }

    /// Start offset from `Content-Range: bytes a-b/total`.
    pub fn content_range_start(&self) -> Option<u64> {
        let v = self.header(header::CONTENT_RANGE)?;
        v.trim().strip_prefix("bytes")?.trim().split('-').next()?.trim().parse().ok()
    }

    pub fn content_length(&self) -> Option<u64> {
        self.header(header::CONTENT_LENGTH)?.parse().ok()
    }

    /// `Retry-After` in seconds (HTTP-date form is treated as 5 s).
    pub fn retry_after(&self) -> Option<Duration> {
        let v = self.header(header::RETRY_AFTER)?;
        Some(Duration::from_secs(v.trim().parse().unwrap_or(5).min(300)))
    }
}

/// One keep-alive connection pinned to a route.
pub struct HttpConn {
    route: Route,
    conn: Option<(String, SendRequest<Empty<Bytes>>)>,
}

impl HttpConn {
    pub fn new(route: Route) -> Self {
        Self { route, conn: None }
    }

    pub fn route(&self) -> &Route {
        &self.route
    }

    /// Drop the current connection (e.g. after abandoning a body mid-stream).
    pub fn reset(&mut self) {
        self.conn = None;
    }

    /// GET with an optional byte range, following redirects.
    pub async fn get(&mut self, spec: &RequestSpec, range: Option<(u64, Option<u64>)>) -> Result<Response, HttpError> {
        let mut url = spec.url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let resp = self.send_once(&url, &spec.headers, range).await?;
            if resp.status.is_redirection()
                && let Some(loc) = resp.header(header::LOCATION) {
                    url = url.join(loc).map_err(|e| HttpError::Url(e.to_string()))?;
                    // The body of a redirect is usually tiny; drop the connection rather than drain.
                    self.reset();
                    continue;
                }
            return Ok(resp);
        }
        Err(HttpError::Redirects)
    }

    async fn send_once(
        &mut self,
        url: &Url,
        extra: &[(String, String)],
        range: Option<(u64, Option<u64>)>,
    ) -> Result<Response, HttpError> {
        let host = url.host_str().ok_or_else(|| HttpError::Url("missing host".into()))?.to_string();
        let https = match url.scheme() {
            "https" => true,
            "http" => false,
            s => return Err(HttpError::Url(format!("unsupported scheme {s}"))),
        };
        let port = url.port_or_known_default().unwrap_or(if https { 443 } else { 80 });
        let origin = format!("{}://{host}:{port}", url.scheme());

        // Reuse the keep-alive connection when it points at the same origin and is idle.
        let reusable = match &mut self.conn {
            Some((o, sender)) if *o == origin && !sender.is_closed() => sender.ready().await.is_ok(),
            _ => false,
        };
        if !reusable {
            self.conn = Some((origin.clone(), self.connect(&host, port, https).await?));
        }
        let (_, sender) = self.conn.as_mut().expect("connection present");

        let path = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let host_header = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.clone(),
        };
        let mut req = hyper::Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::HOST, host_header)
            .header(header::ACCEPT, "*/*")
            .header(header::ACCEPT_ENCODING, "identity");
        let mut has_ua = false;
        for (k, v) in extra {
            has_ua |= k.eq_ignore_ascii_case("user-agent");
            req = req.header(k.as_str(), v.as_str());
        }
        if !has_ua {
            req = req.header(header::USER_AGENT, DEFAULT_USER_AGENT);
        }
        if let Some((start, end)) = range {
            let v = match end {
                Some(e) => format!("bytes={start}-{e}"),
                None => format!("bytes={start}-"),
            };
            req = req.header(header::RANGE, HeaderValue::from_str(&v).expect("ascii"));
        }
        let req = req.body(Empty::new()).map_err(|e| HttpError::Url(e.to_string()))?;

        let resp = match tokio::time::timeout(RESPONSE_HEAD_TIMEOUT, sender.send_request(req)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                self.reset();
                return Err(e.into());
            }
            Err(_) => {
                self.reset();
                return Err(HttpError::Timeout);
            }
        };
        let (parts, body) = resp.into_parts();
        Ok(Response { status: parts.status, headers: parts.headers, url: url.clone(), body })
    }

    async fn connect(&self, host: &str, port: u16, https: bool) -> Result<SendRequest<Empty<Bytes>>, HttpError> {
        let tcp = crate::net::proxy::connect(&self.route, host, port)
            .await
            .map_err(|source| HttpError::Connect { route: self.route.label.clone(), source })?;
        let io: Box<dyn Io> = if https {
            let name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|e| HttpError::Url(e.to_string()))?;
            let tls = tokio_rustls::TlsConnector::from(tls_config())
                .connect(name, tcp)
                .await
                .map_err(HttpError::Tls)?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };
        let (sender, conn) = http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }
}
