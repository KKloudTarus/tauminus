// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * Find in the part of a kept output the viewer shows: the pane's find
 * (`features/terminal/find.ts`) run on the viewer's buffer, which no
 * output changes once a part is drawn, so it reads and searches in this
 * thread, in one go. Lines are the buffer's logical lines, as the pane's
 * index reads them; a match is selected and scrolled to.
 */

import {
  type FindHit,
  type IndexedLine,
  compileQuery,
  searchLines,
} from "@/features/terminal/find.ts";
import { type IndexBuffer, linePlaces, runsOf } from "@/features/terminal/find-index.ts";

/** Anything past printable ASCII, which is NFC already. */
const NOT_ASCII = /[^ -~]/u;

/** A match's place: the line it is in, by its first buffer row, and its offset there. */
export interface FoundAt {
  readonly line: number;
  readonly start: number;
}

/** The parts of an xterm.js `Terminal` the find uses. */
interface FoundTerminal {
  readonly cols: number;
  readonly rows: number;
  readonly buffer: { readonly active: IndexBuffer & { readonly viewportY: number } };
  select(column: number, row: number, length: number): void;
  scrollToLine(line: number): void;
}

/** One row's text as the pane's index reads it: NFC, its empty end left out. */
function rowText(buffer: IndexBuffer, row: number): string {
  const text = buffer.getLine(row)?.translateToString(true) ?? "";
  return NOT_ASCII.test(text) ? text.normalize("NFC") : text;
}

/** The buffer's logical lines, wrapped rows joined. O(rows × cols). */
function readLines(buffer: IndexBuffer): IndexedLine[] {
  const lines: IndexedLine[] = [];
  let at = 0;
  while (at < buffer.length) {
    const start = at;
    const breaks: number[] = [];
    let text = rowText(buffer, at);
    at += 1;
    while (at < buffer.length && buffer.getLine(at)?.isWrapped) {
      breaks.push(text.length);
      text += rowText(buffer, at);
      at += 1;
    }
    lines.push({ start, breaks, text });
  }
  return lines;
}

/**
 * The next match of `term`, ignoring case, after `from` (or before it,
 * `back`), or the first (last) without one; and whether it came round past
 * the end to get there. `undefined` without a match. O(buffer).
 */
export function findIn(
  term: FoundTerminal,
  text: string,
  from: FoundAt | undefined,
  back: boolean,
): { hit: FindHit; wrapped: boolean } | undefined {
  const pattern = compileQuery({ term: text, matchCase: false, regex: false });
  if (!pattern || "error" in pattern) return undefined;
  const buffer = term.buffer.active;
  const lines = readLines(buffer);
  const place = from ?? { line: back ? Number.MAX_SAFE_INTEGER : -1, start: 0 };
  const found = searchLines(
    lines,
    0,
    new RegExp(pattern.source, pattern.flags),
    { from: 0, fromAt: 0, to: Math.max(0, buffer.length - 1), toAt: undefined },
    { line: place.line, start: place.start, after: back ? -1 : 1 },
    undefined,
    1,
  );
  const hit = found.currentHit;
  if (!hit) return undefined;
  const order = hit.line - place.line || hit.start - place.start;
  return { hit, wrapped: back ? order >= 0 : order <= 0 };
}

/** Selects `hit` and scrolls it into view when it is out of it. */
export function selectHit(term: FoundTerminal, hit: FindHit): void {
  const buffer = term.buffer.active;
  const places = linePlaces(buffer, hit.line, hit.lastRow - hit.line + 1);
  const runs = runsOf(places, hit.start, hit.end);
  const first = runs[0];
  const last = runs.at(-1);
  if (!first || !last) return;
  const length = (last.row - first.row) * term.cols + last.x + last.width - first.x;
  term.select(first.x, first.row, length);
  const top = buffer.viewportY;
  if (first.row < top || last.row >= top + term.rows) {
    term.scrollToLine(Math.max(0, first.row - Math.floor(term.rows / 2)));
  }
}
