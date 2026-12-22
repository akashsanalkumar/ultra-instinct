import {
  ChevronDown,
  ChevronRight,
  File,
  FileVideo,
  FolderOpen,
  Server,
  Magnet,
  Pause,
  Play,
  Plus,
  Search,
  RotateCcw,
  Trash2,
  Tv,
  Video,
} from "lucide-react";
import { useMemo, useState } from "react";
import { type Download, type Lane, commands, errorText } from "../lib/api";
import { bytes, duration, percent, speed } from "../lib/format";
import { useStore } from "../lib/store";
import { Button, Empty, IconButton, Modal, Progress, Toggle } from "./ui";

export type Filter = "all" | "active" | "queued" | "completed" | "failed" | "torrents" | "video" | `queue:${string}`;

const KIND_ICON = { http: File, hls: Tv, video: Video, torrent: Magnet, ftp: Server, dash: FileVideo } as const;

function matches(d: Download, f: Filter): boolean {
  switch (f) {
    case "all":
      return true;
    case "active":
      return d.status === "downloading" || d.status === "probing";
    case "queued":
      return d.status === "queued" || d.status === "paused";
    case "completed":
      return d.status === "completed";
    case "failed":
      return d.status === "error";
    case "torrents":
      return d.kind === "torrent";
    case "video":
      return d.kind === "video" || d.kind === "hls" || d.kind === "dash";
    default:
      return d.queue_id === f.slice("queue:".length);
  }
}

const STATUS_LABEL: Record<Download["status"], string> = {
  queued: "Queued",
  probing: "Connecting",
  downloading: "Downloading",
  paused: "Paused",
  completed: "Completed",
  error: "Failed",
};

export function DownloadsView({ filter, title, onAdd }: { filter: Filter; title: string; onAdd: () => void }) {
  const downloads = useStore((s) => s.downloads);
  const notify = useStore((s) => s.notify);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [removing, setRemoving] = useState<Download | null>(null);
  const [query, setQuery] = useState("");
  const q = query.trim().toLowerCase();
  const list = useMemo(
    () =>
      Object.values(downloads)
        .filter((d) => matches(d, filter) && (!q || d.file_name.toLowerCase().includes(q) || d.url.toLowerCase().includes(q)))
        .sort((a, b) => b.created_at - a.created_at),
    [downloads, filter, q],
  );
  const totalSpeed = list.reduce((s, d) => s + d.speed_bps, 0);

  const run = (p: Promise<unknown>) => p.catch((e) => notify(errorText(e), true));

  return (
    <section className="view">
      {removing && (
        <Modal title="Remove download" onClose={() => setRemoving(null)}>
          <p className="muted">
            What should happen to <strong>{removing.file_name}</strong>?
          </p>
          <div className="remove-choices">
            {(
              [
                ["list", "Remove from list only", "Keep the file on disk", "ghost"],
                ["recycle", "Move file to Recycle Bin", "You can restore it later", "ghost"],
                ["delete", "Delete file permanently", "Cannot be undone", "danger"],
              ] as const
            ).map(([mode, label, hint, kind]) => (
              <Button
                key={mode}
                variant={kind}
                onClick={() => {
                  const id = removing.id;
                  setRemoving(null);
                  run(commands.removeDownload(id, mode));
                }}
              >
                {label} <span className="hint">— {hint}</span>
              </Button>
            ))}
          </div>
        </Modal>
      )}
      <header className="view-header">
        <div>
          <h1>{title}</h1>
          <p className="muted">
            {list.length} item{list.length === 1 ? "" : "s"}
            {totalSpeed > 0 && ` · ${speed(totalSpeed)}`}
          </p>
        </div>
        <div className="header-actions">
          <label className="search">
            <Search size={15} aria-hidden />
            <input
              id="download-search"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => e.key === "Escape" && setQuery("")}
              placeholder="Search downloads"
              aria-label="Search downloads"
              spellCheck={false}
            />
            <kbd>Ctrl F</kbd>
          </label>
          <Button onClick={onAdd} title="Add a download (Ctrl+N)">
            <Plus size={16} /> Add
          </Button>
        </div>
      </header>

      {list.length === 0 ? (
        <Empty icon={q ? <Search size={26} /> : <Plus size={26} />}>
          {q ? (
            <>
              <p className="empty-title">No match for “{query}”</p>
              <p className="muted">Try a different word, or clear the search with Esc.</p>
            </>
          ) : (
            <>
              <p className="empty-title">Nothing here yet</p>
              <p className="muted">Paste a URL, magnet link or video page. You can also send links from the browser extension.</p>
              <div>
                <Button onClick={onAdd}>
                  <Plus size={16} /> Add a download
                </Button>
              </div>
            </>
          )}
        </Empty>
      ) : (
        <div className="table" role="table">
          <div className="row head" role="row">
            <span />
            <span>Name</span>
            <span>Size</span>
            <span>Progress</span>
            <span>Speed</span>
            <span>ETA</span>
            <span />
          </div>
          {list.map((d) => {
            const Icon = KIND_ICON[d.kind];
            const pct = percent(d.downloaded_bytes, d.total_bytes);
            const running = d.status === "downloading" || d.status === "probing";
            const open = expanded === d.id;
            return (
              <div key={d.id} className={`item ${d.status}`}>
                <div className="row" role="row">
                  <button className="expander" onClick={() => setExpanded(open ? null : d.id)} aria-label="Details">
                    {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                  </button>
                  <span className="name" title={d.url}>
                    <Icon size={15} className="kind" />
                    <span className="ellipsis">{d.file_name}</span>
                  </span>
                  <span className="num">{bytes(d.total_bytes)}</span>
                  <span className="progress-cell">
                    <Progress
                      value={d.status === "completed" ? 100 : running && pct == null ? null : (pct ?? 0)}
                      state={d.status}
                    />
                    <span className="status-text">
                      {d.status === "error" ? (
                        <span className="error-text" title={d.error ?? ""}>
                          {d.error ?? "Failed"}
                        </span>
                      ) : d.status === "completed" && d.error ? (
                        <span className="error-text" title={d.error}>
                          {d.error}
                        </span>
                      ) : (
                        <>
                          {STATUS_LABEL[d.status]}
                          {pct != null && d.status !== "completed" && ` · ${pct.toFixed(1)}%`}
                        </>
                      )}
                    </span>
                  </span>
                  <span className="num">{running ? speed(d.speed_bps) : "—"}</span>
                  <span className="num">{running ? duration(d.eta_secs) : "—"}</span>
                  <span className="actions">
                    {running && (
                      <IconButton title="Pause" onClick={() => run(commands.pauseDownload(d.id))}>
                        <Pause size={15} />
                      </IconButton>
                    )}
                    {(d.status === "paused" || d.status === "queued") && (
                      <IconButton title="Start" onClick={() => run(commands.resumeDownload(d.id))}>
                        <Play size={15} />
                      </IconButton>
                    )}
                    {d.status === "error" && (
                      <IconButton title="Retry" onClick={() => run(commands.resumeDownload(d.id))}>
                        <RotateCcw size={15} />
                      </IconButton>
                    )}
                    {d.status === "completed" && (
                      <IconButton title="Open" onClick={() => run(commands.openFile(d.id))}>
                        <File size={15} />
                      </IconButton>
                    )}
                    <IconButton title="Show in folder" onClick={() => run(commands.showInFolder(d.id))}>
                      <FolderOpen size={15} />
                    </IconButton>
                    <IconButton
                      title="Remove"
                      onClick={() => {
                        // Unfinished downloads always drop their partial data; finished files ask what to do.
                        if (d.status === "completed") setRemoving(d);
                        else run(commands.removeDownload(d.id, "list"));
                      }}
                    >
                      <Trash2 size={15} />
                    </IconButton>
                  </span>
                </div>
                {open && <Details d={d} running={running} />}
              </div>
            );
          })}
        </div>
      )}
    </section>
  );
}

