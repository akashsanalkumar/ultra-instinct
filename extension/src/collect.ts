// Page link/media collection (runs via chrome.scripting in the target tab).

/** Runs in the page: collect absolute http(s)/magnet URLs of a kind. Must be self-contained. */
export function collectInPage(kind: "links" | "images" | "videos" | "selection"): string[] {
  const abs = (u: string | null) => {
    try {
      return u ? new URL(u, location.href).href : null;
    } catch {
      return null;
    }
  };
  let urls: (string | null)[] = [];
  if (kind === "links") urls = Array.from(document.links).map((a) => a.href);
  if (kind === "images") urls = Array.from(document.images).map((i) => i.currentSrc || i.src);
  if (kind === "videos")
    urls = Array.from(document.querySelectorAll<HTMLMediaElement | HTMLSourceElement>("video, video source, audio, audio source")).map(
      (v) => ("currentSrc" in v && v.currentSrc) || v.src,
    );
  if (kind === "selection") {
    const sel = getSelection();
    const box = document.createElement("div");
    for (let i = 0; sel && i < sel.rangeCount; i++) box.appendChild(sel.getRangeAt(i).cloneContents());
    urls = Array.from(box.querySelectorAll("a[href]")).map((a) => abs(a.getAttribute("href")));
    // Bare magnet/http text in the selection too.
    const text = sel?.toString() ?? "";
    urls.push(...(text.match(/(magnet:\?[^\s"'<>]+|https?:\/\/[^\s"'<>]+)/g) ?? []));
  }
  return Array.from(new Set(urls.filter((u): u is string => !!u && /^(https?:|magnet:)/.test(u))));
}

export async function collect(tabId: number, kind: "links" | "images" | "videos" | "selection"): Promise<string[]> {
  const [res] = await chrome.scripting.executeScript({ target: { tabId }, func: collectInPage, args: [kind] });
  return (res?.result as string[]) ?? [];
}

