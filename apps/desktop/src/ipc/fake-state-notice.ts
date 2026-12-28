// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { StateNoticeClient, StateNoticeView } from "./state-notice.ts";

/** The state notice in memory for tests and the `e2e` build. */
export function fakeStateNotice(notice: StateNoticeView | null = null): StateNoticeClient {
  let current = notice;
  return {
    read: async () => current,
    dismiss: async (generation) => {
      if (current?.kind === "setAside") {
        if (current.generation !== generation) throw new Error("The workspace notice changed");
        current = null;
      }
    },
    startEmpty: async () => {
      if (current?.kind === "unavailable" && current.canStartEmpty) {
        current = { kind: "restartNeeded" };
      }
    },
  };
}
