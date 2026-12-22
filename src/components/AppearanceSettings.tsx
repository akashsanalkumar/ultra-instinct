import { Check, Monitor, Moon, Sun } from "lucide-react";
import { useState } from "react";
import { ACCENTS, type Mode, type Theme, loadTheme, saveTheme } from "../lib/theme";
import { Toggle } from "./ui";

const MODES: { id: Mode; label: string; icon: typeof Sun }[] = [
  { id: "system", label: "Windows", icon: Monitor },
  { id: "dark", label: "Dark", icon: Moon },
  { id: "light", label: "Light", icon: Sun },
];

export function AppearanceSettings() {
  const [theme, setTheme] = useState<Theme>(loadTheme);
  const update = (patch: Partial<Theme>) => {
    const next = { ...theme, ...patch };
    setTheme(next);
    saveTheme(next);
  };
  return (
    <div className="card">
      <header>
        <h3>Appearance</h3>
      </header>
      <div className="field">
        <span className="field-label">Theme</span>
        <div className="segmented" role="radiogroup" aria-label="Theme">
          {MODES.map((m) => (
            <button key={m.id} role="radio" aria-checked={theme.mode === m.id} className={theme.mode === m.id ? "on" : ""} onClick={() => update({ mode: m.id })}>
              <m.icon size={14} /> {m.label}
            </button>
          ))}
        </div>
      </div>
      <div className="field">
        <span className="field-label">Accent colour</span>
        <div className="swatches" role="radiogroup" aria-label="Accent colour">
          {ACCENTS.map((a) => (
            <button
              key={a.id}
              role="radio"
              aria-checked={theme.accent === a.id}
              title={a.label}
              aria-label={a.label}
              className={`swatch ${theme.accent === a.id ? "on" : ""}`}
              style={{ background: `linear-gradient(135deg, ${a.a}, ${a.b})` }}
              onClick={() => update({ accent: a.id })}
            >
              {theme.accent === a.id && <Check size={14} />}
            </button>
          ))}
        </div>
      </div>
      <Toggle checked={theme.compact} onChange={(v) => update({ compact: v })} label="Compact rows (fit more downloads on screen)" />
    </div>
  );
}
