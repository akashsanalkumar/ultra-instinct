// Service worker: download capture, media sniffer, context menus, native host RPC.

import {
  type AddDownload,
  type ExtMessage,
  type SniffedMedia,
  fileExt,
  getSettings,
  hostMatches,
  sendNative,
} from "./shared";
import { collect } from "./collect";

// ---------------------------------------------------------------------------
// Context for a URL: referer + cookies + UA, so the app's requests look like the browser's.
// ---------------------------------------------------------------------------

async function cookieHeader(url: string, storeId?: string): Promise<string | null> {
  try {
    const cookies = await chrome.cookies.getAll({ url, ...(storeId ? { storeId } : {}) });
    return cookies.length ? cookies.map((c) => `${c.name}=${c.value}`).join("; ") : null;
  } catch {
    return null;
  }
}

async function withContext(url: string, referer?: string | null, storeId?: string): Promise<AddDownload> {
  return {
    url,
    referer: referer ?? null,
    cookies: url.startsWith("http") ? await cookieHeader(url, storeId) : null,
    user_agent: navigator.userAgent,
  };
}

// ---------------------------------------------------------------------------
// Download capture
// ---------------------------------------------------------------------------

let bypassUntil = 0;
/** URLs we re-issued to the browser after the app was unreachable: don't capture again. */
const passThrough = new Set<string>();

async function shouldCapture(item: chrome.downloads.DownloadItem): Promise<boolean> {
  const s = await getSettings();
  const url = item.finalUrl || item.url;
  if (!s.capture || Date.now() < bypassUntil) return false;
  if (passThrough.delete(url)) return false;
  if (item.byExtensionId) return false; // started by an extension (incl. us)
  if (!/^https?:/i.test(url)) return false; // blob:, data:, file: stay in the browser
  if (hostMatches(url, s.excludedSites) || hostMatches(item.referrer || "", s.excludedSites)) return false;
  const name = item.filename || url;
  const ext = (name.includes(".") ? name.slice(name.lastIndexOf(".") + 1) : fileExt(url)).toLowerCase();
  if (!s.captureAll && !s.extensions.includes(ext)) return false;
  const size = item.fileSize > 0 ? item.fileSize : item.totalBytes;
  if (size > 0 && size < s.minSizeKB * 1024) return false;
  return true;
}

async function capture(item: chrome.downloads.DownloadItem): Promise<void> {
  const url = item.finalUrl || item.url;
  try {
    await chrome.downloads.cancel(item.id);
    await chrome.downloads.erase({ id: item.id });
  } catch {
    /* already gone */
  }
  const req = await withContext(url, item.referrer || null);
  const base = (item.filename || "").split(/[\\/]/).pop();
  if (base) req.file_name = base;
  const r = await sendNative({ type: "add_download", ...req });
  if (!r.ok) {
    // App unreachable: give the download back to the browser instead of losing it.
    passThrough.add(url);
    await chrome.downloads.download({ url });
    notify("Download not captured", r.message ?? "Ultra Instinct is not running.");
  }
}

if (chrome.downloads.onDeterminingFilename) {
  // Chromium: decide before the file name is chosen (no partial file is written).
  chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
    void shouldCapture(item).then((yes) => {
      if (yes) void capture(item);
      else suggest();
    });
    return true; // we answer asynchronously
  });
} else {
  // Firefox: no onDeterminingFilename; cancel right after the download is created.
  chrome.downloads.onCreated.addListener((item) => {
    void shouldCapture(item).then((yes) => {
      if (yes) void capture(item);
    });
  });
}

function notify(title: string, message: string) {
  // Badge-based feedback (notifications permission not requested on purpose).
  void chrome.action.setBadgeBackgroundColor({ color: "#d9534f" });
  void chrome.action.setBadgeText({ text: "!" });
  void chrome.action.setTitle({ title: `${title}: ${message}` });
  setTimeout(() => void refreshBadge(), 6000);
}

// ---------------------------------------------------------------------------
// Media sniffer (HLS playlists + progressive audio/video), per tab
// ---------------------------------------------------------------------------

const media = new Map<number, SniffedMedia[]>();
const MAX_PER_TAB = 40;

function classify(url: string, contentType: string): SniffedMedia["kind"] | null {
  const ct = contentType.toLowerCase();
  const ext = fileExt(url);
  if (ct.includes("mpegurl") || ext === "m3u8") return "hls";
  // Skip individual stream segments.
  if (["ts", "m4s", "m4v", "m4a", "aac"].includes(ext) && /seg|chunk|frag|\d{3,}\./i.test(url)) return null;
  if (ct.startsWith("video/") || ["mp4", "webm", "mkv", "mov"].includes(ext)) return "video";
  if (ct.startsWith("audio/") || ["mp3", "flac", "ogg", "opus", "wav"].includes(ext)) return "audio";
  return null;
}

async function loadMedia() {
  const s = await chrome.storage.session.get("media");
  for (const [k, v] of Object.entries((s.media ?? {}) as Record<string, SniffedMedia[]>)) media.set(Number(k), v);
}
const ready = loadMedia();

function persistMedia() {
  void chrome.storage.session.set({ media: Object.fromEntries(media) });
}

