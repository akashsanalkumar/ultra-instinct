import { Volume2 } from "lucide-react";
import { useEffect, useState } from "react";
import { type ExtraSettings, commands, errorText } from "../lib/api";
import { type SoundKind, play } from "../lib/sounds";
import { useStore } from "../lib/store";
import { Button, Field, Toggle } from "./ui";

const BROWSERS = ["", "chrome", "edge", "firefox", "brave", "opera", "vivaldi", "chromium"];
const HOST_LIMITS = [0, 4, 8, 16, 32, 64];

/** Connection, archive, video and sound settings. They share one saved object. */
export function ExtrasSettings() {
  const notify = useStore((s) => s.notify);
  const setSounds = useStore((s) => s.setSounds);
  const [x, setX] = useState<ExtraSettings | null>(null);
  const [saved, setSaved] = useState<ExtraSettings | null>(null);

  useEffect(() => {
    void commands.getExtraSettings().then((s) => {
      setX(s);
      setSaved(s);
    });
  }, []);
  if (!x) return null;

  const dirty = JSON.stringify(x) !== JSON.stringify(saved);
  const save = async () => {
    try {
      const s = await commands.saveExtraSettings(x);
      setX(s);
      setSaved(s);
      setSounds(s.sounds);
      notify("Settings saved");
    } catch (e) {
      notify(errorText(e), true);
    }
  };
  const SaveBar = (
    <footer>
      <Button small disabled={!dirty} onClick={() => void save()}>
        Save
      </Button>
    </footer>
  );
  const v = x.video;
  const setV = (p: Partial<typeof v>) => setX({ ...x, video: { ...v, ...p } });
  const a = x.archives;
  const snd = x.sounds;
  const setSnd = (p: Partial<typeof snd>) => setX({ ...x, sounds: { ...snd, ...p } });
  const test = (k: SoundKind) => play(k, snd.volume);

  return (
    <>
      <div className="card">
        <h3>Connections</h3>
        <Field
          label="Max connections per server"
          hint="Across all adapters and downloads. Each adapter opens its own streams, so many adapters multiply the load on one server; most servers ban clients that open too many. Applies to multi-part HTTP downloads."
        >
          <select value={x.per_host_limit} onChange={(e) => setX({ ...x, per_host_limit: Number(e.target.value) })}>
            {HOST_LIMITS.map((n) => (
              <option key={n} value={n}>
                {n === 0 ? "Unlimited" : n}
              </option>
            ))}
          </select>
        </Field>
        {SaveBar}
      </div>

      <div className="card">
        <h3>Archives</h3>
        <Toggle checked={a.auto_extract} onChange={(c) => setX({ ...x, archives: { ...a, auto_extract: c } })} label="Extract finished archives into a folder next to them" />
        <Toggle checked={a.delete_after} disabled={!a.auto_extract} onChange={(c) => setX({ ...x, archives: { ...a, delete_after: c } })} label="Delete the archive after a successful extraction" />
        <Field label="Passwords to try" hint="One per line. .zip is extracted by Ultra Instinct itself; .7z, .rar, .tar.gz and others use 7-Zip if installed, otherwise Windows' built-in tar (no passwords).">
          <textarea
            rows={3}
            value={a.passwords.join("\n")}
            onChange={(e) => setX({ ...x, archives: { ...a, passwords: e.target.value.split("\n") } })}
            spellCheck={false}
            placeholder="(none)"
          />
        </Field>
        {SaveBar}
      </div>

      <div className="card">
        <h3>Video</h3>
        <p className="muted small">
          Plain downloads and subtitle files keep the fast multi-adapter engine. The options marked <em>yt-dlp</em> make yt-dlp download the video itself, which uses one connection.
        </p>
        <Toggle checked={v.write_subtitles} onChange={(c) => setV({ write_subtitles: c })} label="Save subtitles as a file next to the video" />
        <div className="grid2">
          <Field label="Subtitle languages" hint="e.g. en.*  or  en,fr">
            <input value={v.subtitle_langs} onChange={(e) => setV({ subtitle_langs: e.target.value })} spellCheck={false} />
          </Field>
          <Field label="Subtitle format">
            <select value={v.subtitle_format} onChange={(e) => setV({ subtitle_format: e.target.value })}>
              <option value="srt">srt</option>
              <option value="vtt">vtt</option>
              <option value="ass">ass</option>
            </select>
          </Field>
        </div>
        <Toggle checked={v.auto_subtitles} onChange={(c) => setV({ auto_subtitles: c })} label="Include auto-generated subtitles" />
        <Toggle checked={v.embed_subtitles} onChange={(c) => setV({ embed_subtitles: c })} label="Embed subtitles in the video (yt-dlp)" />
        <Field label="SponsorBlock (yt-dlp)" hint="Skip or mark sponsor, intro and outro segments on YouTube.">
          <select value={v.sponsorblock} onChange={(e) => setV({ sponsorblock: e.target.value })}>
            <option value="off">Off</option>
            <option value="remove">Cut segments out</option>
            <option value="mark">Mark as chapters</option>
          </select>
        </Field>
        <Toggle checked={v.embed_thumbnail} onChange={(c) => setV({ embed_thumbnail: c })} label="Embed the thumbnail as cover art (yt-dlp)" />
        <Toggle checked={v.embed_metadata} onChange={(c) => setV({ embed_metadata: c })} label="Embed title, artist and description (yt-dlp)" />
        <Toggle checked={v.embed_chapters} onChange={(c) => setV({ embed_chapters: c })} label="Embed chapters (yt-dlp)" />
        <Field label="File name template (yt-dlp)" hint="Must contain %(ext)s. Example: %(uploader)s - %(title)s.%(ext)s">
          <input value={v.file_template} onChange={(e) => setV({ file_template: e.target.value })} spellCheck={false} />
        </Field>
        <Field label="Use cookies from browser" hint="Lets yt-dlp reach videos that need you to be signed in. Close the browser first if it reports a locked cookie database.">
          <select value={v.cookies_from_browser} onChange={(e) => setV({ cookies_from_browser: e.target.value })}>
            {BROWSERS.map((b) => (
              <option key={b} value={b}>
                {b || "None"}
              </option>
            ))}
          </select>
        </Field>
        {SaveBar}
      </div>

      <div className="card">
        <h3>Sounds</h3>
        <Toggle checked={snd.enabled} onChange={(c) => setSnd({ enabled: c })} label="Play sounds" />
        {(
          [
            ["on_complete", "A download finishes", "complete"],
            ["on_queue_done", "A whole queue finishes", "queue"],
            ["on_failed", "A download fails", "failed"],
            ["on_added", "A download is added", "added"],
          ] as const
        ).map(([key, label, kind]) => (
          <div key={key} className="sound-row">
            <Toggle checked={snd[key]} disabled={!snd.enabled} onChange={(c) => setSnd({ [key]: c })} label={label} />
            <Button small variant="ghost" aria-label={`Test sound: ${label}`} onClick={() => test(kind)}>
              <Volume2 size={13} /> Test
            </Button>
          </div>
        ))}
        <Field label={`Volume · ${snd.volume}%`}>
          <input type="range" min={0} max={100} value={snd.volume} onChange={(e) => setSnd({ volume: Number(e.target.value) })} />
        </Field>
        {SaveBar}
      </div>
    </>
  );
}
