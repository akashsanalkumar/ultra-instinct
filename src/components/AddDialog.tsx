import { useEffect, useMemo, useState } from "react";
import { type Format, type TorrentPreview, type VideoProbe, commands, errorText } from "../lib/api";
import { bytes } from "../lib/format";
import { useStore } from "../lib/store";
import { Button, Field, Modal } from "./ui";

type Tab = "url" | "batch" | "video" | "torrent";

export function AddDialog({ onClose, initialTab = "url" }: { onClose: () => void; initialTab?: Tab }) {
  const [tab, setTab] = useState<Tab>(initialTab);
  return (
    <Modal title="Add download" onClose={onClose} wide>
      <nav className="tabs">
        {(
          [
            ["url", "File URL"],
            ["batch", "Batch"],
            ["video", "Video page"],
            ["torrent", "Torrent / magnet"],
          ] as const
        ).map(([id, label]) => (
          <button key={id} className={tab === id ? "active" : ""} onClick={() => setTab(id)}>
            {label}
          </button>
        ))}
      </nav>
      {tab === "url" && <UrlTab onDone={onClose} />}
      {tab === "batch" && <BatchTab onDone={onClose} />}
      {tab === "video" && <VideoTab onDone={onClose} />}
      {tab === "torrent" && <TorrentTab onDone={onClose} />}
    </Modal>
  );
}

