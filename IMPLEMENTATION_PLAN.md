# Ultra Instinct — Master Implementation Plan (v2)

**Goal:** Build a zero-compromise, native Windows-first download and media accelerator combining **Plexo's multi-NIC aggregation, hedging, resilience, data caps, and BitTorrent engine** with **Prism's lightweight Tauri v2 + Rust footprint, SQLite queues/categories, HLS/`yt-dlp`/`ffmpeg` media pipeline, and deep Chromium browser integration**.

**Core Shipping Focus (v1):** **Windows 11 + Chromium MV3 + Multi-NIC HTTP/HTTPS + HLS + `yt-dlp`/`ffmpeg` + BitTorrent**. Secondary items (`FTP/FTPS`, `DASH`, `Site Grabber`, `Firefox`) are deferred cleanly to **Post-v1 (Phase 6)** so the core multi-adapter engine ships fast without compromising architecture.

---

## 1. Upfront Project Decisions & Identifiers

| Decision | Choice | Why |
| :--- | :--- | :--- |
| **App & Identifiers** | App: `Ultra Instinct` · Bundle: `dev.ultrainstinct.app` · Native Host: `dev.ultrainstinct.host` · URI: `ultrainstinct://` · Part file: `.uipart` | Locked before any Windows Registry or browser manifest work |
| **Desktop / Engine Stack** | Tauri v2 (`wry` / WebView2) + Rust (`tokio`, `socket2`, `hyper`, `rustls`, `axum`, `rusqlite`) + React/TypeScript (`pnpm`) | ~15 MB native footprint + strict Windows `IP_UNICAST_IF` & `FSCTL_SET_SPARSE` control |
| **IPC Contract** | `ui-ipc` crate using `ts-rs` (for `axum` / native-host JSON types) + `tauri-specta` (for Tauri commands/events) | Single source of truth generated in Phase 0 so Rust engine, UI, and extension never drift |
| **SQLite Pattern** | **Single dedicated writer task** (`tokio::sync::mpsc` -> `rusqlite` in `WAL` mode) | Download scheduler and socket tasks never block on disk DB writes |
| **License & Clean-Room Hygiene** | **Plexo** is **MIT** (`Copyright (c) 2026 Anmol Kapil`); **Prism** (`FortoGraphy/prism-download-manager`) ships minified JS without a `LICENSE` file in the installer | **Do not copy** Prism's minified code or SVG/icon assets. Build clean-room UI, icons, and extension (optionally adapting MIT-licensed Plexo MV3 patterns with attribution) |
| **Version Control** | `git init` in Phase 0 with `.gitignore` excluding `Reference/*.exe`, `target/`, `node_modules/`, `dist/` | Keep large reference binaries out of git history from commit #1 |

---

## 2. Workspace Layout

```text
Ultra Instinct/
├── Cargo.toml                      # Rust workspace manifest
├── package.json                    # pnpm workspace root (UI + extension + Playwright)
├── docs/
│   └── MULTI_NIC_TEST_CHECKLIST.md # Manual multi-adapter hardware test checklist
├── crates/
│   ├── ui-ipc/                     # Shared IPC types (ts-rs) + local axum HTTP server (127.0.0.1 + ipc.json)
│   ├── ui-core/                    # Core download, network, scheduler, storage & media engine
│   │   ├── examples/
│   │   │   ├── vertical_slice.rs   # Phase 0.5 CLI spike: 1 URL over 2 NICs -> sparse file + sanity mode
│   │   │   └── rqbit_spike.rs      # Week-1 spike: librqbit per-NIC socket binding validation
│   │   └── src/
│   │       ├── net/                # NetworkMonitor, socket2/IP_UNICAST_IF binding, Happy Eyeballs
│   │       ├── scheduler/          # Block planner, ConcurrencyController, DiskWatch, Hedger
│   │       ├── transfer/           # HTTP/HTTPS, HLS, yt-dlp/ffmpeg, BitTorrent, Mirrors
│   │       ├── disk/               # Sparse file writer (FSCTL_SET_SPARSE), block bitmap, SHA256/MD5
│   │       ├── policy/             # Queues, Categories, Schedules, Per-NIC Data Caps, Speed Limits
│   │       └── db/                 # Single-writer SQLite actor (WAL mode) + migrations
│   ├── ui-native-host/             # Native Messaging binary (dev.ultrainstinct.host) <-> axum IPC + auto-launch
│   └── ui-tauri/                   # Tauri v2 shell (tauri-specta commands, events, tray, single-instance)
├── src/                            # React + TypeScript desktop UI (generated types from ui-ipc/specta)
├── extension/                      # Clean-room Chromium MV3 extension (TypeScript + esbuild)
└── tests/                          # Rust CI chaos/origin tests + Playwright E2E suite
```

