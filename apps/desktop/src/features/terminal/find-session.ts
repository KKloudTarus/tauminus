// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * A pane's find: the query, its matches and the one that is current, and
 * the decorations that show them. Lives with the terminal, outside React;
 * the find bar reads `state` and calls the methods.
 *
 * The search runs in a worker over the index's copy of the lines, under a
 * deadline: a pattern that backtracks without end is stopped there and the
 * bar says it was too slow. The page reads only rows that changed, and
 * finds cells only for the matches it draws. Rows are absolute, buffer row
 * plus rows trimmed, so matches and decorations stay on their text as the
 * scrollback moves.
 *
 * Only matches on screen are decorated, as the highlighter does: every
 * marker costs each scrolled line a call. While the bar is open and its
 * pane shown, output runs the search again at most every 100 ms (longer
 * when a search takes long), and the current match stays the one it was.
 */

import type { IDecorationOptions, IDisposable, IMarker } from "@xterm/xterm";

import {
  type FindHit,
  type FindQuery,
  compileQuery,
  countLabel,
  firstEndingFrom,
  hitAtOrAfter,
  hitFromRow,
} from "./find.ts";
import {
  type CellPlace,
  type CellRun,
  type IndexBuffer,
  type IndexTerminal,
  LineIndex,
  linePlaces,
  runsOf,
} from "./find-index.ts";
import type { FromFinder, ToFinder } from "./find-worker-core.ts";

/** The parts of an xterm.js `Terminal` a find uses. */
export interface FindTerminal extends IndexTerminal {
  readonly buffer: {
    readonly active: IndexBuffer & { readonly viewportY: number };
    onBufferChange(listener: () => void): IDisposable;
  };
  onWriteParsed(listener: () => void): IDisposable;
  onScroll(listener: () => void): IDisposable;
  onResize(listener: () => void): IDisposable;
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

/** Where the search runs; the worker in the app, the same code in this thread in tests. */
export interface FindRunner {
  post(message: ToFinder): void;
  terminate(): void;
}

export type MakeRunner = (reply: (message: FromFinder) => void) => FindRunner;

/** The screen rows from the top, and the columns from `fromCol` on, the bar covers. */
export interface FindCover {
  readonly rows: number;
  readonly fromCol: number;
}

export interface FindOptions {
  readonly runner?: MakeRunner;
  /** How long a search may take before it is stopped, in ms. */
  readonly deadlineMs?: number;
  /** How long typing must pause before the search, in ms. */
  readonly typingMs?: number;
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
  /** The search ran past its deadline and was stopped. */
  readonly slow: boolean;
  /** What a screen reader says: changed by the user's own changes and steps, not by output. */
  readonly spoken: string;
  /** Goes up each time the bar should take the focus and select its text. */
  readonly focusRequest: number;
}

/** The least time between two searches while output runs, in ms. */
const EVERY_MS = 100;
/** Decorations on screen at most; the current match is always one of them. */
const MAX_DECORATIONS = 128;
/** A search stopped past this, in ms: far past what a plain one takes on a full scrollback. */
export const DEADLINE_MS = 1500;
/** A worker that has not begun the search by this, in ms, failed to load or read. */
const STARTUP_MS = 15_000;
/** Typing pauses this long before the search: an input method sends a backspace and a letter per mark. */
export const TYPING_MS = 75;
export const TOO_SLOW = "Pattern too slow";
export const NOT_A_PATTERN = "Not a valid regular expression";

type Mode = "view" | "keep";

interface Drawn {
  readonly marker: IMarker;
  readonly decoration: { dispose(): void };
  readonly x: number;
  readonly width: number;
  readonly colour: string;
  readonly text: string;
}

interface Inflight {
  readonly id: number;
  /** The query's generation it searched for. */
  readonly gen: number;
  readonly mode: Mode;
  readonly announce: boolean;
  readonly epoch: number;
  readonly posted: number;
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
  slow: false,
  spoken: "",
  focusRequest: 0,
};

/** The worker the app searches in. */
export const workerRunner: MakeRunner = (reply) => {
  const worker = new Worker(new URL("./find.worker.ts", import.meta.url), { type: "module" });
  worker.addEventListener("message", (event: MessageEvent<FromFinder>) => reply(event.data));
  return {
    post: (message) => worker.postMessage(message, []),
    terminate: () => worker.terminate(),
  };
};

export class TerminalFind {
  readonly #term: FindTerminal;
  readonly #pane: FindPane;
  readonly #makeRunner: MakeRunner;
  readonly #deadlineMs: number;
  readonly #typingMs: number;
  #state: FindState = CLOSED;
  readonly #listeners = new Set<() => void>();
  readonly #index: LineIndex;
  #runner: FindRunner | undefined;
  #hits: readonly FindHit[] = [];
  #hitsEpoch = -1;
  /** The current match, by its line's absolute row and its offset there. */
  #anchor: { line: number; start: number; epoch: number } | undefined;
  /** The block "In this command" took. */
  #block: number | undefined;
  #drawn: Drawn[] = [];
  /** Goes up with each change of what is searched for: a reply for an older one is dropped. */
  #gen = 0;
  #nextId = 0;
  #inflight: Inflight | undefined;
  #queued: { mode: Mode; announce: boolean } | undefined;
  /** A step asked for before the search it steps through came back. */
  #pendingStep: -1 | 1 | undefined;
  #deadline: ReturnType<typeof setTimeout> | undefined;
  #typingTimer: ReturnType<typeof setTimeout> | undefined;
  #searchTimer: ReturnType<typeof setTimeout> | undefined;
  #drawTimer: ReturnType<typeof setTimeout> | undefined;
  #lastSearch = 0;
  #searchCost = 0;
  #subscriptions: IDisposable[] = [];
  #attached = false;
  /** The focus request the bar last served: a bar shown again does not take the focus. */
  #focusServed = 0;
  #cover: (() => FindCover | undefined) | undefined;