async function refreshBadge(tabId?: number) {
  const tabs = tabId != null ? [{ id: tabId }] : await chrome.tabs.query({ active: true });
  await chrome.action.setTitle({ title: "Ultra Instinct" });
  for (const t of tabs) {
    if (t.id == null) continue;
    const n = media.get(t.id)?.length ?? 0;
    await chrome.action.setBadgeBackgroundColor({ color: "#4f6ef7", tabId: t.id });
    await chrome.action.setBadgeText({ text: n ? String(n) : "", tabId: t.id });
  }
}

chrome.webRequest.onHeadersReceived.addListener(
  (d): undefined => {
    if (d.tabId < 0 || d.statusCode >= 400) return;
    const header = (n: string) => d.responseHeaders?.find((h) => h.name.toLowerCase() === n)?.value ?? "";
    const ct = header("content-type");
    const kind = classify(d.url, ct);
    if (!kind) return;
    const len = Number(header("content-length")) || null;
    if (kind !== "hls" && len != null && len < 300 * 1024) return; // ignore tiny clips/thumbnails
    void ready.then(async () => {
      const list = media.get(d.tabId) ?? [];
      if (list.some((m) => m.url === d.url)) return;
      const tab = await chrome.tabs.get(d.tabId).catch(() => null);
      list.unshift({ url: d.url, kind, contentType: ct, size: len, pageUrl: tab?.url ?? "", seenAt: Date.now() });
      media.set(d.tabId, list.slice(0, MAX_PER_TAB));
      persistMedia();
      void refreshBadge(d.tabId);
    });
  },
  { urls: ["<all_urls>"], types: ["media", "xmlhttprequest", "other", "object"] },
  ["responseHeaders"],
);

chrome.tabs.onRemoved.addListener((tabId) => {
  media.delete(tabId);
  persistMedia();
});
chrome.tabs.onUpdated.addListener((tabId, info) => {
  if (info.status === "loading" && info.url) {
    media.delete(tabId); // navigated: old page's media is gone
    persistMedia();
    void refreshBadge(tabId);
  }
});
chrome.tabs.onActivated.addListener(({ tabId }) => void refreshBadge(tabId));

// ---------------------------------------------------------------------------
// Context menus
// ---------------------------------------------------------------------------

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: "ui-link", title: "Download link with Ultra Instinct", contexts: ["link"] });
    chrome.contextMenus.create({ id: "ui-media", title: "Download this media with Ultra Instinct", contexts: ["image", "video", "audio"] });
    chrome.contextMenus.create({ id: "ui-page-video", title: "Download video on this page…", contexts: ["page", "video"] });
    chrome.contextMenus.create({ id: "ui-selection", title: "Download links in selection", contexts: ["selection"] });
  });
});

async function sendBatch(urls: string[], pageUrl: string) {
  const items: AddDownload[] = [];
  const cookieCache = new Map<string, string | null>();
  for (const url of urls) {
    let origin = "";
    try {
      origin = new URL(url).origin;
    } catch {
      /* magnet */
    }
    if (origin && !cookieCache.has(origin)) cookieCache.set(origin, await cookieHeader(url));
    items.push({ url, referer: pageUrl, cookies: origin ? cookieCache.get(origin) : null, user_agent: navigator.userAgent });
  }
  return sendNative({ type: "add_batch", items });
}

async function videoBest(pageUrl: string) {
  return sendNative({ type: "add_download", ...(await withContext(pageUrl, pageUrl)), kind: "video", format: "best" });
}

async function videoChoose(pageUrl: string) {
  const ctx = await withContext(pageUrl, pageUrl);
  return sendNative({ type: "probe_video", url: pageUrl, referer: ctx.referer, cookies: ctx.cookies, user_agent: ctx.user_agent });
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const page = info.pageUrl ?? tab?.url ?? "";
  switch (info.menuItemId) {
    case "ui-link":
      if (info.linkUrl) await sendNative({ type: "add_download", ...(await withContext(info.linkUrl, page)) });
      break;
    case "ui-media": {
      const src = info.srcUrl ?? "";
      // blob:/MSE players can't be fetched directly: let yt-dlp resolve the page.
      if (/^https?:/.test(src)) await sendNative({ type: "add_download", ...(await withContext(src, page)) });
      else await videoChoose(page);
      break;
    }
    case "ui-page-video":
      await videoChoose(page);
      break;
    case "ui-selection":
      if (tab?.id != null) {
        const urls = await collect(tab.id, "selection");
        if (urls.length) await sendBatch(urls, page);
      }
      break;
  }
});

// ---------------------------------------------------------------------------
// Messages from popup / content script
// ---------------------------------------------------------------------------

chrome.runtime.onMessage.addListener((msg: ExtMessage, sender, reply) => {
  (async () => {
    switch (msg.type) {
      case "bypass":
        bypassUntil = Date.now() + 2500;
        return { ok: true };
      case "get-media": {
        await ready;
        const tabId = msg.tabId ?? sender.tab?.id;
        return tabId != null ? (media.get(tabId) ?? []) : [];
      }
      case "send": {
        const ctx = await withContext(msg.item.url, msg.item.referer);
        return sendNative({ type: "add_download", ...ctx, ...msg.item, cookies: msg.item.cookies ?? ctx.cookies });
      }
      case "send-batch":
        return sendBatch(
          msg.items.map((i) => i.url),
          msg.pageUrl,
        );
      case "video-best":
        return videoBest(msg.pageUrl);
      case "video-choose":
        return videoChoose(msg.pageUrl);
      case "status":
        return sendNative({ type: "status" });
    }
  })().then(reply);
  return true;
});
