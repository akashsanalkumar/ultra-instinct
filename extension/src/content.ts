// Content script: bypass-key tracking + floating "Download" pill on videos (Shadow DOM).

import { type ExtMessage, type SniffedMedia, formatBytes, getSettings } from "./shared";

const send = (m: ExtMessage) => chrome.runtime.sendMessage(m);

// ---------------------------------------------------------------- bypass key

void getSettings().then((s) => {
  const held = (e: MouseEvent | KeyboardEvent) =>
    (s.bypassKey === "Alt" && e.altKey) ||
    (s.bypassKey === "Shift" && e.shiftKey) ||
    (s.bypassKey === "Ctrl" && e.ctrlKey) ||
    (s.bypassKey === "Meta" && e.metaKey);
  if (s.bypassKey === "None") return;
  // A click with the key held: the next browser download is not captured.
  document.addEventListener("mousedown", (e) => held(e) && void send({ type: "bypass" }), true);
  document.addEventListener("keydown", (e) => held(e) && e.key === "Enter" && void send({ type: "bypass" }), true);

  if (s.videoPill) initPill();
});

// ---------------------------------------------------------------- video pill

function initPill() {
  const host = document.createElement("div");
  host.style.cssText = "position:fixed;z-index:2147483647;top:0;left:0;width:0;height:0;";
  const root = host.attachShadow({ mode: "closed" });
  root.innerHTML = `
    <style>
      :host { all: initial; }
      .pill { position: fixed; display: none; align-items: center; gap: 6px; padding: 6px 12px;
        border-radius: 999px; border: 1px solid rgba(255,255,255,.25); cursor: pointer;
        font: 600 12px/1 "Segoe UI", system-ui, sans-serif; color: #fff;
        background: rgba(20, 24, 36, .72); backdrop-filter: blur(10px); box-shadow: 0 4px 16px rgba(0,0,0,.35); }
      .pill:hover { background: rgba(79, 110, 247, .9); }
      .menu { position: fixed; display: none; min-width: 240px; max-width: 360px; padding: 6px;
        border-radius: 10px; background: rgba(20, 24, 36, .96); color: #e6ebf5; box-shadow: 0 8px 28px rgba(0,0,0,.45);
        font: 13px/1.3 "Segoe UI", system-ui, sans-serif; }
      .item { padding: 8px 10px; border-radius: 6px; cursor: pointer; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
      .item:hover { background: rgba(79, 110, 247, .35); }
      .muted { color: #8c98b0; font-size: 11px; padding: 6px 10px 2px; }
    </style>
    <div class="pill" part="pill">⬇ Download</div>
    <div class="menu"></div>`;
  const pill = root.querySelector<HTMLDivElement>(".pill")!;
  const menu = root.querySelector<HTMLDivElement>(".menu")!;
  document.documentElement.appendChild(host);

  let current: HTMLVideoElement | null = null;
  let hideTimer = 0;

  const place = () => {
    if (!current) return;
    const r = current.getBoundingClientRect();
    if (r.width < 200 || r.height < 120 || r.bottom < 0 || r.top > innerHeight) {
      pill.style.display = "none";
      return;
    }
    pill.style.display = "flex";
    pill.style.top = `${Math.max(8, r.top + 10)}px`;
    pill.style.left = `${Math.min(innerWidth - 130, r.right - 120)}px`;
  };

  const hideSoon = () => {
    clearTimeout(hideTimer);
    hideTimer = window.setTimeout(() => {
      if (menu.style.display !== "block") pill.style.display = "none";
    }, 1200);
  };

  document.addEventListener(
    "mouseover",
    (e) => {
      const v = (e.target as Element)?.closest?.("video") as HTMLVideoElement | null;
      if (!v) return;
      current = v;
      clearTimeout(hideTimer);
      place();
      hideSoon();
    },
    true,
  );
  addEventListener("scroll", place, { passive: true });
  addEventListener("resize", place);
  pill.addEventListener("mouseenter", () => clearTimeout(hideTimer));
  pill.addEventListener("mouseleave", hideSoon);

  const item = (label: string, onClick: () => void, title = label) => {
    const d = document.createElement("div");
    d.className = "item";
    d.textContent = label;
    d.title = title;
    d.addEventListener("click", (e) => {
      e.stopPropagation();
      menu.style.display = "none";
      pill.textContent = "✓ Sent to Ultra Instinct";
      setTimeout(() => (pill.textContent = "⬇ Download"), 2000);
      onClick();
    });
    return d;
  };

  pill.addEventListener("click", async (e) => {
    e.stopPropagation();
    const page = location.href;
    menu.replaceChildren(
      item("Best quality", () => void send({ type: "video-best", pageUrl: page })),
      item("Choose quality…", () => void send({ type: "video-choose", pageUrl: page })),
    );
    const sniffed = ((await send({ type: "get-media" })) as SniffedMedia[]) ?? [];
    const direct = current?.currentSrc && /^https?:/.test(current.currentSrc) ? current.currentSrc : null;
    if (direct || sniffed.length) {
      const h = document.createElement("div");
      h.className = "muted";
      h.textContent = "Detected streams";
      menu.appendChild(h);
    }
    if (direct) menu.appendChild(item(`This video (${direct.split("/").pop()?.slice(0, 40)})`, () => void send({ type: "send", item: { url: direct, referer: page } }), direct));
    for (const m of sniffed.slice(0, 8)) {
      const label = `${m.kind.toUpperCase()} ${formatBytes(m.size)} · ${new URL(m.url).pathname.split("/").pop()?.slice(0, 36)}`;
      menu.appendChild(item(label, () => void send({ type: "send", item: { url: m.url, referer: page, kind: m.kind === "hls" ? "hls" : null } }), m.url));
    }
    const r = pill.getBoundingClientRect();
    menu.style.display = "block";
    menu.style.top = `${r.bottom + 6}px`;
    menu.style.left = `${Math.max(8, Math.min(innerWidth - 370, r.right - 240))}px`;
  });
  document.addEventListener("click", () => (menu.style.display = "none"));
}
