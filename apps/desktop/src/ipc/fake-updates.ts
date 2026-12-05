// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Updates for end-to-end tests. Only the `e2e` build loads it. A test sets
// `tauminus.e2e.update` in local storage before the page loads:
// - `"1"`: an update (9.9.9) is available and downloads cleanly.
// - `"offline"`: `check` fails with `connect_failed` (Offline).
// - `"check-failed"`: `check` fails with `protocol_error` (Failed).
// - `"install-failed"`: `check` finds 9.9.9, `install` fails with a signature error.
// Without it this version is the newest.

import { SessionCommandError } from "./sessions.ts";
import type { UpdatesClient } from "./updates.ts";

const FAKE_UPDATE = {
  version: "9.9.9",
  current: "0.0.0",
  date: null,
  notes: "Faster sync.\nFewer bugs.",
};

export function fakeUpdates(storage: Storage | undefined): UpdatesClient {
  return {
    check: async () => {
      const mode = storage?.getItem("tauminus.e2e.update");
      if (mode === "offline") {
        throw new SessionCommandError({
          code: "connect_failed",
          message: "Could not reach github.com",
        });
      }
      if (mode === "check-failed") {
        throw new SessionCommandError({
          code: "protocol_error",
          message: "Release manifest returned HTTP 500",
        });
      }
      if (mode !== "1" && mode !== "install-failed") return null;
      return FAKE_UPDATE;
    },
    install: async (progress) => {
      const mode = storage?.getItem("tauminus.e2e.update");
      progress(40);
      if (mode === "install-failed") {
        throw new SessionCommandError({
          code: "protocol_error",
          message: "signature verification failed",
        });
      }
      progress(100);
      storage?.setItem("tauminus.e2e.installed", FAKE_UPDATE.version);
    },
    restart: async () => {
      storage?.setItem("tauminus.e2e.restarted", FAKE_UPDATE.version);
    },
  };
}
