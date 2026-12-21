// Builds the extension for Chromium (MV3 service worker) and Firefox (MV3 event page).
//   node extension/build.mjs [--watch]
//   -> extension/dist/chromium, extension/dist/firefox
import { build, context } from "esbuild";
import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const watch = process.argv.includes("--watch");
const base = JSON.parse(readFileSync(join(here, "manifest.json"), "utf8"));

const targets = {
  chromium: { manifest: base, target: "chrome116" },
  firefox: {
    manifest: (() => {
      const m = structuredClone(base);
      delete m.key; // Chromium-only: pins the extension ID
      delete m.minimum_chrome_version;
      m.background = { scripts: ["background.js"], type: "module" };
      m.browser_specific_settings = { gecko: { id: "ultrainstinct@ultrainstinct.dev", strict_min_version: "128.0" } };
      return m;
    })(),
    target: "firefox128",
  },
};

for (const [name, t] of Object.entries(targets)) {
  const out = join(here, "dist", name);
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  cpSync(join(here, "static"), out, { recursive: true });
  writeFileSync(join(out, "manifest.json"), JSON.stringify(t.manifest, null, 2));
  const options = {
    entryPoints: ["background", "content", "popup", "options"].map((n) => join(here, "src", `${n}.ts`)),
    outdir: out,
    bundle: true,
    format: "esm",
    target: t.target,
    sourcemap: watch ? "inline" : false,
    minify: !watch,
    logLevel: "warning",
  };
  if (watch) await (await context(options)).watch();
  else await build(options);
  console.log(`Extension built: ${out}`);
}