function Details({ d, running }: { d: Download; running: boolean }) {
  const queues = useStore((s) => s.queues);
  const notify = useStore((s) => s.notify);
  // Optimistic per-lane toggles (the engine applies them live).
  const [disabled, setDisabled] = useState<Record<number, boolean>>({});

  const toggle = async (l: Lane, on: boolean) => {
    setDisabled((x) => ({ ...x, [l.if_index]: !on }));
    try {
      await commands.setLaneEnabled(d.id, l.if_index, on);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <div className="details">
      <dl>
        <dt>URL</dt>
        <dd className="ellipsis" title={d.url}>
          {d.url}
        </dd>
        <dt>Saved to</dt>
        <dd className="ellipsis">{d.save_dir}</dd>
        <dt>Queue</dt>
        <dd>
          <select
            value={d.queue_id}
            onChange={(e) => commands.setDownloadQueue(d.id, e.target.value).catch((er) => notify(errorText(er), true))}
          >
            {queues.map((q) => (
              <option key={q.id} value={q.id}>
                {q.name}
              </option>
            ))}
          </select>
          {d.category && <span className="badge">{d.category}</span>}
        </dd>
      </dl>

      {d.lanes.length > 0 && (
        <div className="lanes">
          <div className="lane head">
            <span>Adapter</span>
            <span>State</span>
            <span>Streams</span>
            <span>Speed</span>
            <span>Contributed</span>
            <span>Use</span>
          </div>
          {d.lanes.map((l) => {
            const share = d.downloaded_bytes > 0 ? (l.bytes / d.downloaded_bytes) * 100 : 0;
            return (
              <div className="lane" key={`${l.if_index}-${l.label}`}>
                <span className="ellipsis" title={l.error ?? l.label}>
                  {l.label}
                  {l.error && <span className="lane-error"> · {l.error}</span>}
                </span>
                <span className={`state ${l.state}`}>{l.state.replace("_", " ")}</span>
                <span className="num">{l.streams}</span>
                <span className="num">{speed(l.speed_bps)}</span>
                <span className="num">
                  {bytes(l.bytes)} <span className="muted">({share.toFixed(0)}%)</span>
                </span>
                <span>
                  {d.kind !== "torrent" && l.if_index !== 0 && (
                    <Toggle
                      checked={!(disabled[l.if_index] ?? l.state === "disabled")}
                      disabled={!running}
                      onChange={(on) => void toggle(l, on)}
                    />
                  )}
                </span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
