// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { expect, test } from "vitest";
import { optimizeWebKitScrollback } from "./webkit-scrollback.ts";

test("a relative scroll during the write callback uses the new history extent", async () => {
  const host = document.createElement("div");
  document.body.append(host);
  const terminal = new Terminal({ cols: 12, rows: 4, scrollback: 30, allowProposedApi: true });
  try {
    terminal.open(host);
    optimizeWebKitScrollback(terminal);
    await new Promise<void>((resolve) => {
      terminal.write("line\r\n".repeat(12), () => {
        terminal.scrollLines(-1);
        resolve();
      });
    });
    const buffer = terminal.buffer.active;
    expect(buffer.baseY).toBeGreaterThan(1);
    expect(buffer.viewportY).toBe(buffer.baseY - 1);
  } finally {
    terminal.dispose();
    host.remove();
  }
});
