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

/** Toggles are styled checkboxes: click the label, not the hidden input. */
const toggle = (page: import("@playwright/test").Page, text: string) => page.locator("label.toggle").filter({ hasText: text }).click();

test("settings: connection limit, archives, video and sounds save as one object", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByLabel("Max connections per server").selectOption("32");
  await toggle(page, "Extract finished archives into a folder next to them");
  await page.getByPlaceholder("(none)").fill("hunter2\nswordfish");
  await page.getByLabel("SponsorBlock (yt-dlp)").selectOption("remove");
  await toggle(page, "Save subtitles as a file next to the video");
  await toggle(page, "A download is added");
  // Every extras card shares one object, so any of their Save buttons saves everything.
  await page.locator(".card").filter({ hasText: "Max connections per server" }).getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText("Settings saved")).toBeVisible();
  const saved = (await calls(page)).filter((x) => x.cmd === "save_extra_settings").at(-1)!.args.settings;
  expect(saved.per_host_limit).toBe(32);
  expect(saved.archives).toEqual({ auto_extract: true, delete_after: false, passwords: ["hunter2", "swordfish"] });
  expect(saved.video.sponsorblock).toBe("remove");
  expect(saved.video.write_subtitles).toBe(true);
  expect(saved.sounds.on_added).toBe(true);
});

test("send: lists nearby devices and sends the picked files with the PIN", async ({ page }) => {
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByText("Living room PC")).toBeVisible();
  await expect(page.getByText(/code 0F9E-8D7C/)).toBeVisible();
  expect((await calls(page)).some((x) => x.cmd === "send_scan" && x.args.on === true)).toBe(true);

  await page.getByLabel("PIN for the other device").fill("482913");
  await page.getByRole("button", { name: /Send files/ }).click();
  await expect(page.getByText("Sending 2 files to Living room PC")).toBeVisible();
  const sent = (await calls(page)).find((x) => x.cmd === "send_files")!;
  expect(sent.args).toEqual({ deviceId: "dev1", paths: ["C:\\Users\\me\\a.zip", "C:\\Users\\me\\b.txt"], pin: "482913" });

  // Progress arrives as backend events.
  await page.evaluate(() =>
    (window as any).__emit("send-changed", {
      kind: "transfer",
      transfer: { id: "t1", direction: "outgoing", peer: "Living room PC", file_name: "a.zip", size: 1000, done: 500, status: "sending", error: null, path: null },
    }),
  );
  await expect(page.getByText("Sending · 50%")).toBeVisible();
});

test("send: receiving is off by default and turning it on saves the setting", async ({ page }) => {
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByText(/doesn't listen on the network/)).toBeVisible();
  await toggle(page, "Receive files from other devices");
  await expect(page.getByText(/Your code is/)).toBeVisible();
  const saved = (await calls(page)).filter((x) => x.cmd === "save_extra_settings").at(-1)!.args.settings;
  expect(saved.send.enabled).toBe(true);
});

test("an incoming offer asks first and the answer reaches the backend", async ({ page }) => {
  await expect(page.getByText("big.iso")).toBeVisible();
  await page.evaluate(() =>
    (window as any).__emit("send-changed", {
      kind: "offer",
      offer: { id: "o1", from_alias: "Dad's laptop", from_address: "192.168.1.44", file_name: "holiday.zip", size: 5_000_000 },
    }),
  );
  const dialog = page.getByRole("dialog", { name: "Incoming file" });
  await expect(dialog).toContainText("Dad's laptop");
  await expect(dialog).toContainText("holiday.zip");
  await dialog.getByRole("button", { name: "Decline" }).click();
  await expect(dialog).toBeHidden();
  const r = (await calls(page)).find((x) => x.cmd === "send_respond")!;
  expect(r.args).toEqual({ offerId: "o1", accept: false });
});

test("a finished download plays a sound, and extraction problems are shown", async ({ page }) => {
  await expect(page.getByText("big.iso")).toBeVisible();
  await page.evaluate(() => {
    const w = window as any;
    w.__beeps = 0;
    w.AudioContext = class {
      currentTime = 0; state = "running"; destination = {};
      resume() {}
      createGain() { return { gain: { setValueAtTime() {}, exponentialRampToValueAtTime() {} }, connect: () => ({ connect() {} }) }; }
      createOscillator() { w.__beeps++; return { type: "", frequency: { value: 0 }, connect: () => ({ connect() {} }), start() {}, stop() {} }; }
    };
  });
  const done = {
    id: "d1", kind: "http", url: "u", file_name: "big.iso", save_dir: "x", total_bytes: 100, downloaded_bytes: 100,
    status: "completed", speed_bps: 0, eta_secs: null, error: "Extraction failed: the archive is password protected", queue_id: "main", category: null, lanes: [], created_at: 1,
  };
  await page.evaluate((d) => (window as any).__emit("download-changed", { type: "updated", download: d }), done);
  await expect.poll(() => page.evaluate(() => (window as any).__beeps)).toBeGreaterThan(0);
  await expect(page.getByText("Extraction failed: the archive is password protected")).toBeVisible();
});

test("search filters the list and the theme choice is applied and remembered", async ({ page }) => {
  await page.getByLabel("Search downloads").fill("done");
  await expect(page.getByText("done.zip")).toBeVisible();
  await expect(page.getByText("big.iso")).toHaveCount(0);
  await page.getByLabel("Search downloads").fill("nothing-like-this");
  await expect(page.getByText("No match for")).toBeVisible();

  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("radio", { name: "Light" }).click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await page.getByRole("radio", { name: "Rose" }).click();
  await page.reload();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  expect(await page.evaluate(() => document.documentElement.style.getPropertyValue("--accent"))).toBe("#f0508a");
});
