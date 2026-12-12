// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * A pane's find: the query, its matches and the one that is current, and
 * the decorations that show them. Lives with the terminal, outside React;
 * the find bar reads `state` and calls the methods.
 *
 * Only matches on screen are decorated, as the highlighter does: every
 * marker costs each scrolled line a call. While the bar is open, output
 * runs the search again at most every 100 ms (longer when a search takes
 * long), and the current match stays the one it was.
 */

import type { IDecorationOptions, IDisposable, IMarker } from "@xterm/xterm";

import {
  type FindMatch,
  type FindQuery,
  type FindSegment,
  compileQuery,
  findMatches,
  matchAtOrAfter,
  matchStart,
} from "./find.ts";
import type { GridBuffer } from "./highlight-lines.ts";

/** The parts of an xterm.js `Terminal` a find uses. */
export interface FindTerminal {
  readonly buffer: {
    readonly active: GridBuffer & {
      readonly baseY: number;
      readonly cursorY: number;
      readonly type: "normal" | "alternate";
    };
    onBufferChange(listener: () => void): IDisposable;
  };
  readonly cols: number;
  readonly rows: number;
  onWriteParsed(listener: () => void): IDisposable;
  onScroll(listener: () => void): IDisposable;
  onResize(listener: () => void): IDisposable;
  registerMarker(cursorYOffset: number): IMarker | undefined;
  registerDecoration(options: IDecorationOptions): { dispose(): void } | undefined;
  scrollToLine(line: number): void;
}

/** What a find needs from its pane besides the terminal. */
export interface FindPane {
  /** The block "In this command" takes now, by id: none on the alternate screen. */
  pickBlock(): number | undefined;
  /** Block `id`'s first and last buffer rows, or `undefined` once it has gone. */
  blockRows(id: number): { from: number; to: number } | undefined;
  /** The colours to draw with, `#rrggbb`; `undefined` draws nothing. */
  colours(): FindColours | undefined;
}

export interface FindColours {
  readonly match: string;
  readonly active: string;
  readonly text: string;
}

export interface FindState extends FindQuery {
  readonly open: boolean;
  /** Search only the command's block. */
  readonly scoped: boolean;
  /** A block can be taken for "In this command" now. */
  readonly canScope: boolean;
  readonly count: number;
  /** The current match, -1 for none. */
  readonly index: number;
  readonly capped: boolean;
  /** Why the regular expression is not one. */
  readonly error: string | undefined;
  /** Goes up each time the bar should take the focus and select its text. */
  readonly focusRequest: number;
}

/** The least time between two searches while output runs, in ms. */
const EVERY_MS = 100;
/** Decorations on screen at most; the current match is always one of them. */
const MAX_DECORATIONS = 128;
/** Rows above the screen whose matches may wrap onto it. */
const WRAP_ROWS = 64;

interface Drawn {
  readonly key: string;
  readonly marker: IMarker;
  readonly decoration: { dispose(): void };
}

const CLOSED: FindState = {
  open: false,
  term: "",
  matchCase: false,
  regex: false,
  scoped: false,
  canScope: false,
  count: 0,
  index: -1,
  capped: false,
  error: undefined,
  focusRequest: 0,
};

export class TerminalFind {
  readonly #term: FindTerminal;
  readonly #pane: FindPane;
  #state: FindState = CLOSED;
  readonly #listeners = new Set<() => void>();
  #matches: readonly FindMatch[] = [];
  /** The block "In this command" took. */
  #block: number | undefined;
  /** Follows the current match's row as the scrollback moves. */
  #anchor: IMarker | undefined;
  #anchorX = 0;
  #drawn: Drawn[] = [];
  #searchTimer: ReturnType<typeof setTimeout> | undefined;
  #drawTimer: ReturnType<typeof setTimeout> | undefined;
  #lastSearch = 0;
  #searchCost = 0;
  #subscriptions: IDisposable[] = [];

  constructor(term: FindTerminal, pane: FindPane) {
    this.#term = term;
    this.#pane = pane;
  }

  get state(): FindState {
    return this.#state;
  }

