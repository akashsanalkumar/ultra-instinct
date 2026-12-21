//! Local IPC server used by `ui-native-host`.
//!
//! Binds `127.0.0.1:0` (never a routable address), generates a per-launch bearer
//! token, and advertises both in `%LOCALAPPDATA%\Ultra Instinct\ipc.json`.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};

use crate::{IPC_PROTOCOL_VERSION, IpcDiscovery, NativeHostRequest, NativeHostResponse, app_data_dir, ids};

/// Handles requests forwarded by the native host (implemented by the app).
pub trait IpcHandler: Send + Sync + 'static {
    fn handle(&self, req: NativeHostRequest) -> Pin<Box<dyn Future<Output = NativeHostResponse> + Send + '_>>;
}

#[derive(Clone)]
struct ServerState {
    token: String,
    app_version: String,
    handler: Option<Arc<dyn IpcHandler>>,
}

/// A running IPC server. Removes `ipc.json` when dropped.
pub struct IpcServer {
    pub addr: SocketAddr,
    discovery_path: PathBuf,
}

impl IpcServer {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.discovery_path);
    }
}

/// Start the server on the current tokio runtime and write `ipc.json` to the app data dir.
pub async fn start_ipc_server(app_version: &str, handler: Option<Arc<dyn IpcHandler>>) -> anyhow::Result<IpcServer> {
    start_in(app_version, &app_data_dir(), handler).await
}

async fn start_in(app_version: &str, dir: &Path, handler: Option<Arc<dyn IpcHandler>>) -> anyhow::Result<IpcServer> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let state = ServerState { token: token.clone(), app_version: app_version.to_string(), handler };

    let app = Router::new()
        .route("/v1/status", get(status))
        .route("/v1/request", post(request))
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("bind IPC listener on 127.0.0.1")?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("IPC server stopped: {e}");
        }
    });

    let discovery = IpcDiscovery {
        host: addr.ip().to_string(),
        port: addr.port(),
        token,
        pid: std::process::id(),
        protocol: IPC_PROTOCOL_VERSION,
        app_version: app_version.to_string(),
    };
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let discovery_path = dir.join(ids::IPC_DISCOVERY_FILE);
    // Write-then-rename so the native host never reads a half-written file.
    let tmp = discovery_path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&discovery)?)?;
    std::fs::rename(&tmp, &discovery_path)?;

    tracing::info!("IPC server listening on {addr}");
    Ok(IpcServer { addr, discovery_path })
}

/// Read `ipc.json` written by a running app (used by the native host).
pub fn read_discovery() -> anyhow::Result<IpcDiscovery> {
    let path = app_data_dir().join(ids::IPC_DISCOVERY_FILE);
    let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn require_token(
    State(state): State<ServerState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t == state.token);
    if ok { Ok(next.run(req).await) } else { Err(StatusCode::UNAUTHORIZED) }
}

async fn status(State(state): State<ServerState>) -> Json<NativeHostResponse> {
    Json(NativeHostResponse {
        ok: true,
        protocol: IPC_PROTOCOL_VERSION,
        app_version: state.app_version,
        message: Some("app running".into()),
        download_id: None,
    })
}

async fn request(State(state): State<ServerState>, Json(req): Json<NativeHostRequest>) -> Json<NativeHostResponse> {
    match &state.handler {
        Some(h) => Json(h.handle(req).await),
        None => Json(NativeHostResponse {
            ok: false,
            protocol: IPC_PROTOCOL_VERSION,
            app_version: state.app_version,
            message: Some("app is starting".into()),
            download_id: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Echo;
    impl IpcHandler for Echo {
        fn handle(&self, req: NativeHostRequest) -> Pin<Box<dyn Future<Output = NativeHostResponse> + Send + '_>> {
            Box::pin(async move {
                let url = match req {
                    NativeHostRequest::AddDownload(r) => r.url,
                    _ => String::new(),
                };
                NativeHostResponse { ok: true, protocol: 1, app_version: "t".into(), message: Some(url), download_id: Some("id1".into()) }
            })
        }
    }

    #[tokio::test]
    async fn forwards_requests_to_handler_with_auth() {
        let dir = std::env::temp_dir().join(format!("ui-ipc-test-{}", uuid::Uuid::new_v4()));
        let server = start_in("1", &dir, Some(Arc::new(Echo))).await.unwrap();
        let disc: IpcDiscovery = serde_json::from_slice(&std::fs::read(dir.join(ids::IPC_DISCOVERY_FILE)).unwrap()).unwrap();
        let body = r#"{"type":"add_download","url":"https://x/a.zip"}"#;
        let send = |auth: Option<String>| {
            let body = body.to_string();
            let addr = server.addr;
            async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                let auth = auth.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
                let req = format!(
                    "POST /v1/request HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(req.as_bytes()).await.unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                out
            }
        };
        assert!(send(None).await.starts_with("HTTP/1.1 401"));
        let ok = send(Some(disc.token.clone())).await;
        assert!(ok.contains(r#""message":"https://x/a.zip""#) && ok.contains(r#""download_id":"id1""#), "{ok}");
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn get_status(addr: SocketAddr, token: Option<&str>) -> String {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let req = format!("GET /v1/status HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn writes_discovery_and_enforces_token() {
        let dir = std::env::temp_dir().join(format!("ui-ipc-test-{}", uuid::Uuid::new_v4()));
        let server = start_in("9.9.9", &dir, None).await.unwrap();

        let disc: IpcDiscovery =
            serde_json::from_slice(&std::fs::read(dir.join(ids::IPC_DISCOVERY_FILE)).unwrap()).unwrap();
        assert_eq!(disc.host, "127.0.0.1");
        assert_eq!(disc.port, server.port());

        assert!(get_status(server.addr, None).await.starts_with("HTTP/1.1 401"));
        assert!(get_status(server.addr, Some("wrong")).await.starts_with("HTTP/1.1 401"));
        let ok = get_status(server.addr, Some(&disc.token)).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains(r#""app_version":"9.9.9""#));

        drop(server);
        assert!(!dir.join(ids::IPC_DISCOVERY_FILE).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
