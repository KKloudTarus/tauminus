// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { PART_BYTES, PART_LINES, PART_MAX_BYTES, Parts, partText } from "./pages.ts";
import type { OutputRecord } from "./records.ts";

const bytes = (text: string): OutputRecord => ({
  kind: "bytes",
  bytes: new TextEncoder().encode(text),
});

/** The output of each part, as text. */
function texts(parts: Parts): string[] {
  return parts.parts.map((part) => {
    const decoder = new TextDecoder();
    return part.records
      .map((record) => (record.kind === "bytes" ? decoder.decode(record.bytes) : ""))
      .join("");
  });
}

describe("parts of a kept output", () => {
  it("end at a line end once they hold their lines, and keep every byte in order", () => {
    const parts = new Parts();
    parts.add({ kind: "begin", cols: 100, rows: 10 });
    const lines = Array.from({ length: 2 * PART_LINES + 5 }, (_, n) => `line ${n}\r\n`);
    // Records that do not end at a line end, as the file splits them.
    const all = lines.join("");
    for (let at = 0; at < all.length; at += 7777) parts.add(bytes(all.slice(at, at + 7777)));
    parts.add({ kind: "end", exit: 0, cut: false });
    expect(parts.parts.map((part) => part.lines)).toEqual([PART_LINES, PART_LINES, 5]);
    expect(texts(parts).join("")).toBe(all);
    expect(texts(parts)[1]?.startsWith(`line ${PART_LINES}\r\n`)).toBe(true);
    // Each part after the first starts at the width the output had.
    expect(parts.parts.map((part) => part.cols)).toEqual([undefined, 100, 100]);
    expect(parts.parts.at(-1)?.records.at(-1)?.kind).toBe("end");
  });

  it("end by size at a line end, and inside a line only past twice that", () => {
    const parts = new Parts();
    // One byte, then two-byte characters: the size falls inside one.
    const long = `y${"é".repeat(PART_MAX_BYTES / 2)}`;
    parts.add(bytes(`${"x".repeat(PART_BYTES)}\n${long}`));
    const [first, second, third] = parts.parts;
    expect(first?.bytes).toBe(PART_BYTES + 1);
    // Never inside a character: each part reads whole.
    expect(second?.bytes).toBe(PART_MAX_BYTES - 1);
    expect(third?.bytes).toBe(2);
    expect(texts(parts)).toEqual([`${"x".repeat(PART_BYTES)}\n`, long.slice(0, -1), "é"]);
  });

  it("start no empty part after one that ended with its record", () => {
    const parts = new Parts();
    parts.add(bytes("a\n".repeat(PART_LINES)));
    parts.add({ kind: "end", exit: null, cut: false });
    expect(parts.parts).toHaveLength(1);
  });

  it("read for Find without their sequences, lower-cased", () => {
    const parts = new Parts();
    parts.add(bytes("\u001b[1;31mNeedle\u001b[0m in \u001b]0;title\u0007a\r\nHay\u001b(B"));
    expect(partText(parts.parts[0]!)).toBe("needle in a\nhay");
  });
});