---

## 3. Core Technical Design

### 3.1 Multi-NIC Socket Binding & Routing (`ui-core/src/net`)
- **Interface Discovery & Identity (`NetworkMonitor`):** Uses Windows `GetAdaptersAddresses` (`windows-sys`) to enumerate active NICs. Adapters are uniquely identified by **`(if_index, MAC, friendly_name)`—never by IP or subnet**, since two tethers can share `192.168.42.x`. Filters out loopback and inactive/VPN interfaces unless enabled, detects shared subnet+gateway collisions (for UI warnings), and tracks hotplug, DHCP lease updates, and `WM_POWERBROADCAST` sleep/resume events.
- **Strict Per-Interface Binding (`RoutedConnector`):** Every TCP socket created via `socket2` applies **both**:
  1. `socket.bind(&local_addr)` (source IP), **and**
  2. `IP_UNICAST_IF` / `IPV6_UNICAST_IF` (`if_index`) before `connect()`, never relying on the OS routing table.
  - *Colliding-subnet fallback:* If Phase 0.5 testing reveals Windows still misroutes two adapters on the exact same subnet, fall back to a per-adapter route entry or explicit gateway binding on the socket.
- **Probe-Based Reachability:** Never trust Windows' NCSI "no internet" connectivity flag (which often misfires on USB tethers). Adapter reachability is determined strictly by actual download/connect probes; failed adapters are marked `unreachable` and periodically re-probed.
- **Sanity Mode (`--sanity` / diagnostics):** Built-in diagnostic test mode & local origin endpoint logging the exact **source IP** received per TCP connection so weak-host leaks are caught immediately.

### 3.2 Block Scheduler, Hedging & Sparse Disk (`ui-core/src/scheduler`, `disk`)
- **Pre-Commit Adapter Probe & IP-Lock Handling:** Before committing blocks to a secondary adapter, probe it with a small `Range` request. If an adapter receives repeated `401`/`403` responses, remove that adapter **only from that download** (keeping other adapters running and notifying the user), falling back to single-adapter mode for IP-locked links.
- **Range Splitting & Sparse I/O:** Range-capable files split into adaptive blocks written out-of-order via Windows `FSCTL_SET_SPARSE` (`DeviceIoControl`) + `FileExt::seek_write`, with block bitmaps pushed asynchronously to the single-writer SQLite task.
- **`ConcurrencyController` + Plateau Scaling + `DiskWatch`:** Enforces a per-adapter stream ceiling and **throughput-plateau scaling** (adds streams only while aggregate throughput keeps rising, stopping when it plateaus). Backs off on `429`/`503`/`Retry-After` responses and throttles on `DiskWatch` write lag.
- **Adapter Priority, Weights & Overflow Mode:** Supports per-adapter weights/priorities (e.g., Wi-Fi & Ethernet run freely while tethers take a smaller share) plus a **"Tether as overflow only"** mode so metered phones stay idle unless primary links cannot saturate the download.
- **`Hedger`:** Races slow/stalled blocks on faster idle NICs (`maxHedgesPerBlock = 2`) when projected ETA justifies connection startup cost.
- **Resilience:** `unreachable` adapters keep 1 periodic probe stream; sleep/wake drops pooled keep-alive sockets immediately.

