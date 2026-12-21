// Popup: connection health, capture toggle, detected media, batch grabbers.

import { type ExtMessage, type HostResponse, type SniffedMedia, fileExt, formatBytes, getSettings, saveSettings } from "./shared";
import { collect } from "./collect";

const $ = <T extends HTMLElement>(sel: string) => document.querySelector<T>(sel)!;
const send = (m: ExtMessage) => chrome.runtime.sendMessage(m);

async function init() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const settings = await getSettings();

  // Health chip.
  const chip = $("#health");
  const st = (await send({ type: "status" })) as HostResponse;
  chip.textContent = st.ok ? `Connected · v${st.app_version}` : "App not running";
  chip.className = `chip ${st.ok ? "ok" : "bad"}`;
  chip.title = st.message ?? "";

  // Capture toggle.
  const toggle = $<HTMLInputElement>("#capture");
  toggle.checked = settings.capture;
  toggle.addEventListener("change", () => void saveSettings({ ...settings, capture: toggle.checked }));

  // Detected media.
  const list = $("#media");
  const items = ((await send({ type: "get-media", tabId: tab?.id })) as SniffedMedia[]) ?? [];
  list.replaceChildren();
  if (!items.length) list.innerHTML = `<p class="muted">No media detected on this tab yet. Play the video first.</p>`;
  for (const m of items) {
    const row = document.createElement("div");
    row.className = "row";
    const name = new URL(m.url).pathname.split("/").pop() || m.url;
    row.innerHTML = `<span class="tag">${m.kind.toUpperCase()}</span><span class="name" title="${m.url}"></span><span class="muted">${formatBytes(m.size)}</span>`;
    row.querySelector(".name")!.textContent = name;
    const btn = document.createElement("button");
    btn.textContent = "Download";
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      const r = (await send({ type: "send", item: { url: m.url, referer: m.pageUrl, kind: m.kind === "hls" ? "hls" : null } })) as HostResponse;
      btn.textContent = r.ok ? "Sent" : "Failed";
    });
    row.appendChild(btn);
    list.appendChild(row);
  }

  // Page video via yt-dlp.
  $("#video-best").addEventListener("click", () => tab?.url && void send({ type: "video-best", pageUrl: tab.url }).then(() => window.close()));
  $("#video-choose").addEventListener("click", () => tab?.url && void send({ type: "video-choose", pageUrl: tab.url }).then(() => window.close()));

  // Batch grabbers: collect, let the user tick, then send.
  for (const kind of ["links", "images", "videos", "selection"] as const) {
    $(`#grab-${kind}`).addEventListener("click", async () => {
      if (tab?.id == null) return;
      const urls = await collect(tab.id, kind);
      showBatch(urls, tab.url ?? "", kind);
    });
  }
}

function showBatch(urls: string[], pageUrl: string, kind: string) {
  const box = $("#batch");
  box.hidden = false;
  const list = $("#batch-list");
  list.replaceChildren();
  // Pre-select links that look like files (or everything for images/videos).
  for (const u of urls) {
    const row = document.createElement("label");
    row.className = "row";
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.value = u;
    cb.checked = kind !== "links" || fileExt(u) !== "" || u.startsWith("magnet:");
    const span = document.createElement("span");
    span.className = "name";
    span.textContent = u;
    span.title = u;
    row.append(cb, span);
    list.appendChild(row);
  }
  const count = () => list.querySelectorAll<HTMLInputElement>("input:checked").length;
  const btn = $<HTMLButtonElement>("#batch-send");
  const update = () => (btn.textContent = `Send ${count()} of ${urls.length} to Ultra Instinct`);
  list.addEventListener("change", update);
  update();
  btn.onclick = async () => {
    const chosen = Array.from(list.querySelectorAll<HTMLInputElement>("input:checked")).map((c) => ({ url: c.value }));
    if (!chosen.length) return;
    btn.disabled = true;
    const r = (await send({ type: "send-batch", items: chosen, pageUrl })) as HostResponse;
    btn.textContent = r.ok ? `Sent ${chosen.length}` : (r.message ?? "Failed");
  };
}

void init();
