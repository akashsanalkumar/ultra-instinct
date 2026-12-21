// In-page mock of the Tauri IPC bridge (window.__TAURI_INTERNALS__), installed before the app loads.
// Records every invoke in window.__calls so tests can assert on them.
export function installMock() {
  const w = window as any;
  const calls: { cmd: string; args: any }[] = [];
  w.__calls = calls;
  const listeners: Record<string, number[]> = {};
  let nextId = 1;
  const download = (over: any = {}) => ({
    id: "d1", kind: "http", url: "https://example.com/big.iso", file_name: "big.iso", save_dir: "C:\\Downloads\\Compressed",
    total_bytes: 1_000_000_000, downloaded_bytes: 400_000_000, status: "downloading", speed_bps: 25_000_000, eta_secs: 24,
    error: null, queue_id: "main", category: "Compressed", created_at: 1_765_000_000,
    lanes: [
      { label: "Wi-Fi", if_index: 6, state: "active", streams: 4, bytes: 250_000_000, speed_bps: 15_000_000, error: null },
      { label: "Ethernet", if_index: 9, state: "active", streams: 4, bytes: 150_000_000, speed_bps: 10_000_000, error: null },
    ],
    ...over,
  });
  const state: any = {
    downloads: [download(), download({ id: "d2", file_name: "done.zip", status: "completed", downloaded_bytes: 1_000_000_000, speed_bps: 0, lanes: [] })],
    queues: [{ id: "main", name: "Main", max_concurrent: 3, speed_limit_bps: 0, schedule: { enabled: false, start_minute: 0, end_minute: 0, days: [] } }],
  };
  state.extra = {
    per_host_limit: 16,
    archives: { auto_extract: false, delete_after: false, passwords: [] },
    video: {
      write_subtitles: false, auto_subtitles: false, subtitle_langs: "en.*", subtitle_format: "srt", embed_subtitles: false,
      sponsorblock: "off", embed_thumbnail: false, embed_metadata: false, embed_chapters: false,
      file_template: "%(title)s.%(ext)s", cookies_from_browser: "",
    },
    sounds: { enabled: true, on_complete: true, on_failed: true, on_queue_done: true, on_added: false, volume: 60 },
    send: { enabled: false, alias: "My PC", pin: "", folder: "" },
  };
  const FP = "ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";
  const handlers: Record<string, (a: any) => any> = {
    get_extra_settings: () => state.extra,
    save_extra_settings: (a) => (state.extra = a.settings),
    send_status: () => ({ listening: state.extra.send.enabled, port: 53333, fingerprint: FP, addresses: ["192.168.1.5:53333"] }),
    send_scan: () => null,
    send_devices: () => [{ id: "dev1", alias: "Living room PC", address: "192.168.1.20:53333", fingerprint: "0f9e8d7c" + FP.slice(8) }],
    send_add_device: () => ({ id: "dev2", alias: "Laptop", address: "192.168.1.30:53333", fingerprint: FP }),
    send_transfers: () => [],
    send_pending_offers: () => [],
    send_respond: () => null,
    send_files: (a) => [a.paths.length, null],
    send_cancel: () => null,
    send_clear_finished: () => null,
    send_show_file: () => null,
    "plugin:dialog|open": () => ["C:\\Users\\me\\a.zip", "C:\\Users\\me\\b.txt"],
    list_downloads: () => state.downloads,
    list_queues: () => state.queues,
    add_download: (a) => {
      const d = download({ id: "new", url: a.request.url, file_name: a.request.url.split("/").pop(), status: "queued", lanes: [] });
      state.downloads.push(d);
      return d;
    },
    add_batch: (a) => [a.requests.length, null],
    set_lane_enabled: () => null,
    pause_download: () => null,
    list_adapters: () => [
      {
        info: { if_index: 6, mac: "AA-BB", friendly_name: "Wi-Fi", description: "Intel", kind: "wifi", ipv4: ["192.168.1.5"], ipv6: [], has_gateway: true, link_speed_bps: 1_200_000_000 },
        settings: { mac: "AA-BB", enabled: true, streams: 4, overflow_only: false, cap_bytes: null, cap_period: "monthly" },
        used_bytes: 5_000_000_000, warning: null,
      },
      {
        info: { if_index: 12, mac: "CC-DD", friendly_name: "Phone", description: "Remote NDIS", kind: "usb_tether", ipv4: ["192.168.42.10"], ipv6: [], has_gateway: true, link_speed_bps: 400_000_000 },
        settings: { mac: "CC-DD", enabled: true, streams: 2, overflow_only: true, cap_bytes: 10 * 1024 ** 3, cap_period: "monthly" },
        used_bytes: 9 * 1024 ** 3, warning: "Shares subnet 192.168.42.x with Phone 2",
      },
    ],
    save_adapter_settings: () => null,
    get_settings: () => ({ routing_mode: "auto", default_dir: "C:\\Downloads", proxy: "" }),
    save_settings: () => null,
    tools_status: () => ({ ytdlp: "C:\\tools\\yt-dlp.exe", ffmpeg: null }),
    browser_integration_status: () => ({ host_path: "C:\\app\\ui-native-host.exe", manifest_path: "x", extension_id: "abc", browsers: [{ browser: "Google Chrome / Opera", registered: true }] }),
    extension_folder: () => "C:\\app\\extension",
    list_categories: () => [],
    list_grab_projects: () => [],
    grab_site: () => ({
      pages_crawled: 3,
      errors: [],
      files: [
        { url: "https://example.com/a.zip", ext: "zip", found_on: "https://example.com/", depth: 0 },
        { url: "https://example.com/docs/b.pdf", ext: "pdf", found_on: "https://example.com/docs/", depth: 1 },
      ],
    }),
    "plugin:event|listen": (a) => {
      (listeners[a.event] ??= []).push(a.handler);
      return nextId++;
    },
    "plugin:event|unlisten": () => null,
  };
  w.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { windowLabel: "main", label: "main" } },
    transformCallback: (cb: any) => {
      const id = nextId++;
      w[`_${id}`] = cb;
      return id;
    },
    invoke: async (cmd: string, args: any) => {
      calls.push({ cmd, args });
      const h = handlers[cmd];
      if (!h) throw `mock: unhandled command ${cmd}`;
      return h(args ?? {});
    },
  };
  // Let tests push backend events: window.__emit("download-changed", payload)
  w.__emit = (event: string, payload: any) => {
    for (const id of listeners[event] ?? []) w[`_${id}`]?.({ event, id: 0, payload });
  };
}
