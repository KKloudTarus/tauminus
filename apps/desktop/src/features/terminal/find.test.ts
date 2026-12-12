// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Unicode11Addon } from "@xterm/addon-unicode11";
import { Terminal } from "@xterm/headless";
import { describe, expect, it } from "vitest";

import {
  MAX_MATCHES,
  compileQuery,
  countLabel,
  findMatches,
  matchAtOrAfter,
  matchStart,
} from "./find.ts";

async function terminal(cols: number, rows: number, text: string, scrollback = 100) {
  const term = new Terminal({ cols, rows, allowProposedApi: true, scrollback });
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  await new Promise<void>((resolve) => term.write(text, resolve));
  return term;
}

function pattern(term: string, options: { matchCase?: boolean; regex?: boolean } = {}): RegExp {
  const compiled = compileQuery({
    term,
    matchCase: options.matchCase ?? false,
    regex: options.regex ?? false,
  });
  if (!(compiled instanceof RegExp)) throw new Error(`no pattern for ${term}`);
  return compiled;
}

async function find(text: string, term: string, options = {}, cols = 20, rows = 6) {
  const terminalNow = await terminal(cols, rows, text);
  const buffer = terminalNow.buffer.active;
  return findMatches(buffer, cols, pattern(term, options), 0, buffer.length - 1);
}

describe("compileQuery", () => {
  it("is nothing for an empty term", () => {
    expect(compileQuery({ term: "", matchCase: false, regex: true })).toBeUndefined();
  });

  it("takes a plain term as typed, its pattern characters included", () => {
    const literal = pattern("a.b*(c)[d]{1}|e/f\\g^$+?");
    expect(literal.test("x a.b*(c)[d]{1}|e/f\\g^$+? y")).toBe(true);
    literal.lastIndex = 0;
    expect(literal.test("aXbbc")).toBe(false);
  });

  it("says why a regular expression is not one, without throwing", () => {
    const compiled = compileQuery({ term: "(open", matchCase: false, regex: true });
    expect(compiled).toEqual({ error: expect.any(String) });
  });

  it("ignores case unless asked", () => {
    expect(pattern("error").test("ERROR")).toBe(true);
    expect(pattern("error", { matchCase: true }).test("ERROR")).toBe(false);
  });
});

describe("findMatches", () => {
  it("finds each match in order, with the cells it covers", async () => {
    const found = await find("one two one\r\nthree one", "one");
    expect(found.matches.map((m) => m.segments)).toEqual([
      [{ row: 0, x: 0, width: 3 }],
      [{ row: 0, x: 8, width: 3 }],
      [{ row: 1, x: 6, width: 3 }],
    ]);
    expect(found.capped).toBe(false);
  });

  it("finds a match across a wrapped row as one, in a run per row", async () => {
    const found = await find(`${"x".repeat(8)}needle`, "needle", {}, 10);
    expect(found.matches.map((m) => m.segments)).toEqual([
      [
        { row: 0, x: 8, width: 2 },
        { row: 1, x: 0, width: 4 },
      ],
    ]);
  });

  it("gives a wide character both its cells and counts one outside the BMP once", async () => {
    const found = await find("a漢字b 😀ok", "字b 😀o");
    // 漢 takes cells 1-2, 字 3-4, b 5, space 6, 😀 7-8, o 9.
    expect(found.matches.map((m) => m.segments)).toEqual([[{ row: 0, x: 3, width: 7 }]]);
  });

  it("finds a letter with a combining mark in its cell", async () => {
    const found = await find("café au lait", "é au");
    expect(found.matches.map((m) => m.segments)).toEqual([[{ row: 0, x: 3, width: 4 }]]);
  });

  it("matches a regular expression, and skips what matches nothing", async () => {
    const found = await find("id=12 id=345 x", String.raw`\d*`, { regex: true });
    // Empty matches between the digits are not results.
    expect(found.matches.map((m) => m.segments)).toEqual([
      [{ row: 0, x: 3, width: 2 }],
      [{ row: 0, x: 9, width: 3 }],
    ]);
    const anchored = await find("ab\r\nab", "^a", { regex: true });
    expect(anchored.matches).toHaveLength(2);
  });

  it("moves past an empty match without splitting a character outside the BMP", async () => {
    const found = await find("😀a😀", "a?", { regex: true });
    expect(found.matches.map((m) => m.segments)).toEqual([[{ row: 0, x: 2, width: 1 }]]);
  });

  it("looks only at the rows in range", async () => {
    const term = await terminal(20, 6, "hit 0\r\nhit 1\r\nhit 2\r\nhit 3");
    const found = findMatches(term.buffer.active, 20, pattern("hit"), 1, 2);
    expect(found.matches.map((m) => matchStart(m).row)).toEqual([1, 2]);
  });

  it("stops at the cap and says so", async () => {
    const term = await terminal(100, 4, "", 200);
    const buffer = term.buffer.active;
    // 120 rows of 100 matches each: 12 000 in all.
    for (let line = 0; line < 120; line += 1) {
      // oxlint-disable-next-line no-await-in-loop -- writes land in order
      await new Promise<void>((resolve) => term.write(`${"a".repeat(100)}\r\n`, resolve));
    }
    const found = findMatches(buffer, 100, pattern("a"), 0, buffer.length - 1);
    expect(found.matches).toHaveLength(MAX_MATCHES);
    expect(found.capped).toBe(true);
  });
});

describe("matchAtOrAfter", () => {
  it("finds the first match from a place, round to the first past the end", async () => {
    const found = await find("x\r\nhit\r\nx\r\nhit hit", "hit");
    expect(matchAtOrAfter(found.matches, 0, 0)).toBe(0);
    expect(matchAtOrAfter(found.matches, 3, 1)).toBe(2);
    expect(matchAtOrAfter(found.matches, 4, 0)).toBe(0);
    expect(matchAtOrAfter([], 0, 0)).toBe(-1);
  });
});

describe("countLabel", () => {
  it("says where the bar is and how many there are", () => {
    expect(countLabel(-1, 0, false)).toBe("No results");
    expect(countLabel(2, 12, false)).toBe("3 of 12");
    expect(countLabel(0, MAX_MATCHES, true)).toBe(`1 of ${MAX_MATCHES}+`);
  });
});
