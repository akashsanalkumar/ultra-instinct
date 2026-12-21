// Shared types + helpers for the Ultra Instinct extension.

export const HOST = "dev.ultrainstinct.host";

export type BypassKey = "Alt" | "Shift" | "Ctrl" | "Meta" | "None";

export interface Settings {
  /** Intercept browser downloads. */
  capture: boolean;
  /** Capture every download regardless of extension. */
  captureAll: boolean;
  extensions: string[];
  /** Skip downloads smaller than this (when the size is known). */
  minSizeKB: number;
  /** Host names (suffix match) never captured. */
  excludedSites: string[];
  /** Hold this key while clicking to let the browser download normally. */
  bypassKey: BypassKey;
  /** Show the floating download pill on videos. */
  videoPill: boolean;
}

export const DEFAULTS: Settings = {
  capture: true,
  captureAll: false,
  extensions: (
    "zip rar 7z gz tgz bz2 xz tar zst iso img exe msi msix apk dmg pkg deb rpm appimage " +
    "pdf epub mp4 mkv avi mov webm flv wmv m4v mp3 flac wav aac m4a ogg opus torrent"
  ).split(" "),
  minSizeKB: 0,
  excludedSites: [],
  bypassKey: "Alt",
  videoPill: true,
};

export async function getSettings(): Promise<Settings> {
  const stored = await chrome.storage.sync.get("settings");
  return { ...DEFAULTS, ...(stored.settings ?? {}) };
}

export async function saveSettings(s: Settings): Promise<void> {
  await chrome.storage.sync.set({ settings: s });
}

/** Mirrors ui_ipc::AddDownloadRequest (snake_case). */
export interface AddDownload {
  url: string;
  file_name?: string | null;
  referer?: string | null;
  cookies?: string | null;
  user_agent?: string | null;
  kind?: "http" | "hls" | "video" | "torrent" | null;
  format?: string | null;
}

export type HostRequest =
  | { type: "ping" }
  | { type: "status" }
  | ({ type: "add_download" } & AddDownload)
  | { type: "add_batch"; items: AddDownload[] }
  | { type: "probe_video"; url: string; referer?: string | null; cookies?: string | null; user_agent?: string | null }
  | { type: "show" };

export interface HostResponse {
  ok: boolean;
  protocol: number;
  app_version: string;
  message: string | null;
  download_id: string | null;
}

export async function sendNative(msg: HostRequest): Promise<HostResponse> {
  try {
    return (await chrome.runtime.sendNativeMessage(HOST, msg)) as HostResponse;
  } catch (e) {
    return {
      ok: false,
      protocol: 0,
      app_version: "",
      message: `Ultra Instinct is not reachable (${String(e)}). Open the app → Settings → Browser integration → Install.`,
      download_id: null,
    };
  }
}

/** A media request seen on a tab. */
export interface SniffedMedia {
  url: string;
  kind: "hls" | "video" | "audio";
  contentType: string;
  size: number | null;
  pageUrl: string;
  seenAt: number;
}

export type ExtMessage =
  | { type: "bypass" }
  | { type: "get-media"; tabId?: number }
  | { type: "send"; item: AddDownload }
  | { type: "send-batch"; items: AddDownload[]; pageUrl: string }
  | { type: "video-best"; pageUrl: string }
  | { type: "video-choose"; pageUrl: string }
  | { type: "status" };

export function fileExt(url: string): string {
  try {
    const path = new URL(url).pathname;
    const name = path.slice(path.lastIndexOf("/") + 1);
    const dot = name.lastIndexOf(".");
    return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
  } catch {
    return "";
  }
}

export function hostMatches(url: string, sites: string[]): boolean {
  try {
    const h = new URL(url).hostname.toLowerCase();
    return sites.some((s) => {
      const site = s.trim().toLowerCase();
      return site !== "" && (h === site || h.endsWith("." + site));
    });
  } catch {
    return false;
  }
}

export function formatBytes(n: number | null | undefined): string {
  if (n == null || n < 0) return "";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < u.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(v >= 10 || i === 0 ? 0 : 1)} ${u[i]}`;
}
