import { AlertTriangle, Cable, RefreshCw, Smartphone, Wifi } from "lucide-react";
import { useEffect, useState } from "react";
import { type Adapter, commands, errorText } from "../lib/api";
import { GB, bytes } from "../lib/format";
import { useStore } from "../lib/store";
import { Button, Empty, Field, IconButton, Progress, Toggle } from "./ui";

const KIND = {
  wifi: { icon: Wifi, label: "Wi-Fi" },
  ethernet: { icon: Cable, label: "Ethernet" },
  usb_tether: { icon: Smartphone, label: "USB tether" },
  other: { icon: Cable, label: "Other" },
} as const;

export function NetworkView() {
  const notify = useStore((s) => s.notify);
  const [adapters, setAdapters] = useState<Adapter[] | null>(null);
  const [routing, setRouting] = useState("auto");

  const load = async () => {
    try {
      setAdapters(await commands.listAdapters());
      setRouting((await commands.getSettings()).routing_mode);
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  useEffect(() => {
    void load();
    const t = setInterval(() => void load(), 5000);
    return () => clearInterval(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const usable = adapters?.filter((a) => a.info.has_gateway && a.info.ipv4.length > 0) ?? [];
  const active = usable.filter((a) => a.settings.enabled);
  const mode =
    routing === "system" ? "OS default route only" : routing === "multi" || active.length >= 2 ? `Bonding ${active.length} adapter${active.length === 1 ? "" : "s"}` : "OS default route (one usable adapter)";

  return (
    <section className="view">
      <header className="view-header">
        <div>
          <h1>Network & data caps</h1>
          <p className="muted">
            {mode}. Routing mode is in Settings. Usage counts every byte downloaded through each adapter.
          </p>
        </div>
        <IconButton title="Refresh" onClick={() => void load()}>
          <RefreshCw size={16} />
        </IconButton>
      </header>
      {adapters === null ? (
        <Empty>Scanning adapters…</Empty>
      ) : adapters.length === 0 ? (
        <Empty>No active network adapters.</Empty>
      ) : (
        <div className="cards">
          {adapters.map((a) => (
            <AdapterCard key={a.info.mac + a.info.if_index} a={a} onSaved={() => void load()} />
          ))}
        </div>
      )}
    </section>
  );
}

function AdapterCard({ a, onSaved }: { a: Adapter; onSaved: () => void }) {
  const notify = useStore((s) => s.notify);
  const [s, setS] = useState(a.settings);
  useEffect(() => setS(a.settings), [a.settings]);
  const dirty = JSON.stringify(s) !== JSON.stringify(a.settings);
  const K = KIND[a.info.kind];
  const usable = a.info.has_gateway && a.info.ipv4.length > 0;
  const capPct = s.cap_bytes ? Math.min(100, (a.used_bytes / s.cap_bytes) * 100) : null;

  const save = async () => {
    try {
      await commands.saveAdapterSettings(s);
      notify(`Saved ${a.info.friendly_name}`);
      onSaved();
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <div className={`card adapter ${usable ? "" : "inactive"}`}>
      <header>
        <div className="adapter-title">
          <K.icon size={18} />
          <div>
            <strong>{a.info.friendly_name}</strong>
            <p className="muted small">
              {K.label} · if {a.info.if_index} · {a.info.mac}
            </p>
          </div>
        </div>
        <Toggle checked={s.enabled} onChange={(v) => setS({ ...s, enabled: v })} />
      </header>
      <p className="muted small">
        {a.info.ipv4.join(", ") || "no IPv4"}
        {a.info.link_speed_bps > 0 && ` · link ${(a.info.link_speed_bps / 1e6).toFixed(0)} Mbps`}
        {!a.info.has_gateway && " · no gateway (not used)"}
      </p>
      {a.warning && (
        <p className="warning">
          <AlertTriangle size={14} /> {a.warning}
        </p>
      )}
      <div className="grid2">
        <Field label="Parallel streams">
          <select value={s.streams} onChange={(e) => setS({ ...s, streams: Number(e.target.value) })}>
            {[1, 2, 4, 8, 16, 32].map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
            {![1, 2, 4, 8, 16, 32].includes(s.streams) && <option value={s.streams}>{s.streams}</option>}
          </select>
        </Field>
        <Field label="Data cap (GB)" hint="Empty = no cap.">
          <input
            type="number"
            min={0}
            step={0.5}
            value={s.cap_bytes != null ? +(s.cap_bytes / GB).toFixed(2) : ""}
            onChange={(e) => setS({ ...s, cap_bytes: e.target.value === "" ? null : Math.round(Number(e.target.value) * GB) })}
          />
        </Field>
        <Field label="Cap period">
          <select value={s.cap_period} onChange={(e) => setS({ ...s, cap_period: e.target.value as typeof s.cap_period })}>
            <option value="daily">Daily</option>
            <option value="weekly">Weekly</option>
            <option value="monthly">Monthly</option>
          </select>
        </Field>
      </div>
      <Toggle checked={s.overflow_only} onChange={(v) => setS({ ...s, overflow_only: v })} label="Overflow only (help with the tail end; good for metered tethers)" />
      <div className="usage">
        <span className="muted small">
          Used this {s.cap_period.replace("ly", "").replace("dai", "day")}: {bytes(a.used_bytes)}
          {s.cap_bytes != null && ` of ${bytes(s.cap_bytes)}`}
        </span>
        {capPct != null && <Progress value={capPct} state={capPct >= 100 ? "error" : capPct > 85 ? "paused" : "downloading"} />}
      </div>
      <footer>
        <Button
          small
          variant="ghost"
          onClick={() =>
            void commands
              .resetAdapterUsage(a.info.mac)
              .then(onSaved)
              .catch((e) => notify(errorText(e), true))
          }
        >
          Reset usage
        </Button>
        <Button small disabled={!dirty} onClick={() => void save()}>
          Save
        </Button>
      </footer>
    </div>
  );
}
