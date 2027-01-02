// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { flushSync } from "react-dom";
import type { AgentKeyView } from "@/ipc/index.ts";
import type { PaneAttention } from "@/features/terminal/activity.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { focusFellBack, isTextField, overlayHasFocus, stillAtPick } from "@/design/focus.ts";
import { isLive } from "@/features/workspace/close-tab.ts";
import { hasAnswered } from "@/features/workspace/saved-workspaces.ts";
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

/** A clicked notice of an agent. */
interface Click {
  readonly target: AgentKeyView;
  /** Tells the app, once, that no later page needs it. */
  readonly done: () => void;
  /** Whether it did. */
  readonly isDone: () => boolean;
  /** Stops following what the person does. */
  readonly stop: () => void;
  /** The sessions could not be listed: only a pane that turns up shows the agent. */
  waitsForPane?: boolean;
  /** Restore session is offered for it. */
  offered?: boolean;
  /** Its agent is in front: stops following its pane and the save. */
  stopPane?: () => void;
  /** The pane in front, once its agent attached there. */
  shownIn?: PaneId;
  /** The last press or scroll was in the terminal there. */
  pressedIn?: boolean;
  /** The person used that terminal since: where they go from there is a newer choice. */
  used?: boolean;
}

/** Whether `target` is in the phone's input for the pane it shows. */
function inPhoneInput(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest("[data-pane-input]") !== null;
}

