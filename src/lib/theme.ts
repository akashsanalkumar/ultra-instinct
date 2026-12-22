/** Appearance: colour mode (follows Windows by default) and accent colour. Stored locally. */
export type Mode = "system" | "dark" | "light";

export const ACCENTS = [
  { id: "indigo", label: "Indigo", a: "#5b7bff", b: "#9b5cfb" },
  { id: "blue", label: "Blue", a: "#2f8cff", b: "#22c1ee" },
  { id: "teal", label: "Teal", a: "#14b8a6", b: "#3b82f6" },
  { id: "green", label: "Green", a: "#22b573", b: "#9acd32" },
  { id: "rose", label: "Rose", a: "#f0508a", b: "#ff8a4c" },
  { id: "amber", label: "Amber", a: "#f59e0b", b: "#ef5b3c" },
] as const;

export type Theme = { mode: Mode; accent: (typeof ACCENTS)[number]["id"]; compact: boolean };
const KEY = "ui.theme";
const DEFAULT: Theme = { mode: "system", accent: "indigo", compact: false };

export function loadTheme(): Theme {
  try {
    const raw = JSON.parse(localStorage.getItem(KEY) ?? "{}") as Partial<Theme>;
    return {
      mode: raw.mode === "dark" || raw.mode === "light" ? raw.mode : "system",
      accent: ACCENTS.some((a) => a.id === raw.accent) ? (raw.accent as Theme["accent"]) : DEFAULT.accent,
      compact: raw.compact === true,
    };
  } catch {
    return DEFAULT;
  }
}

export function applyTheme(t: Theme) {
  const dark = t.mode === "dark" || (t.mode === "system" && matchMedia("(prefers-color-scheme: dark)").matches);
  const root = document.documentElement;
  root.dataset.theme = dark ? "dark" : "light";
  root.dataset.density = t.compact ? "compact" : "comfortable";
  const accent = ACCENTS.find((a) => a.id === t.accent) ?? ACCENTS[0];
  root.style.setProperty("--accent", accent.a);
  root.style.setProperty("--accent-2", accent.b);
}

export function saveTheme(t: Theme) {
  localStorage.setItem(KEY, JSON.stringify(t));
  applyTheme(t);
}

/** Apply the saved theme now and keep following Windows while the mode is "system". */
export function initTheme() {
  applyTheme(loadTheme());
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => applyTheme(loadTheme()));
}