function QueueSelect({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  const queues = useStore((s) => s.queues);
  return (
    <select value={value} onChange={(e) => onChange(e.target.value)}>
      {queues.map((q) => (
        <option key={q.id} value={q.id}>
          {q.name}
        </option>
      ))}
    </select>
  );
}

function UrlTab({ onDone }: { onDone: () => void }) {
  const notify = useStore((s) => s.notify);
  const [url, setUrl] = useState("");
  const [name, setName] = useState("");
  const [dir, setDir] = useState("");
  const [queue, setQueue] = useState("main");
  const [checksum, setChecksum] = useState("");
  const [referer, setReferer] = useState("");
  const [mirrors, setMirrors] = useState("");
  const [paused, setPaused] = useState(false);
  const [busy, setBusy] = useState(false);

  // Prefill from clipboard when it holds a link.
  useEffect(() => {
    navigator.clipboard
      ?.readText()
      .then((t) => /^(https?:|ftps?:|magnet:)/i.test(t.trim()) && setUrl((u) => u || t.trim()))
      .catch(() => {});
  }, []);

  const submit = async () => {
    setBusy(true);
    try {
      const d = await commands.addDownload({
        url: url.trim(),
        file_name: name.trim() || null,
        save_dir: dir.trim() || null,
        queue_id: queue,
        checksum: checksum.trim() || null,
        referer: referer.trim() || null,
        mirrors: mirrors.split(/\s+/).filter((m) => /^https?:/i.test(m)),
        start_paused: paused,
      });
      notify(`Added ${d.file_name}`);
      onDone();
    } catch (e) {
      notify(errorText(e), true);
    } finally {
      setBusy(false);
    }
  };

  return (
    <form
      className="form"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      <Field label="URL" hint="HTTP/HTTPS or FTP/FTPS file, .m3u8 / .mpd stream, .torrent or magnet link.">
        <input autoFocus value={url} onChange={(e) => setUrl(e.target.value)} placeholder="https://…" required />
      </Field>
      <div className="grid2">
        <Field label="File name" hint="Leave empty to use the server's name.">
          <input value={name} onChange={(e) => setName(e.target.value)} />
        </Field>
        <Field label="Save to folder" hint="Empty = category folder.">
          <input value={dir} onChange={(e) => setDir(e.target.value)} placeholder="C:\Users\…\Downloads" />
        </Field>
        <Field label="Queue">
          <QueueSelect value={queue} onChange={setQueue} />
        </Field>
        <Field label="Checksum" hint="md5:… or sha256:… — verified when done.">
          <input value={checksum} onChange={(e) => setChecksum(e.target.value)} spellCheck={false} />
        </Field>
        <Field label="Referer" hint="Some servers require the page the link came from.">
          <input value={referer} onChange={(e) => setReferer(e.target.value)} />
        </Field>
      </div>
      <Field label="Mirrors" hint="Optional: other URLs for the same file, one per line. Streams are spread across them.">
        <textarea rows={2} value={mirrors} onChange={(e) => setMirrors(e.target.value)} spellCheck={false} />
      </Field>
      <label className="check">
        <input type="checkbox" checked={paused} onChange={(e) => setPaused(e.target.checked)} /> Add paused
      </label>
      <footer>
        <Button type="submit" disabled={busy || !url.trim()}>
          {busy ? "Adding…" : "Download"}
        </Button>
      </footer>
    </form>
  );
}

function BatchTab({ onDone }: { onDone: () => void }) {
  const notify = useStore((s) => s.notify);
  const [text, setText] = useState("");
  const [queue, setQueue] = useState("main");
  const urls = useMemo(
    () => Array.from(new Set(text.split(/\s+/).map((s) => s.trim()).filter((s) => /^(https?:|ftps?:|magnet:)/i.test(s)))),
    [text],
  );
  const submit = async () => {
    try {
      const [ok, err] = await commands.addBatch(urls.map((url) => ({ url, queue_id: queue })));
      notify(`Added ${ok} of ${urls.length}${err ? ` — ${err}` : ""}`, ok === 0);
      if (ok > 0) onDone();
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  return (
    <div className="form">
      <Field label="Links" hint="One per line (or separated by spaces).">
        <textarea rows={10} value={text} onChange={(e) => setText(e.target.value)} spellCheck={false} autoFocus />
      </Field>
      <Field label="Queue">
        <QueueSelect value={queue} onChange={setQueue} />
      </Field>
      <footer>
        <Button disabled={!urls.length} onClick={() => void submit()}>
          Add {urls.length} link{urls.length === 1 ? "" : "s"}
        </Button>
      </footer>
    </div>
  );
}

export function FormatPicker({
  probe,
  onPick,
  busy,
}: {
  probe: VideoProbe;
  onPick: (format: string, label: string) => void;
  busy?: boolean;
}) {
  const [showAll, setShowAll] = useState(false);
  const combined = probe.formats.filter((f) => f.has_video && f.has_audio);
  const videoOnly = probe.formats.filter((f) => f.has_video && !f.has_audio);
  const audioOnly = probe.formats.filter((f) => !f.has_video && f.has_audio);
  const bestAudio = audioOnly.slice().sort((a, b) => (b.size ?? 0) - (a.size ?? 0))[0];
  // Each video height once: video-only + best audio merged by yt-dlp, or a combined format.
  const byHeight = new Map<number, { id: string; label: string; size: number | null }>();
  for (const f of [...combined, ...videoOnly]) {
    const h = f.height ?? 0;
    if (!h || byHeight.has(h)) continue;
    const merged = !f.has_audio && bestAudio;
    byHeight.set(h, {
      id: merged ? `${f.id}+${bestAudio.id}` : f.id,
      label: `${h}p${merged ? " + audio" : ""} · ${f.ext}`,
      size: f.size != null ? f.size + (merged ? (bestAudio.size ?? 0) : 0) : null,
    });
  }
  const row = (id: string, label: string, size: number | null) => (
    <button key={id} className="format" disabled={busy} onClick={() => onPick(id, label)}>
      <span>{label}</span>
      <span className="muted">{size ? bytes(size) : ""}</span>
    </button>
  );
  return (
    <div className="formats">
      {row("best", "Best quality (automatic)", null)}
      {[...byHeight.values()].map((f) => row(f.id, f.label, f.size))}
      {bestAudio && row(bestAudio.id, `Audio only · ${bestAudio.ext}`, bestAudio.size)}
      <button className="linklike" onClick={() => setShowAll(!showAll)}>
        {showAll ? "Hide" : "Show"} all {probe.formats.length} formats
      </button>
      {showAll && probe.formats.map((f: Format) => row(f.id, `${f.id} · ${f.label}`, f.size))}
    </div>
  );
}

export function VideoTab({
  onDone,
  initialUrl = "",
  context,
}: {
  onDone: () => void;
  initialUrl?: string;
  context?: { referer: string | null; cookies: string | null; user_agent: string | null };
}) {
  const notify = useStore((s) => s.notify);
  const [url, setUrl] = useState(initialUrl);
  const [probe, setProbe] = useState<VideoProbe | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const doProbe = async (u = url) => {
    setBusy(true);
    setError(null);
    setProbe(null);
    try {
      setProbe(await commands.probeVideo(u.trim(), context?.referer ?? null, context?.cookies ?? null, context?.user_agent ?? null));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    if (initialUrl) void doProbe(initialUrl);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialUrl]);

  const pick = async (format: string, label: string) => {
    try {
      await commands.addDownload({
        url: probe!.url,
        kind: "video",
        format,
        referer: context?.referer ?? null,
        cookies: context?.cookies ?? null,
        user_agent: context?.user_agent ?? null,
      });
      notify(`Added ${probe!.title} (${label})`);
      onDone();
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <div className="form">
      <form
        className="inline"
        onSubmit={(e) => {
          e.preventDefault();
          void doProbe();
        }}
      >
        <input value={url} onChange={(e) => setUrl(e.target.value)} placeholder="https://www.youtube.com/watch?v=…" autoFocus={!initialUrl} />
        <Button type="submit" disabled={busy || !url.trim()}>
          {busy ? "Reading…" : "Get formats"}
        </Button>
      </form>
      {error && <p className="error-text">{error}</p>}
      {probe && (
        <div className="video-probe">
          <div className="video-head">
            {probe.thumbnail && <img src={probe.thumbnail} alt="" />}
            <div>
              <strong>{probe.title}</strong>
              <p className="muted">
                {probe.extractor}
                {probe.duration_secs != null && ` · ${Math.floor(probe.duration_secs / 60)}:${String(probe.duration_secs % 60).padStart(2, "0")}`}
              </p>
            </div>
          </div>
          <FormatPicker probe={probe} onPick={(f, l) => void pick(f, l)} />
        </div>
      )}
    </div>
  );
}

function TorrentTab({ onDone }: { onDone: () => void }) {
  const notify = useStore((s) => s.notify);
  const [url, setUrl] = useState("");
  const [preview, setPreview] = useState<TorrentPreview | null>(null);
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [busy, setBusy] = useState(false);

  const load = async () => {
    setBusy(true);
    setPreview(null);
    try {
      const p = await commands.previewTorrent(url.trim());
      setPreview(p);
      setSelected(new Set(p.files.map((f) => f.index)));
    } catch (e) {
      notify(errorText(e), true);
    } finally {
      setBusy(false);
    }
  };

  const add = async () => {
    try {
      const all = preview && selected.size === preview.files.length;
      await commands.addDownload({ url: url.trim(), kind: "torrent", only_files: all ? null : [...selected] });
      notify(`Added ${preview?.name ?? "torrent"}`);
      onDone();
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const chosenSize = preview?.files.filter((f) => selected.has(f.index)).reduce((s, f) => s + f.len, 0) ?? 0;

  return (
    <div className="form">
      <form
        className="inline"
        onSubmit={(e) => {
          e.preventDefault();
          void load();
        }}
      >
        <input value={url} onChange={(e) => setUrl(e.target.value)} placeholder="magnet:?xt=… or https://…/file.torrent or C:\…\file.torrent" autoFocus />
        <Button type="submit" disabled={busy || !url.trim()}>
          {busy ? "Fetching metadata…" : "Show files"}
        </Button>
      </form>
      {preview && (
        <>
          <p>
            <strong>{preview.name ?? preview.info_hash}</strong> <span className="muted">· {bytes(preview.total_len)}</span>
          </p>
          <div className="file-list">
            {preview.files.map((f) => (
              <label key={f.index} className="check">
                <input
                  type="checkbox"
                  checked={selected.has(f.index)}
                  onChange={(e) => {
                    const s = new Set(selected);
                    if (e.target.checked) s.add(f.index);
                    else s.delete(f.index);
                    setSelected(s);
                  }}
                />
                <span className="ellipsis">{f.path}</span>
                <span className="muted">{bytes(f.len)}</span>
              </label>
            ))}
          </div>
          <footer>
            <Button disabled={!selected.size} onClick={() => void add()}>
              Download {selected.size} file{selected.size === 1 ? "" : "s"} ({bytes(chosenSize)})
            </Button>
          </footer>
        </>
      )}
      {!preview && (
        <footer>
          <Button variant="ghost" disabled={!url.trim()} onClick={() => void add()}>
            Add without choosing files
          </Button>
        </footer>
      )}
    </div>
  );
}