### 3.3 Protocols, Media & BitTorrent (`ui-core/src/transfer`)
- **v1 Protocols:** HTTP/HTTPS (`hyper` + `rustls` + SOCKS5/HTTP proxy), multi-mirror URLs, MD5/SHA-256 verification.
- **HLS + `yt-dlp` + `ffmpeg`:** Native `m3u8-rs` playlist parsing dispatching segments through the **multi-NIC scheduler** + `ffmpeg` muxing; `yt-dlp -J` probing and hybrid download handoff.
- **BitTorrent (`librqbit` vs `libtorrent` FFI):** Decided via **Week-1 Spike** (`examples/rqbit_spike.rs`) testing whether `librqbit` cleanly accepts a custom per-NIC socket/dialer factory bound via `IP_UNICAST_IF`. If blocked, commit early to `libtorrent-rasterbar` FFI before Phase 5.

### 3.4 Browser Integration (`ui-native-host` + `extension/`)
- **Clean-Room Chromium MV3 Extension:**
  - Native Messaging (`dev.ultrainstinct.host`) <-> `axum` local HTTP IPC (`ipc.json`) with app auto-launch.
  - Download interception (`downloads.onDeterminingFilename`) with extension/MIME/min-size filters, excluded sites, configurable bypass key (`Alt`/`Shift`/`Ctrl`/`Meta`), and cookie/referer/incognito handoff.
  - Floating Shadow DOM `<video>` download pill (`content.ts`), `webRequest` HLS/MP4 stream sniffer, and batch `"All links"` / `"All images"` / `"All videos"` / `"Selection"` grabbers.

---

## 4. Phased Roadmap & Gates

### Phase 0: Git, Contracts & Tooling Bootstrap
1. Run `git init` and add `.gitignore` (excluding `Reference/*.exe`, `target/`, `node_modules/`, `dist/`).
2. Verify **Visual Studio 2022 C++ Build Tools** (`cl.exe` + Windows SDK) and `cargo build`.
3. Scaffold Cargo + `pnpm` workspace, lock identifiers (`dev.ultrainstinct.app`, `dev.ultrainstinct.host`), and define `ui-ipc` DTOs with `ts-rs` + `tauri-specta` type generation.
- **Exit Gate:** `cargo check` passes, TypeScript IPC bindings generate cleanly, and an empty Tauri v2 window + SQLite WAL writer task boots.

### Phase 0.5: Thin Vertical Slice + Week-1 `librqbit` Spike *(Before Full Phase 1)*
1. **Vertical Slice (`examples/vertical_slice.rs`):** No UI, no hedging, no SQLite. Downloads **1 range-supported URL over 2 real Windows adapters** (e.g., Wi-Fi + Ethernet/USB tether) into a `FSCTL_SET_SPARSE` file and verifies SHA-256.
2. **Same-Subnet & Sanity Check:** Test **two adapters sharing the same subnet** first; verify via `--sanity` that distinct source IPs/egress interfaces are observed per adapter (and validate per-adapter route/gateway fallback if Windows misroutes).
3. **BitTorrent Binding Spike (`examples/rqbit_spike.rs`):** Prototype per-adapter socket binding in `librqbit`; lock in `librqbit` vs `libtorrent` FFI decision now.
- **Exit Gate:** Real 2-NIC download (including same-subnet tether test) completes with verified hash + confirmed distinct egress, and BitTorrent engine choice is locked.

### Phase 1: Full Multi-NIC Scheduler & Resilience Engine
1. Add `NetworkMonitor` hotplug, DHCP lease-change recovery, and `WM_POWERBROADCAST` wake handling.
2. Add `ConcurrencyController`, `DiskWatch`, `Hedger`, and single-writer SQLite block-state persistence (`.uipart` resume).
3. **CI Chaos Suite:** Automated tests against simulated multi-IP origin servers (throttling, cut-after-N-bytes, `Retry-After`, stalled bodies, ETag mismatch).
- **Exit Gate:** Automated chaos suite passes in CI; manual 2- and 3-NIC hardware checklist passes.

