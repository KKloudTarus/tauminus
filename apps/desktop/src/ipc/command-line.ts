// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type CommandError, type CommandLineView, commands } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type { CommandLineView };

/** The `tauminus` command on this computer's `PATH`. */
export interface CommandLineClient {
  status(): Promise<CommandLineView>;
  install(): Promise<CommandLineView>;
  remove(): Promise<CommandLineView>;
}

async function view(
  call: Promise<{ status: "ok"; data: CommandLineView } | { status: "error"; error: CommandError }>,
): Promise<CommandLineView> {
  const result = await call;
  if (result.status === "error") throw new SessionCommandError(result.error);
  return result.data;
}

export const tauriCommandLine: CommandLineClient = {
  status: () => view(commands.commandLineStatus()),
  install: () => view(commands.commandLineInstall()),
  remove: () => view(commands.commandLineRemove()),
};
