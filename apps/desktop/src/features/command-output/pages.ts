// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * A kept output split into parts the viewer draws one at a time, so no
 * part of a long output is pushed out of the viewer's scrollback: the
 * first lines stay as reachable, and as findable, as the last.
 */

import type { OutputRecord } from "./records.ts";

/** Lines in one part: with lines wrapped at the width, well inside the viewer's scrollback. */
export const PART_LINES = 10_000;
/** Output bytes in one part, past which it ends at the next line end. */
export const PART_BYTES = 1024 * 1024;
/** A part ends here even inside a line, at a character's start. */
export const PART_MAX_BYTES = 2 * PART_BYTES;

const NEWLINE = 0x0a;

export interface Part {
  /** The width output was drawn at as the part starts; unset before the first size. */
  cols: number | undefined;
  /** In order, as the file has them. */
  records: OutputRecord[];
  bytes: number;
  lines: number;
}

/** Splits records into parts as they are read. O(bytes) in all. */
export class Parts {
  readonly parts: Part[] = [{ cols: undefined, records: [], bytes: 0, lines: 0 }];
  #cols: number | undefined;
  /** The last part is full: output from now on starts the next. */
  #full = false;

  add(record: OutputRecord): void {
    if (record.kind === "begin" || record.kind === "resize") this.#cols = record.cols;
    if (record.kind !== "bytes") {
      this.#last().records.push(record);
      return;
    }
    let bytes = record.bytes;
    while (bytes.length > 0) {
      if (this.#full) {
        this.parts.push({ cols: this.#cols, records: [], bytes: 0, lines: 0 });
        this.#full = false;
      }
      const part = this.#last();
      const cut = cutAt(part, bytes);
      const piece = cut < 0 ? bytes : bytes.subarray(0, cut);
      part.records.push({ kind: "bytes", bytes: piece });
      part.bytes += piece.length;
      part.lines += count(piece);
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

/** Where `part` is full within `bytes`, or -1 when all of them fit. */
function cutAt(part: Part, bytes: Uint8Array): number {
  let lines = part.lines;
  for (let at = 0; at < bytes.length; at++) {
    const size = part.bytes + at + 1;
    if (bytes[at] === NEWLINE) {
      lines += 1;
      if (lines >= PART_LINES || size >= PART_BYTES) return at + 1;
    } else if (size >= PART_MAX_BYTES) {
      // Not inside a character: back to the start of the one that follows.
      let cut = at + 1;
      while (cut > 1 && cut < bytes.length && ((bytes[cut] ?? 0) & 0xc0) === 0x80) cut -= 1;
      return cut;
    }
  }
  return -1;
}

function count(bytes: Uint8Array): number {
  let lines = 0;
  for (let at = bytes.indexOf(NEWLINE); at >= 0; at = bytes.indexOf(NEWLINE, at + 1)) lines += 1;
  return lines;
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
