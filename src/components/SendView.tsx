import { open } from "@tauri-apps/plugin-dialog";
import { FolderOpen, Laptop, Plus, RefreshCw, Send as SendIcon, ShieldCheck, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { type ExtraSettings, type SendDevice, type SendStatus, type SendTransfer, commands, errorText, events } from "../lib/api";
import { bytes, percent, speed } from "../lib/format";
import { useStore } from "../lib/store";
import { Button, Empty, Field, IconButton, Progress, Toggle } from "./ui";

/** `AB12CD34…` -> `AB12-CD34`: short enough to read out and compare on both screens. */
export const shortCode = (fp: string) => `${fp.slice(0, 4)}-${fp.slice(4, 8)}`.toUpperCase();

const ACTIVE = ["waiting", "sending", "receiving"];
const STATUS_TEXT: Record<string, string> = {
  waiting: "Waiting for the other device to accept…",
  sending: "Sending",
  receiving: "Receiving",
  done: "Done",
  declined: "Declined",
  error: "Failed",
};

export function SendView() {
  const notify = useStore((s) => s.notify);
  const [settings, setSettings] = useState<ExtraSettings | null>(null);
  const [saved, setSaved] = useState<ExtraSettings | null>(null);
  const [status, setStatus] = useState<SendStatus | null>(null);
  const [devices, setDevices] = useState<SendDevice[]>([]);
  const [transfers, setTransfers] = useState<SendTransfer[]>([]);
  const [pin, setPin] = useState("");
  const [address, setAddress] = useState("");

  const refreshDevices = useCallback(() => void commands.sendDevices().then(setDevices), []);
  const refreshStatus = useCallback(() => void commands.sendStatus().then(setStatus), []);

  useEffect(() => {
    void commands.getExtraSettings().then((s) => {
      setSettings(s);
      setSaved(s);
    });
    refreshStatus();
    refreshDevices();
    void commands.sendTransfers().then(setTransfers);
    // Look for other devices only while this screen is open.
    void commands.sendScan(true).catch((e) => notify(errorText(e), true));
    let off: (() => void) | undefined;
    let closed = false;
    void events.sendChanged
      .listen((e) => {
        const ev = e.payload;
        if (ev.kind === "devices") refreshDevices();
        if (ev.kind === "transfer") {
          setTransfers((all) => (all.some((t) => t.id === ev.transfer.id) ? all.map((t) => (t.id === ev.transfer.id ? ev.transfer : t)) : [ev.transfer, ...all]));
        }
      })
      .then((u) => (closed ? u() : (off = u)));
    return () => {
      closed = true;
      off?.();
      void commands.sendScan(false).catch(() => undefined);
    };
  }, [notify, refreshDevices, refreshStatus]);

  const save = async (next: ExtraSettings) => {
    try {
      const s = await commands.saveExtraSettings(next);
      setSettings(s);
      setSaved(s);
      refreshStatus();
      notify("Saved");
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const sendTo = async (d: SendDevice) => {
    const picked = await open({ multiple: true, title: `Send to ${d.alias}` });
    const paths = picked == null ? [] : Array.isArray(picked) ? picked : [picked];
    if (paths.length === 0) return;
    try {
      const [started, firstErr] = await commands.sendFiles(d.id, paths, pin.trim() || null);
      if (firstErr) notify(firstErr, true);
      else notify(`Sending ${started} file${started === 1 ? "" : "s"} to ${d.alias}`);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const addDevice = async () => {
    try {
      const d = await commands.sendAddDevice(address);
      setAddress("");
      refreshDevices();
      notify(`Added ${d.alias}`);
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  const s = settings?.send;
  const dirty = JSON.stringify(settings) !== JSON.stringify(saved);

  return (
    <section className="view">
      <header className="view-header">
        <h1>Send</h1>
      </header>
      <p className="muted">Send files to another PC running Ultra Instinct on the same network. Files are encrypted, and the receiver has to accept them.</p>

      {settings && s && (
        <div className="card">
          <h3>This device</h3>
          <Toggle
            checked={s.enabled}
            onChange={(c) => void save({ ...settings, send: { ...s, enabled: c } })}
            label="Receive files from other devices"
          />
          {s.enabled && status?.listening && (
            <p className="small">
              <ShieldCheck size={14} className="ok" /> Listening. Your code is <strong>{shortCode(status.fingerprint)}</strong>
              {status.addresses.length > 0 && (
                <span className="muted"> · other devices can also add you by address: {status.addresses.join(", ")}</span>
              )}
            </p>
          )}
          {!s.enabled && <p className="muted small">Off: this device doesn't listen on the network. Turn it on to receive; Windows may ask you to allow Ultra Instinct on private networks.</p>}
          <div className="grid2">
            <Field label="Device name" hint="What other devices see.">
              <input value={s.alias} maxLength={40} onChange={(e) => setSettings({ ...settings, send: { ...s, alias: e.target.value } })} />
            </Field>
            <Field label="PIN (optional)" hint="Senders who type it are accepted without a prompt. Use 6 or more digits.">
              <input value={s.pin} inputMode="numeric" autoComplete="off" onChange={(e) => setSettings({ ...settings, send: { ...s, pin: e.target.value } })} />
            </Field>
          </div>
          <Field label="Save received files to" hint="Empty = a Received folder inside your download folder.">
            <input value={s.folder} onChange={(e) => setSettings({ ...settings, send: { ...s, folder: e.target.value } })} placeholder="(default)" />
          </Field>
          <footer>
            <Button small disabled={!dirty} onClick={() => void save(settings)}>
              Save
            </Button>
          </footer>
        </div>
      )}

      <div className="card">
        <header>
          <div className="header-title">
          <h3>Nearby devices</h3>
          <Button
            small
            variant="ghost"
            onClick={() =>
              void commands
                .sendScan(false)
                .then(() => commands.sendScan(true))
                .then(refreshDevices)
                .catch((e) => notify(errorText(e), true))
            }
          >
            <RefreshCw size={14} /> Rescan
          </Button>
          </div>
          <Field label="PIN for the other device (if it has one)">
            <input value={pin} onChange={(e) => setPin(e.target.value)} inputMode="numeric" autoComplete="off" aria-label="PIN for the other device" />
          </Field>
        </header>
        {devices.length === 0 ? (
          <Empty>No devices found yet. On the other PC, open Send and turn on "Receive files". Both must be on the same network.</Empty>
        ) : (
          <ul className="device-list">
            {devices.map((d) => (
              <li key={d.id} className="device">
                <Laptop size={18} />
                <div>
                  <strong>{d.alias}</strong>
                  <div className="muted small">
                    {d.address} · code {shortCode(d.fingerprint)}
                  </div>
                </div>
                <Button small onClick={() => void sendTo(d)}>
                  <SendIcon size={13} /> Send files…
                </Button>
              </li>
            ))}
          </ul>
        )}
        <div className="add-device">
          <input value={address} onChange={(e) => setAddress(e.target.value)} placeholder="192.168.1.20:53333" aria-label="Device address" spellCheck={false} />
          <Button small variant="ghost" disabled={!address.trim()} onClick={() => void addDevice()}>
            <Plus size={14} /> Add by address
          </Button>
        </div>
        <p className="muted small">Compare the code on both screens to make sure you're talking to the right device.</p>
      </div>

      <div className="card">
        <header>
          <h3>Transfers</h3>
          {transfers.some((t) => !ACTIVE.includes(t.status)) && (
            <Button small variant="ghost" onClick={() => void commands.sendClearFinished().then(() => setTransfers((all) => all.filter((t) => ACTIVE.includes(t.status))))}>
              <Trash2 size={13} /> Clear finished
            </Button>
          )}
        </header>
        {transfers.length === 0 ? (
          <Empty>Nothing sent or received yet.</Empty>
        ) : (
          <ul className="transfer-list">
            {transfers.map((t) => (
              <TransferRow key={t.id} t={t} />
            ))}
          </ul>
        )}
      </div>
    </section>
  );
}

function TransferRow({ t }: { t: SendTransfer }) {
  const active = ACTIVE.includes(t.status);
  const pct = percent(t.done, t.size);
  // Speed from successive progress updates, smoothed so it doesn't jitter.
  const last = useRef<{ at: number; done: number; rate: number }>({ at: 0, done: 0, rate: 0 });
  const now = Date.now();
  if (active && t.done !== last.current.done) {
    const dt = (now - last.current.at) / 1000;
    if (last.current.at && dt > 0 && t.done > last.current.done) {
      const inst = (t.done - last.current.done) / dt;
      last.current.rate = last.current.rate ? last.current.rate * 0.7 + inst * 0.3 : inst;
    }
    last.current.at = now;
    last.current.done = t.done;
  }
  const rate = active && now - last.current.at < 3000 ? last.current.rate : 0;
  return (
    <li className={`transfer ${t.status}`}>
      <div className="transfer-main">
        <span className="ellipsis" title={t.file_name}>
          <strong>{t.file_name}</strong>
        </span>
        <span className="muted small">
          {t.direction === "incoming" ? "from" : "to"} {t.peer} · {bytes(t.size)}
        </span>
        <Progress value={t.status === "done" ? 100 : t.status === "waiting" ? null : (pct ?? 0)} state={t.status === "error" || t.status === "declined" ? "error" : t.status} />
        <span className={`small ${t.error ? "error-text" : "muted"}`} title={t.error ?? ""}>
          {t.error ?? STATUS_TEXT[t.status] ?? t.status}
          {(t.status === "sending" || t.status === "receiving") && pct != null && ` · ${pct.toFixed(0)}%`}
          {(t.status === "sending" || t.status === "receiving") && rate > 0 && ` · ${speed(rate)}`}
        </span>
      </div>
      {active ? (
        <IconButton title="Cancel" onClick={() => void commands.sendCancel(t.id)}>
          <X size={15} />
        </IconButton>
      ) : (
        t.direction === "incoming" &&
        t.status === "done" && (
          <IconButton title="Show in folder" onClick={() => void commands.sendShowFile(t.id)}>
            <FolderOpen size={15} />
          </IconButton>
        )
      )}
    </li>
  );
}

/** Asks before accepting a file from another device. Shown from anywhere in the app. */
export function OfferPrompts() {
  const offers = useStore((s) => s.offers);
  const removeOffer = useStore((s) => s.removeOffer);
  const notify = useStore((s) => s.notify);
  const offer = offers[0];
  if (!offer) return null;
  const answer = async (accept: boolean) => {
    removeOffer(offer.id);
    try {
      await commands.sendRespond(offer.id, accept);
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  return (
    <div className="modal-backdrop">
      <div className="modal" role="dialog" aria-label="Incoming file">
        <header>
          <h2>Incoming file</h2>
        </header>
        <p>
          <strong>{offer.from_alias}</strong> <span className="muted">({offer.from_address})</span> wants to send you:
        </p>
        <p className="offer-file">
          {offer.file_name} <span className="muted">· {bytes(offer.size)}</span>
        </p>
        <p className="muted small">Only accept files you expect. Received files are saved to your Received folder and are not opened.</p>
        {offers.length > 1 && <p className="muted small">{offers.length - 1} more waiting.</p>}
        <footer>
          <Button variant="ghost" onClick={() => void answer(false)}>
            Decline
          </Button>
          <Button onClick={() => void answer(true)}>Accept</Button>
        </footer>
      </div>
    </div>
  );
}


