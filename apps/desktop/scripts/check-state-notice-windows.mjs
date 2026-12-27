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

const [exePath, desktopPath, outPath] = process.argv.slice(2);
assert.equal(process.platform, "win32", "This job requires the Windows native app");
assert.ok(
  exePath && desktopPath && outPath,
  "Usage: node scripts/check-state-notice-windows.mjs <exe> <desktop-directory> <new-output-directory>",
);
const exe = path.resolve(exePath);
const desktop = path.resolve(desktopPath);
const out = path.resolve(outPath);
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
const damaged = Buffer.from("this is not a database, however long it is made to be");
const results = [];
const profiles = [];
const note = (message) => {
  results.push(message);
  log(`${new Date().toISOString()} PASS: ${message}`);
};
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
fs.mkdirSync(out, { recursive: true });
function createProfile(name, record = false) {
  const root = path.join(out, `tauminus-mixed-${name}-${Date.now()}`);
  const config = path.join(root, "home/config/io.github.kkloudtarus.tauminus");
  fs.mkdirSync(config, { recursive: true });
  fs.writeFileSync(path.join(config, "state.db"), damaged);
  if (record) fs.writeFileSync(path.join(config, "state.db.quarantine"), "not a record");
  const created = { root, config };
  profiles.push(created);
  return created;
}
async function start(profile) {
  const child = spawn(exe, [], {
    windowsHide: true,
    stdio: "ignore",
    env: {
      ...process.env,
      TAUMINUS_BENCH_PROFILE: profile.root,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=9377",
    },
  });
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
  };
  fs.writeFileSync(path.join(out, "results.json"), JSON.stringify(evidence, null, 2));
  log(JSON.stringify(evidence, null, 2));
} finally {
  await unlock?.();
  await app?.stop();
}
