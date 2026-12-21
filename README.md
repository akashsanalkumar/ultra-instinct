# Ultra Instinct

A Windows 11 download and media accelerator. It bonds several network adapters (Wi-Fi, Ethernet, USB tethering) so a single download can use all of them at once, and it handles HLS and DASH video, FTP, BitTorrent and yt-dlp sites.

It is built with Tauri v2, a Rust core and a React UI. A browser extension sends downloads to the app.

## Features

- **Multi-adapter bonding.** Each adapter is bound to its own socket with `IP_UNICAST_IF`, so traffic leaves through that adapter. Work is split into blocks, and idle adapters take over the largest unfinished block.
- **Routing modes.** `auto`, `multi` (bond every adapter) or `system` (use the OS default route). Use `system` when a VPN kill switch blocks pinned sockets.
- **Resume.** Partial data is kept in `<file>.uipart` with state in `<file>.uipart.json`.
- **Protocols.** HTTP/HTTPS, HLS (including AES-128), DASH (SegmentTemplate, SegmentList and SegmentBase; DRM and live streams are refused), FTP and FTPS, BitTorrent, and video sites via yt-dlp.
- **Mirrors and proxies.** Extra URLs for the same file, and SOCKS5 or HTTP CONNECT proxies. Each adapter connects through the proxy separately.
- **Site grabber.** Crawls a site with depth and file-type filters, then queues the files you select.
- **Queues, categories and caps.** Scheduled queues, data caps per adapter by day, week or month, and a global speed limit.
- **Per-host connection limit.** Caps total connections to one server across all adapters (default 16), so bonding can't get you banned.
- **Archive extraction.** Extracts finished archives next to them, with saved passwords for protected `.zip` files.
- **Video options.** Subtitles, SponsorBlock, embedded thumbnail/metadata/chapters, a file name template, and cookies from your browser.
- **Sounds.** Optional sounds when a download or a whole queue finishes, fails, or is added.
- **LAN Send.** Send files to another PC running Ultra Instinct on the same network. Files are encrypted, the receiver must accept (or you share a PIN), and receiving is off until you turn it on.
- **Browser bridge.** A native messaging host and an extension for Chrome, Edge, Brave, Vivaldi, Chromium and Firefox.

## Requirements

- Windows 10 or 11, x64
- Rust 1.95 or newer
- Node.js 20 or newer and pnpm
- `ffmpeg` and `yt-dlp` on `PATH` (optional, needed for HLS and video sites)

## Install (prebuilt)

Run `Ultra Instinct_0.1.0_x64-setup.exe`. It installs for the current user only and does not need administrator rights. Windows SmartScreen may warn because the installer is not code-signed.

After installing, open **Settings → Browser integration → Install** to register the native messaging host for your browsers. Then load the extension:

- **Chrome, Edge or Brave:** open `chrome://extensions`, turn on Developer mode, choose **Load unpacked**, and select the `extension\chromium` folder in the install directory.
- **Firefox:** open `about:debugging`, choose **Load Temporary Add-on**, and select the Firefox extension. Firefox removes temporary add-ons when it restarts.

## Build from source

```powershell
pnpm install
pnpm tauri build
```

The installer is written to `target\release\bundle\nsis\`. For development, run `pnpm tauri dev`.

## Project layout

| Path | Purpose |
| --- | --- |
| `crates/ui-core` | Download engine: network, scheduler, transfers, disk writer, database, manager |
| `crates/ui-ipc` | Shared types and the local HTTP API used by the native host |
| `crates/ui-tauri` | Tauri app: commands, tray, browser registration, torrent backend |
| `crates/ui-native-host` | Native messaging host that relays browser requests to the app |
| `crates/ui-torrent` | BitTorrent engine built on librqbit |
| `vendor/librqbit-dualstack-sockets` | Vendored copy with Windows device binding for torrents |
| `extension/` | Chromium and Firefox extension |
| `src/` | React UI |
| `e2e/` | Playwright tests for the UI |
| `IMPLEMENTATION_PLAN.md` | Design notes and status |

## Tests

```powershell
cargo test --workspace          # Rust tests, including real FFmpeg HLS/DASH and FTP runs
pnpm typecheck                  # TypeScript check for the UI and the extension
pnpm test:e2e                   # UI tests against a mocked Tauri backend
```

The live yt-dlp test is ignored by default. Run it with `cargo test -p ui-core --test ytdlp_live -- --ignored`.

To check bonding on real hardware, disconnect any VPN and run:

```powershell
cargo run -p ui-core --release --example vertical_slice -- --sanity
```

Each connected adapter should report a different public IP.

## LAN Send

Open **Send** in the sidebar. On the receiving PC, turn on **Receive files from other devices**; Windows may ask you to allow Ultra Instinct on private networks. The sending PC then lists it under **Nearby devices**; pick files and send. The receiver sees a prompt with the sender's name and the file. A sender who types the receiver's PIN is accepted without a prompt, but only three wrong PINs are allowed per address before the PIN stops working for it.

Both screens show a short code (for example `AB12-CD34`); compare them to be sure you are talking to the right device. If discovery doesn't find a device (some Wi-Fi networks block it), add it by `ip:port`.

LAN Send only works between two Ultra Instinct installs, and a file goes over one connection.

## Known limitations

- Bonding does not work through a VPN kill switch. Use **system** routing while a VPN is on.
- The installer is not code-signed.
- Firefox needs Mozilla to sign the add-on for a permanent install.
- DRM-protected and live DASH streams are not supported.
- The per-host limit applies to multi-part HTTP downloads, not to HLS, FTP or torrents.
- Video options marked yt-dlp (embedding, SponsorBlock, file name template) make yt-dlp download the video itself, using one connection.
- Archive extraction of `.7z`, `.rar` and `.tar.gz` needs 7-Zip or Windows' built-in `tar`; passwords only work for `.zip` and 7-Zip.

## License

See [LICENSE](LICENSE).
