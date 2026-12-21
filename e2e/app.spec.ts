import { expect, test } from "@playwright/test";
import { installMock } from "./mock";

const calls = (page: import("@playwright/test").Page) => page.evaluate(() => (window as any).__calls as { cmd: string; args: any }[]);

test.beforeEach(async ({ page }) => {
  await page.addInitScript(installMock);
  await page.goto("/");
});

test("lists downloads with live per-adapter breakdown and toggles", async ({ page }) => {
  await expect(page.getByText("big.iso")).toBeVisible();
  await expect(page.getByText("done.zip")).toBeVisible();
  await expect(page.getByText("Downloading · 40.0%")).toBeVisible();

  await page.getByRole("button", { name: "Details" }).first().click();
  await expect(page.locator(".lane").filter({ hasText: "Wi-Fi" })).toBeVisible();
  await expect(page.locator(".lane").filter({ hasText: "Ethernet" })).toContainText("(38%)");

  // Turn the Ethernet adapter off for this download.
  await page.locator(".lane").filter({ hasText: "Ethernet" }).locator(".toggle").click();
  const c = await calls(page);
  expect(c.find((x) => x.cmd === "set_lane_enabled")?.args).toEqual({ id: "d1", ifIndex: 9, enabled: false });
});

test("backend events update the list live", async ({ page }) => {
  await expect(page.getByText("big.iso")).toBeVisible();
  await page.evaluate(() =>
    (window as any).__emit("download-changed", {
      type: "updated",
      download: {
        id: "d1", kind: "http", url: "u", file_name: "big.iso", save_dir: "x", total_bytes: 100, downloaded_bytes: 100,
        status: "completed", speed_bps: 0, eta_secs: null, error: null, queue_id: "main", category: null, lanes: [], created_at: 1,
      },
    }),
  );
  await page.getByRole("button", { name: /Completed/ }).click();
  await expect(page.getByText("big.iso")).toBeVisible();
});

test("add dialog sends URL, mirrors and queue", async ({ page }) => {
  await page.getByRole("button", { name: "Add", exact: true }).click();
  await page.getByPlaceholder("https://…").fill("https://cdn.example.com/file.iso");
  await page.locator("textarea").first().fill("https://mirror1.example.com/file.iso\nnot-a-url");
  await page.getByRole("button", { name: "Download", exact: true }).click();
  await expect(page.getByText("Added file.iso")).toBeVisible();
  const add = (await calls(page)).find((x) => x.cmd === "add_download")!;
  expect(add.args.request.url).toBe("https://cdn.example.com/file.iso");
  expect(add.args.request.mirrors).toEqual(["https://mirror1.example.com/file.iso"]);
  expect(add.args.request.queue_id).toBe("main");
});

test("network view shows adapters, caps and subnet warning", async ({ page }) => {
  await page.getByRole("button", { name: "Network & caps" }).click();
  await expect(page.getByText("Bonding 2 adapters")).toBeVisible();
  await expect(page.getByText("USB tether · if 12")).toBeVisible();
  await expect(page.getByText(/Shares subnet 192\.168\.42\.x/)).toBeVisible();
  await expect(page.getByText(/9\.0 GB of 10\.0 GB/)).toBeVisible();
});

test("site grabber crawls and queues the selected files", async ({ page }) => {
  await page.getByRole("button", { name: "Site Grabber" }).click();
  await page.getByPlaceholder("https://example.com/downloads/").fill("https://example.com/");
  await page.getByRole("button", { name: "Crawl", exact: true }).click();
  await expect(page.getByText("2 files · 3 pages")).toBeVisible();
  // Untick the PDF, queue the rest.
  await page.locator("label.check").filter({ hasText: "b.pdf" }).locator("input").uncheck();
  await page.getByRole("button", { name: "Queue 1 file" }).click();
  const batch = (await calls(page)).find((x) => x.cmd === "add_batch")!;
  expect(batch.args.requests).toEqual([{ url: "https://example.com/a.zip", referer: "https://example.com/", queue_id: "main" }]);
});

test("settings shows proxy, tools and browser status", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(page.getByPlaceholder("socks5://127.0.0.1:1080")).toBeVisible();
  await expect(page.getByText("C:\\tools\\yt-dlp.exe")).toBeVisible();
  await expect(page.getByText("Google Chrome / Opera")).toBeVisible();
});
