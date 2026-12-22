import {
  CheckCircle2,
  Download as DownloadIcon,
  Film,
  Gauge,
  Globe,
  Layers,
  ListOrdered,
  Magnet,
  Network,
  PauseCircle,
  Send as SendIcon,
  Settings,
  XCircle,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { AddDialog, VideoTab } from "./components/AddDialog";
import { DownloadsView, type Filter } from "./components/DownloadsView";
import { GrabberView } from "./components/GrabberView";
import { NetworkView } from "./components/NetworkView";
import { QueuesView } from "./components/QueuesView";
import { OfferPrompts, SendView } from "./components/SendView";
import { SettingsView } from "./components/SettingsView";
import { Modal } from "./components/ui";
import { speed } from "./lib/format";
import { subscribe, useStore } from "./lib/store";

type View = { kind: "downloads"; filter: Filter; title: string } | { kind: "queues" } | { kind: "network" } | { kind: "settings" } | { kind: "grabber" } | { kind: "send" };

const DOWNLOAD_VIEWS: { filter: Filter; title: string; icon: typeof Layers }[] = [
  { filter: "all", title: "All downloads", icon: Layers },
  { filter: "active", title: "Active", icon: DownloadIcon },
  { filter: "queued", title: "Queued & paused", icon: PauseCircle },
  { filter: "completed", title: "Completed", icon: CheckCircle2 },
  { filter: "failed", title: "Failed", icon: XCircle },
  { filter: "video", title: "Video", icon: Film },
  { filter: "torrents", title: "Torrents", icon: Magnet },
];

export default function App() {
  const { downloads, queues, load, loadQueues, toast, videoRequest, setVideoRequest } = useStore();
  const [view, setView] = useState<View>({ kind: "downloads", filter: "all", title: "All downloads" });
  const [adding, setAdding] = useState(false);

  // Keyboard: Ctrl+N adds a download, Ctrl+F searches the list.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!e.ctrlKey || e.altKey || e.shiftKey) return;
      const k = e.key.toLowerCase();
      if (k === "n") {
        e.preventDefault();
        setAdding(true);
      } else if (k === "f") {
        const box = document.getElementById("download-search");
        if (box) {
          e.preventDefault();
          box.focus();
        }
      }
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, []);

  useEffect(() => {
    void subscribe().then(load);
    void loadQueues();
  }, [load, loadQueues]);

  const counts = useMemo(() => {
    const all = Object.values(downloads);
    const c: Record<string, number> = {};
    for (const v of DOWNLOAD_VIEWS) c[v.filter] = 0;
    for (const d of all) {
      c.all++;
      if (d.status === "downloading" || d.status === "probing") c.active++;
      if (d.status === "queued" || d.status === "paused") c.queued++;
      if (d.status === "completed") c.completed++;
      if (d.status === "error") c.failed++;
      if (d.kind === "video" || d.kind === "hls" || d.kind === "dash") c.video++;
      if (d.kind === "torrent") c.torrents++;
    }
    return c;
  }, [downloads]);
  const totalSpeed = Object.values(downloads).reduce((s, d) => s + d.speed_bps, 0);

  const isActive = (v: View) => JSON.stringify(v) === JSON.stringify(view);

  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          <Gauge size={20} />
          <span>Ultra Instinct</span>
        </div>
        <nav>
          {DOWNLOAD_VIEWS.map((v) => {
            const target: View = { kind: "downloads", filter: v.filter, title: v.title };
            return (
              <button key={v.filter} className={isActive(target) ? "active" : ""} onClick={() => setView(target)}>
                <v.icon size={16} />
                <span>{v.title}</span>
                {counts[v.filter] > 0 && <span className="count">{counts[v.filter]}</span>}
              </button>
            );
          })}
          <div className="nav-label">Queues</div>
          {queues.map((q) => {
            const target: View = { kind: "downloads", filter: `queue:${q.id}`, title: `Queue: ${q.name}` };
            return (
              <button key={q.id} className={isActive(target) ? "active" : ""} onClick={() => setView(target)}>
                <ListOrdered size={16} />
                <span>{q.name}</span>
              </button>
            );
          })}
          <button className={view.kind === "queues" ? "active" : ""} onClick={() => setView({ kind: "queues" })}>
            <Settings size={16} />
            <span>Manage queues</span>
          </button>
          <div className="nav-label">Tools</div>
          <button className={view.kind === "grabber" ? "active" : ""} onClick={() => setView({ kind: "grabber" })}>
            <Globe size={16} />
            <span>Site Grabber</span>
          </button>
          <button className={view.kind === "send" ? "active" : ""} onClick={() => setView({ kind: "send" })}>
            <SendIcon size={16} />
            <span>Send</span>
          </button>
          <div className="nav-label">System</div>
          <button className={view.kind === "network" ? "active" : ""} onClick={() => setView({ kind: "network" })}>
            <Network size={16} />
            <span>Network & caps</span>
          </button>
          <button className={view.kind === "settings" ? "active" : ""} onClick={() => setView({ kind: "settings" })}>
            <Settings size={16} />
            <span>Settings</span>
          </button>
        </nav>
        <div className="sidebar-footer">
          <DownloadIcon size={14} /> <span className="num">{speed(totalSpeed)}</span>
          {counts.active > 0 && <span className="footer-active">{counts.active} active</span>}
        </div>
      </aside>

      <main>
        {view.kind === "downloads" && <DownloadsView filter={view.filter} title={view.title} onAdd={() => setAdding(true)} />}
        {view.kind === "queues" && <QueuesView />}
        {view.kind === "network" && <NetworkView />}
        {view.kind === "settings" && <SettingsView />}
        {view.kind === "grabber" && <GrabberView />}
        {view.kind === "send" && <SendView />}
      </main>

      {adding && <AddDialog onClose={() => setAdding(false)} />}
      {videoRequest && (
        <Modal title="Download video" onClose={() => setVideoRequest(null)} wide>
          <VideoTab
            initialUrl={videoRequest.url}
            context={{ referer: videoRequest.referer, cookies: videoRequest.cookies, user_agent: videoRequest.user_agent }}
            onDone={() => setVideoRequest(null)}
          />
        </Modal>
      )}
      <OfferPrompts />
      {toast && <div className={`toast ${toast.error ? "error" : ""}`}>{toast.text}</div>}
    </div>
  );
}
