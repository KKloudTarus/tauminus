// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/* eslint-disable no-await-in-loop -- Native restarts and recovery choices must run in order. */

import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { createRequire } from "node:module";
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";

import { launchStateNoticeProfile } from "./state-notice-native-profile.mjs";

const [exePath, desktopPath, outPath] = process.argv.slice(2);
assert.equal(process.platform, "win32", "This job requires the Windows native app");
assert.ok(
  exePath && desktopPath && outPath,
  "Usage: node scripts/check-state-notice-windows.mjs <exe> <desktop-directory> <new-output-directory>",
);
const exe = path.resolve(exePath);
const desktop = path.resolve(desktopPath);
const out = path.resolve(outPath);
const normalArgument = process.argv
  .slice(5)
  .find((arg) => arg.startsWith("--normal-webview-folder="));
const normalFolder = normalArgument?.slice("--normal-webview-folder=".length);
for (const option of process.argv.slice(5)) {
  assert.ok(
    option === "--disposable-account" || option.startsWith("--normal-webview-folder="),
    "Unknown native job option",
  );
}
assert.ok(
  normalFolder && process.argv.includes("--disposable-account"),
  "The native job requires both --disposable-account and --normal-webview-folder in a disposable Windows account or VM",
);
if (normalFolder) {
  assert.ok(
    path.isAbsolute(normalFolder),
    "Use the actual absolute --user-data-dir of the account's normal WebView2 browser",
  );
  assert.ok(
    fs.existsSync(path.join(normalFolder, "Default", "Local Storage", "leveldb")),
    "Start and close the normal app in the disposable account first; pass its existing WebView2 user-data directory",
  );
  const relativeNormal = path.relative(out, normalFolder);
  assert.ok(
    path.isAbsolute(relativeNormal) ||
      relativeNormal === ".." ||
      relativeNormal.startsWith(`..${path.sep}`),
    "The normal profile fixture must be outside the job output",
  );
}
const normalMarker = "tauminus-normal-profile-sentinel-1168";
const normalLegacy = JSON.stringify([
  { id: normalMarker, name: normalMarker, tabs: [{ kind: "pane", spec: { kind: "local" } }] },
]);
assert.equal(fs.existsSync(out), false, "Use a new output directory for each run");
const hash = (file) => createHash("sha256").update(fs.readFileSync(file)).digest("hex");
const binarySha256 = hash(exe);
const log = (message) => process.stdout.write(`${message}\n`);
const startedUtc = new Date().toISOString();
const sourceCommit = execFileSync("git", ["rev-parse", "HEAD"], {
  cwd: desktop,
  encoding: "utf8",
}).trim();
assert.equal(
  execFileSync("git", ["status", "--porcelain"], { cwd: desktop, encoding: "utf8" }).trim(),
  "",
  "Run the job on a clean committed revision",
);
log(`START ${startedUtc} native Windows job on ${sourceCommit}`);
const frontendRevision = sourceCommit.slice(0, 12);
const frontendHtml = fs.readFileSync(path.join(desktop, "dist/index.html"), "utf8");
const frontendEntry = frontendHtml.match(/<script\b[^>]*\bsrc="([^"]+)"/)?.[1];
assert.ok(frontendEntry, "the built frontend has a module entry");
const revisionAsset = fs
  .readdirSync(path.join(desktop, "dist/assets"))
  .find(
    (name) =>
      name.endsWith(".js") &&
      fs.readFileSync(path.join(desktop, "dist/assets", name), "utf8").includes(frontendRevision),
  );
