// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { spawn } from "node:child_process";
import path from "node:path";

/** The native job must isolate browser storage before any frontend code runs. */
export function launchStateNoticeProfile(executable, root, options = {}) {
  const env = { ...(options.env ?? process.env) };
  const replaced = new Set([
    "TAUMINUS_BENCH_PROFILE",
    "WEBVIEW2_USER_DATA_FOLDER",
    "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
  ]);
  // Windows environment names are case insensitive. Remove inherited variants
  // before constructing the child block so none can select the normal profile.
  for (const key of Object.keys(env)) {
    if (replaced.has(key.toUpperCase())) delete env[key];
  }
  return spawn(executable, options.args ?? [], {
    windowsHide: true,
    stdio: options.stdio ?? "ignore",
    env: {
      ...env,
      TAUMINUS_BENCH_PROFILE: root,
      WEBVIEW2_USER_DATA_FOLDER: path.join(root, "webview"),
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=9377 --enable-automation",
    },
  });
}
