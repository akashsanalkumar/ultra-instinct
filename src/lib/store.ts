import { create } from "zustand";
import { type Download, type IncomingOffer, type QueueInfo, type SoundSettings, type VideoRequest, commands, events } from "./api";
import { play, soundFor } from "./sounds";

interface State {
  downloads: Record<string, Download>;
  queues: QueueInfo[];
  /** A pending "choose quality" request from the browser extension. */
  videoRequest: VideoRequest | null;
  /** Files other devices want to send here, waiting for a yes or no. */
  offers: IncomingOffer[];
  sounds: SoundSettings | null;
  toast: { text: string; error: boolean } | null;
  load: () => Promise<void>;
  loadQueues: () => Promise<void>;
  setVideoRequest: (r: VideoRequest | null) => void;
  setSounds: (s: SoundSettings) => void;
  removeOffer: (id: string) => void;
  notify: (text: string, error?: boolean) => void;
}

export const useStore = create<State>((set) => ({
  downloads: {},
  queues: [],
  videoRequest: null,
  offers: [],
  sounds: null,
  toast: null,
  load: async () => {
    const list = await commands.listDownloads();
    set({ downloads: Object.fromEntries(list.map((d) => [d.id, d])) });
  },
  loadQueues: async () => set({ queues: await commands.listQueues() }),
  setVideoRequest: (r) => set({ videoRequest: r }),
  setSounds: (sounds) => set({ sounds }),
  removeOffer: (id) => set((s) => ({ offers: s.offers.filter((o) => o.id !== id) })),
  notify: (text, error = false) => {
    set({ toast: { text, error } });
    setTimeout(() => set((s) => (s.toast?.text === text ? { toast: null } : s)), 4000);
  },
}));

let subscribed = false;
/** Subscribe once to backend events. */
export async function subscribe() {
  if (subscribed) return;
  subscribed = true;
  await events.downloadChanged.listen((e) => {
    const ev = e.payload;
    const { downloads, sounds } = useStore.getState();
    if (ev.type === "updated" && sounds) {
      const others = Object.values(downloads).filter((d) => d.id !== ev.download.id);
      const kind = soundFor(downloads[ev.download.id], ev.download, others, sounds);
      if (kind) play(kind, sounds.volume);
    }
    useStore.setState((s) => {
      const downloads = { ...s.downloads };
      if (ev.type === "updated") downloads[ev.download.id] = ev.download;
      else delete downloads[ev.id];
      return { downloads };
    });
  });
  await events.videoRequest.listen((e) => useStore.getState().setVideoRequest(e.payload));
  await events.sendChanged.listen((e) => {
    const ev = e.payload;
    if (ev.kind === "offer") {
      useStore.setState((s) => (s.offers.some((o) => o.id === ev.offer.id) ? s : { offers: [...s.offers, ev.offer] }));
    }
  });
  // Settings and any offer that arrived before we were listening.
  void commands.getExtraSettings().then((x) => useStore.getState().setSounds(x.sounds));
  void commands.sendPendingOffers().then((offers) => useStore.setState({ offers }));
}