assert.ok(revisionAsset, "the frontend was built for this source revision");
let frontendVerified = false;
const { chromium } = createRequire(path.join(desktop, "package.json"))("playwright");
async function normalProfileFixture(seed) {
  // Only opt in from a disposable account/VM. A blank page at the app's origin
  // reads storage without running Tauminus's legacy importer on verification.
  const context = await chromium.launchPersistentContext(normalFolder, {
    channel: "msedge",
    headless: true,
  });
  try {
    await context.route("http://tauri.localhost/**", (route) =>
      route.fulfill({
        contentType: "text/html",
        body: "<!doctype html><title>State notice storage fixture</title>",
      }),
    );
    const page = context.pages()[0] ?? (await context.newPage());
    await page.goto("http://tauri.localhost/");
    const current = await page.evaluate(() => localStorage.getItem("tauminus.workspaces"));
    if (seed) {
      assert.equal(
        current === null,
        true,
        "Use a fresh disposable account with no existing legacy workspaces; no key was overwritten",
      );
      await page.evaluate((raw) => localStorage.setItem("tauminus.workspaces", raw), normalLegacy);
    } else {
      assert.equal(
        current === normalLegacy,
        true,
        "The account's synthetic normal-profile legacy key must stay unchanged",
      );
    }
  } finally {
    await context.close();
  }
}
const damaged = Buffer.from("this is not a database, however long it is made to be");
const results = [];
const profiles = [];
const note = (message) => {
  results.push(message);
  log(`${new Date().toISOString()} PASS: ${message}`);
};
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
fs.mkdirSync(out, { recursive: true });
function createProfile(name, record = false, seedDamagedDatabase = true) {
  const root = path.join(out, `tauminus-mixed-${name}-${Date.now()}`);
  const config = path.join(root, "home/config/io.github.kkloudtarus.tauminus");
  fs.mkdirSync(config, { recursive: true });
  if (seedDamagedDatabase) fs.writeFileSync(path.join(config, "state.db"), damaged);
  if (record) fs.writeFileSync(path.join(config, "state.db.quarantine"), "not a record");
  const created = { root, config, webview: path.join(root, "webview") };
  profiles.push(created);
  return created;
}
async function start(profile) {
  const child = launchStateNoticeProfile(exe, profile.root);
  const exited = new Promise((resolve) => child.once("exit", resolve));
  let browser;
  try {
    for (let i = 0; i < 150 && !browser; i++) {
      if (child.exitCode !== null) throw new Error(`App exited: ${child.exitCode}`);
      try {
        browser = await chromium.connectOverCDP("http://127.0.0.1:9377", { timeout: 1000 });
      } catch {
        await pause(300);
      }
    }
    assert.ok(browser, "native app WebView opened");
    let page;
    for (let i = 0; i < 60 && !page; i++) {
      page = browser.contexts()[0]?.pages()[0];
      if (!page) await pause(250);
    }
    assert.ok(page);
    const session = await browser.newBrowserCDPSession();
    const command = await session.send("Browser.getBrowserCommandLine");
    await session.detach();
    const dataArgument = command.arguments.find((arg) => arg.startsWith("--user-data-dir="));
    assert.ok(dataArgument, "WebView2 reports its actual user-data directory");
    const actualData = dataArgument.slice("--user-data-dir=".length).replace(/^"|"$/g, "");
    const relative = path.relative(profile.webview, actualData);
    assert.ok(
      relative === "" ||
        (!path.isAbsolute(relative) && relative !== ".." && !relative.startsWith(`..${path.sep}`)),
      "The actual WebView2 browser must be inside this disposable profile before any harness UI action",
    );
    profile.actualWebview = actualData;
    await page.waitForFunction(() => document.body.innerText.trim().length > 0, null, {
      timeout: 60000,
    });
    const home = await page.evaluate(() => window["__TAURI_INTERNALS__"].invoke("local_home"));
    assert.equal(
      path.resolve(home).toLowerCase(),
      path.resolve(profile.root, "home").toLowerCase(),
      "The app must use this disposable profile",
    );
    const embeddedEntry = await page.evaluate(
      () => new URL(document.querySelector('script[type="module"][src]').src).pathname,
    );
    assert.equal(
      embeddedEntry,
      new URL(frontendEntry, "http://tauri.localhost").pathname,
      "The native binary must embed the frontend built for this revision",
    );
    if (!frontendVerified) {
      log(
        `${new Date().toISOString()} FRONTEND ${frontendRevision} embedded entry ${embeddedEntry}`,
      );
      frontendVerified = true;
    }
    return {
      page,
      exited,
      version: browser.version(),
      running: () => child.exitCode === null && child.signalCode === null,
      stop: async () => {
        await browser.close().catch(() => {});
        if (child.exitCode === null && child.signalCode === null) child.kill();
        await exited;
        await pause(600);
      },
    };
  } catch (error) {
    await browser?.close().catch(() => {});
    child.kill();
    await exited;
    throw error;
  }
}
async function lock(file) {
  const child = spawn(
    "powershell.exe",
    [
      "-NoProfile",
      "-Command",
      '$stream=[IO.File]::Open($env:TAUMINUS_CHECK_LOCK,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::None); try { [Console]::WriteLine("locked"); [Console]::ReadLine() | Out-Null } finally { $stream.Dispose() }',
    ],
    {
      windowsHide: true,
      stdio: ["pipe", "pipe", "pipe"],
      env: { ...process.env, TAUMINUS_CHECK_LOCK: file },
    },
  );
  const exited = new Promise((resolve) => child.once("exit", resolve));
  await new Promise((resolve, reject) => {
    child.stdout.once("data", (data) =>
      String(data).includes("locked") ? resolve() : reject(new Error(String(data))),
    );
    child.once("exit", (code) => reject(new Error(`Lock helper exited: ${code}`)));
    child.once("error", reject);
  });
  return async () => {
    child.stdin.end("\n");
    await exited;
  };
}
function preserved(profile) {
  const files = fs
    .readdirSync(profile.config)
    .filter((name) => name.startsWith("state.db.broken-"));
  assert.ok(files.length > 0, "an archived database exists");
  assert.ok(
    files.some((name) => fs.readFileSync(path.join(profile.config, name)).equals(damaged)),
    "archived bytes are unchanged",
  );
  return files;
}
async function focused(locator) {
  await locator.waitFor();
  assert.equal(
    await locator.evaluate((el) => el === document.activeElement),
    true,
    "new primary action has focus before any next keystroke",
  );
}
async function finishQuit(app) {
  const deadline = Date.now() + 30000;
  let lastError;
  while (app.running() && Date.now() < deadline) {
    try {
      const confirmation = app.page.getByRole("dialog", { name: "Quit tauminus?", exact: true });
      if (await confirmation.count()) {
        const quit = confirmation.getByRole("button", { name: "Quit tauminus", exact: true });
        if ((await quit.getAttribute("aria-disabled")) !== "true")
          await quit.click({ timeout: 1000 });
      }
    } catch (error) {
      lastError = error;
    }
    await pause(100);
  }
  if (app.running()) {
    fs.writeFileSync(
      path.join(out, "quit-failure.txt"),
      await app.page
        .locator("body")
        .ariaSnapshot()
        .catch(() => "page closed"),
    );
    await app.page.screenshot({ path: path.join(out, "quit-failure.png") }).catch(() => {});
    throw new Error("Native Quit request did not exit", { cause: lastError });
  }
  await app.exited;
  await app.stop();
}
async function closeNative(app) {
  const notice = app.page.getByRole("dialog", { name: /^Your saved workspace/ });
  if (await notice.count()) {
    await app.page.keyboard.press("Escape");
    await notice.waitFor({ state: "detached" });
    assert.notEqual(
      await app.page.evaluate(() => window["__TAURI_INTERNALS__"].invoke("state_notice")),
      null,
      "Closing the notice must not dismiss the pending record",
    );
  }
  await app.page
    .evaluate(() => window["__TAURI_INTERNALS__"].invoke("app_quit_request"))
    .catch(() => {});
  await finishQuit(app);
}
let app;
let unlock;
try {
  if (normalFolder) await normalProfileFixture(true);
  const a = createProfile("notice-current");
  app = await start(a);
  const version = app.version;
  const first = app.page.getByRole("dialog");
  await first.getByText(a.config, { exact: true }).waitFor();
  const files = preserved(a);
  for (const file of files) await first.getByText(file, { exact: true }).waitFor();
  await app.page.screenshot({ path: path.join(out, "notice-first.png") });
  note("damaged database opens with its actual folder and archived filename");

  unlock = await lock(path.join(a.config, "state.db.quarantine"));
  await app.page.reload();
  await app.page.getByRole("dialog").getByRole("alert").waitFor();
  const retry = app.page.getByRole("button", { name: "Try again", exact: true });
  await retry.waitFor();
  await unlock();
  unlock = undefined;
  await retry.focus();
  await app.page.keyboard.press("Enter");
  await focused(app.page.getByRole("button", { name: "Don't show again", exact: true }));
  note(
    "a notice read failure is visible; retry after unlocking restores the kept-file notice and focus",
  );
  await closeNative(app);
  app = undefined;

  app = await start(a);
  for (const file of files)
    await app.page.getByRole("dialog").getByText(file, { exact: true }).waitFor();
  await app.page.getByRole("dialog").getByText(a.config, { exact: true }).waitFor();
  note("closing and restarting retains the same folder and archived filenames");
  await app.page.getByRole("button", { name: "Don't show again", exact: true }).click();
  await app.page.getByRole("dialog").waitFor({ state: "detached" });
  await closeNative(app);
  app = undefined;
  app = await start(a);
  await app.page.waitForFunction(() => !!window["__TAURI_INTERNALS__"]);
  const notice = await app.page.evaluate(() =>
    window["__TAURI_INTERNALS__"].invoke("state_notice"),
  );
  assert.equal(notice, null);
  assert.equal(await app.page.getByRole("dialog").count(), 0);
  assert.deepEqual(preserved(a), files);
  note("dismissal survives another native restart; the archive still has the exact original bytes");
  await closeNative(app);
  app = undefined;

  const healthyDatabase = path.join(a.config, "state.db");
  const healthy = fs.readFileSync(healthyDatabase);
  const pendingPath = path.join(a.config, "state.db.quarantine");
  const pendingRecord = JSON.stringify({ phase: 1, time: "20261201T000000Z", paths: [] });
  fs.writeFileSync(pendingPath, pendingRecord);
  fs.writeFileSync(path.join(out, "phase-one-stale-record.json"), pendingRecord);
  app = await start(a);
  await app.page
    .getByRole("dialog")
    .getByText(/state.db can be read/)
    .waitFor();
  const blocked = await app.page.evaluate(async () => {
    const currentNotice = await window["__TAURI_INTERNALS__"].invoke("state_notice");
    let reset;
    try {
      await window["__TAURI_INTERNALS__"].invoke("state_start_empty");
      reset = "allowed";
    } catch (error) {
      reset = error.code;
    }
    return { notice: currentNotice, reset };
  });
  assert.equal(blocked.notice.kind, "unavailable");
  assert.equal(blocked.notice.canStartEmpty, false);
  assert.equal(blocked.reset, "not_allowed");
  assert.equal(await app.page.getByRole("button", { name: "Start empty", exact: true }).count(), 0);
  assert.ok(fs.readFileSync(healthyDatabase).equals(healthy));
  assert.equal(fs.readFileSync(pendingPath, "utf8"), pendingRecord);
  assert.deepEqual(preserved(a), files);
  await app.page.screenshot({ path: path.join(out, "notice-restored-phase-one.png") });
  await closeNative(app);
  app = undefined;
  assert.ok(fs.readFileSync(healthyDatabase).equals(healthy));
  note(
    "a readable database with a stale phase-one record stays byte-identical; native reset is refused",
  );
  fs.unlinkSync(pendingPath);
  app = await start(a);
  assert.equal(
    await app.page.evaluate(() => window["__TAURI_INTERNALS__"].invoke("state_notice")),
    null,
  );
  await closeNative(app);
  app = undefined;
  note("retiring the stale fixture record allows the restored database to open again");

  const c = createProfile("changed-condition-current");
  const restoredPath = path.join(c.config, "state.db");
  const changedRecordPath = path.join(c.config, "state.db.quarantine");
  const newer = Buffer.from(healthy);
  assert.equal(newer.subarray(0, 16).toString(), "SQLite format 3\0");
  newer.writeInt32BE(999, 60);
  fs.writeFileSync(restoredPath, newer);
  app = await start(c);
  const initialRefusal = await app.page.evaluate(() =>
    window["__TAURI_INTERNALS__"].invoke("state_notice"),
  );
  assert.ok(initialRefusal.reason.includes("newer version"));
  assert.equal(initialRefusal.canStartEmpty, true);
  fs.writeFileSync(restoredPath, healthy);
  fs.writeFileSync(changedRecordPath, "a newly malformed record");
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await app.page
    .getByRole("alert")
    .getByText(/recovery condition changed/)
    .waitFor();
  const retryMessage = await app.page.evaluate(async () => {
    try {
      await window["__TAURI_INTERNALS__"].invoke("state_start_empty");
      return "allowed";
    } catch (error) {
      return error.message;
    }
  });
  assert.ok(retryMessage.includes("restart Tauminus"));
  assert.ok(fs.readFileSync(restoredPath).equals(healthy));
  assert.equal(fs.readFileSync(changedRecordPath, "utf8"), "a newly malformed record");
  assert.equal(fs.readdirSync(c.config).filter((name) => name.includes(".broken-")).length, 0);
  await app.page.screenshot({ path: path.join(out, "notice-changed-condition.png") });
  await closeNative(app);
  app = undefined;
  note(
    "a stale newer-version choice cannot reset a healthy replacement under a newly malformed record, including retry",
  );
  app = await start(c);
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await focused(app.page.getByRole("button", { name: "Quit Tauminus", exact: true }));
  const restoredArchives = fs
    .readdirSync(c.config)
    .filter((name) => /^state\.db\.broken-\d{8}T\d{6}Z$/.test(name));
  assert.equal(restoredArchives.length, 1);
  assert.ok(fs.readFileSync(path.join(c.config, restoredArchives[0])).equals(healthy));
  await app.page.getByRole("button", { name: "Quit Tauminus", exact: true }).click();
  await finishQuit(app);
  app = undefined;
  note(
    "after restart, a fresh malformed-record choice can start empty and preserves the restored database bytes",
  );

  const d = createProfile("restored-newer-phase-one-current");
  const newerDatabasePath = path.join(d.config, "state.db");
  const newerRecordPath = path.join(d.config, "state.db.quarantine");
  fs.writeFileSync(newerDatabasePath, newer);
  fs.writeFileSync(newerRecordPath, pendingRecord);
  app = await start(d);
  const newerRefusal = await app.page.evaluate(() =>
    window["__TAURI_INTERNALS__"].invoke("state_notice"),
  );
  assert.equal(newerRefusal.kind, "unavailable");
  assert.equal(newerRefusal.canStartEmpty, true);
  assert.ok(newerRefusal.reason.includes("schema 999"));
  assert.ok(fs.readFileSync(newerDatabasePath).equals(newer));
  assert.equal(fs.readFileSync(newerRecordPath, "utf8"), pendingRecord);
  assert.equal(fs.readdirSync(d.config).filter((name) => name.includes(".broken-")).length, 0);
  await app.page.screenshot({ path: path.join(out, "notice-newer-phase-one.png") });
  note(
    "ordinary native startup refuses schema 999 under phase one; database and pending record remain byte-identical",
  );
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await focused(app.page.getByRole("button", { name: "Quit Tauminus", exact: true }));
  assert.ok(fs.readFileSync(path.join(d.config, "state.db.broken-20261201T000000Z")).equals(newer));
  await app.page.getByRole("button", { name: "Quit Tauminus", exact: true }).click();
  await finishQuit(app);
  app = undefined;
  app = await start(d);
  await app.page
    .getByRole("dialog")
    .getByText("state.db.broken-20261201T000000Z", { exact: true })
    .waitFor();
  assert.ok(fs.readFileSync(path.join(d.config, "state.db.broken-20261201T000000Z")).equals(newer));
  await closeNative(app);
  app = undefined;
  note(
    "a fresh native Start empty choice preserves the newer file under the original journal timestamp and lists it after restart",
  );

  for (const phase of [1, 2]) {
    const changed = createProfile(`changed-corrupt-phase-${phase}`);
    const database = path.join(changed.config, "state.db");
    const recordPath = path.join(changed.config, "state.db.quarantine");
    const record = JSON.stringify({ phase, time: "20261201T000000Z", paths: [] });
    fs.writeFileSync(database, newer);
    fs.writeFileSync(recordPath, record);
    app = await start(changed);
    await app.page
      .getByRole("dialog")
      .getByText(/schema 999/)
      .waitFor();
    fs.writeFileSync(database, damaged);
    if (phase === 1)
      fs.writeFileSync(
        path.join(changed.config, "state.db.broken-20261201T000000Z"),
        "foreign archive",
      );
    const before = fs.readdirSync(changed.config).toSorted();
    await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
    await app.page
      .getByRole("alert")
      .getByText(/recovery condition changed/)
      .waitFor();
    assert.ok(fs.readFileSync(database).equals(damaged));
    assert.equal(fs.readFileSync(recordPath, "utf8"), record);
    assert.deepEqual(fs.readdirSync(changed.config).toSorted(), before);
    await closeNative(app);
    app = undefined;
    app = await start(changed);
    await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
    await focused(app.page.getByRole("button", { name: "Quit Tauminus", exact: true }));
    preserved(changed);
    await closeNative(app);
    app = undefined;
    note(
      `phase ${phase}: a stale schema-999 choice leaves a corrupt replacement and journal untouched; a fresh choice after restart succeeds`,
    );
  }

  const restored = createProfile("healthy-phase-two-current");
  const restoredDb = path.join(restored.config, "state.db");
  const restoredJournal = path.join(restored.config, "state.db.quarantine");
  const creatingRecord = JSON.stringify({ phase: 2, time: "20261201T000000Z", paths: [] });
  fs.writeFileSync(restoredDb, newer);
  fs.writeFileSync(restoredJournal, creatingRecord);
  app = await start(restored);
  await app.page
    .getByRole("dialog")
    .getByText(/schema 999/)
    .waitFor();
  fs.writeFileSync(restoredDb, healthy);
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await app.page
    .getByRole("alert")
    .getByText(/quit and reopen/)
    .waitFor();
  assert.ok(fs.readFileSync(restoredDb).equals(healthy));
  assert.equal(fs.readFileSync(restoredJournal, "utf8"), creatingRecord);
  assert.equal(
    fs.readdirSync(restored.config).filter((name) => name.includes(".broken-")).length,
    0,
  );
  await closeNative(app);
  app = undefined;
  app = await start(restored);
  const resumed = await app.page.evaluate(() =>
    window["__TAURI_INTERNALS__"].invoke("state_notice"),
  );
  assert.notEqual(resumed?.kind, "unavailable");
  assert.equal(
    fs.readdirSync(restored.config).filter((name) => name.includes(".broken-")).length,
    0,
  );
  await closeNative(app);
  app = undefined;
  note(
    "a healthy phase-two replacement rejects an old reset choice unchanged; ordinary restart resumes it without archiving",
  );

  const collision = createProfile("missing-source-foreign-wal-current");
  const collisionDb = path.join(collision.config, "state.db");
  fs.writeFileSync(collisionDb, Buffer.alloc(0));
  const originalDb = new DatabaseSync(collisionDb);
  originalDb.exec(
    "CREATE TABLE quarantine_theme (theme TEXT); INSERT INTO quarantine_theme VALUES ('dark'); PRAGMA user_version=999;",
  );
  originalDb.close();
  const foreignDbPath = path.join(collision.root, "foreign.db");
  fs.copyFileSync(collisionDb, foreignDbPath);
  const foreignDb = new DatabaseSync(foreignDbPath);
  foreignDb.exec(
    "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; UPDATE quarantine_theme SET theme='foreign';",
  );
  const foreignWalBytes = fs.readFileSync(`${foreignDbPath}-wal`);
  foreignDb.close();
  const foreignName = "state.db.broken-20261201T000000Z-wal";
  const foreignWalPath = path.join(collision.config, foreignName);
  fs.writeFileSync(foreignWalPath, foreignWalBytes);
  fs.writeFileSync(path.join(collision.config, "state.db.quarantine"), pendingRecord);
  app = await start(collision);
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await focused(app.page.getByRole("button", { name: "Quit Tauminus", exact: true }));
  await closeNative(app);
  app = undefined;
  app = await start(collision);
  const kept = app.page.getByRole("list", { name: "Files kept" });
  await kept.waitFor();
  assert.equal(await kept.getByText(foreignName, { exact: true }).count(), 0);
  const archiveName = fs
    .readdirSync(collision.config)
    .find((name) => /^state\.db\.broken-\d{8}T\d{6}Z$/.test(name));
  assert.ok(archiveName && archiveName !== "state.db.broken-20261201T000000Z");
  const archive = new DatabaseSync(path.join(collision.config, archiveName), { readOnly: true });
  assert.equal(archive.prepare("SELECT theme FROM quarantine_theme").get().theme, "dark");
  archive.close();
  assert.ok(fs.readFileSync(foreignWalPath).equals(foreignWalBytes));
  await closeNative(app);
  app = undefined;
  note(
    "an unrelated WAL with no active source is excluded from the notice; the archive reads dark and the foreign WAL stays byte-identical",
  );

  const partial = createProfile("independent-partial-set-current");
  const partialDb = path.join(partial.config, "state.db");
  fs.writeFileSync(partialDb, Buffer.alloc(0));
  const partialSource = new DatabaseSync(partialDb);
  partialSource.exec(
    "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;" +
      "CREATE TABLE quarantine_number(value INTEGER); CREATE TABLE quarantine_theme(value TEXT);" +
      "INSERT INTO quarantine_number VALUES(1); INSERT INTO quarantine_theme VALUES('dark');" +
      "PRAGMA user_version=999; PRAGMA wal_checkpoint(TRUNCATE);",
  );
  const partialBase = fs.readFileSync(partialDb);
  partialSource.exec("UPDATE quarantine_number SET value=2;");
  const partialWal = fs.readFileSync(`${partialDb}-wal`);
  const partialShm = fs.readFileSync(`${partialDb}-shm`);
  const partialForeignPath = path.join(partial.root, "foreign.db");
  fs.writeFileSync(partialForeignPath, partialBase);
  const partialForeign = new DatabaseSync(partialForeignPath);
  partialForeign.exec("PRAGMA wal_autocheckpoint=0; UPDATE quarantine_theme SET value='foreign';");
  const partialForeignWal = fs.readFileSync(`${partialForeignPath}-wal`);
  partialForeign.close();
  partialSource.close();
  for (const competitorFirst of [false, true]) {
    const profile = competitorFirst
      ? createProfile("independent-partial-set-reversed-current")
      : partial;
    const active = path.join(profile.config, "state.db");
    const partialOldDb = path.join(profile.config, "state.db.broken-20261201T000000Z");
    const partialOldWal = `${partialOldDb}-wal`;
    if (competitorFirst) fs.writeFileSync(partialOldWal, partialForeignWal);
    fs.writeFileSync(active, partialBase);
    fs.renameSync(active, partialOldDb);
    fs.writeFileSync(`${active}-wal`, partialWal);
    fs.writeFileSync(`${active}-shm`, partialShm);
    if (!competitorFirst) fs.writeFileSync(partialOldWal, partialForeignWal);
    fs.writeFileSync(path.join(profile.config, "state.db.quarantine"), pendingRecord);
    const stateFiles = () =>
      fs
        .readdirSync(profile.config)
        .filter((name) => name.startsWith("state.db") && name !== "state.db.lock")
        .toSorted()
        .map((name) => [
          name,
          fs.statSync(path.join(profile.config, name)).isFile()
            ? hash(path.join(profile.config, name))
            : "<directory>",
        ]);
    const before = stateFiles();
    app = await start(profile);
    const initialDialog = app.page.getByRole("dialog");
    await initialDialog.waitFor();
    const reason = await initialDialog.textContent();
    for (const candidate of [
      path.basename(partialOldDb),
      path.basename(partialOldWal),
      "state.db-wal",
    ]) {
      assert.ok(reason.includes(candidate), reason);
    }
    assert.equal(
      await initialDialog.getByRole("button", { name: "Start empty", exact: true }).count(),
      0,
      "both competing-WAL orders must refuse before a reset button is offered",
    );
    assert.equal(
      await initialDialog
        .getByRole("button", { name: "Continue without saving", exact: true })
        .count(),
      1,
      reason,
    );
    assert.equal(
      await initialDialog.getByRole("button", { name: "Quit Tauminus", exact: true }).count(),
      0,
    );
    assert.deepEqual(stateFiles(), before);
    await closeNative(app);
    app = undefined;
    assert.deepEqual(stateFiles(), before);

    const keptCompetitor = path.join(profile.root, "unrelated-wal-kept-aside");
    fs.renameSync(partialOldWal, keptCompetitor);
    app = await start(profile);
    const list = app.page.getByRole("list", { name: "Files kept" });
    await list.waitFor();
    const names = (await list.getByRole("listitem").allTextContents()).map((name) => name.trim());
    assert.ok(names.includes(path.basename(partialOldDb)), JSON.stringify(names));
    assert.ok(names.includes(path.basename(partialOldWal)), JSON.stringify(names));
    const recovered = new DatabaseSync(partialOldDb);
    assert.equal(recovered.prepare("SELECT value FROM quarantine_number").get().value, 2);
    assert.equal(recovered.prepare("SELECT value FROM quarantine_theme").get().value, "dark");
    recovered.close();
    assert.ok(fs.readFileSync(keptCompetitor).equals(partialForeignWal));
    await closeNative(app);
    app = undefined;
  }
  note(
    "both legacy two-WAL orders refuse without changes; moving only the competitor aside resumes (2, dark) under the original archive name",
  );

  const recordedPartial = createProfile("recorded-db-only-foreign-wal-current", false, false);
  const recordedDb = path.join(recordedPartial.config, "state.db.broken-20261201T000000Z");
  const recordedWal = `${recordedDb}-wal`;
  fs.writeFileSync(recordedDb, partialBase);
  fs.writeFileSync(recordedWal, partialForeignWal);
  fs.writeFileSync(
    path.join(recordedPartial.config, "state.db.quarantine"),
    JSON.stringify({
      phase: 1,
      time: "20261201T000000Z",
      paths: [recordedDb],
    }),
  );
  assert.equal(fs.existsSync(path.join(recordedPartial.config, "state.db")), false);
  app = await start(recordedPartial);
  await app.page.getByRole("button", { name: "Start empty", exact: true }).click();
  await focused(app.page.getByRole("button", { name: "Quit Tauminus", exact: true }));
  await closeNative(app);
  app = undefined;
  app = await start(recordedPartial);
  const recordedList = app.page.getByRole("list", { name: "Files kept" });
  await recordedList.waitFor();
  const recordedNames = (await recordedList.getByRole("listitem").allTextContents()).map((name) =>
    name.trim(),
  );
  assert.equal(recordedNames.includes(path.basename(recordedDb)), false);
  assert.equal(recordedNames.includes(path.basename(recordedWal)), false);
  const recordedDatabases = recordedNames.filter((name) =>
    /^state\.db\.broken-\d{8}T\d{6}Z$/.test(name),
  );
  assert.equal(recordedDatabases.length, 1);
  for (const name of recordedDatabases) {
    const database = new DatabaseSync(path.join(recordedPartial.config, name));
    assert.equal(database.prepare("SELECT value FROM quarantine_theme").get().value, "dark");
    database.close();
  }
  assert.ok(fs.readFileSync(recordedDb).equals(partialBase));
  assert.ok(fs.readFileSync(recordedWal).equals(partialForeignWal));
  await closeNative(app);
  app = undefined;
  note(
    "a recorded partial DB with no active WAL is rebuilt without adopting an unrecorded WAL; originals remain byte-identical",
  );

  const orphaned = createProfile("phase-two-orphaned-wal-current", false, false);
  const orphanArchive = path.join(orphaned.config, "state.db.broken-20261201T000000Z");
  const orphanWalPath = path.join(orphaned.config, "state.db-wal");
  const orphanJournal = path.join(orphaned.config, "state.db.quarantine");
  const orphanSourcePath = path.join(orphaned.root, "foreign.db");
  fs.writeFileSync(orphanSourcePath, healthy);
  const orphanSource = new DatabaseSync(orphanSourcePath);
  orphanSource.exec(
    "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT OR REPLACE INTO device_settings(id,value) VALUES('theme','foreign');",
  );
  const orphanBytes = fs.readFileSync(`${orphanSourcePath}-wal`);
  orphanSource.close();
  const orphanRecord = JSON.stringify({
    phase: 2,
    time: "20261201T000000Z",
    paths: [orphanArchive],
  });
  fs.writeFileSync(orphanArchive, healthy);
  fs.writeFileSync(orphanWalPath, orphanBytes);
  fs.writeFileSync(orphanJournal, orphanRecord);
  for (let restart = 0; restart < 2; restart += 1) {
    assert.equal(fs.existsSync(path.join(orphaned.config, "state.db")), false);
    app = await start(orphaned);
    const orphanNotice = await app.page.evaluate(() =>
      window["__TAURI_INTERNALS__"].invoke("state_notice"),
    );
    assert.equal(orphanNotice.kind, "unavailable");
    assert.equal(orphanNotice.canStartEmpty, false);
    assert.ok(orphanNotice.reason.includes("state.db-wal"));
    assert.equal(fs.existsSync(path.join(orphaned.config, "state.db")), false);
    assert.ok(fs.readFileSync(orphanWalPath).equals(orphanBytes));
    assert.ok(fs.readFileSync(orphanArchive).equals(healthy));
    assert.equal(fs.readFileSync(orphanJournal, "utf8"), orphanRecord);
    await closeNative(app);
    app = undefined;
  }
  note(
    "two phase-two restarts refuse an orphaned WAL before installing a DB; WAL, archive and journal remain byte-identical",
  );

  const b = createProfile("start-empty-current", true);
  app = await start(b);
  const startEmpty = app.page.getByRole("button", { name: "Start empty", exact: true });
  await startEmpty.focus();
  await app.page.keyboard.press("Enter");
  const quit = app.page.getByRole("button", { name: "Quit Tauminus", exact: true });
  await focused(quit);
  preserved(b);
  await app.page.screenshot({ path: path.join(out, "notice-start-empty-focus.png") });
  note("keyboard Start empty keeps focus on Quit and preserves the damaged bytes");
  await quit.click();
  await finishQuit(app);
  app = undefined;
  app = await start(b);
  await app.page.getByRole("dialog").getByRole("list", { name: "Files kept" }).waitFor();
  preserved(b);
  note("the next native start finishes recovery and lists files kept");
  await closeNative(app);
  app = undefined;
  for (const fixture of profiles) {
    for (const entry of fs.readdirSync(fixture.config, { withFileTypes: true })) {
      if (!entry.isFile()) continue;
      const bytes = fs.readFileSync(path.join(fixture.config, entry.name));
      assert.equal(
        bytes.includes(Buffer.from(normalMarker)) ||
          bytes.includes(Buffer.from(normalMarker, "utf16le")),
        false,
        "The synthetic normal-profile workspace must never enter job backend files",
      );
    }
  }
  if (normalFolder) {
    note("the synthetic normal-profile workspace is absent from every job backend file");
    await normalProfileFixture(false);
    note(
      "the disposable account's normal-profile legacy workspace stays unchanged after the native job",
    );
  }
  const commit = execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: desktop,
    encoding: "utf8",
  }).trim();
  assert.equal(commit, sourceCommit, "The source revision must not change during the native job");
  assert.equal(hash(exe), binarySha256, "The binary must not change during the native job");
  const evidence = {
    commit,
    binarySha256,
    frontendRevision,
    frontendEntry,
    startedUtc,
    finishedUtc: new Date().toISOString(),
    os: `${os.type()} ${os.release()}`,
    webview: version,
    results,
    profiles,
    normalProfileSentinelVerified: Boolean(normalFolder),
    normalProfileFolder: normalFolder ?? null,
  };
  fs.writeFileSync(path.join(out, "results.json"), JSON.stringify(evidence, null, 2));
  log(JSON.stringify(evidence, null, 2));
} finally {
  await unlock?.();
  await app?.stop();
}