/** Whether the agent of `terminal` ended. One on a host may go on after its connection was lost. */
function hasEnded(terminal: TerminalController): boolean {
  const { spec } = terminal;
  if (terminal.getStatus().kind !== "exited" || spec.kind !== "plain-agent") return false;
  return spec.exited === true || spec.hostId === null;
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

  /**
   * The last clicked notice, until its agent is shown and attached, it ended or the person chose
   * something newer.
   */
  #click: Click | undefined;

  /**
   * A newer notice replaces one still waiting, as a newer pick does, and another agent still looked
   * for. `done` is called once, when nothing is left to do for this one: until then a page that
   * reloads needs it again.
   */
  queueNotification(key: AgentKeyView, done?: () => void): void {
    this.#startClick(key, done);
    this.#awaitAgent();
  }

  #startClick(key: AgentKeyView, done?: () => void): void {
    this.#cancelObserved?.();
    this.#app.savedWorkspaces.supersede(key);
    this.#endClick();
    const stopChoices = this.#app.workspace.onChoice(() => {
      if (this.#app.savedWorkspaces.restoringTabs || this.#opensClicked) return;
      const click = this.#click;
      if (!click?.shownIn) return this.#endClick();
      // It is counted before what it picks is in front and has the keyboard.
      setTimeout(() => {
        if (this.#click !== click) return;
        if (this.#atAgent(click)) click.used = true;
        else this.#endClick();
      });
    });
    const stopPlaces = this.#watchPlaces();
    let told = false;
    this.#click = {
      // A key of its own, so a second click on the same agent is another target.
      target: { ...key },
      done: () => {
        if (told) return;
        told = true;
        done?.();
      },
      isDone: () => told,
      stop: () => {
        stopChoices();
        stopPlaces();
      },
    };
    this.#countFromNow();
  }

  /** What the person did so far is not newer than the click. */
  #countFromNow(): void {
    this.#atNotice = {
      choices: this.#app.workspace.choices,
      question: this.#app.openQuestion(),
      noneNewer: this.#noneFromNow(),
    };
  }

  #awaitAgent(): void {
    if (!this.#click) return;
    this.#countFromNow();
    this.#app.setState({ ...this.#state, notificationTarget: this.#click.target });
  }

  #endClick(): void {
    const click = this.#click;
    this.#click = undefined;
    this.#clearTarget();
    click?.stopPane?.();
    click?.stop();
    click?.done();
  }

  #clearTarget(): void {
    const { notificationTarget: target, ...rest } = this.#state;
    if (target) this.#app.setState(rest);
  }

  /** The clicked notice, if it is for `key`. */
  #clickFor(key: AgentKeyView): Click | undefined {
    return this.#click && agentKeyId(this.#click.target) === agentKeyId(key)
      ? this.#click
      : undefined;
  }

  /** Whether the waiting notice needs a pane that turns up, as the sessions could not be listed. */
  get waitsForPane(): boolean {
    return this.#click?.waitsForPane === true;
  }

  #opensClicked = false;

  /** Runs `open`, which shows the agent `key`: for a clicked notice of it that is no newer choice. */
  opens<T>(key: AgentKeyView, open: () => T): T {
    if (!this.#clickFor(key)) return open();
    const before = this.#opensClicked;
    this.#opensClicked = true;
    try {
      return open();
    } finally {
      this.#opensClicked = before;
    }
  }

  /**
   * The agent `key` was looked for: `found` is `undefined` when nobody could say where it is. Then
   * a clicked notice for it goes on waiting, for its pane or for the next page, unless the person
   * went elsewhere since. One whose agent is in front now waits until that attached and is saved.
   */
  lookedFor(key: AgentKeyView, found: boolean | undefined): void {
    const click = this.#clickFor(key);
    if (!click) return;
    if (found) {
      if (this.#state.workerWindow) return this.#endClick();
      const { activeTab } = this.#app.workspace;
      // The keyboard may have moved by itself since, as when the page starts.
      const inFront = activeTab && this.agentPane(key)?.tab.id === activeTab.id;
      return inFront || this.noneSinceNotice() ? this.#awaitAttached(click) : this.#endClick();
    }
    if (found === false || click.isDone()) return this.#endClick();
    click.waitsForPane = true;
    this.#app.setState({ ...this.#state, notificationTarget: click.target });
  }

  /**
   * Ends `click` once the pane in front, which has its agent, attached and is saved as the one in
   * front, or once the agent ended. A page that reloads before may still show another, as it does
   * while the tabs cannot be saved.
   */
  #awaitAttached(click: Click): void {
    const pane = this.#app.workspace.activeTab?.focused;
    click.stopPane?.();
    delete click.shownIn;
    delete click.pressedIn;
    delete click.used;
    const end = () => {
      if (this.#click === click) this.#endClick();
    };
    let stopSave: (() => void) | undefined;
    const check = () => {
      const terminal = pane && this.#app.workspace.terminal(pane);
      if (!terminal || hasEnded(terminal)) return end();
      if (stopSave || !hasAnswered(terminal)) return;
      click.shownIn = pane;
      stopSave = this.#app.savedWorkspaces.whenSaved(end);
    };
    const stopPanes = this.subscribePanes(check);
    click.stopPane = () => {
      stopPanes();
      stopSave?.();
    };
    check();
  }

  /**
   * Whether the person is in the terminal that shows the agent of `click`, or in the phone's input
   * for it: using it is no newer choice. Find, a button or a menu of its pane is.
   */
  #atAgent({ shownIn, pressedIn }: Click): boolean {
    if (shownIn === undefined || this.#app.workspace.activeTab?.focused !== shownIn) return false;
    if (this.#app.start.getSnapshot().open) return false;
    const { activeElement } = document;
    const input = this.#app.workspace.terminal(shownIn)?.terminal.textarea;
    return (
      (input !== undefined && activeElement === input) ||
      inPhoneInput(activeElement) ||
      (pressedIn === true && focusFellBack())
    );
  }

  /** Whether `target` is in the terminal that shows the agent of `click`, or in its phone input. */
  #inAgent({ shownIn }: Click, target: EventTarget | null): boolean {
    // The phone shows one pane, and its input types there.
    if (shownIn !== undefined && this.#app.workspace.activeTab?.focused === shownIn) {
      if (inPhoneInput(target)) return true;
    }
    const element = shownIn && this.#app.workspace.terminal(shownIn)?.terminal.element;
    return element instanceof Element && target instanceof Node && element.contains(target);
  }

  /**
   * Follows the presses of the person and the fields they go to, which count as no pick. One that is
   * newer than the click is known to the app at once, so no later page opens the agent.
   */
  #watchPlaces(): () => void {
    const check = () => this.#checkPlace();
    // Whether it was in the terminal of the agent in front, which is remembered.
    const touched = (target: EventTarget | null) => {
      const click = this.#click;
      return click !== undefined && (click.pressedIn = this.#inAgent(click, target));
    };
    const pressed = ({ target }: Event) => {
      if (this.takesPress(target)) return;
      // The keyboard comes to the terminal after the press.
      if (!touched(target)) check();
      // A menu it opens comes after it.
      setTimeout(check);
    };
    const wheel = ({ target }: Event) => void touched(target);
    // Tab may pass a field on the way to Retry or to the offer.
    let tabbing = false;
    const key = ({ key: pressedKey }: KeyboardEvent) => {
      if (pressedKey !== "Tab" || !(this.offersRetry || this.offersRestore)) return;
      tabbing = true;
      setTimeout(() => (tabbing = false));
    };
    const moved = () => {
      if (tabbing) return;
      const field = isTextField(document.activeElement) && !overlayHasFocus();
      if (field || this.#click?.used) check();
    };
    window.addEventListener("pointerdown", pressed, true);
    window.addEventListener("click", pressed, true);
    window.addEventListener("wheel", wheel, { capture: true, passive: true });
    window.addEventListener("keydown", key, true);
    window.addEventListener("focusin", moved, true);
    return () => {
      window.removeEventListener("pointerdown", pressed, true);
      window.removeEventListener("click", pressed, true);
      window.removeEventListener("wheel", wheel, true);
      window.removeEventListener("keydown", key, true);
      window.removeEventListener("focusin", moved, true);
    };
  }

  #checkPlace(): void {
    const click = this.#click;
    if (!click || this.noneSinceNotice()) return;
    if (this.#atAgent(click)) {
      click.used = true;
      return;
    }
    // An offer of Restore session stays there and still works, but no later page makes it again.
    if (click.offered || click.waitsForPane || click.stopPane) this.#endClick();
    // Its agent may still open, but behind.
    else click.done();
  }

  /**
   * Whether a press of `target` is for the clicked notice: on the way to Retry, or in an offer of
   * Restore session. A second click makes a second offer, which stays when the first is taken.
   */
  takesPress(target: EventTarget | null): boolean {
    if (!(target instanceof Element)) return false;
    return (
      (this.offersRetry && target.closest("[data-to-agents]") !== null) ||
      (this.#click !== undefined && target.closest("[data-for-notice]") !== null)
    );
  }

  /** Whether Restore session is there for a clicked notice, so that keys may be on their way to it. */
  get offersRestore(): boolean {
    return this.#click?.offered === true && document.querySelector("[data-for-notice]") !== null;
  }

  /**
   * Puts the clicked notice for `key` aside while the person is asked whether to restore the
   * workspace that has it. It is not done until then. `restore` shows the agent after it, unless
   * the person chose something newer meanwhile, and `decline` drops the notice.
   */
  offerRestore(key: AgentKeyView): { restore: () => Promise<void>; decline: () => void } {
    const click = this.#clickFor(key);
    if (click) {
      click.offered = true;
      this.#clearTarget();
    }
    return {
      restore: async () => {
        // None when it was picked in a list, or after something newer than the notice. A second
        // click on the same notice goes on with the offer of the first.
        if (!this.#clickFor(key)) this.#startClick(key);
        const restored = this.#click;
        if (!restored) return;
        restored.offered = false;
        this.#countFromNow();
        // A field or a menu the person goes to meanwhile keeps the keyboard, though it is no pick.
        const stayed = await this.#app.savedWorkspaces.restoreSession(this.noneSinceNotice);
        if (this.#click !== restored) return;
        if (stayed) this.#awaitAgent();
        else this.#endClick();
      },
      decline: () => {
        if (click && this.#click === click) this.#endClick();
        // The press was on the older offer, not on something newer than this one.
        else if (!this.#click?.offered) this.#checkPlace();
      },
    };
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
    this.#clearTarget();
    const current =
      this.#app.workspace.choices === this.#atNotice.choices &&
      (ended || !this.#app.questionCame(this.#atNotice.question));
    if (!current || ended) this.#endClick();
    return current;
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
    this.#endClick();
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
    const call = this.#app.agentSessions?.row(key)?.call;
    for (const tab of this.#app.workspace.getSnapshot().tabs) {
      for (const pane of paneIds(tab.root)) {
        const terminal = this.#app.workspace.terminal(pane);
        const spec = terminal?.spec;
        if (
          call &&
          spec?.kind === "plain-agent" &&
          spec.worker?.session !== call.session &&
          terminal?.keptSession !== call.session
        )
          continue;
        if (spec?.kind === "plain-agent" && spec.key && agentKeyId(spec.key) === id)
          return { tab, pane };
      }
    }
    return undefined;
  }

  /** Follows the open panes and what each holds. */
  subscribePanes = (listener: () => void): (() => void) => {
    let panes: (() => void)[] = [];
    const watchPanes = () => {
      for (const stop of panes) stop();
      panes = [];
      this.#app.workspace.forEachTerminal((terminal) => panes.push(terminal.subscribe(listener)));
    };
    watchPanes();
    const stopWorkspace = this.#app.workspace.subscribe(() => {
      watchPanes();
      listener();
    });
    return () => {
      stopWorkspace();
      for (const stop of panes) stop();
    };
  };

  /** As {@link agentPane}, only while the agent runs or starts there. O(p). */
  plainAgentPane(key: AgentKeyView): { tab: Tab; pane: PaneId } | undefined {
    const held = this.agentPane(key);
    return held && this.#livePlainAgentKey(held.pane) ? held : undefined;
  }

  /** The live agent `pane` runs, else the run found in its running terminal. */
  #agentIn(pane: PaneId): OnShow | undefined {
    const terminal = this.#app.workspace.terminal(pane);
    if (terminal?.spec.kind === "plain-agent" && terminal.spec.worker)
      return this.#shownWorker(terminal);
    const key = this.#livePlainAgentKey(pane);
    if (key) return { key };
    const run = this.#app.observedRuns.getSnapshot().byPane.get(pane);
    return run?.live ? { run } : undefined;
  }

  #shownWorker(terminal: TerminalController): OnShow | undefined {
    if (
      terminal.status.kind !== "running" &&
      !(terminal.status.kind === "exited" && !terminal.status.lost)
    )
      return undefined;
    const session =
      terminal.spec.kind === "plain-agent" ? terminal.spec.worker?.session : undefined;
    const row = this.#app.agentSessions
      ?.backendRows()
      .find((r) => r.call && r.call.session === session);
    return row && { key: row.key };
  }

  #markShownSeen(shown: OnShow): void {
    const agents = this.#app.agentSessions;
    if (!agents) return;
    const id = showId(shown);
    const row =
      "key" in shown
        ? agents.backendRows().find((one) => agentKeyId(one.key) === id)
        : shown.run.row;
    if (!row?.unseen) return;
    const mark = JSON.stringify([agents.device, id]);
    const sent = row.resultSerial;
    const pending = JSON.stringify([agents.device, id, sent]);
    if (this.#seenPending.has(pending) || this.#seenBlocked.get(mark) === sent) return;
    this.#seenPending.add(pending);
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
        this.#seenPending.delete(pending);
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
    const followTerminals = (worker: TerminalController | undefined) => {
      const tab = this.#app.workspace.activeTab;
      const wanted = new Set<TerminalController>();
      if (worker) wanted.add(worker);
      else if (tab) {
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
        const worker = this.#app.workspace
          .getRetainedTerminals()
          .find((item) => item.paneId === this.#state.workerWindow);
        followTerminals(worker?.terminal);
        const visible =
          (worker ||
            (this.#phoneTerminalVisible &&
              !this.#app.workAreaCovered() &&
              !this.#app.start.getSnapshot().open)) &&
          !(typeof document !== "undefined" && document.hidden);
        const focused = visible
          ? worker
            ? this.#shownWorker(worker.terminal)
            : onShow(true)
          : undefined;
        const selected = focused && "key" in focused ? focused.key : undefined;
        // Without an agent of its own, the session: a run found in it is on show.
        const tab = visible && !worker && !selected ? this.#app.workspace.activeTab : undefined;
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
        const shown = looking ? (focused ?? (worker ? undefined : onShow())) : undefined;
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
        if (shown) this.#markShownSeen(shown);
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

  #stopWorkerTabs: (() => void) | undefined;

  watchSessions(): void {
    const { settings, workspace, agentSessions, savedWorkspaces } = this.#app;
    let tabs = settings.workerTabs;
    let sessions = new Set<string>();
    const sync = () => {
      if (!agentSessions) return;
      const rows = agentSessions.backendRows();
      const active = new Set(rows.flatMap((row) => (row.call ? [row.call.session] : [])));
      const enabled = settings.workerTabs;
      if (tabs && !enabled) {
        workspace.forEachTerminal((terminal, pane) => {
          const spec = terminal.spec;
          if (spec.kind === "plain-agent" && spec.worker) workspace.hidePane(pane);
        });
      }
      for (const { paneId, terminal } of workspace.getRetainedTerminals()) {
        const spec = terminal.spec;
        if (spec.kind !== "plain-agent" || !spec.worker || active.has(spec.worker.session))
          continue;
        if (paneId === this.#state.workerWindow)
          this.#app.setState({ ...this.#state, workerWindow: undefined });
        workspace.releaseRetained(paneId);
      }
      const previous = sessions;
      sessions = active;
      const enableAll = !tabs && enabled;
      tabs = enabled;
      if (enabled) {
        for (const row of rows) {
          if (row.call && !row.call.headless && (enableAll || !previous.has(row.call.session)))
            savedWorkspaces.showWorker(row, "behind");
        }
      }
    };
    this.#stopWorkerTabs = settings.subscribeApp(sync);
    sync();
    this.#startSeenWatch();
    this.#stopConversations = this.#app.agentSessions?.subscribe(() => {
      sync();
      this.#app.workspace.forEachTerminal((terminal, pane) =>
        rememberPaneConversation(this.#app, pane, terminal),
      );
    });
  }

  dispose(): void {
    this.#cancelObserved?.();
    this.#stopWorkerTabs?.();
    this.#stopConversations?.();
    this.#stopSeenWatch?.();
    // The next page needs it again.
    this.#click?.stopPane?.();
    this.#click?.stop();
    this.#click = undefined;
  }
}
