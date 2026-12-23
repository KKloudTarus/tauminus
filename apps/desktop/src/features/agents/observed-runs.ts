// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The observed runs of this window, as the views read them: the source's rows
// matched to the live panes by `observedRuns`. It follows the source, the
// layout and each pane's session, and hands out one snapshot per change for
// `useSyncExternalStore`.

import type { ObservedAgentSource } from "@/ipc/observed-agents.ts";
import { paneIds, type PaneId } from "@/features/workspace/layout.ts";
import type { Workspace } from "@/features/workspace/workspace.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import {
  type ObservedRun,
  type ObservedRunRef,
  type PaneBinding,
  observedRuns,
  resolveObserved,
} from "./live-runs.ts";

export interface ObservedRunsSnapshot {
  readonly runs: readonly ObservedRun[];
  readonly byPane: ReadonlyMap<PaneId, ObservedRun>;
}

const EMPTY: ObservedRunsSnapshot = { runs: [], byPane: new Map() };

type Terminals = Pick<Workspace<TerminalController, unknown>, "getSnapshot" | "terminal">;

/** The panes of every tab, in tab order then pane order, as the selector reads them. */
export function paneBindings(workspace: Terminals): PaneBinding[] {
  return workspace.getSnapshot().tabs.flatMap((tab) =>
    paneIds(tab.root).map((pane) => {
      const terminal = workspace.terminal(pane);
      return {
        tabId: tab.id,
        pane,
        sessionId: terminal?.sessionId,
        live: terminal?.getStatus().kind === "running",
        managed: terminal?.spec.kind === "plain-agent",
      };
    }),
  );
}

export class ObservedRuns {
  readonly #source: ObservedAgentSource;
  readonly #workspace: Terminals & Pick<Workspace<TerminalController, unknown>, "subscribe">;
  readonly #listeners = new Set<() => void>();
  #snapshot = EMPTY;
  #stops: (() => void)[] = [];
  #terminals = new Map<TerminalController, () => void>();

  constructor(
    source: ObservedAgentSource,
    workspace: Terminals & Pick<Workspace<TerminalController, unknown>, "subscribe">,
  ) {
    this.#source = source;
    this.#workspace = workspace;
  }

  get source(): ObservedAgentSource {
    return this.#source;
  }

  subscribe = (listener: () => void): (() => void) => {
    if (this.#listeners.size === 0) this.#attach();
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
      if (this.#listeners.size === 0) this.#detach();
    };
  };

  /**
   * The current runs. Recomputed on each read, O(p + r), and the previous
   * snapshot returned while nothing a view shows changed.
   */
  getSnapshot = (): ObservedRunsSnapshot => {
    const runs = observedRuns(this.#source.getRows(), paneBindings(this.#workspace));
    const before = this.#snapshot.runs;
    if (
      runs.length === before.length &&
      runs.every(
        (run, i) =>
          run.row === before[i]!.row &&
          run.pane === before[i]!.pane &&
          run.tabId === before[i]!.tabId,
      )
    )
      return this.#snapshot;
    this.#snapshot =
      runs.length === 0 ? EMPTY : { runs, byPane: new Map(runs.map((run) => [run.pane, run])) };
    return this.#snapshot;
  };

  /** The run `ref` names, revalidated now; see {@link resolveObserved}. */
  resolve(ref: ObservedRunRef): ObservedRun | undefined {
    return resolveObserved(ref, this.getSnapshot().runs);
  }

  dispose(): void {
    this.#listeners.clear();
    this.#detach();
  }

  #attach(): void {
    this.#stops = [
      this.#source.subscribe(() => this.#changed()),
      this.#workspace.subscribe(() => {
        this.#watchTerminals();
        this.#changed();
      }),
    ];
    this.#watchTerminals();
  }

  #detach(): void {
    for (const stop of this.#stops) stop();
    this.#stops = [];
    for (const stop of this.#terminals.values()) stop();
    this.#terminals.clear();
  }

  /** Follows each pane's session: a session starts, ends or is replaced. O(p). */
  #watchTerminals(): void {
    const open = new Set<TerminalController>();
    for (const tab of this.#workspace.getSnapshot().tabs) {
      for (const pane of paneIds(tab.root)) {
        const terminal = this.#workspace.terminal(pane);
        if (!terminal) continue;
        open.add(terminal);
        if (!this.#terminals.has(terminal)) {
          const stopStatus = terminal.subscribe(() => this.#changed());
          const stopSpec = terminal.subscribeSpec(() => this.#changed());
          this.#terminals.set(terminal, () => {
            stopStatus();
            stopSpec();
          });
        }
      }
    }
    for (const [terminal, stop] of this.#terminals) {
      if (open.has(terminal)) continue;
      stop();
      this.#terminals.delete(terminal);
    }
  }

  #changed(): void {
    const before = this.#snapshot;
    if (this.getSnapshot() === before) return;
    for (const listener of this.#listeners) listener();
  }
}
