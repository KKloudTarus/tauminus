// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { IDecorationOptions } from "@xterm/xterm";
import { Terminal } from "@xterm/headless";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  type FindCover,
  type FindTerminal,
  type MakeRunner,
  TerminalFind,
  TOO_SLOW,
} from "./find-session.ts";
import { FinderCore, type ToFinder } from "./find-worker-core.ts";

const COLOURS = { match: "#111111", active: "#222222", text: "#ffffff" };

interface Drawn extends IDecorationOptions {
  disposed: boolean;
}

/** The worker's code in this thread, answering after the current task as a worker would. */
function inThread(options: { silent?: boolean; startMs?: number } = {}) {
  const posted: ToFinder[] = [];
  let made = 0;
  let terminated = 0;
  /** While set, answers wait until `release`. */
  let holding = false;
  const held: (() => void)[] = [];
  const make: MakeRunner = (reply) => {
    made += 1;
    const core = new FinderCore();
    let alive = true;
    return {
      post(message) {
        posted.push(message);
        // A worker still loading, or reading a full scrollback, begins late.
        const wait = message.type === "search" ? (options.startMs ?? 0) : 0;
        setTimeout(() => {
          if (!alive) return;
          core.handle(message, (answer) => {
            // A silent worker begins and never ends, as one stuck in a pattern.
            if (options.silent && answer.type === "found") return;
            if (holding && answer.type === "found") held.push(() => alive && reply(answer));
            else reply(answer);
          });
        }, wait);
      },
      terminate() {
        alive = false;
        terminated += 1;
      },
    };
  };
  return {
    make,
    posted,
    searches: () => posted.filter((message) => message.type === "search").length,
    syncs: () => posted.filter((message) => message.type === "sync"),
    made: () => made,
    terminated: () => terminated,
    hold: () => {
      holding = true;
    },
    release: () => {
      holding = false;
      for (const answer of held.splice(0)) answer();
    },
  };
}

const finds: { find: TerminalFind; term: Terminal }[] = [];
afterEach(() => {
  for (const { find, term } of finds.splice(0)) {
    find.dispose();
    term.dispose();
  }
});

function setup(
  options: {
    cols?: number;
    rows?: number;
    scrollback?: number;
    runner?: ReturnType<typeof inThread>;
    deadlineMs?: number;
    cover?: FindCover;
  } = {},
) {
  const term = new Terminal({
    cols: options.cols ?? 40,
    rows: options.rows ?? 10,
    scrollback: options.scrollback ?? 1000,
    allowProposedApi: true,
  });
  const decorations: Drawn[] = [];
  const view: FindTerminal = {
    get buffer() {
      return term.buffer;
    },
    get cols() {
      return term.cols;
    },
    get rows() {
      return term.rows;
    },
    onWriteParsed: (listener) => term.onWriteParsed(listener),
    onScroll: (listener) => term.onScroll(listener),
    onResize: (listener) => term.onResize(listener),
    registerMarker: (offset) => term.registerMarker(offset),
    registerDecoration: (decoration) => {
      const drawn: Drawn = {
        ...decoration,
        disposed: false,
      };
      decorations.push(drawn);
      return {
        dispose: () => {
          drawn.disposed = true;
        },
      };
    },
    scrollToLine: (line) => term.scrollToLine(line),
  };
  const runner = options.runner ?? inThread();
  let colours = COLOURS;
  const find = new TerminalFind(
    view,
    {
      pickBlock: () => undefined,
      blockRows: () => undefined,
      colours: () => colours,
    },
    { runner: runner.make, deadlineMs: options.deadlineMs ?? 1000, typingMs: 20 },
  );
  if (options.cover) {
    const cover = options.cover;
    find.setCover(() => cover);
  }
  find.setAttached(true);
  finds.push({ find, term });
  const write = (text: string) => new Promise<void>((resolve) => term.write(text, resolve));
  const live = () => decorations.filter((drawn) => !drawn.disposed && !drawn.marker.isDisposed);
  return {
    term,
    find,
    runner,
    write,
    live,
    setColours: (next: typeof COLOURS) => {
      colours = next;
    },
  };
}

