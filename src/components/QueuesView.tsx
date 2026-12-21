import { Plus, Trash2 } from "lucide-react";
import { useState } from "react";
import { type QueueInfo, commands, errorText } from "../lib/api";
import { MB, minutesToTime, timeToMinutes } from "../lib/format";
import { useStore } from "../lib/store";
import { Button, Field, IconButton, Toggle } from "./ui";

const DAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

export function QueuesView() {
  const queues = useStore((s) => s.queues);
  const loadQueues = useStore((s) => s.loadQueues);
  const notify = useStore((s) => s.notify);

  const add = async () => {
    try {
      await commands.saveQueue({
        id: "",
        name: "Night batch",
        max_concurrent: 2,
        speed_limit_bps: 0,
        schedule: { enabled: true, start_minute: 23 * 60, end_minute: 7 * 60, days: [] },
      });
      await loadQueues();
    } catch (e) {
      notify(errorText(e), true);
    }
  };

  return (
    <section className="view">
      <header className="view-header">
        <div>
          <h1>Queues</h1>
          <p className="muted">Each queue runs up to N downloads at once, can share a speed limit, and can be limited to a time window.</p>
        </div>
        <Button onClick={() => void add()}>
          <Plus size={16} /> New queue
        </Button>
      </header>
      <div className="cards">
        {queues.map((q) => (
          <QueueCard key={q.id} queue={q} />
        ))}
      </div>
    </section>
  );
}

function QueueCard({ queue }: { queue: QueueInfo }) {
  const loadQueues = useStore((s) => s.loadQueues);
  const notify = useStore((s) => s.notify);
  const [q, setQ] = useState(queue);
  const dirty = JSON.stringify(q) !== JSON.stringify(queue);

  const save = async () => {
    try {
      await commands.saveQueue(q);
      await loadQueues();
      notify(`Saved ${q.name}`);
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  const remove = async () => {
    if (!(await confirm(`Delete queue "${q.name}"? Its downloads move to Main.`))) return;
    try {
      await commands.deleteQueue(q.id);
      await loadQueues();
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  const s = q.schedule;

  return (
    <div className="card">
      <header>
        <input className="title-input" value={q.name} onChange={(e) => setQ({ ...q, name: e.target.value })} />
        {q.id !== "main" && (
          <IconButton title="Delete queue" onClick={() => void remove()}>
            <Trash2 size={15} />
          </IconButton>
        )}
      </header>
      <div className="grid2">
        <Field label="Downloads at once">
          <input type="number" min={1} max={32} value={q.max_concurrent} onChange={(e) => setQ({ ...q, max_concurrent: Number(e.target.value) || 1 })} />
        </Field>
        <Field label="Speed limit (MB/s)" hint="0 = unlimited; shared by the whole queue.">
          <input
            type="number"
            min={0}
            step={0.5}
            value={q.speed_limit_bps / MB}
            onChange={(e) => setQ({ ...q, speed_limit_bps: Math.round((Number(e.target.value) || 0) * MB) })}
          />
        </Field>
      </div>
      <Toggle checked={s.enabled} onChange={(v) => setQ({ ...q, schedule: { ...s, enabled: v } })} label="Only run during a time window" />
      {s.enabled && (
        <>
          <div className="grid2">
            <Field label="From">
              <input type="time" value={minutesToTime(s.start_minute)} onChange={(e) => setQ({ ...q, schedule: { ...s, start_minute: timeToMinutes(e.target.value) } })} />
            </Field>
            <Field label="Until" hint="Earlier than 'From' = overnight.">
              <input type="time" value={minutesToTime(s.end_minute)} onChange={(e) => setQ({ ...q, schedule: { ...s, end_minute: timeToMinutes(e.target.value) } })} />
            </Field>
          </div>
          <div className="days">
            {DAYS.map((d, i) => {
              const on = s.days.length === 0 || s.days.includes(i);
              return (
                <button
                  key={d}
                  className={`day ${on ? "on" : ""}`}
                  onClick={() => {
                    const cur = s.days.length === 0 ? [0, 1, 2, 3, 4, 5, 6] : s.days;
                    const next = on ? cur.filter((x) => x !== i) : [...cur, i].sort();
                    setQ({ ...q, schedule: { ...s, days: next.length === 7 ? [] : next } });
                  }}
                >
                  {d}
                </button>
              );
            })}
          </div>
        </>
      )}
      <footer>
        <Button small disabled={!dirty} onClick={() => void save()}>
          Save
        </Button>
      </footer>
    </div>
  );
}
