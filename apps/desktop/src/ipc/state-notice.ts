// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type CommandError, type StateNoticeView, commands } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type { StateNoticeView };

/**
 * What the window says when `state.db` could not be used (ADR 0042). A
 * failed command throws a `SessionCommandError`.
 */
export interface StateNoticeClient {
  /** What to show, or null when there is nothing to say. */
  read(): Promise<StateNoticeView | null>;
  /** The notice of a file set aside is not shown again. */
  dismiss(generation: string): Promise<void>;
  /** Sets the unusable file aside and makes an empty one for the next start. */
  startEmpty(): Promise<void>;
}

async function unwrap<T>(
  call: Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>,
): Promise<T> {
  const result = await call;
  if (result.status === "error") throw new SessionCommandError(result.error);
  return result.data;
}

export const tauriStateNotice: StateNoticeClient = {
  read: () => unwrap(commands.stateNotice()),
  dismiss: async (generation) => {
    await unwrap(commands.stateNoticeDismiss(generation));
  },
  startEmpty: async () => {
    await unwrap(commands.stateStartEmpty());
  },
};
