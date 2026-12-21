// Options page: capture filters, bypass key, excluded sites, video pill.

import { type BypassKey, DEFAULTS, getSettings, saveSettings } from "./shared";

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

async function init() {
  const s = await getSettings();
  $<HTMLInputElement>("capture").checked = s.capture;
  $<HTMLInputElement>("captureAll").checked = s.captureAll;
  $<HTMLTextAreaElement>("extensions").value = s.extensions.join(" ");
  $<HTMLInputElement>("minSizeKB").value = String(s.minSizeKB);
  $<HTMLTextAreaElement>("excludedSites").value = s.excludedSites.join("\n");
  $<HTMLSelectElement>("bypassKey").value = s.bypassKey;
  $<HTMLInputElement>("videoPill").checked = s.videoPill;

  $("save").addEventListener("click", async () => {
    await saveSettings({
      capture: $<HTMLInputElement>("capture").checked,
      captureAll: $<HTMLInputElement>("captureAll").checked,
      extensions: $<HTMLTextAreaElement>("extensions")
        .value.split(/[\s,]+/)
        .map((e) => e.trim().replace(/^\./, "").toLowerCase())
        .filter(Boolean),
      minSizeKB: Math.max(0, Number($<HTMLInputElement>("minSizeKB").value) || 0),
      excludedSites: $<HTMLTextAreaElement>("excludedSites")
        .value.split(/\s+/)
        .map((x) => x.trim())
        .filter(Boolean),
      bypassKey: $<HTMLSelectElement>("bypassKey").value as BypassKey,
      videoPill: $<HTMLInputElement>("videoPill").checked,
    });
    $("status").textContent = "Saved.";
    setTimeout(() => ($("status").textContent = ""), 1500);
  });

  $("reset").addEventListener("click", async () => {
    await saveSettings(DEFAULTS);
    location.reload();
  });
}

void init();
