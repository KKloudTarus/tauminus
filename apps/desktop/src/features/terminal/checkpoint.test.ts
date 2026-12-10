// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Unicode11Addon } from "@xterm/addon-unicode11";
import { Terminal } from "@xterm/headless";
import { expect, it } from "vitest";
import inputModes from "../../../../../ci/fixtures/terminal/input-modes-checkpoint.json";
import checkpoint from "../../../../../ci/fixtures/terminal/combining-checkpoint.json";

function terminal(): Terminal {
  const term = new Terminal({ cols: 80, rows: 24, allowProposedApi: true });
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  return term;
}

const write = (term: Terminal, data: string) => new Promise<void>((done) => term.write(data, done));

function screen(term: Terminal) {
  const buffer = term.buffer.active;
  const line = buffer.getLine(0)!;
  const cells = Array.from({ length: term.cols }, (_, col) => {
    const cell = line.getCell(col)!;
    return [cell.getChars(), cell.getWidth()];
  });
  return [buffer.type, buffer.cursorX, buffer.cursorY, cells];
}

it("restores the host checkpoint with the same combining cells and next write as live xterm", async () => {
  const live = terminal();
  const restored = terminal();
  try {
    await write(live, "e\u0301P\x1b[?1049h\x1b[H界\u0301");
    await write(restored, checkpoint);
    expect(screen(restored)).toEqual(screen(live));
    await Promise.all([live, restored].map((term) => write(term, "\u0300X\u0300Z")));
    expect(screen(restored)).toEqual(screen(live));
    await Promise.all([live, restored].map((term) => write(term, "\x1b[?1049l!")));
    expect(screen(restored)).toEqual(screen(live));
  } finally {
    live.dispose();
    restored.dispose();
  }
});

it("restores paste, focus and mouse modes before the next write in xterm", async () => {
  const live = terminal();
  const restored = terminal();
  try {
    await write(live, inputModes.output);
    await write(restored, inputModes.checkpoint);
    for (const term of [live, restored]) {
      expect(term.modes).toMatchObject({
        bracketedPasteMode: true,
        mouseTrackingMode: "vt200",
        sendFocusMode: true,
      });
      const replies: string[] = [];
      const subscription = term.onData((data) => replies.push(data));
      await write(term, "\x1b[?1006$p\x08!");
      subscription.dispose();
      expect(replies.join("")).toBe("\x1b[?1006;1$y");
      expect(term.buffer.active.getLine(0)?.translateToString(true)).toBe("read!");
    }
    expect(screen(restored)).toEqual(screen(live));
    for (const term of [live, restored]) {
      await write(term, "\x1b[?9;1016;1004;2004l");
      expect(term.modes).toMatchObject({
        bracketedPasteMode: false,
        mouseTrackingMode: "none",
        sendFocusMode: false,
      });
    }
  } finally {
    live.dispose();
    restored.dispose();
  }
});
