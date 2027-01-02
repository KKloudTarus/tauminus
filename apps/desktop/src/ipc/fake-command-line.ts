// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Keeps the installed command in memory, for end-to-end and component tests.
// Only the `e2e` build loads it.

import type { CommandLineClient } from "./command-line.ts";

export function fakeCommandLine(
  options: { installed?: boolean; warning?: string; refuse?: string } = {},
): CommandLineClient {
  let installed = options.installed ?? false;
  const view = () => ({ installed, warning: installed ? (options.warning ?? null) : null });
  const change = async (to: boolean) => {
    if (options.refuse !== undefined) throw new Error(options.refuse);
    installed = to;
    return view();
  };
  return {
    status: async () => view(),
    install: () => change(true),
    remove: () => change(false),
  };
}

export const sharedFakeCommandLine = fakeCommandLine();
