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
 * marker costs each scrolled line a call. Matches side by side on a row
 * share one decoration, so a screen dense with them is drawn whole. While
 * the bar is open and its pane shown, output runs the search again at most
 * every 100 ms (longer when reading and searching take long), a resize
 * once the size settles, and the current match stays the one it was: a
 * marker on its line follows trims and the rows a resize rewraps.
 *
 * The worker is let go of when the bar closes; one that fails to load or
 * breaks makes the bar say find is unavailable.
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
  rowOffset,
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
interface FindPane {
  /** The block "In this command" takes now, by id: none on the alternate screen. */
  pickBlock(): number | undefined;
  /**
   * Block `id`'s buffer rows and the cells it starts and ends at, or
   * `undefined` once it has gone: from cell `fromX` of row `from` to cell
   * `toX` of row `to`, or the row's end without one.
   */
  blockRange(
    id: number,
  ): { from: number; fromX: number; to: number; toX: number | undefined } | undefined;
  /** The colours to draw with, `#rrggbb`; `undefined` draws nothing. */
  colours(): FindColours | undefined;
}

export interface FindColours {
  readonly match: string;
  readonly active: string;
  readonly text: string;
}

/** Where the search runs; the worker in the app, the same code in this thread in tests. */
interface FindRunner {
  post(message: ToFinder): void;
  terminate(): void;
}

/** Makes a runner that answers through `reply`, and calls `fail` when it cannot go on. */
export type MakeRunner = (reply: (message: FromFinder) => void, fail: () => void) => FindRunner;

/** The screen rows from the top, and the columns from `fromCol` on, the bar covers. */
export interface FindCover {
  readonly rows: number;
  readonly fromCol: number;
}

interface FindOptions {
  readonly runner?: MakeRunner;
  /** How long a search may take before it is stopped, in ms. */
  readonly deadlineMs?: number;
  /** How long typing must pause before the search, in ms. */
  readonly typingMs?: number;
  /** How long the size must stay the same before a resize reads everything again, in ms. */
  readonly resizeMs?: number;
  /** How long a worker may take to begin a search before it counts as failed to load, in ms. */
  readonly startupMs?: number;
}

interface FindState extends FindQuery {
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
  /** The worker failed to load, or broke: nothing can be found until the query changes. */
  readonly unavailable: boolean;
  /** What a screen reader says: changed by the user's own changes and steps, not by output. */
  readonly spoken: string;
  /** Goes up each time the bar should take the focus and select its text. */
  readonly focusRequest: number;
}

/** The least time between two searches while output runs, in ms. */
const EVERY_MS = 100;
/** A search stopped past this, in ms: far past what a plain one takes on a full scrollback. */
const DEADLINE_MS = 1500;
/** A worker that has not begun the search by this, in ms, failed to load or read. */
const STARTUP_MS = 15_000;
/** Typing pauses this long before the search: an input method sends a backspace and a letter per mark. */
const TYPING_MS = 75;
/** A resize reads every row again: once, this long after a drag's last step. */
const RESIZE_MS = 250;
export const TOO_SLOW = "Pattern too slow";
export const UNAVAILABLE = "Find unavailable";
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
  /** When the search began on this side: reading the rows counts in its cost. */
  readonly posted: number;
  /** The worker has begun it: a worker that never begins failed to load. */
  started: boolean;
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
  unavailable: false,
  spoken: "",
  focusRequest: 0,
};