  constructor(term: FindTerminal, pane: FindPane, options: FindOptions = {}) {
    this.#term = term;
    this.#index = new LineIndex(term);
    this.#pane = pane;
    this.#makeRunner = options.runner ?? workerRunner;
    this.#deadlineMs = options.deadlineMs ?? DEADLINE_MS;
    this.#typingMs = options.typingMs ?? TYPING_MS;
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
    this.#set({
      open: true,
      ...(term === undefined ? {} : { term }),
      focusRequest: this.#state.focusRequest + 1,
    });
    this.#syncListening();
    if (!wasOpen || term !== undefined) {
      this.#gen += 1;
      this.#search("view", true);
    } else {
      // Reopened as it was: the blocks may have changed since.
      this.#set({});
    }
  }

  /** Closes the bar: the matches stop showing; the query is kept for the next open. */
  close(): void {
    if (!this.#state.open) return;
    this.#gen += 1;
    this.#pendingStep = undefined;
    this.#set({
      open: false,
      count: 0,
      index: -1,
      capped: false,
      scoped: false,
      slow: false,
      spoken: "",
    });
    this.#syncListening();
    clearTimeout(this.#typingTimer);
    this.#typingTimer = undefined;
    this.#queued = undefined;
    // A search still running is for nothing now.
    if (this.#inflight) this.#dropRunner();
    this.#clear();
    this.#hits = [];
    this.#anchor = undefined;
    this.#block = undefined;
  }

  /** Changes the query and finds again from the top of the view; typing waits for a pause. */
  setQuery(change: Partial<FindQuery>): void {
    if (!this.#state.open) return;
    const typed = change.term !== undefined && change.term !== this.#state.term;
    const toggled =
      (change.matchCase !== undefined && change.matchCase !== this.#state.matchCase) ||
      (change.regex !== undefined && change.regex !== this.#state.regex);
    this.#set(change);
    if (!typed && !toggled) return;
    this.#gen += 1;
    this.#pendingStep = undefined;
    clearTimeout(this.#typingTimer);
    this.#typingTimer = undefined;
    if (typed && !toggled) {
      this.#typingTimer = setTimeout(() => {
        this.#typingTimer = undefined;
        this.#search("view", true);
      }, this.#typingMs);
    } else {
      this.#search("view", true);
    }
  }

  /** "In this command": takes the block the pane offers, or the whole buffer again. */
  setScoped(scoped: boolean): void {
    if (!this.#state.open) return;
    this.#block = scoped ? this.#pane.pickBlock() : undefined;
    this.#set({ scoped: this.#block !== undefined });
    this.#gen += 1;
    this.#search("view", true);
  }

  /** Moves to the next (1) or previous (-1) match, round past the ends, and shows it. */
  step(direction: -1 | 1): void {
    if (!this.#state.open) return;
    // Typed, then Enter before the pause ended: the search runs now, and the step after it.
    const searching = this.#inflight;
    if (
      this.#typingTimer !== undefined ||
      (searching?.announce === true && searching.gen === this.#gen)
    ) {
      this.#pendingStep = direction;
      if (this.#typingTimer !== undefined) {
        clearTimeout(this.#typingTimer);
        this.#typingTimer = undefined;
        this.#search("view", true);
      }
      return;
    }
    if (this.#hits.length === 0) return;
    const count = this.#hits.length;
    const index =
      this.#state.index < 0
        ? direction > 0
          ? 0
          : count - 1
        : (this.#state.index + direction + count) % count;
    this.#makeCurrent(index);
    this.#set({ spoken: countLabel(index, count, this.#state.capped) });
    this.#reveal();
    this.#draw();
  }

  /**
   * The pane is shown (true) or out of sight: a hidden pane's find waits,
   * holding no decorations, and draws again when shown.
   */
  setAttached(attached: boolean): void {
    if (attached === this.#attached) return;
    this.#attached = attached;
    this.#syncListening();
    this.#clear();
    if (attached && this.#state.open) this.#search("keep", false);
  }

  /** Whether the bar should take the focus for `request`; true once per request. */
  takeFocus(request: number): boolean {
    if (!this.#state.open || this.#focusServed >= request) return false;
    this.#focusServed = request;
    return true;
  }

  /** What the bar covers, to scroll a match out from under it. */
  setCover(cover: (() => FindCover | undefined) | undefined): void {
    this.#cover = cover;
  }

  /** Draws again with the colours the theme has now. */
  redraw(): void {
    this.#clear();
    this.#draw();
  }

  /** The buffer was reset (RIS), keeping the old markers: everything is read again. */
  reset(): void {
    this.#index.invalidate();
    this.#clear();
    this.#hits = [];
    this.#anchor = undefined;
    this.#block = undefined;
    if (this.#state.open) this.#later();
  }

  dispose(): void {
    this.#attached = false;
    this.#syncListening();
    clearTimeout(this.#typingTimer);
    this.#dropRunner();
    this.#clear();
    this.#index.dispose();
    this.#listeners.clear();
  }

  /** Decorations held now; for tests. */
  get held(): number {
    return this.#drawn.length;
  }

  /** Listens to the terminal only while the bar is open and its pane shown. */
  #syncListening(): void {
    const listen = this.#state.open && this.#attached;
    if (listen === this.#subscriptions.length > 0) return;
    if (!listen) {
      for (const subscription of this.#subscriptions) subscription.dispose();
      this.#subscriptions = [];
      clearTimeout(this.#searchTimer);
      clearTimeout(this.#drawTimer);
      this.#searchTimer = undefined;
      this.#drawTimer = undefined;
      return;
    }
    const term = this.#term;
    this.#subscriptions = [
      term.onWriteParsed(() => this.#later()),
      term.onResize(() => this.#later()),
      term.buffer.onBufferChange(() => {
        // The other screen has its own rows, markers and no blocks.
        this.#clear();
        this.#block = undefined;
        this.#set({ scoped: false });
        this.#gen += 1;
        this.#search("view", false);
      }),
      term.onScroll(() => this.#drawSoon()),
    ];
  }

  /** A search after output, no sooner than the last one allows. */
  #later(): void {
    if (this.#searchTimer !== undefined || !this.#state.open) return;
    const wait = Math.max(EVERY_MS, this.#searchCost * 4) - (performance.now() - this.#lastSearch);
    this.#searchTimer = setTimeout(
      () => {
        this.#searchTimer = undefined;
        this.#search("keep", false);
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
   * `announce`: the user asked, so the result is said.
   */
  #search(mode: Mode, announce: boolean): void {
    if (!this.#state.open || !this.#attached) return;
    if (this.#inflight) {
      // One at a time: the newest waits, and one for the user wins over one for output.
      const queued = this.#queued;
      this.#queued = {
        mode: queued?.mode === "view" ? "view" : mode,
        announce: (queued?.announce ?? false) || announce,
      };
      return;
    }
    const pattern = compileQuery(this.#state);
    if (!pattern || "error" in pattern) {
      this.#hits = [];
      this.#anchor = undefined;
      const error = pattern?.error;
      this.#set({
        count: 0,
        index: -1,
        capped: false,
        error,
        slow: false,
        ...(announce ? { spoken: error === undefined ? "" : NOT_A_PATTERN } : {}),
      });
      this.#clear();
      return;
    }
    // A pattern too slow is not run again for output: only when the query changes.
    if (!announce && mode === "keep" && this.#state.slow) return;
    const before = this.#index.trimmed();
    const anchorRow =
      this.#anchor && before !== undefined && this.#anchor.epoch === this.#index.epoch
        ? this.#anchor.line - before
        : undefined;
    const fresh = this.#runner === undefined;
    const runner = this.#runner ?? this.#makeRunner((reply) => this.#reply(reply));
    this.#runner = runner;
    runner.post(this.#index.refresh(fresh));
    const trimmed = this.#index.trimmed() ?? 0;
    const epoch = this.#index.epoch;
    // The current match's line, where it is after the read.
    if (this.#anchor && anchorRow !== undefined) {
      this.#anchor = { ...this.#anchor, line: anchorRow + trimmed, epoch };
    }
    let range = this.#block === undefined ? undefined : this.#pane.blockRows(this.#block);
    if (this.#block !== undefined && !range) {
      // The block went: trimmed, erased or reset.
      this.#block = undefined;
      range = undefined;
      this.#set({ scoped: false });
    }
    const buffer = this.#term.buffer.active;
    const id = ++this.#nextId;
    this.#inflight = { id, gen: this.#gen, mode, announce, epoch, posted: performance.now() };
    runner.post({
      type: "search",
      id,
      source: pattern.source,
      flags: pattern.flags,
      from: (range?.from ?? 0) + trimmed,
      to: (range?.to ?? buffer.length - 1) + trimmed,
    });
    this.#deadline = setTimeout(() => this.#timeout(id), Math.max(STARTUP_MS, this.#deadlineMs));
  }

  #reply(reply: FromFinder): void {
    const inflight = this.#inflight;
    if (!inflight || reply.id !== inflight.id) return;
    if (reply.type === "started") {
      clearTimeout(this.#deadline);
      this.#deadline = setTimeout(() => this.#timeout(reply.id), this.#deadlineMs);
      return;
    }
    clearTimeout(this.#deadline);
    this.#inflight = undefined;
    this.#lastSearch = performance.now();
    this.#searchCost = this.#lastSearch - inflight.posted;
    if (inflight.gen === this.#gen && this.#state.open) this.#take(reply, inflight);
    this.#next();
  }

  /** The search ran past its deadline: the worker goes, and a new one reads everything again. */
  #timeout(id: number): void {
    const inflight = this.#inflight;
    if (!inflight || inflight.id !== id) return;
    this.#inflight = undefined;
    this.#dropRunner();
    if (inflight.gen === this.#gen && this.#state.open) {
      this.#hits = [];
      this.#anchor = undefined;
      this.#set({
        count: 0,
        index: -1,
        capped: false,
        error: undefined,
        slow: true,
        ...(inflight.announce ? { spoken: TOO_SLOW } : {}),
      });
      this.#clear();
    }
    this.#next();
  }

  #next(): void {
    const queued = this.#queued;
    this.#queued = undefined;
    if (queued) this.#search(queued.mode, queued.announce);
  }

  #take(reply: Extract<FromFinder, { type: "found" }>, inflight: Inflight): void {
    this.#hits = reply.hits;
    this.#hitsEpoch = inflight.epoch;
    const anchor =
      inflight.mode === "keep" && this.#anchor?.epoch === inflight.epoch ? this.#anchor : undefined;
    const trimmed = this.#index.trimmed() ?? 0;
    const index = anchor
      ? hitAtOrAfter(reply.hits, anchor)
      : hitFromRow(reply.hits, this.#term.buffer.active.viewportY + trimmed);
    const count = reply.hits.length;
    this.#set({
      count,
      capped: reply.capped,
      error: undefined,
      slow: false,
      ...(inflight.announce ? { spoken: countLabel(index, count, reply.capped) } : {}),
    });
    if (index < 0) {
      this.#anchor = undefined;
      this.#set({ index: -1 });
    } else {
      this.#makeCurrent(index);
      if (inflight.mode === "view") this.#reveal();
    }
    this.#draw();
    const step = this.#pendingStep;
    this.#pendingStep = undefined;
    if (step !== undefined) this.step(step);
  }

  #makeCurrent(index: number): void {
    const hit = this.#hits[index];
    if (!hit) return;
    this.#anchor = { line: hit.line, start: hit.start, epoch: this.#hitsEpoch };
    this.#set({ index });
  }

  /** Scrolls the current match into view, a third down, unless it shows already, clear of the bar. */
  #reveal(): void {
    const hit = this.#hits[this.#state.index];
    const trimmed = this.#index.trimmed();
    if (!hit || trimmed === undefined || this.#hitsEpoch !== this.#index.epoch) return;
    const buffer = this.#term.buffer.active;
    const first = hit.row - trimmed;
    const last = hit.lastRow - trimmed;
    const top = buffer.viewportY;
    const bottom = top + this.#term.rows - 1;
    if (first >= top && last <= bottom && !this.#underBar(hit, trimmed)) return;
    this.#term.scrollToLine(Math.max(0, first - Math.floor(this.#term.rows / 3)));
  }

  /** Whether a match on screen lies under the bar. */
  #underBar(hit: FindHit, trimmed: number): boolean {
    const cover = this.#cover?.();
    if (!cover) return false;
    const top = this.#term.buffer.active.viewportY;
    if (hit.row - trimmed - top >= cover.rows) return false;
    const runs = this.#runsFor(hit, trimmed, new Map()) ?? [];
    return runs.some((run) => run.row - top < cover.rows && run.x + run.width > cover.fromCol);
  }

  /** A hit's cells, by buffer row; `undefined` when its line changed since the search. */
  #runsFor(
    hit: FindHit,
    trimmed: number,
    cache: Map<number, CellPlace[] | undefined>,
  ): CellRun[] | undefined {
    if (!cache.has(hit.line)) {
      const line = this.#index.line(hit.line);
      const row = hit.line - trimmed;
      let places: CellPlace[] | undefined;
      if (line && row >= 0) {
        places = linePlaces(this.#term.buffer.active, row, line.rows);
        if (places.length !== line.length) places = undefined;
      }
      cache.set(hit.line, places);
    }
    const places = cache.get(hit.line);
    return places && runsOf(places, hit.start, hit.end);
  }

  /** Draws the matches on screen, keeping decorations that stay the same. O(M log + D). */
  #draw(): void {
    const colours = this.#state.open && this.#attached ? this.#pane.colours() : undefined;
    const trimmed = this.#index.trimmed();
    if (!colours || this.#hits.length === 0 || this.#hitsEpoch !== this.#index.epoch) {
      this.#clear();
      return;
    }
    if (trimmed === undefined) {
      // Cleared or reset under the matches: they show again after the next search.
      this.#clear();
      this.#later();
      return;
    }
    const buffer = this.#term.buffer.active;
    const top = buffer.viewportY;
    const bottom = top + this.#term.rows - 1;
    const cache = new Map<number, CellPlace[] | undefined>();
    const wanted = new Map<string, { run: CellRun; colour: string }>();
    const add = (hit: FindHit, colour: string) => {
      for (const run of this.#runsFor(hit, trimmed, cache) ?? []) {
        if (run.row < top || run.row > bottom) continue;
        if (wanted.size >= MAX_DECORATIONS) return;
        wanted.set(`${run.row}:${run.x}:${run.width}:${colour}:${colours.text}`, { run, colour });
      }
    };
    const current = this.#hits[this.#state.index];
    if (current) add(current, colours.active);
    for (
      let index = firstEndingFrom(this.#hits, top + trimmed);
      index < this.#hits.length;
      index += 1
    ) {
      const hit = this.#hits[index];
      if (!hit || hit.row - trimmed > bottom || wanted.size >= MAX_DECORATIONS) break;
      if (hit !== current) add(hit, colours.match);
    }
    const kept: Drawn[] = [];
    for (const drawn of this.#drawn) {
      // Keyed by where its marker is now: a trim moves the marker with its text.
      const key = `${drawn.marker.line}:${drawn.x}:${drawn.width}:${drawn.colour}:${drawn.text}`;
      if (!drawn.marker.isDisposed && wanted.delete(key)) {
        kept.push(drawn);
      } else {
        drawn.decoration.dispose();
        drawn.marker.dispose();
      }
    }
    for (const { run, colour } of wanted.values()) {
      const marker = this.#term.registerMarker(run.row - (buffer.baseY + buffer.cursorY));
      if (!marker) continue;
      const decoration = this.#term.registerDecoration({
        marker,
        x: run.x,
        width: run.width,
        backgroundColor: colour,
        foregroundColor: colours.text,
        layer: "top",
      });
      if (decoration) {
        kept.push({ marker, decoration, x: run.x, width: run.width, colour, text: colours.text });
      } else {
        marker.dispose();
      }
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

  #dropRunner(): void {
    clearTimeout(this.#deadline);
    this.#runner?.terminate();
    this.#runner = undefined;
    this.#inflight = undefined;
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
    a.slow === b.slow &&
    a.spoken === b.spoken &&
    a.focusRequest === b.focusRequest
  );
}