### Phase 2: Desktop UI, Queues, Categories, Data Caps & Checksums
1. Build React/TS UI using generated `ui-ipc` types: download list with **live per-adapter speed, stream count, bytes contributed**, mid-download adapter toggles, and **shared subnet+gateway collision warnings**.
2. Implement named **Queues** (concurrency, per-queue speed limits, schedules), auto-**Categories**, **Per-NIC Data Caps** (daily/weekly/monthly), **adapter priority/weights**, **"Tether as overflow only"** mode, **Mirrors**, **SOCKS5/HTTP Proxy**, and MD5/SHA-256 verification.
- **Exit Gate:** Full queue/schedule/data-cap workflow persists across restarts; metered tether stops at cap (or stays idle in overflow mode) while Wi-Fi/Ethernet finish the transfer.

### Phase 3: Media Pipeline (`HLS` + `yt-dlp` + `ffmpeg`)
1. Implement native `m3u8-rs` HLS segment downloader routed through the multi-NIC scheduler + `ffmpeg` muxing.
2. Integrate `yt-dlp` probing (`Best quality` & format picker) with cookie/UA handoff and multi-NIC acceleration for direct streams.
- **Exit Gate:** HLS streams and `yt-dlp` videos download, mux cleanly, and accelerate across active NICs.

### Phase 4: Native Messaging & Clean-Room Chromium Extension
1. Implement `ui-native-host.exe` (`dev.ultrainstinct.host`) + Windows registry installer/repair UI in Tauri Settings.
2. Build clean-room Chromium MV3 extension (capture + bypass key, floating video pill, stream sniffer, popup + batch grabbers).
- **Exit Gate:** Browser downloads, right-click magnets/links, embedded video downloads, and batch grabs hand off seamlessly (including cold auto-launch).

### Phase 5: BitTorrent Engine & NSIS Packaging
1. Implement full BitTorrent/Magnet engine (using the engine locked in the Phase 0.5 spike) with selective file picking and per-NIC traffic tracking.
2. Build Windows NSIS installer bundling `ui-tauri.exe`, `ui-native-host.exe`, and Chromium extension assets, plus E2E Playwright verification + manual multi-NIC sign-off.
- **Exit Gate:** Production Windows installer passes automated CI suite and manual 3-NIC hardware checklist.

### Phase 6: Post-v1 Scope (Deferred Cleanly)
- **FTP / FTPS** (`PASV`/`EPSV` over `RoutedConnector`)
- **DASH (`dash-mpd-core`)** multi-NIC segment fetcher
- **Site Grabber** recursive crawler & project persistence
- **Firefox Extension** (`webRequest.onHeadersReceived` + FPI cookie handling)

---

## 5. Test Strategy
1. **CI Automated Suite (No real multi-NIC hardware required):**
   - Rust unit tests + simulated multi-IP local origin server (`chaos`, `hedge`, `retry`, `disk backpressure`, `resume/ETag`).
   - Playwright E2E tests driving the Tauri UI + mock origin.
2. **`--sanity` Source-IP Verification Mode:**
   - Diagnostic server/client mode asserting that each adapter slot binds and transmits from its expected local interface IP (catching weak-host routing regressions immediately).
3. **Manual Hardware Checklist (`docs/MULTI_NIC_TEST_CHECKLIST.md`):**
   - Real-world sign-off on `Wi-Fi + Ethernet`, `Wi-Fi + USB Tether`, and `Wi-Fi + Ethernet + USB Tether` (including same-subnet tethers, adapter unplug/replug mid-download, metered cap cutoff, overflow mode, and sleep/wake recovery).

---

## 6. Risk & Mitigation Matrix

