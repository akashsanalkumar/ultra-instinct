//! Native Messaging registration for Chromium browsers (per user, no admin).
//!
//! Writes `%LOCALAPPDATA%\Ultra Instinct\dev.ultrainstinct.host.json` and points
//! each browser's `HKCU\...\NativeMessagingHosts\dev.ultrainstinct.host` at it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ui_ipc::ids::NATIVE_HOST_ID;

/// Stable extension ID, derived from the public key in `extension/manifest.json`.
pub const EXTENSION_ID: &str = include_str!("../../../extension/extension-id.txt");

/// Firefox extension ID (`browser_specific_settings.gecko.id` in the Firefox manifest).
pub const FIREFOX_EXTENSION_ID: &str = "ultrainstinct@ultrainstinct.dev";
const FIREFOX_KEY: &str = r"Software\Mozilla\NativeMessagingHosts";

/// (display name, registry path under HKCU). Opera reads Chrome's key.
pub const BROWSERS: &[(&str, &str)] = &[
    ("Google Chrome / Opera", r"Software\Google\Chrome\NativeMessagingHosts"),
    ("Microsoft Edge", r"Software\Microsoft\Edge\NativeMessagingHosts"),
    ("Brave", r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts"),
    ("Vivaldi", r"Software\Vivaldi\NativeMessagingHosts"),
    ("Chromium", r"Software\Chromium\NativeMessagingHosts"),
];

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct BrowserStatus {
    pub browser: String,
    pub registered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct IntegrationStatus {
    pub host_path: Option<String>,
    pub manifest_path: String,
    pub extension_id: String,
    pub browsers: Vec<BrowserStatus>,
}

fn manifest_path() -> PathBuf {
    ui_ipc::app_data_dir().join(format!("{NATIVE_HOST_ID}.json"))
}

/// Firefox needs `allowed_extensions` instead of `allowed_origins`, so it gets its own manifest.
fn firefox_manifest_path() -> PathBuf {
    ui_ipc::app_data_dir().join(format!("{NATIVE_HOST_ID}.firefox.json"))
}

/// The host exe ships next to the app exe (installer) / in the same target dir (dev).
pub fn host_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let p = dir.join("ui-native-host.exe");
    p.is_file().then_some(p)
}

pub fn status() -> IntegrationStatus {
    let manifest = manifest_path();
    let mut browsers: Vec<BrowserStatus> = BROWSERS
        .iter()
        .map(|(name, key)| BrowserStatus { browser: name.to_string(), registered: registered_at(key, &manifest) })
        .collect();
    browsers.push(BrowserStatus { browser: "Mozilla Firefox".into(), registered: registered_at(FIREFOX_KEY, &firefox_manifest_path()) });
    IntegrationStatus {
        host_path: host_exe().map(|p| p.display().to_string()),
        manifest_path: manifest.display().to_string(),
        extension_id: EXTENSION_ID.trim().to_string(),
        browsers,
    }
}

#[cfg(windows)]
fn registered_at(key: &str, manifest: &std::path::Path) -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(format!(r"{key}\{NATIVE_HOST_ID}"))
        .and_then(|k| k.get_value::<String, _>(""))
        .is_ok_and(|v| std::path::Path::new(&v) == manifest && manifest.is_file())
}

#[cfg(not(windows))]
fn registered_at(_key: &str, _manifest: &std::path::Path) -> bool {
    false
}

/// Write the host manifest and register it with every supported browser.
pub fn install() -> anyhow::Result<IntegrationStatus> {
    let host = host_exe().ok_or_else(|| anyhow::anyhow!("ui-native-host.exe not found next to the app"))?;
    let manifest = manifest_path();
    std::fs::create_dir_all(manifest.parent().unwrap())?;
    let json = serde_json::json!({
        "name": NATIVE_HOST_ID,
        "description": "Ultra Instinct download manager bridge",
        "path": host,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{}/", EXTENSION_ID.trim())],
    });
    std::fs::write(&manifest, serde_json::to_vec_pretty(&json)?)?;
    let ff = firefox_manifest_path();
    let ff_json = serde_json::json!({
        "name": NATIVE_HOST_ID,
        "description": "Ultra Instinct download manager bridge",
        "path": host,
        "type": "stdio",
        "allowed_extensions": [FIREFOX_EXTENSION_ID],
    });
    std::fs::write(&ff, serde_json::to_vec_pretty(&ff_json)?)?;
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for (_, key) in BROWSERS {
            let (k, _) = hkcu.create_subkey(format!(r"{key}\{NATIVE_HOST_ID}"))?;
            k.set_value("", &manifest.display().to_string())?;
        }
        let (k, _) = hkcu.create_subkey(format!(r"{FIREFOX_KEY}\{NATIVE_HOST_ID}"))?;
        k.set_value("", &ff.display().to_string())?;
    }
    Ok(status())
}

pub fn uninstall() -> anyhow::Result<IntegrationStatus> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for (_, key) in BROWSERS {
            let _ = hkcu.delete_subkey_all(format!(r"{key}\{NATIVE_HOST_ID}"));
        }
        let _ = hkcu.delete_subkey_all(format!(r"{FIREFOX_KEY}\{NATIVE_HOST_ID}"));
    }
    let _ = std::fs::remove_file(manifest_path());
    let _ = std::fs::remove_file(firefox_manifest_path());
    Ok(status())
}
