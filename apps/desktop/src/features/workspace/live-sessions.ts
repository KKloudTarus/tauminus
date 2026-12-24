// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { LiveSessionView, PaneLaunchSpec, PaneTreeSpec, WorkspaceSpec } from "@/ipc/index.ts";

/** A session a kept pane shows again. `view` is missing when the list could not be read. */
export interface ClaimedSession {
  readonly id: string;
  readonly view?: LiveSessionView;
}

/**
 * Whether its tab would close by itself, as after `exit` in a shell, or had
 * shown its end before it closed.
 */
function isOver({ end, seen, runsAgent }: LiveSessionView): boolean {
  return end !== null && (seen || (end.exitCode === 0 && !end.lost && !runsAgent));
}

/**
 * The sessions that run while a page has no pane for them, each given to
 * one pane at most: a second pane on the same session would take it from
 * the first.
 */
export class LiveSessions {
  readonly #waiting: Map<string, LiveSessionView>;
  readonly #taken = new Set<string>();
  /** The list could not be read: a pane asks for its session and hears whether it runs. */
  readonly #unknown: boolean;

  constructor(list: readonly LiveSessionView[] | undefined) {
    this.#unknown = list === undefined;
    this.#waiting = new Map((list ?? []).map((one) => [one.id, one]));
  }

  /** A pane shows `id` already. */
  forget(id: string): void {
    this.#taken.add(id);
    this.#waiting.delete(id);
  }

  /** The session `id` for the pane kept with it, if it runs and no other pane took it. */
  claim(id: string, launch: PaneLaunchSpec): ClaimedSession | undefined {
    if (this.#taken.has(id)) return undefined;
    const view = this.#waiting.get(id);
    // A pane that opens nothing by itself has nothing to fall back to, so it
    // asks only for a session known to run. An agent's asks: called ended while
    // it may run, it would offer to resume its conversation in a second one.
    const asks = launch.kind !== "unavailable" || launch.reason === "plainAgent";
    if (!view && (!this.#unknown || !asks)) return undefined;
    this.forget(id);
    return view ? { id, view } : { id };
  }

  /** Whether a pane of `workspace` was kept with a session that is here. O(P). */
  anyIn(workspace: WorkspaceSpec): boolean {
    const has = (tree: PaneTreeSpec): boolean =>
      tree.kind === "pane"
        ? tree.session != null && this.#waiting.has(tree.session)
        : tree.children.some(has);
    return workspace.tabs.some((tab) => has(tab.tree));
  }

  /** Those no pane took that have something to show. */
  unclaimed(): LiveSessionView[] {
    return [...this.#waiting.values()].filter((one) => !isOver(one));
  }

  /** Those no pane took that have nothing left to show. */
  over(): LiveSessionView[] {
    return [...this.#waiting.values()].filter(isOver);
  }
}
