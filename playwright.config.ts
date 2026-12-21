import { defineConfig } from "@playwright/test";

// UI end-to-end tests: the real React app in Chromium with a mocked Tauri backend (e2e/mock.ts).
export default defineConfig({
  testDir: "e2e",
  timeout: 30_000,
  use: { baseURL: "http://localhost:1420", viewport: { width: 1300, height: 850 } },
  webServer: { command: "pnpm dev", url: "http://localhost:1420", reuseExistingServer: true, timeout: 60_000 },
});
