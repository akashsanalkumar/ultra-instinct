#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod torrent;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager as _, RunEvent, State, WindowEvent};
use tauri_specta::Event as _;
use ui_core::db::DbHandle;
use tokio_util::sync::CancellationToken;
use ui_core::grabber::{GrabOptions, GrabProject, GrabResult};
use ui_core::manager::{Manager, ManagerConfig, RoutingMode};
use ui_core::send::SendService;
use ui_ipc::{
    APP_NAME, AdapterSettings, AdapterView, AddDownloadRequest, AppInfo, BUNDLE_ID, CategoryInfo, DownloadEvent,
    DownloadView, ExtraSettings, IPC_PROTOCOL_VERSION, IncomingOffer, IpcHandler, IpcServer, NativeHostRequest,
    NativeHostResponse, QueueInfo, SendDevice, SendEvent, SendStatus, SendTransfer, ToolsStatus, TorrentPreview,
    VideoProbe, app_data_dir, start_ipc_server,
};

struct AppState {
    /// Cancels the running Site Grabber crawl, if any.
    grab_cancel: Mutex<Option<CancellationToken>>,
    mgr: Manager,
    send: SendService,
    db: DbHandle,
    /// Held for the app's lifetime; dropping it removes `ipc.json`.
    ipc: IpcServer,
}

type CmdResult<T> = Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// A download changed or was removed.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, tauri_specta::Event)]
pub struct DownloadChanged(pub DownloadEvent);

/// LAN send: a request, a transfer or the device list changed.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, tauri_specta::Event)]
pub struct SendChanged(pub SendEvent);

/// Site Grabber progress.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, tauri_specta::Event)]
pub struct GrabProgress {
    pub pages: u32,
    pub files: u32,
}