| Risk | Mitigation |
| :--- | :--- |
| **Two tethers on the same subnet** (e.g., `192.168.42.x`) | Pin sockets with `IP_UNICAST_IF` (`if_index`) + `bind(local_ip)`; identify adapters by `(if_index, MAC, friendly_name)`, never IP/subnet. Test this first in Phase 0.5 (with per-adapter route/gateway fallback) and warn in UI when subnet+gateway collide. |
| **Servers rejecting a second IP** (IP-locked signed URLs) | Probe each adapter with a small `Range` request before committing blocks; on repeated `401`/`403`, evict that adapter from that download only, notify the user, and fall back to single-adapter mode. |
| **Per-account / per-connection throttling** | Enforce per-adapter stream ceilings + throughput-plateau scaling (stop adding streams when total throughput plateaus), and show live per-adapter speeds in the UI. |
| **Tether data limits & metering** | Per-adapter data caps (daily/weekly/monthly), adapter priority/weights, and a **"Tether as overflow only"** mode so metered phones only assist when primary NICs can't saturate the link. |
| **VPN with kill switch (e.g. McAfee/WireGuard)** | Found on the dev machine: the VPN's WFP filters reject any socket pinned to a physical adapter (`WSAEACCES`). Surfaced as a clear lane error; Settings → *Adapter routing* → **OS default route** keeps downloads working through the tunnel (no bonding while the VPN is on). |
| **Windows falsely flagging tether as "No Internet"** | Ignore Windows' NCSI connectivity flag; determine reachability solely via actual probe requests, marking failed adapters `unreachable` and keeping periodic probes active. |

---

## 7. Implementation Status (2026-12-21)

All phases are implemented. Installer: `target/release/bundle/nsis/Ultra Instinct_0.1.0_x64-setup.exe` (app, native host, Chromium + Firefox extension builds).

| Area | Status | Verified by |
| :--- | :--- | :--- |
| Bootstrap, IPC, SQLite (schema v3) | Done | App boots; `ipc.json`; WAL; migration tests |
| Multi-NIC HTTP engine | Done | 13 chaos tests (stall takeover, 403 eviction, 503 Retry-After, cut connections, resume, ETag change, no-range, checksum, data cap, overflow lane, speed limit, mirrors); real 10 MiB HTTPS hash-matches curl |
| Proxies (SOCKS5 / HTTP CONNECT) | Done | SOCKS5 tunnel test; tunnelled per adapter so bonding still works |
| Mirrors | Done | Streams spread across mirrors; dead mirror falls back to primary |
| FTP / FTPS | Done | 20 MB segmented over two adapters against an in-process FTP server; manager-level FTP test |
| HLS | Done | AES-128 + METHOD=NONE; real ffmpeg-encrypted stream → MP4 |
| DASH | Done | Template/timeline/list parsing tests; real ffmpeg DASH (video + audio) → MP4 over two adapters |
| yt-dlp / ffmpeg | Done | Live YouTube: native engine output byte-identical to yt-dlp |
| Queues, schedules, categories, caps, overflow | Done | 7 manager tests |
| BitTorrent (librqbit + vendored Windows binding) | Done | Seed/leech loopback incl. pinned-adapter list; engine rebuilds when adapters change |
| Site Grabber (+ saved projects) | Done | Crawl test (depth, host, exclude, types) |
| Browser: Chromium + Firefox, native host | Done | Native host E2E (frame → app → file on disk); both builds type-check |
| Desktop UI | Done | 11 Playwright tests against a mocked Tauri backend |
| Per-host connection limit (default 16, 0 = unlimited) | Done | Unit test; enforced in the scheduler worker across all adapters and downloads |
| Archive auto-extract (+ delete, passwords) | Done | Native `.zip` incl. AES passwords and zip-slip guard; `.7z`/`.rar`/`.tar.gz` via 7-Zip or Windows `tar` |
| Video extras (subtitles, SponsorBlock, embeds, template, browser cookies) | Done | Sidecar subtitles keep the native engine; embed/SponsorBlock use yt-dlp's downloader (single connection) |
| Sounds (complete, queue done, failed, added) | Done | Web Audio, no sound files; UI test counts oscillators |
| LAN Send (mDNS discovery, TLS 1.3 cert pinning, accept prompt / PIN) | Done | 7 loopback tests (5 MiB hash match, decline, wrong certificate refused, PIN lockout, oversize/replayed token rejected); real mDNS discovery test (opt-in) |

**Not built, by design:** LAN Send is Ultra Instinct to Ultra Instinct only (no Prism interop) and uses one connection per file (no multi-adapter split). Playlists, UI themes, languages, an antivirus hook and statistics are not done.

**Still needs a human:** the real multi-adapter run (`vertical_slice --sanity`) with the VPN kill switch off; loading the extension in a real browser; Firefox add-on signing for permanent install; code-signing the installer.
