// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * A kept output split into parts the viewer draws one at a time, so no
 * part of a long output is pushed out of the viewer's scrollback: the
 * first lines stay as reachable, and as findable, as the last.
 */

import type { OutputRecord } from "./records.ts";

/** Rows in one part, past which it ends at the next line end. */
export const PART_ROWS = 10_000;
/**
 * A part ends here even inside a line, at a character's start: with the
 * screen's rows, well inside the viewer's scrollback of 50,000.
 */
export const PART_MAX_ROWS = 40_000;
/** Output bytes in one part, past which it ends at the next line end. */
export const PART_BYTES = 1024 * 1024;
/** A part ends here even inside a line, at a character's start. */
export const PART_MAX_BYTES = 2 * PART_BYTES;

const TAB = 0x09;
const NEWLINE = 0x0a;
const FORM_FEED = 0x0c;
const RETURN = 0x0d;
const ESC = 0x1b;
/** Columns a tab may move, at most. */
const TAB_COLUMNS = 8;

export interface Part {
  /** The width output is drawn at in the part; unset before the first size. */
  cols: number | undefined;
  /** In order, as the file has them. */
  records: OutputRecord[];
  bytes: number;
  /**
   * Rows the part's output takes at its width, counted high: a character
   * past ASCII as two columns, and each escape as a row it may scroll.
   */
  rows: number;
  /** The column the next character goes in. */
  column: number;
}

/** Splits records into parts as they are read. O(bytes) in all. */
export class Parts {
  readonly parts: Part[] = [{ cols: undefined, records: [], bytes: 0, rows: 0, column: 0 }];
  #cols: number | undefined;
  /** The last part is full: output from now on starts the next. */
  #full = false;
  /** Sizes for the next part, which starts with them. */
  #deferred: OutputRecord[] = [];

  add(record: OutputRecord): void {
    if (record.kind === "begin" || record.kind === "resize") {
      const changed = this.#cols !== undefined && record.cols !== this.#cols;
      this.#cols = record.cols;
      // Lines drawn reflow at a new width, past the rows they were counted
      // at: a part keeps one width, and the next starts at the new one.
      if (record.kind === "resize" && changed && this.#last().bytes > 0) this.#full = true;
      if (this.#full) this.#deferred.push(record);
      else this.#last().records.push(record);
      return;
    }
    if (record.kind !== "bytes") {
      this.#last().records.push(record);
      return;
    }
    let bytes = record.bytes;
    while (bytes.length > 0) {
      if (this.#full) {
        this.parts.push({
          cols: this.#cols,
          records: this.#deferred,
          bytes: 0,
          rows: 0,
          column: 0,
        });
        this.#deferred = [];
        this.#full = false;
      }
      const part = this.#last();
      const cut = cutAt(part, bytes, Math.max(1, this.#cols ?? 80));
      const piece = cut < 0 ? bytes : bytes.subarray(0, cut);
      part.records.push({ kind: "bytes", bytes: piece });
      part.bytes += piece.length;
      if (cut < 0) break;
      this.#full = true;
      bytes = bytes.subarray(cut);
    }
  }

  #last(): Part {
    // There is always one.
    return this.parts[this.parts.length - 1] as Part;
  }
}

/**
 * Counts `bytes` into `part`'s rows at `width` columns, and says where the
 * part is full within them, or -1 when all of them fit.
 */
function cutAt(part: Part, bytes: Uint8Array, width: number): number {
  for (let at = 0; at < bytes.length; at++) {
    const byte = bytes[at] ?? 0;
    const size = part.bytes + at + 1;
    let columns = 0;
    if (byte === NEWLINE || byte === 0x0b || byte === FORM_FEED) {
      part.rows += 1;
      part.column = 0;
      if (byte === NEWLINE && (part.rows >= PART_ROWS || size >= PART_BYTES)) return at + 1;
    } else if (byte === RETURN) {
      part.column = 0;
    } else if (byte === ESC) {
      part.rows += 1;
    } else if (byte === TAB) {
      columns = TAB_COLUMNS;
    } else if (byte >= 0x20 && byte < 0x7f) {
      columns = 1;
    } else if (byte >= 0xc0) {
      // The lead byte of a character that may be wide.
      columns = 2;
    }
    if (columns > 0) {
      if (part.column + columns > width) {
        part.rows += 1;
        part.column = 0;
      }
      part.column += columns;
    }
    if (part.rows >= PART_MAX_ROWS || size >= PART_MAX_BYTES) {
      // Not inside a character: back to the start of the one that follows.
      let cut = at + 1;
      while (cut > 1 && cut < bytes.length && ((bytes[cut] ?? 0) & 0xc0) === 0x80) cut -= 1;
      return cut;
    }
  }
  return -1;
}

/** Sequences and control characters but line ends: the terminal draws none of them. */
const SEQUENCES =
  // oxlint-disable-next-line no-control-regex -- matching controls is the point
  /\u001b(?:\[[0-?]*[ -/]*[@-~]|\][^\u0007\u001b]*(?:\u0007|\u001b\\)?|[ -/]*[0-~])|[\u0000-\u0008\u000b-\u001f\u007f]/gu;

/** A part's text as Find reads it, lower-cased: its sequences left out. O(bytes). */
export function partText(part: Part): string {
  const decoder = new TextDecoder();
  let text = "";
  for (const record of part.records) {
    if (record.kind === "bytes") text += decoder.decode(record.bytes, { stream: true });
  }
  text += decoder.decode();
  return text.replace(SEQUENCES, "").toLowerCase();
}
