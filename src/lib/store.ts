import { create } from "zustand";
import { type Download, type QueueInfo, type VideoRequest, commands, events } from "./api";

interface State {
  downloads: Record<string, Download>;
  queues: QueueInfo[];
  /** A pending "choose quality" request from the browser extension. */
  videoRequest: VideoRequest | null;
  toast: { text: string; error: boolean } | null;
  load: () => Promise<void>;
  loadQueues: () => Promise<void>;
  setVideoRequest: (r: VideoRequest | null) => void;
  notify: (text: string, error?: boolean) => void;
}

export const useStore = create<State>((set) => ({
  downloads: {},
  queues: [],
  videoRequest: null,
  toast: null,
  load: async () => {
    const list = await commands.listDownloads();
    set({ downloads: Object.fromEntries(list.map((d) => [d.id, d])) });
  },
  loadQueues: async () => set({ queues: await commands.listQueues() }),
  setVideoRequest: (r) => set({ videoRequest: r }),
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
    useStore.setState((s) => {
      const downloads = { ...s.downloads };
      if (ev.type === "updated") downloads[ev.download.id] = ev.download;
      else delete downloads[ev.id];
      return { downloads };
    });
  });
  await events.videoRequest.listen((e) => useStore.getState().setVideoRequest(e.payload));
}
