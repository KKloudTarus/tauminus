// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { AgentKeyView } from "@/ipc/index.ts";
import type { PaneAttention } from "@/features/terminal/activity.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { noneOpenedSince } from "@/design/focus.ts";
import { isLive } from "@/features/workspace/close-tab.ts";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { rememberPaneConversation } from "@/app/agent-conversation.ts";
import { agentKeyId, type AgentAttentionView } from "@/ipc/agents.ts";
import type { WindowState } from "@/app/window-state.ts";
import type { Workbench } from "@/app/workbench.ts";

const PANE_MARK = {
  needsInput: "waiting",
  failed: "error",
  interrupted: "error",
  completed: "unread",
} satisfies Record<AgentAttentionView, Exclude<PaneAttention, "idle">>;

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
   * whether no dialog or menu opened, and the person went to no text field and no other screen of
   * the phone.
   */
  #atNotice: {
    choices: number;
    question?: WeakRef<Element> | undefined;
    noneNewer: () => boolean;
    /** Retry was pressed for it. */
    retried?: boolean;
  } = { choices: 0, noneNewer: () => true };

  /** Whether nothing opened over the terminals since the last notice came. */
  get noneSinceNotice(): () => boolean {
    return this.#atNotice.noneNewer;
  }

  /** A newer notice replaces one still waiting, as a newer pick does, and another agent still looked for. */
  queueNotification(key: AgentKeyView): void {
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
    const noneOpened = noneOpenedSince();
    return () => noneOpened() && (this.#phoneTerminalVisible || windowLayout.visits === visits);
  }

  /** Lists the agents again. For a waiting notice what is open now was the way here, not newer. */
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

  /**
   * Marks a finished result seen once the user is shown it: its tab is the
   * active tab with a live attached client and the window is visible. One
   * watcher for the whole app; a result already in flight is not sent twice,
   * and a failed attach marks nothing (there is no live client then). A
   * rejection is reported through the existing notify.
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
    /** The canonical key text of the live session the active tab shows, or `undefined`. */
    const shownKey = (focusedOnly = false): AgentKeyView | undefined => {
      const tab = this.#app.workspace.activeTab;
      if (!tab) return undefined;
      // The focused pane first; a tab that shows several panes falls back to
      // the others when the focused one holds no session.
      const focused = tab.focused;
      const focusedKey = this.#livePlainAgentKey(focused);
      if (
        focusedOnly ||
        this.#app.windowLayout.isPhone ||
        focusedKey !== undefined ||
        this.#state.maximized === tab.id
      )
        return focusedKey;
      for (const pane of paneIds(tab.root)) {
        if (pane === focused) continue;
        const text = this.#livePlainAgentKey(pane);
        if (text !== undefined) return text;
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
          !this.#app.start.getSnapshot().open &&
          !(typeof document !== "undefined" && document.hidden);
        const selected = visible ? shownKey(true) : undefined;
        const selectedId = selected && agentKeyId(selected);
        if (selectedId !== noticePane) {
          noticePane = selectedId;
          focusUpdate = focusUpdate
            .then(() => agents.client.noticePane?.(selected ?? null))
            .catch((error: unknown) =>
              console.warn("Agent notification focus update failed", error),
            );
        }
        const shown =
          visible && (typeof document === "undefined" || document.hasFocus())
            ? (selected ?? shownKey())
            : undefined;
        const text = shown && agentKeyId(shown);
        // A different session became the shown one: retry blocked results, and
        // drop the memory-only unread override for the session now shown.
        if (text !== this.shownAgent) {
          this.shownAgent = text;
          this.#seenBlocked.clear();
          if (text !== undefined) {
            const row = agents.backendRows().find((r) => agentKeyId(r.key) === text);
            if (row) agents.clearUnread(row.key);
          }
        }
        if (text === undefined) return;
        for (const row of agents.backendRows()) {
          if (!row.unseen || (row.result !== "completed" && row.result !== "failed")) continue;
          const id = agentKeyId(row.key);
          if (id !== text) continue;
          const mark = JSON.stringify([agents.device, id]);
          if (
            this.#seenPending.has(mark) ||
            (this.#seenBlocked.has(mark) && this.#seenBlocked.get(mark) === row.resultSerial)
          )
            continue;
          const sent = row.resultSerial;
          this.#seenPending.add(mark);
          void agents
            .markShown(row.key, sent)
            .catch((error: unknown) => {
              this.#seenBlocked.set(mark, sent);
              this.#app.hosts.notify(`Could not mark the result seen: ${messageOf(error)}`);
            })
            .finally(() => {
              this.#seenPending.delete(mark);
              // A new result that arrived while this `seen` was in flight was
              // skipped above, so check again. Only check when the row's
              // result serial moved on from the one sent, so it does not loop
              // when nothing changed.
              const now = agents.backendRows().find((r) => agentKeyId(r.key) === id);
              if (now && now.resultSerial !== sent) check();
            });
        }
      } finally {
        checking = false;
      }
    };
    const onVisibility = () => {
      this.#seenBlocked.clear();
      check();
    };
    const unsubStart = this.#app.start.subscribe(check);
    const unsubAttention = agents.onAttention((row, edge) => {
      const plain = this.plainAgentPane(row.key);
      if (plain) this.#app.workspace.terminal(plain.pane)?.markAgentActivity(PANE_MARK[edge]);
    });
    const unsubStore = agents.subscribe(check);
    const unsubWorkspace = this.#app.workspace.subscribe(check);
    const unsubShell = this.#app.subscribe(check);
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibility);
      window.addEventListener("focus", onVisibility);
    }
    this.#stopSeenWatch = () => {
      unsubStart();
      unsubAttention();
      unsubStore();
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
    this.#stopConversations?.();
    this.#stopSeenWatch?.();
  }
}
