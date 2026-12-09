// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { SerializeAddon } from "@xterm/addon-serialize";
import { Terminal as HeadlessTerminal } from "@xterm/headless";
import { expect, test } from "vitest";
import { optimizeWebKitScrollback } from "./webkit-scrollback.ts";

function write(output: string) {
  return (terminal: HeadlessTerminal) =>
    new Promise<void>((resolve) => terminal.write(output, resolve));
}

test("a shared scrollback preserves wrapped cells, styles and scrollback across reflow", async () => {
  const pair = Array.from({ length: 2 }, () => {
    const terminal = new HeadlessTerminal({
      cols: 28,
      rows: 8,
      scrollback: 170,
      allowProposedApi: true,
    });
    const serialize = new SerializeAddon();
    terminal.loadAddon(serialize);
    return { terminal, serialize };
  });
  const [control, candidate] = pair;
  optimizeWebKitScrollback(candidate!.terminal);

  function snapshot({ terminal, serialize }: (typeof pair)[number]) {
    const buffer = terminal.buffer.active;
    return {
      length: buffer.length,
      viewport: buffer.viewportY,
      type: buffer.type,
      screen: serialize.serialize(),
    };
  }

  async function apply(action: (terminal: HeadlessTerminal) => void | Promise<void>) {
    await Promise.all(pair.map(({ terminal }) => Promise.resolve(action(terminal))));
    expect(snapshot(candidate!)).toEqual(snapshot(control!));
  }

  try {
    await apply(write("same completed line\r\n".repeat(240)));
    const core: unknown = Reflect.get(candidate!.terminal, "_core");
    if (typeof core !== "object" || core === null) throw new Error("Missing xterm core");
    const filter: unknown = Reflect.get(core, "_scrollEventFilter");
    if (typeof filter !== "function") throw new Error("Missing WebKit scroll event filter");
    const offerScroll = (): unknown =>
      Reflect.apply(filter, core, [candidate!.terminal.buffer.active.viewportY]);
    expect(offerScroll()).toBe(true);
    expect(offerScroll()).toBe(false);
    await apply((terminal) => terminal.scrollLines(-75));
    expect(offerScroll()).toBe(true);
    expect(offerScroll()).toBe(true);
    await apply(write("same completed line\r\n".repeat(50)));
    await apply(write("\u001b[31mred 界 e\u0301\u001b[0m\r\n".repeat(45)));
    await apply(write("wrap ".repeat(120) + "\r\n"));
    await apply((terminal) => terminal.resize(16, 13));
    await apply((terminal) => terminal.resize(43, 6));
    await apply(write("\u001b[?1049h" + "alternate\r\n".repeat(50)));
    await apply(write("\u001b[?1049l"));
    await apply(write("\u001b[3J" + "new history\r\n".repeat(48)));
  } finally {
    for (const { terminal } of pair) terminal.dispose();
  }
});

test("erasing one row preserves the wrap flags of matching history rows", async () => {
  const options = { cols: 8, rows: 3, scrollback: 30, allowProposedApi: true };
  const control = new HeadlessTerminal(options);
  const candidate = new HeadlessTerminal(options);
  optimizeWebKitScrollback(candidate);
  try {
    const terminals = [control, candidate];
    await Promise.all(terminals.map(write("a".repeat(80) + "\u001b[1;8H\u001b[1J")));
    const [expected, actual] = terminals.map((terminal) => {
      const buffer = terminal.buffer.active;
      return Array.from({ length: buffer.length }, (_, i) => buffer.getLine(i)?.isWrapped);
    });
    expect(control.buffer.active.getLine(1)?.isWrapped).toBe(false);
    expect(control.buffer.active.getLine(2)?.isWrapped).toBe(true);
    expect(actual).toEqual(expected);
  } finally {
    control.dispose();
    candidate.dispose();
  }
});