describe("a terminal's find", () => {
  it("waits for typing to pause before it searches", async () => {
    const { find, runner, write } = setup();
    await write("needle\r\n");
    find.open("x");
    await vi.waitFor(() => expect(find.state.spoken).toBe("No results"));
    const before = runner.searches();
    for (const term of ["ne", "nee", "need", "needl", "needle"]) find.setQuery({ term });
    await vi.waitFor(() => expect(find.state.spoken).toBe("1 of 1"));
    expect(runner.searches() - before).toBe(1);
  });

  it("stops a search past its deadline, says so, and does not run it again for output", async () => {
    const runner = inThread({ silent: true });
    const { find, write } = setup({ runner, deadlineMs: 50 });
    await write("line\r\n");
    find.open("line");
    await vi.waitFor(() => expect(find.state.slow).toBe(true));
    expect(find.state.spoken).toBe(TOO_SLOW);
    expect(runner.terminated()).toBe(1);
    const searches = runner.searches();
    await write("more line\r\n");
    await new Promise((resolve) => setTimeout(resolve, 250));
    expect(runner.searches()).toBe(searches);
    // A new query runs in a new worker, which reads everything.
    find.setQuery({ matchCase: true });
    expect(runner.made()).toBe(2);
    const last = runner.syncs().at(-1);
    expect(last?.type === "sync" && last.reset).toBe(true);
  });

  it("times a search from when it begins, not while its worker starts", async () => {
    const runner = inThread({ startMs: 200 });
    const { find, write } = setup({ runner, deadlineMs: 50 });
    await write("line\r\n");
    find.open("line");
    await vi.waitFor(() => expect(find.state.count).toBe(1));
    expect(find.state.slow).toBe(false);
  });

  it("reads only new rows as output comes", async () => {
    const { find, runner, write } = setup({ rows: 10 });
    await write(Array.from({ length: 200 }, (_, n) => `line ${n}`).join("\r\n"));
    find.open("line");
    await vi.waitFor(() => expect(find.state.count).toBe(200));
    await write("\r\nline 200\r\nline 201");
    await vi.waitFor(() => expect(find.state.count).toBe(202));
    const last = runner.syncs().at(-1);
    if (last?.type !== "sync") throw new Error("no sync");
    expect(last.reset).toBe(false);
    expect(last.lines.length).toBeLessThanOrEqual(12);
  });

  it("keeps its highlights on their text as the scrollback trims", async () => {
    // As the review's lab: a full scrollback, every third line a match.
    const { term, find, write, live } = setup({ cols: 40, rows: 10, scrollback: 30 });
    let n = 0;
    const line = () => {
      n += 1;
      return `${n % 3 === 0 ? `ERROR ${n}` : `info ${n} ok`}\r\n`;
    };
    for (let index = 0; index < 60; index += 1) {
      // oxlint-disable-next-line no-await-in-loop -- output lands in order
      await write(line());
    }
    find.open("error");
    /** Every decoration on a match; with `all`, every match on screen decorated. */
    const check = (all: boolean) => {
      const buffer = term.buffer.active;
      const decorated = live().map((drawn) => drawn.marker.line);
      for (const row of decorated) {
        expect(buffer.getLine(row)?.translateToString(true)).toMatch(/^ERROR/u);
      }
      const shown: number[] = [];
      for (let row = buffer.viewportY; row < buffer.viewportY + term.rows; row += 1) {
        if (buffer.getLine(row)?.translateToString(true).startsWith("ERROR")) shown.push(row);
      }
      // Before the search after new output, its newest matches may wait.
      const covered = all ? decorated.toSorted((a, b) => a - b) : shown;
      expect(covered).toEqual(shown);
    };
    await vi.waitFor(() => expect(live().length).toBeGreaterThan(0));
    check(true);
    for (let burst = 0; burst < 5; burst += 1) {
      for (let index = 0; index < 4; index += 1) {
        // oxlint-disable-next-line no-await-in-loop -- output lands in order
        await write(line());
      }
      // The scroll's redraw, before the next search.
      // oxlint-disable-next-line no-await-in-loop -- one burst at a time
      await new Promise((resolve) => setTimeout(resolve, 30));
      check(false);
      // oxlint-disable-next-line no-await-in-loop -- one burst at a time
      await new Promise((resolve) => setTimeout(resolve, 200));
      check(true);
    }
    // Read back in the scrollback as output goes on: the rows shown are old ones.
    term.scrollToLine(5);
    for (let burst = 0; burst < 3; burst += 1) {
      for (let index = 0; index < 4; index += 1) {
        // oxlint-disable-next-line no-await-in-loop -- output lands in order
        await write(line());
      }
      // oxlint-disable-next-line no-await-in-loop -- one burst at a time
      await new Promise((resolve) => setTimeout(resolve, 200));
      expect(term.buffer.active.viewportY).toBeLessThan(term.buffer.active.baseY);
      check(true);
    }
  });

  it("steps at once while a search for output runs", async () => {
    const runner = inThread();
    const { find, write } = setup({ runner, deadlineMs: 5000 });
    await write("hit a\r\nhit b\r\n");
    find.open("hit");
    await vi.waitFor(() => expect(find.state.index).toBe(0));
    runner.hold();
    const searches = runner.searches();
    await write("more\r\n");
    await vi.waitFor(() => expect(runner.searches()).toBe(searches + 1));
    find.step(1);
    expect(find.state.index).toBe(1);
    runner.release();
  });

  it("waits while its pane is hidden, and draws again when shown", async () => {
    const { find, runner, write, live } = setup();
    await write("hit\r\n");
    find.open("hit");
    await vi.waitFor(() => expect(live()).toHaveLength(1));
    find.setAttached(false);
    const searches = runner.searches();
    await write("hit again\r\n");
    await new Promise((resolve) => setTimeout(resolve, 250));
    expect(runner.searches()).toBe(searches);
    find.setAttached(true);
    await vi.waitFor(() => expect(find.state.count).toBe(2));
    expect(live()).toHaveLength(2);
  });

  it("says the count when the user asks, not as output changes it", async () => {
    const { find, write } = setup();
    await write("hit a\r\nhit b\r\n");
    find.open("hit");
    await vi.waitFor(() => expect(find.state.spoken).toBe("1 of 2"));
    find.step(1);
    expect(find.state.spoken).toBe("2 of 2");
    await write("hit c\r\n");
    await vi.waitFor(() => expect(find.state.count).toBe(3));
    expect(find.state.spoken).toBe("2 of 2");
  });

  it("steps after the search when Enter comes before typing pauses", async () => {
    const { find, write } = setup();
    await write("hit a\r\nhit b\r\n");
    find.open("x");
    await vi.waitFor(() => expect(find.state.spoken).toBe("No results"));
    find.setQuery({ term: "hit" });
    find.step(1);
    await vi.waitFor(() => expect(find.state.spoken).toBe("2 of 2"));
  });

  it("takes the focus once per request", () => {
    const { find } = setup();
    find.open();
    expect(find.takeFocus(find.state.focusRequest)).toBe(true);
    expect(find.takeFocus(find.state.focusRequest)).toBe(false);
    find.open();
    expect(find.takeFocus(find.state.focusRequest)).toBe(true);
  });

  it("scrolls a match out from under the bar", async () => {
    const { term, find, write } = setup({ cols: 40, rows: 10, cover: { rows: 2, fromCol: 20 } });
    await write(
      Array.from({ length: 40 }, (_, n) => `${"x".repeat(30)}${n === 20 ? "hit" : ""}`).join(
        "\r\n",
      ),
    );
    term.scrollToLine(20);
    find.open("hit");
    // On the top row, past column 20: under the bar, so it moves a third down.
    await vi.waitFor(() => expect(find.state.count).toBe(1));
    expect(term.buffer.active.viewportY).toBe(20 - 3);
  });

  it("draws again in the theme's colours", async () => {
    const { find, write, live, setColours } = setup();
    await write("hit\r\n");
    find.open("hit");
    await vi.waitFor(() => expect(live()).toHaveLength(1));
    setColours({ match: "#333333", active: "#444444", text: "#000000" });
    find.redraw();
    expect(live().map((drawn) => drawn.backgroundColor)).toEqual(["#444444"]);
  });

  it("reads everything again after a reset", async () => {
    const { find, runner, write } = setup();
    await write("hit\r\n");
    find.open("hit");
    await vi.waitFor(() => expect(find.state.count).toBe(1));
    const before = runner.syncs().length;
    // As the controller does, from the reset's escape, before xterm.js resets.
    find.reset();
    await write("\u001bchit hit\r\n");
    await vi.waitFor(() => expect(find.state.count).toBe(2));
    const next = runner.syncs()[before];
    expect(next?.type === "sync" && next.reset).toBe(true);
  });
});
