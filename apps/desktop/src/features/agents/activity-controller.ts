// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { flushSync } from "react-dom";
import type { AgentKeyView } from "@/ipc/index.ts";
import type { PaneAttention } from "@/features/terminal/activity.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { stillAtPick } from "@/design/focus.ts";
import { isLive } from "@/features/workspace/close-tab.ts";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import type { ObservedRun, ObservedRunRef } from "./live-runs.ts";
import { activateRun } from "./run-activation.ts";
import { rememberPaneConversation } from "@/app/agent-conversation.ts";
import { agentKeyId, type AgentAttentionView } from "@/ipc/agents.ts";
import type { WindowState } from "@/app/window-state.ts";
import type { Workbench } from "@/app/workbench.ts";

const PANE_MARK = {
  needsInput: "waiting",
  failed: "error",
  completed: "unread",
} satisfies Record<AgentAttentionView, Exclude<PaneAttention, "idle">>;

/** An agent a pane has on show: started from the app, or found in its terminal. */
type OnShow = { readonly key: AgentKeyView } | { readonly run: ObservedRun };

function showId(shown: OnShow): string {
  return "key" in shown ? agentKeyId(shown.key) : shown.run.row.observationId;
}

/** Follows live agent sessions and marks the results shown in this window. */
export class AgentActivityController {
  get #state(): WindowState {
    return this.#app.getState();
  }

  readonly #app: Workbench;

  constructor(app: Workbench) {
    this.#app = app;
  }

  #stopConversations: (() => void) | undefined;

  /** Stops the Agents seen watcher. */
  #stopSeenWatch: (() => void) | undefined;
  #checkShown: (() => void) | undefined;

  coverChanged(): void {
    this.#checkShown?.();
  }

  /** The result keys a `seen` call is already in flight for, so none repeats. */
  readonly #seenPending = new Set<string>();

  /** Keys whose `seen` was rejected, with the result serial it was blocked at: not retried until the next tab change, visibility change or new result. */
  readonly #seenBlocked = new Map<string, string>();

  /** The shown session key the watcher last saw, so the session becoming shown clears the override once. */
  shownAgent: string | undefined;
  #phoneTerminalVisible = true;
  get phoneTerminalVisible(): boolean {
    return this.#phoneTerminalVisible;
  }

  setPhoneTerminalVisible(visible: boolean): void {
    if (this.#phoneTerminalVisible === visible) return;
    this.#phoneTerminalVisible = visible;
    this.#app.tabs.syncWatched();
    this.#app.setState({ ...this.#state });
  }

  /**
   * At the last notice: the workspace's count of picks and the question with the keyboard. Since:
   * whether the person is still where they were, as {@link stillAtPick} says, and went to no other
   * screen of the phone.
   */
  #atNotice: {
    choices: number;
    question?: WeakRef<Element> | undefined;
    noneNewer: () => boolean;
    /** Retry was pressed for it. */
    retried?: boolean;
  } = { choices: 0, noneNewer: () => true };

  /** Whether the person is still where they were when the last notice came. */
  get noneSinceNotice(): () => boolean {
    return this.#atNotice.noneNewer;
  }

  /** A newer notice replaces one still waiting, as a newer pick does, and another agent still looked for. */
  queueNotification(key: AgentKeyView): void {
    this.#cancelObserved?.();
    this.#app.savedWorkspaces.supersede(key);
    this.#atNotice = {
      choices: this.#app.workspace.choices,
      question: this.#app.openQuestion(),
      noneNewer: this.#noneFromNow(),
    };
    this.#app.setState({ ...this.#state, notificationTarget: key });
  }

  #noneFromNow(): () => boolean {
    const { windowLayout } = this.#app;
    const { visits } = windowLayout;
    const still = stillAtPick();
    return () => still() && (this.#phoneTerminalVisible || windowLayout.visits === visits);
  }

  /** Lists the agents again. For a waiting notice the press on Retry is the pick now. */
  retry(): void {
    if (this.awaitsRetry)
      this.#atNotice = { ...this.#atNotice, noneNewer: this.#noneFromNow(), retried: true };
    this.#app.agentSessions?.retry();
  }

  /** The page opened its tabs by itself, before it took any input: a waiting notice is not older. */
  keepNotice(): void {
    this.#atNotice = { ...this.#atNotice, choices: this.#app.workspace.choices };
  }

  /**
   * Takes the waiting notice off. False when it is not `expected`, or when it is stale: the person
   * picked or typed something since, or a question asked since holds the keyboard. For an agent
   * that has `ended` no question counts, as nothing opens.
   */
  takeNotificationTarget(expected: AgentKeyView, ended = false): boolean {
    if (this.#state.notificationTarget !== expected) return false;
    const { notificationTarget: _target, ...rest } = this.#state;
    this.#app.setState(rest);
    return (
      this.#app.workspace.choices === this.#atNotice.choices &&
      (ended || !this.#app.questionCame(this.#atNotice.question))
    );
  }

  /**
   * Whether a notice waits for Retry, as the list of agents failed, or for the list that Retry asked
   * for, and nothing newer was picked.
   */
  get awaitsRetry(): boolean {
    return (
      this.#state.notificationTarget !== undefined &&
      (this.#atNotice.retried === true ||
        this.#app.agentSessions?.getSnapshot().error !== undefined) &&
      this.#app.workspace.choices === this.#atNotice.choices
    );
  }

  /** Whether Retry is there for that notice now, so that keys may be on their way to it. */
  get offersRetry(): boolean {
    return this.awaitsRetry && this.#app.agentSessions?.getSnapshot().error !== undefined;
  }

  #showPhoneTerminal: (() => void) | undefined;

  onPhoneNotice(showTerminal: () => void): () => void {
    this.#showPhoneTerminal = showTerminal;
    return () => {
      this.#showPhoneTerminal = undefined;
    };
  }

  showNoticePane(): void {
    if (this.#showPhoneTerminal) this.#showPhoneTerminal();
    else this.#app.savedWorkspaces.closeStart(false);
  }

  #cancelObserved: (() => void) | undefined;

  /** A notice can beat both the observer's row and the attachment of its terminal. */
  openObservedNotice(ref: ObservedRunRef): void {
    this.#cancelObserved?.();
    const { observedRuns, workspace } = this.#app;
    const { notificationTarget, ...rest } = this.#state;
    if (notificationTarget) this.#app.setState(rest);
    this.#app.savedWorkspaces.supersede();
    if (observedRuns.resolve(ref)?.live) {
      this.#showObserved(ref);
      return;
    }
    this.#atNotice = { choices: workspace.choices, noneNewer: this.#noneFromNow() };
    const row = () =>
      observedRuns.source.getRows().find((one) => one.observationId === ref.observationId);
    let matched = false;
    const check = () => {
      const current = row();
      if (!current && !matched) return;
      if (!current || current.generation < ref.generation) {
        cancel();
        return;
      }
      matched = true;
      if (!observedRuns.resolve(ref)?.live) return;
      // A replacement may already be in the same batch of changes.
      queueMicrotask(() => {
        if (this.#cancelObserved !== cancel) return;
        cancel();
        if (workspace.choices !== this.#atNotice.choices || !this.#atNotice.noneNewer()) return;
        if (observedRuns.resolve(ref)?.live) this.#showObserved(ref);
      });
    };
    const stopRows = observedRuns.source.subscribe(check);
    const stopRuns = observedRuns.subscribe(check);
    const cancel = () => {
      stopRows();
      stopRuns();
      this.#cancelObserved = undefined;
    };
    this.#cancelObserved = cancel;
    check();
  }

  #showObserved(ref: ObservedRunRef): void {
    // Let the sheet release its focus trap and restore its opener before the pick.
    if (!this.#showPhoneTerminal && this.#state.navSheet)
      flushSync(() => this.#app.windowLayout.setNavSheet(false));
    if (activateRun(this.#app, { kind: "observed", ref })) this.showNoticePane();
  }

  setNeedsInputOpen(open: boolean): void {
    if (this.#state.needsInputOpen !== open)
      this.#app.setState({ ...this.#state, needsInputOpen: open });
  }

  #livePlainAgentKey(pane: PaneId): AgentKeyView | undefined {
    const terminal = this.#app.workspace.terminal(pane);
    const spec = terminal?.spec;
    return spec?.kind === "plain-agent" && isLive(terminal?.getStatus().kind)
      ? spec.key
      : undefined;
  }

  /**
   * The open tab and pane that holds an agent's key, also once the agent
   * ended or its connection was lost. O(p).
   */
  agentPane(key: AgentKeyView): { tab: Tab; pane: PaneId } | undefined {
    const id = agentKeyId(key);
    for (const tab of this.#app.workspace.getSnapshot().tabs) {
      for (const pane of paneIds(tab.root)) {
        const spec = this.#app.workspace.terminal(pane)?.spec;
        if (spec?.kind === "plain-agent" && spec.key && agentKeyId(spec.key) === id)
          return { tab, pane };
      }
    }
    return undefined;
  }

  /** As {@link agentPane}, only while the agent runs or starts there. O(p). */
  plainAgentPane(key: AgentKeyView): { tab: Tab; pane: PaneId } | undefined {
    const held = this.agentPane(key);
    return held && this.#livePlainAgentKey(held.pane) ? held : undefined;
  }

  /** The live agent `pane` runs, else the run found in its running terminal. */
  #agentIn(pane: PaneId): OnShow | undefined {
    const key = this.#livePlainAgentKey(pane);
    if (key) return { key };
    const run = this.#app.observedRuns.getSnapshot().byPane.get(pane);
    return run?.live ? { run } : undefined;
  }

  /**
   * Marks the result of what is on show as seen, for a managed agent and for
   * a found run alike. A result already in flight is not sent twice. A
   * rejection is reported through the existing notify. `again` runs when a
   * new result arrived while the mark was in flight.
   */
  #markShownSeen(shown: OnShow, again: () => void): void {
    const agents = this.#app.agentSessions;
    if (!agents) return;
    const id = showId(shown);
    const read = () => {
      if ("key" in shown) return agents.backendRows().find((row) => agentKeyId(row.key) === id);
      return this.#app.observedRuns.getSnapshot().runs.find((run) => run.row.observationId === id)
        ?.row;
    };
    const row = read();
    if (!row?.unseen) return;
    const mark = JSON.stringify([agents.device, id]);
    const sent = row.resultSerial;
    if (this.#seenPending.has(mark) || this.#seenBlocked.get(mark) === sent) return;
    this.#seenPending.add(mark);
    const marked =
      "key" in shown
        ? agents.markShown(shown.key, sent)
        : this.#app.observedRuns.markShown(id, sent);
    void marked
      .catch((error: unknown) => {
        this.#seenBlocked.set(mark, sent);
        this.#app.hosts.notify(`Could not mark the result seen: ${messageOf(error)}`);
      })
      .finally(() => {
        this.#seenPending.delete(mark);
        // A new result that arrived while the mark was in flight was skipped
        // above, so check again. Only when the serial moved on from the one
        // sent, so it does not loop when nothing changed.
        const now = read();
        if (now && now.resultSerial !== sent) again();
      });
  }

  /**
   * Marks a result seen once the user is shown it: its tab is the active tab
   * with a live attached client and the window is visible. One watcher for the
   * whole app; a failed attach marks nothing (there is no live client then).
   */
  #startSeenWatch(): void {
    const agents = this.#app.agentSessions;
    if (!agents) return;
    /** The terminals of the active tab, each subscribed to `check` while shown. */
    const terminalSubs = new Map<TerminalController, () => void>();
    /** Guards against re-entry when a terminal notifies at subscribe time. */
    let checking = false;
    let noticePane: string | null | undefined = null;
    let focusUpdate = Promise.resolve();
    /** The agent the active tab shows, or `undefined`. */
    const onShow = (focusedOnly = false): OnShow | undefined => {
      const tab = this.#app.workspace.activeTab;
      if (!tab) return undefined;
      // The focused pane first; a tab that shows several panes falls back to
      // the others when the focused one holds no agent.
      const focused = tab.focused;
      const first = this.#agentIn(focused);
      if (
        focusedOnly ||
        this.#app.windowLayout.isPhone ||
        first !== undefined ||
        this.#state.maximized === tab.id
      )
        return first;
      for (const pane of paneIds(tab.root)) {
        if (pane === focused) continue;
        const other = this.#agentIn(pane);
        if (other !== undefined) return other;
      }
      return undefined;
    };
    /**
     * Follows the terminals of the active tab: each is subscribed to `check`
     * while it is shown, so a status or attach change on a pane runs `check`.
     * Releases the ones no longer shown and adds the new ones.
     */
    const followTerminals = () => {
      const tab = this.#app.workspace.activeTab;
      const wanted = new Set<TerminalController>();
      if (tab) {
        for (const pane of paneIds(tab.root)) {
          const terminal = this.#app.workspace.terminal(pane);
          if (terminal) wanted.add(terminal);
        }
      }
      for (const [terminal, unsub] of terminalSubs) {
        if (!wanted.has(terminal)) {
          unsub();
          terminalSubs.delete(terminal);
        }
      }
      for (const terminal of wanted) {
        if (!terminalSubs.has(terminal)) {
          terminalSubs.set(terminal, terminal.subscribe(check));
        }
      }
    };
    const check = () => {
      if (checking) return;
      checking = true;
      try {
        followTerminals();
        const visible =
          this.#phoneTerminalVisible &&
          !this.#app.workAreaCovered() &&
          !this.#app.start.getSnapshot().open &&
          !(typeof document !== "undefined" && document.hidden);
        const focused = visible ? onShow(true) : undefined;
        const selected = focused && "key" in focused ? focused.key : undefined;
        // Without an agent of its own, the session: a run found in it is on show.
        const tab = visible && !selected ? this.#app.workspace.activeTab : undefined;
        const session = tab && this.#app.workspace.terminal(tab.focused)?.sessionId;
        const selectedId = selected ? agentKeyId(selected) : session;
        if (selectedId !== noticePane) {
          noticePane = selectedId;
          focusUpdate = focusUpdate
            .then(() =>
              session === undefined
                ? agents.client.noticePane?.(selected ?? null)
                : agents.client.noticePane?.(null, session),
            )
            .catch((error: unknown) =>
              console.warn("Agent notification focus update failed", error),
            );
        }
        const looking = visible && (typeof document === "undefined" || document.hasFocus());
        const shown = looking ? (focused ?? onShow()) : undefined;
        const text = shown && showId(shown);
        // A different session became the shown one: retry blocked results, and
        // drop the memory-only unread override for the session now shown.
        if (text !== this.shownAgent) {
          this.shownAgent = text;
          this.#seenBlocked.clear();
          if (shown && "key" in shown) {
            const row = agents.backendRows().find((r) => agentKeyId(r.key) === text);
            if (row) agents.clearUnread(row.key);
          }
        }
        if (shown) this.#markShownSeen(shown, check);
      } finally {
        checking = false;
      }
    };
    const onVisibility = () => {
      this.#seenBlocked.clear();
      check();
    };
    this.#checkShown = check;
    const unsubStart = this.#app.start.subscribe(check);
    const unsubAttention = agents.onAttention((row, edge) => {
      const plain = this.plainAgentPane(row.key);
      if (plain) this.#app.workspace.terminal(plain.pane)?.markAgentActivity(PANE_MARK[edge]);
    });
    const unsubStore = agents.subscribe(check);
    const unsubRuns = this.#app.observedRuns.subscribe(check);
    const unsubWorkspace = this.#app.workspace.subscribe(check);
    const unsubShell = this.#app.subscribe(check);
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibility);
      window.addEventListener("focus", onVisibility);
    }
    this.#stopSeenWatch = () => {
      this.#checkShown = undefined;
      unsubStart();
      unsubAttention();
      unsubStore();
      unsubRuns();
      unsubWorkspace();
      unsubShell();
      for (const unsub of terminalSubs.values()) unsub();
      terminalSubs.clear();
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibility);
        window.removeEventListener("focus", onVisibility);
      }
    };
    check();
  }

  watchSessions(): void {
    this.#startSeenWatch();
    this.#stopConversations = this.#app.agentSessions?.subscribe(() => {
      this.#app.workspace.forEachTerminal((terminal, pane) =>
        rememberPaneConversation(this.#app, pane, terminal),
      );
    });
  }

  dispose(): void {
    this.#cancelObserved?.();
    this.#stopConversations?.();
    this.#stopSeenWatch?.();
  }
}