  readonly getState = (): FindState => this.#state;

  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** Opens the bar, or takes the focus back to it, with `term` when given. */
  open(term?: string): void {
    const wasOpen = this.#state.open;
    if (!wasOpen) this.#listen();
    this.#set({
      open: true,
      ...(term === undefined ? {} : { term }),
      focusRequest: this.#state.focusRequest + 1,
    });
    // Reopened as it was: the blocks may have changed since.
    if (!wasOpen || term !== undefined) this.#search("view");
    else this.#set({});
  }

  /** Closes the bar: the matches stop showing; the query is kept for the next open. */
  close(): void {
    if (!this.#state.open) return;
    this.#unlisten();
    this.#clear();
    this.#matches = [];
    this.#dropAnchor();
    this.#block = undefined;
    this.#set({ open: false, count: 0, index: -1, capped: false, scoped: false });
  }

  /** Changes the query and finds again from the top of the view. */
  setQuery(change: Partial<FindQuery>): void {
    if (!this.#state.open) return;
    this.#set(change);
    this.#search("view");
  }

  /** "In this command": takes the block the pane offers, or the whole buffer again. */
  setScoped(scoped: boolean): void {
    if (!this.#state.open) return;
    this.#block = scoped ? this.#pane.pickBlock() : undefined;
    this.#set({ scoped: this.#block !== undefined });
    this.#search("view");
  }

  /** Moves to the next (1) or previous (-1) match, round past the ends, and shows it. */
  step(direction: -1 | 1): void {
    if (!this.#state.open || this.#matches.length === 0) return;
    const count = this.#matches.length;
    const index =
      this.#state.index < 0
        ? direction > 0
          ? 0
          : count - 1
        : (this.#state.index + direction + count) % count;
    this.#makeCurrent(index);
    this.#reveal();
    this.#draw();
  }

  dispose(): void {
    this.#unlisten();
    this.#clear();
    this.#dropAnchor();
    this.#listeners.clear();
  }

  /** Decorations held now; for tests. */
  get held(): number {
    return this.#drawn.length;
  }

  #listen(): void {
    const term = this.#term;
    this.#subscriptions = [
      term.onWriteParsed(() => this.#later()),
      term.onResize(() => this.#later()),
      term.buffer.onBufferChange(() => {
        // The other screen has its own rows and no blocks.
        this.#block = undefined;
        this.#set({ scoped: false });
        this.#search("view");
      }),
      term.onScroll(() => this.#drawSoon()),
    ];
  }

  #unlisten(): void {
    for (const subscription of this.#subscriptions) subscription.dispose();
    this.#subscriptions = [];
    clearTimeout(this.#searchTimer);
    clearTimeout(this.#drawTimer);
    this.#searchTimer = undefined;
    this.#drawTimer = undefined;
  }

  /** A search after output, no sooner than the last one allows. */
  #later(): void {
    if (this.#searchTimer !== undefined) return;
    const wait = Math.max(EVERY_MS, this.#searchCost * 4) - (performance.now() - this.#lastSearch);
    this.#searchTimer = setTimeout(
      () => {
        this.#searchTimer = undefined;
        this.#search("keep");
      },
      Math.max(0, wait),
    );
  }

  #drawSoon(): void {
    if (this.#drawTimer !== undefined) return;
    this.#drawTimer = setTimeout(() => {
      this.#drawTimer = undefined;
      this.#draw();
    }, 16);
  }

  /**
   * Finds again. `view` makes current the first match from the top of the
   * view and shows it; `keep` keeps the current one where it is.
   */
  #search(from: "view" | "keep"): void {
    const started = performance.now();
    const buffer = this.#term.buffer.active;
    let range = this.#block === undefined ? undefined : this.#pane.blockRows(this.#block);
    if (this.#block !== undefined && !range) {
      // The block went: trimmed, erased or reset.
      this.#block = undefined;
      range = undefined;
    }
    const pattern = compileQuery(this.#state);
    let matches: readonly FindMatch[] = [];
    let capped = false;
    let error: string | undefined;
    if (pattern instanceof RegExp) {
      const found = findMatches(
        buffer,
        this.#term.cols,
        pattern,
        range?.from ?? 0,
        range?.to ?? buffer.length - 1,
      );
      matches = found.matches;
      capped = found.capped;
    } else if (pattern) {
      error = pattern.error;
    }
    this.#matches = matches;
    let index = -1;
    if (matches.length > 0) {
      const anchor = from === "keep" && this.#anchor && !this.#anchor.isDisposed && this.#anchor;
      index = anchor
        ? matchAtOrAfter(matches, anchor.line, this.#anchorX)
        : matchAtOrAfter(matches, from === "view" ? buffer.viewportY : 0, 0);
    }
    this.#lastSearch = performance.now();
    this.#searchCost = this.#lastSearch - started;
    this.#set({ scoped: this.#block !== undefined, count: matches.length, capped, error });
    if (index < 0) {
      this.#dropAnchor();
      this.#set({ index: -1 });
    } else {
      this.#makeCurrent(index);
      if (from === "view") this.#reveal();
    }
    this.#draw();
  }

  #makeCurrent(index: number): void {
    const match = this.#matches[index];
    if (!match) return;
    const start = matchStart(match);
    this.#dropAnchor();
    this.#anchor = this.#mark(start.row);
    this.#anchorX = start.x;
    this.#set({ index });
  }

  /** Scrolls the current match into view, a third down, unless it shows already. */
  #reveal(): void {
    const match = this.#matches[this.#state.index];
    if (!match) return;
    const buffer = this.#term.buffer.active;
    const first = match.segments[0]?.row ?? 0;
    const last = match.segments.at(-1)?.row ?? first;
    const bottom = buffer.viewportY + this.#term.rows - 1;
    if (first >= buffer.viewportY && last <= bottom) return;
    this.#term.scrollToLine(Math.max(0, first - Math.floor(this.#term.rows / 3)));
  }

  /** Draws the matches on screen, keeping decorations that stay the same. O(M + D). */
  #draw(): void {
    const colours = this.#state.open ? this.#pane.colours() : undefined;
    if (!colours || this.#matches.length === 0) {
      this.#clear();
      return;
    }
    const buffer = this.#term.buffer.active;
    const top = buffer.viewportY;
    const bottom = top + this.#term.rows - 1;
    const wanted = new Map<string, { segment: FindSegment; colour: string }>();
    const add = (match: FindMatch, colour: string) => {
      for (const segment of match.segments) {
        if (segment.row < top || segment.row > bottom) continue;
        if (wanted.size >= MAX_DECORATIONS) return;
        const key = `${segment.row}:${segment.x}:${segment.width}:${colour}:${colours.text}`;
        wanted.set(key, { segment, colour });
      }
    };
    const current = this.#matches[this.#state.index];
    if (current) add(current, colours.active);
    for (
      let index = firstFrom(this.#matches, top - WRAP_ROWS);
      index < this.#matches.length;
      index += 1
    ) {
      const match = this.#matches[index];
      if (!match || matchStart(match).row > bottom || wanted.size >= MAX_DECORATIONS) break;
      if (match !== current) add(match, colours.match);
    }
    const kept: Drawn[] = [];
    for (const drawn of this.#drawn) {
      if (!drawn.marker.isDisposed && wanted.delete(drawn.key)) {
        kept.push(drawn);
      } else {
        drawn.decoration.dispose();
        drawn.marker.dispose();
      }
    }
    for (const [key, { segment, colour }] of wanted) {
      const marker = this.#mark(segment.row);
      if (!marker) continue;
      const decoration = this.#term.registerDecoration({
        marker,
        x: segment.x,
        width: segment.width,
        backgroundColor: colour,
        foregroundColor: colours.text,
        layer: "top",
      });
      if (decoration) kept.push({ key, marker, decoration });
      else marker.dispose();
    }
    this.#drawn = kept;
  }

  #clear(): void {
    for (const drawn of this.#drawn) {
      drawn.decoration.dispose();
      drawn.marker.dispose();
    }
    this.#drawn = [];
  }

  #dropAnchor(): void {
    this.#anchor?.dispose();
    this.#anchor = undefined;
  }

  /** A marker on buffer row `row`. */
  #mark(row: number): IMarker | undefined {
    const buffer = this.#term.buffer.active;
    return this.#term.registerMarker(row - (buffer.baseY + buffer.cursorY));
  }

  #set(change: Partial<FindState>): void {
    const next = { ...this.#state, ...change };
    if (next.open && change.canScope === undefined) {
      next.canScope = next.scoped || this.#pane.pickBlock() !== undefined;
    }
    if (sameState(next, this.#state)) return;
    this.#state = next;
    for (const listener of this.#listeners) listener();
  }
}

/** The first match starting on or after `row`, without wrapping. O(log n). */
function firstFrom(matches: readonly FindMatch[], row: number): number {
  let low = 0;
  let high = matches.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (matchStart(matches[middle]).row < row) low = middle + 1;
    else high = middle;
  }
  return low;
}

function sameState(a: FindState, b: FindState): boolean {
  return (
    a.open === b.open &&
    a.term === b.term &&
    a.matchCase === b.matchCase &&
    a.regex === b.regex &&
    a.scoped === b.scoped &&
    a.canScope === b.canScope &&
    a.count === b.count &&
    a.index === b.index &&
    a.capped === b.capped &&
    a.error === b.error &&
    a.focusRequest === b.focusRequest
  );
}