/// The browser asked for a video's quality picker.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, tauri_specta::Event)]
pub struct VideoRequest {
    pub url: String,
    pub referer: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
fn get_app_info(state: State<'_, AppState>) -> AppInfo {
    AppInfo {
        name: APP_NAME.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        bundle_id: BUNDLE_ID.to_string(),
        db_path: state.db.path().display().to_string(),
        ipc_port: state.ipc.port(),
    }
}

#[tauri::command]
#[specta::specta]
fn list_downloads(state: State<'_, AppState>) -> Vec<DownloadView> {
    state.mgr.list()
}

#[tauri::command]
#[specta::specta]
async fn add_download(state: State<'_, AppState>, request: AddDownloadRequest) -> CmdResult<DownloadView> {
    state.mgr.add(request).await.map_err(err)
}

/// Adds many URLs; returns how many were accepted and the first error, if any.
#[tauri::command]
#[specta::specta]
async fn add_batch(state: State<'_, AppState>, requests: Vec<AddDownloadRequest>) -> CmdResult<(u32, Option<String>)> {
    let mut ok = 0;
    let mut first_err = None;
    for r in requests {
        match state.mgr.add(r).await {
            Ok(_) => ok += 1,
            Err(e) => {
                first_err.get_or_insert(err(e));
            }
        }
    }
    Ok((ok, first_err))
}

#[tauri::command]
#[specta::specta]
async fn pause_download(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.mgr.pause(&id).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn resume_download(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.mgr.resume(&id).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn remove_download(state: State<'_, AppState>, id: String, mode: String) -> CmdResult<()> {
    // mode: "list" keeps the file, "recycle" moves it to the Recycle Bin, "delete" removes it for good.
    match mode.as_str() {
        "list" | "delete" => state.mgr.remove(&id, mode == "delete").await.map_err(err),
        "recycle" => {
            if let Some(d) = state.mgr.get(&id) {
                let path = std::path::Path::new(&d.save_dir).join(&d.file_name);
                if path.exists() {
                    trash::delete(&path).map_err(|e| format!("Could not move to the Recycle Bin: {e}"))?;
                }
            }
            state.mgr.remove(&id, false).await.map_err(err)
        }
        _ => Err("unknown remove mode".to_string()),
    }
}

#[tauri::command]
#[specta::specta]
fn set_lane_enabled(state: State<'_, AppState>, id: String, if_index: u32, enabled: bool) -> CmdResult<()> {
    state.mgr.set_lane_enabled(&id, if_index, enabled).map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn set_download_queue(state: State<'_, AppState>, id: String, queue_id: String) -> CmdResult<()> {
    state.mgr.set_queue(&id, &queue_id).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
fn list_queues(state: State<'_, AppState>) -> Vec<QueueInfo> {
    state.mgr.queues()
}

#[tauri::command]
#[specta::specta]
async fn save_queue(state: State<'_, AppState>, queue: QueueInfo) -> CmdResult<QueueInfo> {
    state.mgr.save_queue(queue).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn delete_queue(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.mgr.delete_queue(&id).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
fn list_categories(state: State<'_, AppState>) -> Vec<CategoryInfo> {
    state.mgr.categories()
}

#[tauri::command]
#[specta::specta]
async fn save_category(state: State<'_, AppState>, category: CategoryInfo) -> CmdResult<CategoryInfo> {
    state.mgr.save_category(category).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn delete_category(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.mgr.delete_category(&id).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn list_adapters(state: State<'_, AppState>) -> CmdResult<Vec<AdapterView>> {
    state.mgr.adapters().await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn save_adapter_settings(state: State<'_, AppState>, settings: AdapterSettings) -> CmdResult<()> {
    state.mgr.save_adapter_settings(settings).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn reset_adapter_usage(state: State<'_, AppState>, mac: String) -> CmdResult<()> {
    state.mgr.reset_adapter_usage(&mac).await.map_err(err)
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct AppSettings {
    /// auto | multi | system
    pub routing_mode: String,
    pub default_dir: String,
    /// socks5://[user:pass@]host:port, http://host:port, or empty.
    pub proxy: String,
}

#[tauri::command]
#[specta::specta]
fn get_settings(state: State<'_, AppState>) -> AppSettings {
    AppSettings {
        routing_mode: state.mgr.routing_mode().as_str().to_string(),
        default_dir: state.mgr.default_dir().display().to_string(),
        proxy: state.mgr.proxy(),
    }
}

#[tauri::command]
#[specta::specta]
async fn save_settings(state: State<'_, AppState>, settings: AppSettings) -> CmdResult<()> {
    state.mgr.set_routing_mode(RoutingMode::parse(&settings.routing_mode)).await.map_err(err)?;
    state.mgr.set_proxy(&settings.proxy).await.map_err(err)?;
    if !settings.default_dir.trim().is_empty() {
        state.mgr.set_default_dir(PathBuf::from(settings.default_dir.trim())).await.map_err(err)?;
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
fn get_extra_settings(state: State<'_, AppState>) -> ExtraSettings {
    state.mgr.extras()
}

/// Where received files go when the user hasn't picked a folder.
fn received_dir(state: &AppState) -> PathBuf {
    state.mgr.default_dir().join("Received")
}

#[tauri::command]
#[specta::specta]
async fn save_extra_settings(state: State<'_, AppState>, settings: ExtraSettings) -> CmdResult<ExtraSettings> {
    state.mgr.set_extras(settings).await.map_err(err)?;
    let saved = state.mgr.extras();
    // Turning "Receive" on or off takes effect immediately.
    state.send.apply_settings(saved.send.clone(), received_dir(&state), true).await.map_err(err)?;
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
fn send_status(state: State<'_, AppState>) -> SendStatus {
    state.send.status()
}

/// Look for other devices while the Send screen is open.
#[tauri::command]
#[specta::specta]
fn send_scan(state: State<'_, AppState>, on: bool) -> CmdResult<()> {
    state.send.scan(on).map_err(err)
}

#[tauri::command]
#[specta::specta]
fn send_devices(state: State<'_, AppState>) -> Vec<SendDevice> {
    state.send.devices()
}

#[tauri::command]
#[specta::specta]
async fn send_add_device(state: State<'_, AppState>, address: String) -> CmdResult<SendDevice> {
    state.send.add_device(&address).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
fn send_transfers(state: State<'_, AppState>) -> Vec<SendTransfer> {
    state.send.transfers()
}

#[tauri::command]
#[specta::specta]
fn send_pending_offers(state: State<'_, AppState>) -> Vec<IncomingOffer> {
    state.send.pending_offers()
}

#[tauri::command]
#[specta::specta]
fn send_respond(state: State<'_, AppState>, offer_id: String, accept: bool) -> CmdResult<()> {
    state.send.respond(&offer_id, accept).map_err(err)
}

/// Send each file to a device; returns how many were started and the first error, if any.
#[tauri::command]
#[specta::specta]
async fn send_files(state: State<'_, AppState>, device_id: String, paths: Vec<String>, pin: Option<String>) -> CmdResult<(u32, Option<String>)> {
    let mut started = 0;
    let mut first_err = None;
    for p in paths {
        match state.send.send_file(&device_id, PathBuf::from(p), pin.clone()).await {
            Ok(_) => started += 1,
            Err(e) => {
                first_err.get_or_insert(err(e));
            }
        }
    }
    Ok((started, first_err))
}

#[tauri::command]
#[specta::specta]
fn send_cancel(state: State<'_, AppState>, id: String) {
    state.send.cancel(&id);
}

#[tauri::command]
#[specta::specta]
fn send_clear_finished(state: State<'_, AppState>) {
    state.send.clear_finished();
}

/// Reveal a transfer's file in Explorer (only files this app recorded).
#[tauri::command]
#[specta::specta]
fn send_show_file(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let path = state.send.transfers().into_iter().find(|t| t.id == id).and_then(|t| t.path).ok_or("unknown transfer")?;
    let p = PathBuf::from(path);
    let mut c = std::process::Command::new("explorer");
    if p.exists() {
        c.arg(format!("/select,{}", p.display()));
    } else {
        c.arg(p.parent().unwrap_or(&p));
    }
    c.spawn().map(|_| ()).map_err(err)
}

#[tauri::command]
#[specta::specta]
fn tools_status(state: State<'_, AppState>) -> ToolsStatus {
    state.mgr.tools()
}

#[tauri::command]
#[specta::specta]
async fn probe_video(
    state: State<'_, AppState>,
    url: String,
    referer: Option<String>,
    cookies: Option<String>,
    user_agent: Option<String>,
) -> CmdResult<VideoProbe> {
    state.mgr.probe_video(&url, referer, cookies, user_agent).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn preview_torrent(state: State<'_, AppState>, url: String) -> CmdResult<TorrentPreview> {
    state.mgr.preview_torrent(&url).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn grab_site(app: AppHandle, state: State<'_, AppState>, options: GrabOptions) -> CmdResult<GrabResult> {
    let cancel = CancellationToken::new();
    if let Some(old) = state.grab_cancel.lock().unwrap().replace(cancel.clone()) {
        old.cancel();
    }
    let h = app.clone();
    state
        .mgr
        .grab(options, move |pages, files| {
            let _ = GrabProgress { pages, files }.emit(&h);
        }, cancel)
        .await
        .map_err(err)
}

#[tauri::command]
#[specta::specta]
fn cancel_grab(state: State<'_, AppState>) {
    if let Some(c) = state.grab_cancel.lock().unwrap().take() {
        c.cancel();
    }
}

#[tauri::command]
#[specta::specta]
async fn list_grab_projects(state: State<'_, AppState>) -> CmdResult<Vec<GrabProject>> {
    state.mgr.grab_projects().await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn save_grab_project(state: State<'_, AppState>, project: GrabProject) -> CmdResult<GrabProject> {
    state.mgr.save_grab_project(project).await.map_err(err)
}

#[tauri::command]
#[specta::specta]
async fn delete_grab_project(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.mgr.delete_grab_project(&id).await.map_err(err)
}

fn download_path(state: &AppState, id: &str) -> CmdResult<PathBuf> {
    let d = state.mgr.get(id).ok_or("unknown download")?;
    Ok(PathBuf::from(d.save_dir).join(d.file_name))
}

#[tauri::command]
#[specta::specta]
fn open_file(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let p = download_path(&state, &id)?;
    if !p.exists() {
        return Err("file not found (moved or deleted?)".into());
    }
    std::process::Command::new("explorer").arg(&p).spawn().map(|_| ()).map_err(err)
}

#[tauri::command]
#[specta::specta]
fn show_in_folder(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let p = download_path(&state, &id)?;
    let mut c = std::process::Command::new("explorer");
    if p.exists() {
        c.arg(format!("/select,{}", p.display()));
    } else {
        c.arg(p.parent().unwrap_or(&p));
    }
    c.spawn().map(|_| ()).map_err(err)
}

#[tauri::command]
#[specta::specta]
fn browser_integration_status() -> browser::IntegrationStatus {
    browser::status()
}

#[tauri::command]
#[specta::specta]
fn install_browser_integration() -> CmdResult<browser::IntegrationStatus> {
    browser::install().map_err(err)
}

#[tauri::command]
#[specta::specta]
fn uninstall_browser_integration() -> CmdResult<browser::IntegrationStatus> {
    browser::uninstall().map_err(err)
}

/// Folder containing the unpacked extension for `browser` ("chromium" or "firefox").
#[tauri::command]
#[specta::specta]
fn extension_folder(browser: String) -> Option<String> {
    let b = if browser == "firefox" { "firefox" } else { "chromium" };
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let candidates = [
        exe_dir.join("extension").join(b),
        exe_dir.join("resources").join("extension").join(b),
        // dev: target/debug -> repo
        exe_dir.join("..").join("..").join("extension").join("dist").join(b),
    ];
    candidates.into_iter().find(|p| p.join("manifest.json").is_file()).and_then(|p| p.canonicalize().ok()).map(|p| {
        p.display().to_string().trim_start_matches(r"\\?\").to_string()
    })
}

// ---------------------------------------------------------------------------
// Native host requests (from the browser extension via ui-native-host)
// ---------------------------------------------------------------------------

struct HostHandler {
    mgr: Manager,
    app: AppHandle,
}

fn reply(ok: bool, message: impl Into<String>, id: Option<String>) -> NativeHostResponse {
    NativeHostResponse {
        ok,
        protocol: IPC_PROTOCOL_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        message: Some(message.into()),
        download_id: id,
    }
}

impl IpcHandler for HostHandler {
    fn handle(&self, req: NativeHostRequest) -> Pin<Box<dyn Future<Output = NativeHostResponse> + Send + '_>> {
        Box::pin(async move {
            match req {
                NativeHostRequest::Ping | NativeHostRequest::Status => reply(true, "app running", None),
                NativeHostRequest::AddDownload(r) => match self.mgr.add(r).await {
                    Ok(v) => reply(true, format!("queued {}", v.file_name), Some(v.id)),
                    Err(e) => reply(false, err(e), None),
                },
                NativeHostRequest::AddBatch { items } => {
                    let total = items.len();
                    let mut ok = 0;
                    for r in items {
                        if self.mgr.add(r).await.is_ok() {
                            ok += 1;
                        }
                    }
                    reply(ok > 0, format!("queued {ok} of {total}"), None)
                }
                NativeHostRequest::ProbeVideo { url, referer, cookies, user_agent } => {
                    show_main_window(&self.app);
                    let _ = VideoRequest { url, referer, cookies, user_agent }.emit(&self.app);
                    reply(true, "opened quality picker", None)
                }
                NativeHostRequest::Show => {
                    show_main_window(&self.app);
                    reply(true, "shown", None)
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------

fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn specta_builder() -> tauri_specta::Builder<tauri::Wry> {
    tauri_specta::Builder::<tauri::Wry>::new()
        .commands(tauri_specta::collect_commands![
            get_app_info,
            list_downloads,
            add_download,
            add_batch,
            pause_download,
            resume_download,
            remove_download,
            set_lane_enabled,
            set_download_queue,
            list_queues,
            save_queue,
            delete_queue,
            list_categories,
            save_category,
            delete_category,
            list_adapters,
            save_adapter_settings,
            reset_adapter_usage,
            get_settings,
            save_settings,
            get_extra_settings,
            save_extra_settings,
            send_status,
            send_scan,
            send_devices,
            send_add_device,
            send_transfers,
            send_pending_offers,
            send_respond,
            send_files,
            send_cancel,
            send_clear_finished,
            send_show_file,
            tools_status,
            probe_video,
            preview_torrent,
            open_file,
            show_in_folder,
            browser_integration_status,
            install_browser_integration,
            uninstall_browser_integration,
            extension_folder,
            grab_site,
            cancel_grab,
            list_grab_projects,
            save_grab_project,
            delete_grab_project,
        ])
        .events(tauri_specta::collect_events![DownloadChanged, VideoRequest, GrabProgress, SendChanged])
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let specta = specta_builder();
    #[cfg(debug_assertions)]
    specta
        .export(
            specta_typescript::Typescript::default().header("// @ts-nocheck\n// Generated by tauri-specta. Do not edit."),
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/bindings/commands.ts"),
        )
        .expect("export tauri-specta bindings");

    let background = std::env::args().any(|a| a == "--background");

    // One tokio runtime for the whole app.
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    tauri::async_runtime::set(runtime.handle().clone());

    let db = runtime.block_on(DbHandle::open(app_data_dir().join("ultrainstinct.db"))).expect("open SQLite (WAL)");

    let app = tauri::Builder::default()
        // Must be first: a second launch focuses the existing window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(specta.invoke_handler())
        .setup(move |app| {
            specta.mount_events(app);
            let handle = app.handle().clone();

            // Torrents: spread peers over usable adapters when bonding; re-evaluated per torrent.
            let mgr_cell: Arc<OnceLock<Manager>> = Arc::new(OnceLock::new());
            let cell = mgr_cell.clone();
            let default_dir = ManagerConfig::default().default_dir;
            let backend = torrent::Backend::new(default_dir.clone(), move || {
                let mode = cell.get().map(|m| m.routing_mode()).unwrap_or(RoutingMode::Auto);
                let a: Vec<u32> = ui_core::net::list_adapters()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.has_gateway && !a.ipv4.is_empty())
                    .map(|a| a.if_index)
                    .collect();
                match mode {
                    RoutingMode::System => vec![],
                    RoutingMode::Multi => a,
                    RoutingMode::Auto if a.len() >= 2 => a,
                    RoutingMode::Auto => vec![],
                }
            });

            let emit_handle = handle.clone();
            let mgr = tauri::async_runtime::block_on(Manager::start(
                db.clone(),
                ManagerConfig { default_dir, ..Default::default() },
                Arc::new(move |e: DownloadEvent| {
                    let _ = DownloadChanged(e).emit(&emit_handle);
                }),
                Some(Arc::new(backend)),
            ))?;
            let ipc = tauri::async_runtime::block_on(start_ipc_server(
                env!("CARGO_PKG_VERSION"),
                Some(Arc::new(HostHandler { mgr: mgr.clone(), app: handle.clone() })),
            ))?;
            let _ = mgr_cell.set(mgr.clone());

            // LAN send: the listener only starts if the user turned "Receive" on.
            let send_handle = handle.clone();
            let send = SendService::new(&app_data_dir().join("send"), move |e: SendEvent| {
                if let SendEvent::Offer { .. } = &e {
                    show_main_window(&send_handle);
                }
                let _ = SendChanged(e).emit(&send_handle);
            })?;
            let extras = mgr.extras();
            if let Err(e) = tauri::async_runtime::block_on(send.apply_settings(extras.send, mgr.default_dir().join("Received"), true)) {
                tracing::warn!("LAN send could not start: {e:#}");
            }
            app.manage(AppState { grab_cancel: Mutex::new(None), mgr, send, db: db.clone(), ipc });

            let show = MenuItem::with_id(app, "show", "Show Ultra Instinct", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let mut tray = TrayIconBuilder::with_id("main")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip(APP_NAME)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.build(app)?;

            if !background {
                show_main_window(&handle);
            }
            tracing::info!("{APP_NAME} started");
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps downloads running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event
                && window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
        })
        .build(tauri::generate_context!())
        .expect("build Ultra Instinct");

    app.run(|app, event| {
        if let RunEvent::Exit = event
            && let Some(state) = app.try_state::<AppState>() {
                let mgr = state.mgr.clone();
                let db = state.db.clone();
                tauri::async_runtime::block_on(async move {
                    mgr.shutdown().await;
                    db.shutdown().await;
                });
            }
    });
}

#[cfg(test)]
mod tests {
    /// Regenerates `src/bindings/commands.ts`, so `cargo test --workspace` keeps the UI's types in sync.
    #[test]
    fn export_typescript_bindings() {
        super::specta_builder()
            .export(
                specta_typescript::Typescript::default().header("// @ts-nocheck\n// Generated by tauri-specta. Do not edit."),
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/bindings/commands.ts"),
            )
            .expect("export bindings");
    }
}
