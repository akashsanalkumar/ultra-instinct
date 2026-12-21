// Notification sounds, synthesised with Web Audio so no sound files ship with the app.
import type { SoundSettings } from "./api";

export type SoundKind = "complete" | "failed" | "queue" | "added";

/** [frequency Hz, length in seconds] for each note. */
const PATTERNS: Record<SoundKind, [number, number][]> = {
  complete: [[659, 0.09], [880, 0.18]],
  failed: [[330, 0.14], [247, 0.26]],
  queue: [[523, 0.09], [659, 0.09], [784, 0.09], [1047, 0.22]],
  added: [[988, 0.06]],
};

let ctx: AudioContext | null = null;

/** Play `kind` at `volume` (0-100). Silently does nothing where audio is unavailable. */
export function play(kind: SoundKind, volume: number) {
  try {
    const AC = window.AudioContext;
    if (!AC || volume <= 0) return;
    ctx ??= new AC();
    if (ctx.state === "suspended") void ctx.resume();
    let t = ctx.currentTime + 0.01;
    const peak = Math.min(1, volume / 100) * 0.3;
    for (const [freq, len] of PATTERNS[kind]) {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "triangle";
      osc.frequency.value = freq;
      gain.gain.setValueAtTime(0.0001, t);
      gain.gain.exponentialRampToValueAtTime(peak, t + 0.01);
      gain.gain.exponentialRampToValueAtTime(0.0001, t + len);
      osc.connect(gain).connect(ctx.destination);
      osc.start(t);
      osc.stop(t + len + 0.02);
      t += len * 0.9;
    }
  } catch {
    /* no audio device: ignore */
  }
}

interface Snap {
  status: string;
  queue_id: string;
  created_at: number;
}

/**
 * Which sound (if any) a download change should make. `others` are the other downloads,
 * used to tell "this one finished" from "the whole queue finished".
 */
export function soundFor(
  prev: Snap | undefined,
  cur: Snap,
  others: Snap[],
  cfg: SoundSettings,
  nowSecs = Date.now() / 1000,
): SoundKind | null {
  if (!cfg.enabled) return null;
  // Downloads restored at startup also emit events: only a recently created one counts as "added".
  const fresh = nowSecs - cur.created_at < 15;
  if (cur.status === "error" && prev?.status !== "error") return cfg.on_failed ? "failed" : null;
  if (cur.status === "completed" && (prev ? prev.status !== "completed" : fresh)) {
    const queueBusy = others.some((o) => o.queue_id === cur.queue_id && ["queued", "probing", "downloading"].includes(o.status));
    if (!queueBusy && cfg.on_queue_done) return "queue";
    return cfg.on_complete ? "complete" : null;
  }
  if (!prev && fresh && ["queued", "probing", "downloading"].includes(cur.status)) return cfg.on_added ? "added" : null;
  return null;
}
