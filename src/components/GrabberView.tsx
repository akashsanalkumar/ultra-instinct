import { Play, Save, Square, Trash2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { type GrabOptions, type GrabProject, type GrabResult, commands, errorText, events } from "../lib/api";
import { useStore } from "../lib/store";
import { Button, Empty, Field, IconButton, Toggle } from "./ui";

const NEW: GrabOptions = { root: "", max_depth: 2, same_host: true, include: "", exclude: "", extensions: [], max_pages: 300 };

export function GrabberView() {
  const notify = useStore((s) => s.notify);
  const queues = useStore((s) => s.queues);
  const [projects, setProjects] = useState<GrabProject[]>([]);
  const [current, setCurrent] = useState<GrabProject | null>(null);
  const [opts, setOpts] = useState<GrabOptions>(NEW);
  const [exts, setExts] = useState("");
  const [name, setName] = useState("");
  const [result, setResult] = useState<GrabResult | null>(null);
  const [running, setRunning] = useState(false);
  const [progress, setProgress] = useState({ pages: 0, files: 0 });
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [queue, setQueue] = useState("main");
  const [filter, setFilter] = useState("");

  const loadProjects = () => void commands.listGrabProjects().then(setProjects).catch(() => {});
  useEffect(() => {
    loadProjects();
    const un = events.grabProgress.listen((e) => setProgress(e.payload));
    return () => void un.then((f) => f());
  }, []);

  const open = (p: GrabProject | null) => {
    setCurrent(p);
    const o = p?.options ?? NEW;
    setOpts(o);
    setExts(o.extensions.join(" "));
    setName(p?.name ?? "");
    setResult(p?.result ?? null);
    setSelected(new Set(p?.result?.files.map((f) => f.url) ?? []));
  };

  const options = (): GrabOptions => ({ ...opts, extensions: exts.split(/[\s,]+/).map((e) => e.replace(/^\./, "").toLowerCase()).filter(Boolean) });

  const run = async () => {
    setRunning(true);
    setProgress({ pages: 0, files: 0 });
    try {
      const r = await commands.grabSite(options());
      setResult(r);
      setSelected(new Set(r.files.map((f) => f.url)));
      notify(`Found ${r.files.length} files on ${r.pages_crawled} pages`);
    } catch (e) {
      notify(errorText(e), true);
    } finally {
      setRunning(false);
    }
  };

  const save = async () => {
    try {
      const host = (() => {
        try {
          return new URL(opts.root).hostname;
        } catch {
          return "Project";
        }
      })();
      const p = await commands.saveGrabProject({
        id: current?.id ?? "",
        name: name.trim() || host,
        options: options(),
        result,
        updated_at: 0,
      });
      setCurrent(p);
      setName(p.name);
      loadProjects();
      notify(`Saved ${p.name}`);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const visible = useMemo(() => (result?.files ?? []).filter((f) => !filter || f.url.toLowerCase().includes(filter.toLowerCase())), [result, filter]);

  const enqueue = async () => {
    const items = (result?.files ?? []).filter((f) => selected.has(f.url)).map((f) => ({ url: f.url, referer: f.found_on, queue_id: queue }));
    try {
      const [ok, err] = await commands.addBatch(items);
      notify(`Queued ${ok} of ${items.length}${err ? ` — ${err}` : ""}`, ok === 0);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <section className="view">
      <header className="view-header">
        <div>
          <h1>Site Grabber</h1>
          <p className="muted">Crawl a site, pick the files you want, send them to a queue.</p>
        </div>
        <Button variant="ghost" onClick={() => open(null)}>
          New crawl
        </Button>
      </header>

      {projects.length > 0 && (
        <div className="chips">
          {projects.map((p) => (
            <span key={p.id} className={`chip-btn ${current?.id === p.id ? "active" : ""}`}>
              <button onClick={() => open(p)}>
                {p.name} {p.result && <span className="muted">· {p.result.files.length}</span>}
              </button>
              <IconButton
                title="Delete project"
                onClick={() =>
                  void commands.deleteGrabProject(p.id).then(() => {
                    if (current?.id === p.id) open(null);
                    loadProjects();
                  })
                }
              >
                <Trash2 size={13} />
              </IconButton>
            </span>
          ))}
        </div>
      )}

      <div className="card">
        <div className="grid2">
          <Field label="Start URL">
            <input value={opts.root} onChange={(e) => setOpts({ ...opts, root: e.target.value })} placeholder="https://example.com/downloads/" />
          </Field>
          <Field label="Project name" hint="Used when saving.">
            <input value={name} onChange={(e) => setName(e.target.value)} />
          </Field>
          <Field label="File types" hint="e.g. zip pdf iso — empty = any non-page link.">
            <input value={exts} onChange={(e) => setExts(e.target.value)} spellCheck={false} />
          </Field>
          <div className="grid2">
            <Field label="Depth">
              <input type="number" min={0} max={10} value={opts.max_depth} onChange={(e) => setOpts({ ...opts, max_depth: Number(e.target.value) || 0 })} />
            </Field>
            <Field label="Max pages">
              <input type="number" min={1} max={5000} value={opts.max_pages} onChange={(e) => setOpts({ ...opts, max_pages: Number(e.target.value) || 1 })} />
            </Field>
          </div>
          <Field label="Only URLs matching (regex)">
            <input value={opts.include} onChange={(e) => setOpts({ ...opts, include: e.target.value })} spellCheck={false} />
          </Field>
          <Field label="Skip URLs matching (regex)">
            <input value={opts.exclude} onChange={(e) => setOpts({ ...opts, exclude: e.target.value })} spellCheck={false} />
          </Field>
        </div>
        <Toggle checked={opts.same_host} onChange={(v) => setOpts({ ...opts, same_host: v })} label="Stay on the same host" />
        <footer>
          <Button variant="ghost" small onClick={() => void save()}>
            <Save size={14} /> Save project
          </Button>
          {running ? (
            <Button small variant="danger" onClick={() => void commands.cancelGrab()}>
              <Square size={14} /> Stop ({progress.pages} pages, {progress.files} files)
            </Button>
          ) : (
            <Button small disabled={!opts.root.trim()} onClick={() => void run()}>
              <Play size={14} /> Crawl
            </Button>
          )}
        </footer>
      </div>

      {result &&
        (result.files.length === 0 ? (
          <Empty>
            No matching files on {result.pages_crawled} page{result.pages_crawled === 1 ? "" : "s"}.
            {result.errors.length > 0 && <p className="muted small">{result.errors.slice(0, 3).join(" · ")}</p>}
          </Empty>
        ) : (
          <div className="card">
            <header>
              <h3>
                {result.files.length} files · {result.pages_crawled} pages
              </h3>
              <input className="filter" value={filter} onChange={(e) => setFilter(e.target.value)} placeholder="Filter…" />
            </header>
            <div className="file-list tall">
              <label className="check">
                <input
                  type="checkbox"
                  checked={visible.every((f) => selected.has(f.url))}
                  onChange={(e) => {
                    const s = new Set(selected);
                    for (const f of visible) e.target.checked ? s.add(f.url) : s.delete(f.url);
                    setSelected(s);
                  }}
                />
                <strong>Select all shown</strong>
                <span />
              </label>
              {visible.map((f) => (
                <label key={f.url} className="check">
                  <input
                    type="checkbox"
                    checked={selected.has(f.url)}
                    onChange={(e) => {
                      const s = new Set(selected);
                      e.target.checked ? s.add(f.url) : s.delete(f.url);
                      setSelected(s);
                    }}
                  />
                  <span className="ellipsis" title={f.url}>
                    {decodeURIComponent(f.url.split("/").pop() || f.url)} <span className="muted small">{f.url}</span>
                  </span>
                  <span className="badge">{f.ext || "?"}</span>
                </label>
              ))}
            </div>
            <footer>
              <select value={queue} onChange={(e) => setQueue(e.target.value)}>
                {queues.map((q) => (
                  <option key={q.id} value={q.id}>
                    {q.name}
                  </option>
                ))}
              </select>
              <Button small disabled={!selected.size} onClick={() => void enqueue()}>
                Queue {selected.size} file{selected.size === 1 ? "" : "s"}
              </Button>
            </footer>
          </div>
        ))}
    </section>
  );
}
