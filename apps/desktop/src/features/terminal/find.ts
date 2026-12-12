// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * Finding text in a terminal's buffer: the whole of it, or the rows of one
 * command's block. Lines are read as the user reads them, wrapped rows
 * joined, so a match across a wrap is found; each match comes back as the
 * runs of cells it covers on each row. Pure: the caller draws and scrolls.
 */

import { type GridBuffer, type Place, readLine } from "./highlight-lines.ts";

export interface FindQuery {
  readonly term: string;
  readonly matchCase: boolean;
  readonly regex: boolean;
}

/** Cells a match covers on one row. */
export interface FindSegment {
  readonly row: number;
  readonly x: number;
  readonly width: number;
}

/** One match: its runs of cells, first row first. Never empty. */
export interface FindMatch {
  readonly segments: readonly FindSegment[];
}

export interface FindResult {
  readonly matches: readonly FindMatch[];
  /** More than [`MAX_MATCHES`] matched; only the first are kept. */
  readonly capped: boolean;
}

/** Matches kept at most: past it the count reads "10000+". */
export const MAX_MATCHES = 10_000;
/** A logical line read at most, in UTF-8 bytes: a whole screen of a wide terminal many times. */
const MAX_LINE_BYTES = 1024 * 1024;

/** Characters a pattern gives a meaning to; escaped, the term matches as typed. */
const SYNTAX = /[\\^$.*+?()[\]{}|/]/gu;

/**
 * The pattern for `query`: `undefined` for an empty term, a message for a
 * regular expression the browser does not take. Unicode-aware, so a
 * character outside the BMP is one character, and case-insensitive unless
 * asked otherwise.
 */
export function compileQuery(query: FindQuery): RegExp | { error: string } | undefined {
  if (query.term === "") return undefined;
  const source = query.regex ? query.term : query.term.replace(SYNTAX, "\\$&");
  try {
    return new RegExp(source, query.matchCase ? "gu" : "giu");
  } catch (error) {
    return { error: error instanceof Error ? error.message : String(error) };
  }
}

/**
 * Every match of `pattern` in buffer rows `from` to `to`, in order. A line
 * wrapped onto `from` from above is read from `from`; one running past `to`
 * stops there. Empty matches are skipped. Stops after [`MAX_MATCHES`].
 * O(rows × cols) for the rows in range, plus the text the pattern reads.
 */
export function findMatches(
  buffer: GridBuffer,
  cols: number,
  pattern: RegExp,
  from: number,
  to: number,
): FindResult {
  const matches: FindMatch[] = [];
  const last = Math.min(to, buffer.length - 1);
  let row = Math.max(0, from);
  while (row <= last) {
    const line = readLine(buffer, row, cols, { lastRow: last, maxBytes: MAX_LINE_BYTES });
    row = line.next;
    if (line.text === "") continue;
    const units = unitPlaces(line.text, line.places);
    pattern.lastIndex = 0;
    for (let found = pattern.exec(line.text); found; found = pattern.exec(line.text)) {
      const start = found.index;
      const end = start + found[0].length;
      if (end === start) {
        // An empty match moves on by one character, never into a surrogate pair.
        pattern.lastIndex = start + ((line.text.codePointAt(start) ?? 0) > 0xffff ? 2 : 1);
        continue;
      }
      if (matches.length === MAX_MATCHES) return { matches, capped: true };
      const segments = cellsOf(units, start, end);
      if (segments.length > 0) matches.push({ segments });
    }
  }
  return { matches, capped: false };
}

/** Per UTF-16 unit of `text`, the place of the code point it belongs to. O(n). */
function unitPlaces(text: string, places: readonly Place[]): (Place | undefined)[] {
  const out: (Place | undefined)[] = [];
  let point = 0;
  for (const char of text) {
    const place = places[point];
    for (let unit = 0; unit < char.length; unit += 1) out.push(place);
    point += 1;
  }
  return out;
}

/** The runs of cells units `start` to `end` cover, one per row. O(end − start). */
function cellsOf(units: readonly (Place | undefined)[], start: number, end: number): FindSegment[] {
  const out: { row: number; x: number; width: number }[] = [];
  for (let unit = start; unit < end; unit += 1) {
    const place = units[unit];
    if (!place) continue;
    const last = out.at(-1);
    const right = place.col + place.width;
    if (last && last.row === place.row && place.col <= last.x + last.width) {
      last.width = Math.max(last.width, right - last.x);
    } else {
      out.push({ row: place.row, x: place.col, width: place.width });
    }
  }
  return out;
}

/** Where a match starts, to compare and keep it across searches; no match starts after all. */
export function matchStart(match: FindMatch | undefined): { row: number; x: number } {
  const first = match?.segments[0];
  return first ? { row: first.row, x: first.x } : { row: Number.POSITIVE_INFINITY, x: 0 };
}

/** The index of the first match at or after (`row`, `x`), else 0; -1 without matches. O(log n). */
export function matchAtOrAfter(matches: readonly FindMatch[], row: number, x: number): number {
  if (matches.length === 0) return -1;
  let low = 0;
  let high = matches.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    const start = matchStart(matches[middle]);
    if (start.row < row || (start.row === row && start.x < x)) low = middle + 1;
    else high = middle;
  }
  return low === matches.length ? 0 : low;
}

/** The count as the find bar says it. */
export function countLabel(index: number, count: number, capped: boolean): string {
  if (count === 0) return "No results";
  const total = capped ? `${count}+` : String(count);
  return index < 0 ? `${total} found` : `${index + 1} of ${total}`;
}
