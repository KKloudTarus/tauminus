// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import assert from "node:assert/strict";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import { launchStateNoticeProfile } from "./state-notice-native-profile.mjs";

const probe = `process.stdout.write(JSON.stringify({
  backend: process.env.TAUMINUS_BENCH_PROFILE,
  webview: process.env.WEBVIEW2_USER_DATA_FOLDER,
  browser: process.env.WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS,
  retained: process.env.TAUMINUS_TEST_RETAINED
}));`;

async function childEnvironment(root, env) {
  const child = launchStateNoticeProfile(process.execPath, root, {
    args: ["-e", probe],
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (chunk) => {
    stdout += chunk;
  });
  child.stderr.setEncoding("utf8").on("data", (chunk) => {
    stderr += chunk;
  });
  await new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", (code) => {
      if (code === 0) resolve();
      else reject(new Error(`Probe exited ${code}: ${stderr}`));
    });
  });
  return JSON.parse(stdout);
}

await test("a native child replaces inherited backend and normal WebView2 locations", async () => {
  const root = path.join(os.tmpdir(), "tauminus-mixed-native-child");
  const env = Object.freeze({
    ...process.env,
    TAUMINUS_BENCH_PROFILE: "inherited-backend",
    WEBVIEW2_USER_DATA_FOLDER: "account-normal-webview",
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=1",
    TAUMINUS_TEST_RETAINED: "retained",
  });
  const actual = await childEnvironment(root, env);
  assert.deepEqual(actual, {
    backend: root,
    webview: path.join(root, "webview"),
    browser: "--remote-debugging-port=9377 --enable-automation",
    retained: "retained",
  });
  assert.equal(env.WEBVIEW2_USER_DATA_FOLDER, "account-normal-webview");
});

await test("separate native launches cannot reuse an earlier child's browser profile", async () => {
  const first = path.join(os.tmpdir(), "tauminus-mixed-native-first");
  const second = path.join(os.tmpdir(), "tauminus-mixed-native-second");
  const [a, b] = await Promise.all([
    childEnvironment(first, { ...process.env, WEBVIEW2_USER_DATA_FOLDER: "normal" }),
    childEnvironment(second, {
      ...process.env,
      WEBVIEW2_USER_DATA_FOLDER: path.join(first, "webview"),
    }),
  ]);
  assert.equal(a.webview, path.join(first, "webview"));
  assert.equal(b.webview, path.join(second, "webview"));
  assert.notEqual(a.webview, b.webview);
});

await test("differently cased inherited Windows variables cannot override isolation", async () => {
  const root = path.join(os.tmpdir(), "tauminus-mixed-native-casing");
  const actual = await childEnvironment(root, {
    ...process.env,
    WebView2_User_Data_Folder: "normal",
    Tauminus_Bench_Profile: "normal-backend",
  });
  assert.equal(actual.backend, root);
  assert.equal(actual.webview, path.join(root, "webview"));
});
