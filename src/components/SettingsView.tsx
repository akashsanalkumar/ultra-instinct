import { CheckCircle2, Copy, Plus, Trash2, XCircle } from "lucide-react";
import { useEffect, useState } from "react";
import { type AppSettings, type Category, type Integration, type Tools, commands, errorText } from "../lib/api";
import { useStore } from "../lib/store";
import { AppearanceSettings } from "./AppearanceSettings";
import { ExtrasSettings } from "./ExtrasSettings";
import { Button, Field, IconButton } from "./ui";

export function SettingsView() {
  const notify = useStore((s) => s.notify);
  const [settings, setSettings] = useState<AppSettings | null>(null);
  const [saved, setSaved] = useState<AppSettings | null>(null);
  const [tools, setTools] = useState<Tools | null>(null);
  const [integration, setIntegration] = useState<Integration | null>(null);
  const [extFolder, setExtFolder] = useState<string | null>(null);
  const [ffFolder, setFfFolder] = useState<string | null>(null);

  useEffect(() => {
    void commands.getSettings().then((s) => {
      setSettings(s);
      setSaved(s);
    });
    void commands.toolsStatus().then(setTools);
    void commands.browserIntegrationStatus().then(setIntegration);
    void commands.extensionFolder("chromium").then(setExtFolder);
    void commands.extensionFolder("firefox").then(setFfFolder);
  }, []);

  const save = async () => {
    if (!settings) return;
    try {
      await commands.saveSettings(settings);
      setSaved(settings);
      notify("Settings saved");
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const integrate = async (install: boolean) => {
    try {
      setIntegration(install ? await commands.installBrowserIntegration() : await commands.uninstallBrowserIntegration());
      notify(install ? "Browser integration installed" : "Browser integration removed");
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const copy = (t: string) => void navigator.clipboard.writeText(t).then(() => notify("Copied"));

  return (
    <section className="view">
      <header className="view-header">
        <h1>Settings</h1>
      </header>

      {settings && (
        <div className="card">
          <h3>Downloads</h3>
          <Field
            label="Adapter routing"
            hint="Auto bonds all enabled adapters when 2 or more have internet. Use 'OS default route' behind a VPN with a kill switch — it blocks traffic that bypasses the tunnel."
          >
            <select value={settings.routing_mode} onChange={(e) => setSettings({ ...settings, routing_mode: e.target.value })}>
              <option value="auto">Auto</option>
              <option value="multi">Always bond adapters</option>
              <option value="system">OS default route only</option>
            </select>
          </Field>
          <Field label="Proxy" hint="Optional. socks5://[user:pass@]host:port or http://host:port. Tunnelled per adapter, so bonding still works.">
            <input value={settings.proxy} onChange={(e) => setSettings({ ...settings, proxy: e.target.value })} placeholder="socks5://127.0.0.1:1080" spellCheck={false} />
          </Field>
          <Field label="Default download folder" hint="Category sub-folders (Video, Music, …) are created inside it.">
            <input value={settings.default_dir} onChange={(e) => setSettings({ ...settings, default_dir: e.target.value })} />
          </Field>
          <footer>
            <Button small disabled={JSON.stringify(settings) === JSON.stringify(saved)} onClick={() => void save()}>
              Save
            </Button>
          </footer>
        </div>
      )}

      <AppearanceSettings />
      <ExtrasSettings />

      <div className="card">
        <h3>Browser integration</h3>
        <p className="muted">
          1. Install the bridge below. 2. In Chrome/Edge/Brave/Opera/Vivaldi open <code>chrome://extensions</code>, enable Developer mode, choose <em>Load unpacked</em> and
          pick the extension folder.
        </p>
        {integration && (
          <>
            <ul className="status-list">
              {integration.browsers.map((b) => (
                <li key={b.browser}>
                  {b.registered ? <CheckCircle2 size={15} className="ok" /> : <XCircle size={15} className="muted" />} {b.browser}
                </li>
              ))}
            </ul>
            <p className="muted small">
              Extension ID <code>{integration.extension_id}</code>
              {!integration.host_path && " · ui-native-host.exe not found next to the app (build it with cargo build -p ui-native-host)"}
            </p>
          </>
        )}
        {extFolder && (
          <p className="small">
            Extension folder: <code>{extFolder}</code>{" "}
            <IconButton title="Copy path" onClick={() => copy(extFolder)}>
              <Copy size={13} />
            </IconButton>
          </p>
        )}
        {ffFolder && (
          <p className="small">
            Firefox: open <code>about:debugging#/runtime/this-firefox</code> → <em>Load Temporary Add-on</em> → pick <code>manifest.json</code> in{" "}
            <code>{ffFolder}</code>{" "}
            <IconButton title="Copy path" onClick={() => copy(ffFolder)}>
              <Copy size={13} />
            </IconButton>
            <span className="muted"> (temporary add-ons are removed when Firefox restarts until the add-on is signed by Mozilla).</span>
          </p>
        )}
        <footer>
          <Button small variant="ghost" onClick={() => void integrate(false)}>
            Remove
          </Button>
          <Button small onClick={() => void integrate(true)}>
            Install / repair
          </Button>
        </footer>
      </div>

      <div className="card">
        <h3>Video tools</h3>
        <p className="muted">yt-dlp resolves video pages; ffmpeg merges audio + video. Install with <code>winget install yt-dlp.yt-dlp Gyan.FFmpeg</code>.</p>
        {tools && (
          <ul className="status-list">
            <li>
              {tools.ytdlp ? <CheckCircle2 size={15} className="ok" /> : <XCircle size={15} className="bad" />} yt-dlp{" "}
              <span className="muted small">{tools.ytdlp ?? "not found"}</span>
            </li>
            <li>
              {tools.ffmpeg ? <CheckCircle2 size={15} className="ok" /> : <XCircle size={15} className="bad" />} ffmpeg{" "}
              <span className="muted small">{tools.ffmpeg ?? "not found"}</span>
            </li>
          </ul>
        )}
      </div>

      <Categories />
    </section>
  );
}

function Categories() {
  const notify = useStore((s) => s.notify);
  const [cats, setCats] = useState<Category[]>([]);
  const load = () => void commands.listCategories().then(setCats);
  useEffect(load, []);

  const save = async (c: Category) => {
    try {
      await commands.saveCategory(c);
      load();
      notify(`Saved ${c.name}`);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <div className="card">
      <header>
        <h3>Categories</h3>
        <Button small variant="ghost" onClick={() => void save({ id: "", name: "New category", extensions: [], save_dir: null })}>
          <Plus size={14} /> Add
        </Button>
      </header>
      <p className="muted small">New downloads are sorted by file extension. Empty folder = &lt;default folder&gt;\&lt;name&gt;.</p>
      <div className="category-list">
        {cats.map((c) => (
          <CategoryRow key={c.id} c={c} onSave={(x) => void save(x)} onDelete={() => void commands.deleteCategory(c.id).then(load)} />
        ))}
      </div>
    </div>
  );
}

function CategoryRow({ c, onSave, onDelete }: { c: Category; onSave: (c: Category) => void; onDelete: () => void }) {
  const [name, setName] = useState(c.name);
  const [exts, setExts] = useState(c.extensions.join(" "));
  const [dir, setDir] = useState(c.save_dir ?? "");
  const dirty = name !== c.name || exts !== c.extensions.join(" ") || dir !== (c.save_dir ?? "");
  return (
    <div className="category">
      <input value={name} onChange={(e) => setName(e.target.value)} aria-label="Name" />
      <input value={exts} onChange={(e) => setExts(e.target.value)} aria-label="Extensions" spellCheck={false} />
      <input value={dir} onChange={(e) => setDir(e.target.value)} placeholder="(default)" aria-label="Folder" />
      <Button small disabled={!dirty} onClick={() => onSave({ ...c, name, extensions: exts.split(/[\s,]+/).filter(Boolean), save_dir: dir.trim() || null })}>
        Save
      </Button>
      <IconButton title="Delete category" onClick={onDelete}>
        <Trash2 size={14} />
      </IconButton>
    </div>
  );
}