/** The worker the app searches in. */
const workerRunner: MakeRunner = (reply, fail) => {
  const worker = new Worker(new URL("./find.worker.ts", import.meta.url), { type: "module" });
  worker.addEventListener("message", (event: MessageEvent<FromFinder>) => reply(event.data));
  // A script that does not load, an error thrown in it, or a reply that cannot be read.
  worker.addEventListener("error", fail);
  worker.addEventListener("messageerror", fail);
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
  readonly #resizeMs: number;
  readonly #startupMs: number;
  #state: FindState = CLOSED;
  readonly #listeners = new Set<() => void>();
  readonly #index: LineIndex;
  #runner: FindRunner | undefined;
  #hits: readonly FindHit[] = [];
  #hitsEpoch = -1;
  /** The current match: a marker on its line's first row, and its offset in the line. */
  #anchor: { marker: IMarker; start: number } | undefined;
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
  #resizeTimer: ReturnType<typeof setTimeout> | undefined;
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
    this.#resizeMs = options.resizeMs ?? RESIZE_MS;
    this.#startupMs = options.startupMs ?? STARTUP_MS;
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
      unavailable: false,
      spoken: "",
    });
    this.#syncListening();
    clearTimeout(this.#typingTimer);
    this.#typingTimer = undefined;
    this.#queued = undefined;
    // The worker's copy of the lines, and the page's index of them, go: the next open reads again.
    this.#dropRunner();
    this.#index.release();
    this.#clear();
    this.#hits = [];
    this.#dropAnchor();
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
    this.#dropAnchor();
    this.#block = undefined;
    if (this.#state.open) this.#later();
  }

  dispose(): void {
    this.#attached = false;
    this.#syncListening();
    clearTimeout(this.#typingTimer);
    this.#dropRunner();
    this.#clear();
    this.#dropAnchor();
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
      clearTimeout(this.#resizeTimer);
      this.#searchTimer = undefined;
      this.#drawTimer = undefined;
      this.#resizeTimer = undefined;
      return;
    }
    const term = this.#term;
    this.#subscriptions = [
      term.onWriteParsed(() => this.#later()),
      term.onResize(() => this.#resized()),
      term.buffer.onBufferChange(() => {
        // The other screen has its own rows, markers and no blocks.
        this.#clear();
        this.#dropAnchor();
        this.#block = undefined;
        this.#set({ scoped: false });
        this.#gen += 1;
        this.#search("view", false);
      }),
      term.onScroll(() => this.#drawSoon()),
    ];
  }

  /**
   * The size changed: every row is read again, once the size settles. The
   * decorations go now, as the rows they were on rewrap.
   */
  #resized(): void {
    this.#clear();
    clearTimeout(this.#searchTimer);
    this.#searchTimer = undefined;
    clearTimeout(this.#resizeTimer);
    this.#resizeTimer = setTimeout(() => {
      this.#resizeTimer = undefined;
      this.#search("keep", false);
    }, this.#resizeMs);
  }

  /** A search after output, no sooner than the last one allows; after a resize, when it settles. */
  #later(): void {
    if (this.#searchTimer !== undefined || this.#resizeTimer !== undefined || !this.#state.open) {
      return;
    }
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
      this.#dropAnchor();
      const error = pattern?.error;
      this.#set({
        count: 0,
        index: -1,
        capped: false,
        error,
        slow: false,
        unavailable: false,
        ...(announce ? { spoken: error === undefined ? "" : NOT_A_PATTERN } : {}),
      });
      this.#clear();
      return;
    }
    // A pattern too slow, or a worker that failed, is not tried again for output: only
    // when the query changes.
    if (!announce && mode === "keep" && (this.#state.slow || this.#state.unavailable)) return;
    const posted = performance.now();
    const fresh = this.#runner === undefined;
    const runner =
      this.#runner ??
      this.#makeRunner(
        (reply) => this.#reply(reply),
        () => this.#failed(runner),
      );
    this.#runner = runner;
    runner.post(this.#index.refresh(fresh));
    if (this.#runner !== runner) return;
    const trimmed = this.#index.trimmed() ?? 0;
    const epoch = this.#index.epoch;
    let block = this.#block === undefined ? undefined : this.#pane.blockRange(this.#block);
    if (this.#block !== undefined && !block) {
      // The block went: trimmed, erased or reset.
      this.#block = undefined;
      block = undefined;
      this.#set({ scoped: false });
    }
    const buffer = this.#term.buffer.active;
    const id = ++this.#nextId;
    this.#inflight = { id, gen: this.#gen, mode, announce, epoch, posted, started: false };
    runner.post({
      type: "search",
      id,
      source: pattern.source,
      flags: pattern.flags,
      // A block's edges by cell, as text offsets: a prompt or the next command may share its rows.
      from: (block?.from ?? 0) + trimmed,
      fromAt: block ? rowOffset(buffer, block.from, block.fromX) : 0,
      to: (block?.to ?? buffer.length - 1) + trimmed,
      toAt: block?.toX === undefined ? undefined : rowOffset(buffer, block.to, block.toX),
    });
    this.#deadline = setTimeout(
      () => this.#timeout(id),
      Math.max(this.#startupMs, this.#deadlineMs),
    );
  }

  #reply(reply: FromFinder): void {
    const inflight = this.#inflight;
    if (!inflight || reply.id !== inflight.id) return;
    if (reply.type === "started") {
      inflight.started = true;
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

  /**
   * The search ran past its deadline: the worker goes, and a new one reads
   * everything again. One that never began it did not load.
   */
  #timeout(id: number): void {
    const inflight = this.#inflight;
    if (!inflight || inflight.id !== id) return;
    this.#stopped(inflight.started ? "slow" : "unavailable", inflight);
  }

  /** The worker failed to load, threw, or sent what cannot be read. */
  #failed(runner: FindRunner): void {
    if (this.#runner !== runner) return;
    const inflight = this.#inflight;
    this.#stopped("unavailable", inflight);
  }

  #stopped(why: "slow" | "unavailable", inflight: Inflight | undefined): void {
    this.#dropRunner();
    // A step waits for a search that has ended: it is not one for the next.
    this.#pendingStep = undefined;
    if (this.#state.open && (inflight === undefined || inflight.gen === this.#gen)) {
      this.#hits = [];
      this.#dropAnchor();
      this.#set({
        count: 0,
        index: -1,
        capped: false,
        error: undefined,
        slow: why === "slow",
        unavailable: why === "unavailable",
        ...(inflight?.announce === true ? { spoken: why === "slow" ? TOO_SLOW : UNAVAILABLE } : {}),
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
    const trimmed = this.#index.trimmed() ?? 0;
    const anchor = inflight.mode === "keep" ? this.#anchorAt(trimmed) : undefined;
    const index = anchor
      ? hitAtOrAfter(reply.hits, anchor)
      : hitFromRow(reply.hits, this.#term.buffer.active.viewportY + trimmed);
    const count = reply.hits.length;
    this.#set({
      count,
      capped: reply.capped,
      error: undefined,
      slow: false,
      unavailable: false,
      ...(inflight.announce ? { spoken: countLabel(index, count, reply.capped) } : {}),
    });
    if (index < 0) {
      this.#dropAnchor();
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
    this.#dropAnchor();
    const trimmed = this.#index.trimmed();
    if (trimmed !== undefined && this.#hitsEpoch === this.#index.epoch) {
      const buffer = this.#term.buffer.active;
      const marker = this.#term.registerMarker(
        hit.line - trimmed - (buffer.baseY + buffer.cursorY),
      );
      if (marker) this.#anchor = { marker, start: hit.start };
    }
    this.#set({ index });
  }

  /** The current match's line in absolute rows now, and its offset there. */
  #anchorAt(trimmed: number): { line: number; start: number } | undefined {
    const anchor = this.#anchor;
    if (!anchor || anchor.marker.isDisposed) return undefined;
    return { line: anchor.marker.line + trimmed, start: anchor.start };
  }

  #dropAnchor(): void {
    this.#anchor?.marker.dispose();
    this.#anchor = undefined;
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

  /**
   * Draws every match on screen, keeping decorations that stay the same.
   * Runs that touch on a row in one colour are one decoration, so there
   * are at most rows × cols / 2 of them. O(M log + D).
   */
  #draw(): void {
    const colours = this.#state.open && this.#attached ? this.#pane.colours() : undefined;
    const trimmed = this.#index.trimmed();
    if (!colours || this.#hits.length === 0 || this.#hitsEpoch !== this.#index.epoch) {
      this.#clear();
      return;
    }
    if (trimmed === undefined || !this.#index.fits()) {
      // Cleared, reset or resized under the matches: they show again after the next search,
      // which after a resize waits for the size to settle.
      this.#clear();
      this.#later();
      return;
    }
    const buffer = this.#term.buffer.active;
    const top = buffer.viewportY;
    const bottom = top + this.#term.rows - 1;
    const cache = new Map<number, CellPlace[] | undefined>();
    const runs: { run: CellRun; colour: string }[] = [];
    const add = (hit: FindHit, colour: string) => {
      for (const run of this.#runsFor(hit, trimmed, cache) ?? []) {
        if (run.row >= top && run.row <= bottom) runs.push({ run, colour });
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
      if (!hit || hit.row - trimmed > bottom) break;
      if (hit !== current) add(hit, colours.match);
    }
    const wanted = new Map<string, { run: CellRun; colour: string }>();
    for (const { run, colour } of mergeRuns(runs)) {
      wanted.set(`${run.row}:${run.x}:${run.width}:${colour}:${colours.text}`, { run, colour });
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

/** Runs that touch or overlap on one row in one colour, as one run. O(R log R). */
export function mergeRuns(
  runs: readonly { run: CellRun; colour: string }[],
): { run: CellRun; colour: string }[] {
  const sorted = runs.toSorted(
    (a, b) => a.run.row - b.run.row || a.run.x - b.run.x || a.colour.localeCompare(b.colour),
  );
  const out: { run: { row: number; x: number; width: number }; colour: string }[] = [];
  for (const { run, colour } of sorted) {
    const last = out.at(-1);
    if (
      last &&
      last.run.row === run.row &&
      last.colour === colour &&
      run.x <= last.run.x + last.run.width
    ) {
      last.run.width = Math.max(last.run.width, run.x + run.width - last.run.x);
    } else {
      out.push({ run: { ...run }, colour });
    }
  }
  return out;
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
    a.unavailable === b.unavailable &&
    a.spoken === b.spoken &&
    a.focusRequest === b.focusRequest
  );
}
