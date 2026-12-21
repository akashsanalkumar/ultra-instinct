//! `dev.ultrainstinct.host`: Chrome Native Messaging bridge.
//!
//! Frames on stdin/stdout are a 4-byte little-endian length followed by UTF-8 JSON.
//! `ping` is answered locally; everything else is forwarded to the running app's
//! local IPC server (`ipc.json` gives port + bearer token). If the app isn't
//! running it is launched and we wait for it to come up.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ui_ipc::{IPC_PROTOCOL_VERSION, IpcDiscovery, NativeHostRequest, NativeHostResponse};

/// Chrome allows up to 64 MiB extension -> host; refuse anything larger.
const MAX_INBOUND: usize = 64 * 1024 * 1024;
const LAUNCH_WAIT: Duration = Duration::from_secs(15);

fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_INBOUND {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame too large: {len}")));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn respond(ok: bool, message: &str) -> NativeHostResponse {
    NativeHostResponse {
        ok,
        protocol: IPC_PROTOCOL_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        message: Some(message.to_string()),
        download_id: None,
    }
}

/// POST `body` to the app with a hand-rolled HTTP/1.1 request (keeps the host tiny).
fn post(d: &IpcDiscovery, body: &[u8]) -> io::Result<NativeHostResponse> {
    let addr: SocketAddr = format!("{}:{}", d.host, d.port).parse().map_err(io::Error::other)?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(120)))?; // video probes can take a while
    let head = format!(
        "POST /v1/request HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        d.token,
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    let mut r = BufReader::new(s);
    let mut status = String::new();
    r.read_line(&mut status)?;
    if !status.contains(" 200 ") {
        return Err(io::Error::other(format!("app replied {}", status.trim())));
    }
    let mut len = None;
    loop {
        let mut line = String::new();
        r.read_line(&mut line)?;
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim()) {
            len = v.parse::<usize>().ok();
        }
    }
    let mut buf = Vec::new();
    match len {
        Some(n) => {
            buf.resize(n, 0);
            r.read_exact(&mut buf)?;
        }
        None => {
            r.read_to_end(&mut buf)?;
        }
    }
    serde_json::from_slice(&buf).map_err(io::Error::other)
}

/// The desktop app lives next to this host binary.
fn app_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    ["Ultra Instinct.exe", "ultra-instinct.exe", "ui-tauri.exe"].iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

fn launch_app() -> io::Result<()> {
    let exe = app_exe().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Ultra Instinct app not found next to the native host"))?;
    let mut c = std::process::Command::new(exe);
    c.arg("--background").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        c.creation_flags(DETACHED_PROCESS);
    }
    c.spawn().map(|_| ())
}

/// Forward to the app, launching it first if needed.
fn forward(frame: &[u8]) -> NativeHostResponse {
    if let Ok(d) = ui_ipc::read_discovery() {
        match post(&d, frame) {
            Ok(r) => return r,
            Err(e) if e.kind() != io::ErrorKind::ConnectionRefused && e.kind() != io::ErrorKind::TimedOut => {
                return respond(false, &format!("app error: {e}"));
            }
            Err(_) => {} // stale ipc.json from a crashed app: launch a new one
        }
    }
    let before = ui_ipc::read_discovery().ok().map(|d| (d.pid, d.port));
    if let Err(e) = launch_app() {
        return respond(false, &format!("app not running and could not be started: {e}"));
    }
    let deadline = Instant::now() + LAUNCH_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        if let Ok(d) = ui_ipc::read_discovery()
            && Some((d.pid, d.port)) != before
                && let Ok(r) = post(&d, frame) {
                    return r;
                }
    }
    respond(false, "started Ultra Instinct but it did not respond in time")
}

fn handle(frame: &[u8]) -> NativeHostResponse {
    match serde_json::from_slice::<NativeHostRequest>(frame) {
        Ok(NativeHostRequest::Ping) => respond(true, "pong"),
        Ok(NativeHostRequest::Status) => match ui_ipc::read_discovery().and_then(|d| post(&d, frame).map_err(Into::into)) {
            Ok(r) => r,
            Err(_) => respond(false, "app not running"),
        },
        Ok(_) => forward(frame),
        Err(e) => respond(false, &format!("bad request: {e}")),
    }
}

fn main() -> anyhow::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    while let Some(frame) = read_frame(&mut stdin)? {
        let encoded = serde_json::to_vec(&handle(&frame))?;
        write_frame(&mut stdout, &encoded)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip_and_ping() {
        let mut wire = Vec::new();
        write_frame(&mut wire, br#"{"type":"ping"}"#).unwrap();
        let frame = read_frame(&mut wire.as_slice()).unwrap().unwrap();
        let resp = handle(&frame);
        assert!(resp.ok);
        assert_eq!(resp.message.as_deref(), Some("pong"));
    }

    #[test]
    fn bad_json_is_an_error_reply_not_a_crash() {
        assert!(!handle(b"not json").ok);
    }

    #[test]
    fn clean_eof_ends_the_loop() {
        assert!(read_frame(&mut [].as_slice()).unwrap().is_none());
    }

    #[test]
    fn posts_to_a_live_app_endpoint() {
        // Minimal fake app: answers one request with a canned JSON body.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            // Read the whole request (headers + body) before answering: replying while request
            // bytes are unread makes Windows reset the connection and drop our response.
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if body.len() >= want {
                        break;
                    }
                }
                assert!(n > 0, "client closed before sending a full request");
            }
            let req = String::from_utf8_lossy(&data);
            assert!(req.contains("Authorization: Bearer tok"));
            let body = r#"{"ok":true,"protocol":1,"app_version":"9","message":"queued","download_id":"d1"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        });
        let d = IpcDiscovery { host: "127.0.0.1".into(), port, token: "tok".into(), pid: 1, protocol: 1, app_version: "9".into() };
        let r = post(&d, br#"{"type":"add_download","url":"https://x/a"}"#).unwrap();
        assert!(r.ok);
        assert_eq!(r.download_id.as_deref(), Some("d1"));
    }
}
