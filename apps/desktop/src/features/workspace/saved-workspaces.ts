// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { TerminalController } from "@/features/terminal/controller.ts";
import { WorkspaceSaver, templateOf, workspaceSpecOf } from "@/features/workspace/persist.ts";
import type { NamedSplits } from "@/features/workspace/pane-ratios.ts";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import { HOME_PROJECT, HOME_TERMINAL, type Placement } from "@/features/workspace/workspace.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { cliName } from "@/features/agents/agents-list.ts";
import { dismissFloating, noFieldSince, overlayHasFocus } from "@/design/focus.ts";
import { type AgentRowView, agentKeyId } from "@/ipc/agents.ts";
import { SessionCommandError } from "@/ipc/index.ts";
import type {
  AgentKeyView,
  LiveSessionView,
  LoadedWorkspaceView,
  PaneLaunchSpec,
  PaneTreeSpec,
  PlainAgentSpec,
  RecentsClient,
  SessionClient,
  SessionSpec,
  WorkspaceSpec,
  WorkspacesClient,
} from "@/ipc/index.ts";
import type { WorkspaceAction, WindowState, WorkbenchOptions } from "@/app/window-state.ts";
import { serialDevice, specFor, plainSshSpec } from "@/features/workspace/session-place.ts";
import type { Workbench } from "@/app/workbench.ts";
import { LiveSessions } from "@/features/workspace/live-sessions.ts";

/** Whether the terminal was told what became of its session. */
export function hasAnswered(terminal: TerminalController): boolean {
  return ["running", "away", "exited"].includes(terminal.getStatus().kind);
}

function keepTerminalOnSwitch(terminal: TerminalController): boolean {
  return terminal.keepsProcessOnSwitch;
}

/** "1 tab", "2 tabs". */
function tabCount(count: number): string {
  return `${count} tab${count === 1 ? "" : "s"}`;
}

/** A shell of This computer in `project`'s folder; `shell` for this session only. */
/** The saved workspace held for Restore session, and the tab launch opened instead. */
interface HeldWorkspace {
  readonly client: WorkspacesClient;
  /** The tab launch opened in place of the workspace, when it is still the one to give up. */
  readonly launched: string | undefined;
  /** The sessions its tabs show again. Missing when they could not be listed. */
  readonly sessions?: readonly LiveSessionView[];
}

/** What opening the saved tabs left: how many tabs are usable, and what stayed behind. */
interface OpenedSaved {
  /** Ids of the tabs opened from the saved ones that are not placeholders. */
  readonly usable: readonly string[];
  /** Every tab opened from the saved ones, placeholders included. */
  readonly opened: readonly string[];
  /** Saved tab ids that did not come back: unreadable, not loaded, or not fitting. */
  readonly missing: readonly string[];
  /** Why each one did not, as the notice words it. */
  readonly notes: readonly string[];
  /** The Home terminal opened because no tab did, when that happened. */
  readonly fallback: string | undefined;
  /**
   * Whether this window may save its tabs once the restore is settled. False
   * when something saved did not come back whole: saving would replace it.
   */
  readonly saving: boolean;
}

function paneCountOf(tree: PaneTreeSpec): number {
  return tree.kind === "pane" ? 1 : tree.children.reduce((sum, c) => sum + paneCountOf(c), 0);
}

/** Leaf order survives template normalization and the assignment of fresh pane IDs. */
function focusedPaneIndex(tree: PaneTreeSpec): number {
  if (tree.kind === "pane") return 0;
  const index = tree.focusedChild ?? 0;
  const child = tree.children[index];
  if (!child) return 0;
  return (
    tree.children.slice(0, index).reduce((sum, c) => sum + paneCountOf(c), 0) +
    focusedPaneIndex(child)
  );
}

/** A restored pane that opens nothing and says why. */
function unavailablePane(label: string, message: string, saved: PaneLaunchSpec): SessionSpec {
  return { kind: "unavailable", label, message, saved };
}

/** Whether a pane shows a question: a password or host key, a paste, or a failed connect. */
export function asksUser(terminal: TerminalController | undefined): boolean {
  if (!terminal) return false;
  return (
    terminal.getPrompt() !== undefined ||
    terminal.getPasteRequest() !== undefined ||
    terminal.getStatus().kind === "failed"
  );
}

/** Restores and saves this window’s workspaces and recent projects. */
export class SavedWorkspaces {
  get #state(): WindowState {
    return this.#app.getState();
  }

  readonly #app: Workbench;

  constructor(app: Workbench, options: WorkbenchOptions) {
    this.#app = app;
    this.#recents = options.recents;
    this.#sessions = options.sessions;
  }

  readonly #sessions: SessionClient;

  /** Stops saving the open tabs, once restoring started it. */
  #workspaceClient: WorkspacesClient | undefined;

  #drainWorkspace: (() => Promise<void>) | undefined;

  /** Whether the open tabs are saved as they are. None while they are not to be. */
  #isSaved: (() => boolean) | undefined;

  /** What waits for that. */
  readonly #untilSaved = new Set<() => void>();

  #stopSaving: (() => void) | undefined;

  /** Tells the saver that what is kept of a pane changed by itself. */
  paneSpecChanged: (() => void) | undefined;

  /** The saved workspace held for Restore session, and the tab launch opened instead. */
  #heldWorkspace: HeldWorkspace | undefined;

  /**
   * Whether the workspace held for Restore session has the agent `key`:
   * "maybe" while nobody could list its sessions or tell whose one is.
   * O(sessions).
   */
  holdsAgent(key: AgentKeyView): "yes" | "maybe" | "no" {
    const held = this.#heldWorkspace;
    if (!held) return "no";
    if (!held.sessions) return "maybe";
    if (held.sessions.some(({ agent }) => agent && agentKeyId(agent.key) === agentKeyId(key)))
      return "yes";
    return held.sessions.some((one) => one.runsAgent && !one.agent && one.hostId === key.hostId)
      ? "maybe"
      : "no";
  }

  /** The sessions could not be listed, so those without a tab are not shown yet. */
  #unlisted = false;

  readonly #recents: RecentsClient | undefined;

  /**
   * Shows Start in place of the sidebar and the work area, and reads the
   * recent projects again. The tabs stay open behind it.
   */
  openStart(): void {
    if (this.#app.start.getSnapshot().open) return;
    if (this.#state.navSheet) this.#app.setState({ ...this.#state, navSheet: false });
    // An agent still looked for would close it again.
    this.#app.workspace.noteChoice();
    this.#app.start.setOpen(true);
    void this.#readRecents();
  }

  /**
   * Puts Start away and, with `focus`, hands the keyboard to the active pane,
   * unless a menu or dialog over Start has it.
   */
  closeStart(focus = true): void {
    if (!this.#app.start.getSnapshot().open) return;
    this.#app.start.setOpen(false);
    if (focus) this.#app.focusActivePane(() => !overlayHasFocus());
  }

  async #readRecents(): Promise<void> {
    const client = this.#recents;
    if (!client) {
      this.#app.start.setRecents({ kind: "ready", ids: [] });
      return;
    }
    try {
      // A project noted a moment ago is still on its way to state.db: read
      // after it, so Start lists it first and not the list from before.
      await Promise.allSettled(this.#recentWrites);
      this.#app.start.setRecents({ kind: "ready", ids: await client.projects() });
    } catch (error) {
      this.#app.start.setRecents({ kind: "failed", message: messageOf(error) });
    }
  }

  /** Saved tabs are opening; each one turns active, which is not a use. */
  openingSaved = false;

  /** The project noted last, so showing it again writes nothing. */
  #notedRecent: string | undefined;

  /** Puts a project first among the recent ones. Home is not noted. */
  noteRecent(project: string): void {
    if (!this.#recents || project === HOME_PROJECT || project === this.#notedRecent) return;
    this.#notedRecent = project;
    const write = this.#recents
      .noteProject(project)
      .catch((error: unknown) => {
        // Shown next time it is noted; Start lists what was kept.
        if (this.#notedRecent === project) this.#notedRecent = undefined;
        console.warn("could not note a recent project", error);
      })
      .finally(() => this.#recentWrites.delete(write));
    this.#recentWrites.add(write);
  }

  /** Notes on their way to state.db; a read of the recents waits for them. */
  readonly #recentWrites = new Set<Promise<void>>();

  /**
   * Reads the workspace the backend kept, then opens it, or with `restore`
   * false (the person chose a new terminal at launch) opens one terminal in
   * Home and holds it for Restore session. A held workspace stays in the
   * store as it was: nothing in this window is saved until Restore session
   * opens it, so a later launch or Restore session still finds it. With
   * nothing kept, or the backend out of reach, one terminal tab opens in
   * Home; see `#openSaved` for how the kept tabs open.
   */
  async restoreWorkspace(client: WorkspacesClient, restore = true): Promise<void> {
    this.#restoringTabs = true;
    try {
      await this.#restoreWorkspace(client, restore);
    } finally {
      this.#restoringTabs = false;
      this.#app.agentActivity.keepNotice();
    }
  }

  #restoringTabs = false;
  /** Whether kept tabs open by themselves now, which counts as picks of nobody. */
  get restoringTabs(): boolean {
    return this.#restoringTabs;
  }

  async #restoreWorkspace(client: WorkspacesClient, restore: boolean): Promise<void> {
    this.#workspaceClient = client;
    // An empty list while it loads would read every saved host as deleted.
    if (this.#app.hosts.getSnapshot().status === "loading") await this.#app.hosts.load();
    let loaded: LoadedWorkspaceView | undefined;
    let failed: string | undefined;
    try {
      loaded = await client.load();
    } catch (error) {
      failed = messageOf(error);
    }
    // Sessions outlive a page: those still running are shown again, by the
    // tabs that had them, and not started a second time.
    const live = await this.#liveSessions();
    const saved =
      loaded !== undefined &&
      (loaded.workspace.tabs.length > 0 ||
        loaded.failedTabs.length > 0 ||
        loaded.unreadableTabs.length > 0);
    const hosts = this.#app.hosts.getSnapshot();
    // A device that has hosts was used before, even with no tab kept.
    this.#app.start.setFirstLaunch(
      failed === undefined && !saved && hosts.status === "ready" && hosts.view.hosts.length === 0,
    );
    this.#markHint();
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    this.#heldWorkspace = undefined;
    // "New terminal at launch" is for a new launch. A page that loads again
    // had these tabs open a moment ago.
    if (!restore && loaded !== undefined && saved && !loaded.current) {
      // Restore session shows those its tabs were kept with.
      const waiting = live.leaveTo(loaded.workspace);
      this.openingSaved = true;
      this.#openUnclaimed(live);
      this.openingSaved = false;
      let launched: string | undefined;
      // The one from before a page that loads again is among the others.
      if (!loaded.again || this.#app.workspace.getSnapshot().tabs.length === 0) {
        this.#app.workspace.newTab(
          HOME_TERMINAL,
          { kind: "local", project: HOME_PROJECT },
          { chosen: false },
        );
        launched = this.#app.workspace.getSnapshot().activeTabId;
      }
      const count = waiting.filter((one) => one.end === null).length;
      this.#heldWorkspace = { client, launched, ...(live.unknown ? {} : { sessions: waiting }) };
      if (count > 0)
        this.#app.hosts.notify(
          `${String(count)} terminal${count === 1 ? "" : "s"} of the last workspace still run${count === 1 ? "s" : ""}. Restore session on Start shows ${count === 1 ? "it" : "them"}`,
        );
      this.#app.start.setRestore({ kind: "held" });
      void this.#app.terminalTools.resumeRecordings();
      return;
    }
    this.#app.start.setRestore(
      failed === undefined
        ? { kind: saved ? "open" : "none" }
        : { kind: "failed", message: failed },
    );
    const result = this.#openSaved(loaded, failed, live);
    void this.#app.terminalTools.resumeRecordings();
    // What came of the restore is decided before any save is queued.
    const usable =
      saved || failed !== undefined
        ? this.#settleRestore(client, failed, result, result.fallback)
        : true;
    if (usable && result.saving) this.#startSaving(client);
  }

  /**
   * Says on Start what the restore left. Everything opened: the workspace is
   * open. Some tabs did not come back: the rest is open and Start lists
   * what stayed saved. Nothing usable opened, or the workspace could not be
   * read: the window keeps a Home terminal, the saved copy stays as it is,
   * and Restore session stays available to try again. Returns whether
   * something usable is open.
   */
  #settleRestore(
    client: WorkspacesClient,
    failed: string | undefined,
    result: OpenedSaved,
    launched: string | undefined,
  ): boolean {
    if (failed !== undefined) {
      this.#heldWorkspace = { client, launched };
      this.#app.start.setRestore({ kind: "failed", message: failed });
      return false;
    }
    if (result.usable.length === 0) {
      // Placeholders would be all the window shows: they go, and a terminal
      // takes their place so the window is usable while the snapshot waits.
      for (const id of result.opened) this.#app.workspace.closeTab(id);
      let home = launched;
      if (this.#app.workspace.getSnapshot().tabs.length === 0) {
        this.#app.workspace.newTab(
          HOME_TERMINAL,
          { kind: "local", project: HOME_PROJECT },
          { chosen: false },
        );
        home = this.#app.workspace.getSnapshot().activeTabId;
      }
      this.#heldWorkspace = { client, launched: home };
      this.#app.start.setRestore({
        kind: "unusable",
        message: `Nothing in the last workspace could be opened: ${this.#missingNote(result)}. Tabs in this window are not saved until it opens`,
      });
      return false;
    }
    this.#app.start.setRestore(
      result.missing.length === 0
        ? { kind: "open" }
        : {
            kind: "partial",
            message: `Part of the last workspace is open: ${this.#missingNote(result)}. The rest stays saved${
              result.saving ? "" : ", and changes in this window are not saved for now"
            }`,
          },
    );
    return true;
  }

  #missingNote(result: OpenedSaved): string {
    return result.notes.join("; ") || "nothing was kept";
  }

  /**
   * Decides whether the first-launch hint shows in this window, and marks
   * it shown on the device the first time it does, so it shows once: a
   * later launch that again finds nothing saved does not bring it back.
   * Settings that could not be read keep it hidden, since the mark is
   * unknown. A mark that cannot be saved is tried again on dismissal.
   */
  #markHint(): void {
    const show =
      this.#app.start.getSnapshot().firstLaunch &&
      this.#app.settings.read &&
      !this.#app.settings.hintShown;
    this.#app.start.setHintHidden(!show);
    if (show) {
      this.#keepHintShown().catch((error: unknown) =>
        console.warn("the first-launch hint could not be marked shown", error),
      );
    }
  }

  async #keepHintShown(): Promise<void> {
    const client = this.#app.settings.client;
    if (!client) return;
    this.#app.settings.take(await client.set("start.hintShown", true));
  }

  /**
   * Closes the first-launch hint. It hides at once; the mark that keeps it
   * closed on later launches is saved again in case the launch's save
   * failed, and a failure is reported.
   */
  async dismissHint(): Promise<void> {
    this.#app.start.setHintHidden(true);
    if (this.#app.settings.hintShown) return;
    try {
      await this.#keepHintShown();
    } catch (error) {
      this.#app.toast(`The hint may show again on the next launch: ${messageOf(error)}`);
    }
  }

  /**
   * Restore session: opens the workspace held at launch next to the tabs
   * open now, shows its active tab unless the person picked another, typed
   * or went elsewhere meanwhile, as `noneNewer` says, and from then on saves
   * the open tabs as a restore at launch does. Does nothing when no workspace
   * is held. False when they did. Pressed again while it loads, it goes on, and the last press is
   * the one that counts.
   */
  async restoreSession(noneNewer: () => boolean = noFieldSince()): Promise<boolean> {
    const { workspace } = this.#app;
    const held = this.#heldWorkspace;
    if (!held) return true;
    // Counted now, as it takes a while, and again once it is done.
    this.#restoringTabs = true;
    workspace.noteChoice();
    this.#restoringTabs = false;
    const { choices } = workspace;
    this.#atRestore = () => workspace.choices === choices && noneNewer();
    this.#restore ??= this.#restoreHeld(held).finally(() => (this.#restore = undefined));
    return this.#restore;
  }

  #restore: Promise<boolean> | undefined;

  /** Whether the person is still where they pressed Restore session last. */
  #atRestore: () => boolean = () => true;

  async #restoreHeld(held: HeldWorkspace): Promise<boolean> {
    const { workspace } = this.#app;
    if (this.#app.hosts.getSnapshot().status === "loading") await this.#app.hosts.load();
    // The workspace is read again: a retry finds what was repaired since.
    let loaded: LoadedWorkspaceView;
    try {
      loaded = await held.client.load();
    } catch (error) {
      if (this.#heldWorkspace === held)
        this.#app.start.setRestore({ kind: "failed", message: messageOf(error) });
      return this.#atRestore();
    }
    const live = await this.#liveSessions();
    const stayed = this.#atRestore();
    // A named workspace opened meanwhile took its place.
    if (this.#heldWorkspace !== held) return stayed;
    this.#heldWorkspace = undefined;
    // What they went to stays: a tab, a project with none, or Start.
    const front = stayed ? undefined : this.#front();
    this.#restoringTabs = true;
    workspace.noteChoice();
    // Start stays up while the tabs open, so a restore that opens nothing
    // usable can say why on the screen the person clicked Restore on.
    this.#keepStart = true;
    let usable: boolean;
    let result: OpenedSaved;
    let closed: Promise<void> | undefined;
    try {
      if (!front || held.launched !== front.tab)
        closed = this.#closeUnusedLaunchTab(held.launched, live);
      // Sessions no tab has were shown when this page came, or come below.
      result = this.#openSaved(loaded, undefined, live, false);
      void this.#app.terminalTools.resumeRecordings();
      usable = this.#settleRestore(
        held.client,
        undefined,
        result,
        result.fallback ?? held.launched,
      );
      front?.show();
      this.#keepStart = false;
      if (usable) {
        if (result.saving) this.#startSaving(held.client);
        if (stayed) this.closeStart();
      }
    } finally {
      this.#keepStart = false;
      this.#restoringTabs = false;
    }
    if (usable && this.#unlisted) void this.#openLeft(closed);
    return stayed;
  }

  /**
   * What is in front now, to be put back once other tabs opened by themselves: a tab, or the empty
   * place of a picked project or host. `undefined` when nothing is.
   */
  #front(): { tab: string | undefined; show: () => void } | undefined {
    const { workspace } = this.#app;
    const tab = workspace.getSnapshot().activeTabId;
    if (tab !== undefined)
      return { tab, show: () => workspace.activateTab(tab, { chosen: false }) };
    const { pickedProject, pickedHost } = this.#state;
    if (pickedProject === undefined && pickedHost === undefined) return undefined;
    return {
      tab,
      show: () => {
        workspace.deactivate();
        // A tab that opened took its place.
        this.#app.setState({ ...this.#state, pickedProject, pickedHost });
      },
    };
  }

  /** Start stays open while Restore session opens tabs and decides its outcome. */
  #keepStart = false;

  repairFolder(pane: PaneId, folder: string): string | undefined {
    const terminal = this.#app.workspace.terminal(pane);
    return terminal?.retryInFolder(folder, () => {
      this.#app.workspace.confirmPaneFolder(
        pane,
        terminal.spec,
        terminal.spec.kind === "local" ? folder : undefined,
      );
    });
  }

  finishRestorePath(confirmed = false): void {
    const repair = this.#state.restorePath;
    this.#app.setState({ ...this.#state, restorePath: undefined });
    if (!repair || !confirmed) return;
    const saved = this.#app.projects.getSnapshot().projects.find((p) => p.id === repair.project.id);
    if (!saved?.path || saved.host !== repair.project.host) return;
    const terminal = this.#app.workspace.terminal(repair.pane);
    const spec = terminal?.spec;
    if ((spec?.kind === "local" || spec?.kind === "host") && spec.folder !== undefined) {
      this.repairFolder(repair.pane, saved.path);
    } else terminal?.retryInProjectFolder();
  }

  /**
   * Closes the terminal launch opened when it is still as launch left it:
   * one pane in which nothing was typed. Restore session then brings back
   * the kept tabs in its place, so each launch and restore does not add
   * one more Home terminal to what is kept. A tab that was split, or a
   * pane that was used, stays open. Returns what settles once its session is
   * closed. O(P) for P panes of that tab.
   */
  #closeUnusedLaunchTab(tabId: string | undefined, live: LiveSessions): Promise<void> | undefined {
    const tab = this.#app.workspace.getSnapshot().tabs.find((t) => t.id === tabId);
    if (!tab || tab.root.kind !== "pane") return undefined;
    const terminal = this.#app.workspace.terminal(tab.root.id);
    if (terminal?.used !== false || terminal.spec.kind !== "local") return undefined;
    if (terminal.creating) {
      return terminal
        .waitForOpenOrPrompt()
        .then(() => (terminal.creating ? undefined : this.#closeUnusedLaunchTab(tabId, live)));
    }
    // Automatic replacement of the launch tab is not a dismissal of a lost
    // program's warning. Keep that pane accessible until display or explicit close.
    if (
      terminal.unreadRecovery ||
      (terminal.status.kind === "exited" && terminal.status.lost) ||
      live.hasUnreadLoss(terminal.keptSession)
    )
      return undefined;
    this.#app.workspace.closeTab(tab.id, { preserveRecovery: true });
    return terminal.closed;
  }

  /**
   * Opens the tabs the backend kept and reports what came back. It saves
   * nothing and starts no saver: the caller settles the outcome first, then
   * calls `#startSaving` only when something usable is open. A pane of a saved host opens as the host is saved now; one
   * whose host is gone, or that cannot be opened again, shows why and
   * opens nothing, never a local shell in its place. Each tab opens where it
   * was placed. A pane of that host starts in the tab's project, and a local
   * pane in a remote tab starts in Home. With no tab open after that, one terminal
   * tab opens in Home. A tab that did not load stays in the store, which
   * writes it back on every save, so saving may go on. When other kept tabs
   * did not come back (the load failed, a tab did not read, or tabs did not
   * fit), `saving` is false, so the store keeps them.
   *
   * A pane whose session is in `live` shows that session. With `unclaimed`,
   * the sessions no pane names open in tabs of their own after the kept ones.
   */
  #openSaved(
    loaded: LoadedWorkspaceView | undefined,
    failed: string | undefined,
    live: LiveSessions,
    unclaimed = true,
    serialPanes?: ReadonlyMap<string, PaneId>,
  ): OpenedSaved {
    const ready = this.#app.hosts.getSnapshot().status === "ready";
    const hosts = this.#app.hosts.getSnapshot().view.hosts;
    const missing = new Set(loaded?.missingHosts ?? []);
    const gone = new Set<string>();
    const open = (
      launch: PaneLaunchSpec,
      placement: Placement,
      tabFolder: string | null | undefined,
    ): SessionSpec => {
      switch (launch.kind) {
        case "preview":
          return unavailablePane("Web preview", "A preview opens in its own tab.", launch);
        case "diff":
          return unavailablePane("Diff", "A diff opens in its own tab.", launch);
        case "local": {
          const folder = launch.folder ?? (placement.host === null ? tabFolder : undefined);
          return {
            kind: "local",
            ...(folder != null ? { folder } : {}),
            project: placement.host === null ? (placement.project ?? HOME_PROJECT) : HOME_PROJECT,
          };
        }
        case "serial":
          return { kind: "serial", port: launch.port };
        case "unavailable":
          return unavailablePane(
            launch.label,
            launch.reason === "plainAgentExited"
              ? "The previous agent terminal has ended."
              : launch.reason === "plainAgent"
                ? launch.conversation?.hostId === null
                  ? "The previous local agent terminal has ended."
                  : "The previous agent terminal cannot be reattached. The remote process is unverified."
                : launch.reason === "connectionNotSaved"
                  ? "This pane was opened over a connection typed in by hand, which is not kept. Choose a saved host to open it."
                  : "This pane cannot be restored. Choose New tab to start a new session.",
            launch,
          );
        default: {
          if (!ready) {
            return unavailablePane("Saved host", "The saved hosts could not be read.", launch);
          }
          const host = missing.has(launch.hostId)
            ? undefined
            : hosts.find((h) => h.id === launch.hostId);
          if (!host) {
            gone.add(launch.hostId);
            return unavailablePane(
              "Deleted host",
              "The saved host this pane opened is gone.",
              launch,
            );
          }
          const folder =
            launch.folder ?? (placement.host === launch.hostId ? tabFolder : undefined);
          const spec =
            launch.transport === "plainSsh"
              ? (plainSshSpec(host) ?? "This host has no SSH target.")
              : specFor(host);
          if (typeof spec === "string") return unavailablePane(host.label, spec, launch);
          if (
            spec.kind === "host" &&
            placement.host === spec.hostId &&
            placement.project !== null
          ) {
            return {
              ...spec,
              project: placement.project,
              ...(folder == null && placement.project !== HOME_PROJECT
                ? { restoreProjectFolder: true }
                : {}),
              ...(folder != null ? { folder } : {}),
            };
          }
          if (folder != null) {
            return spec.kind === "host"
              ? { ...spec, folder }
              : unavailablePane(
                  host.label,
                  "This transport cannot restore the saved working directory.",
                  launch,
                );
          }
          return spec;
        }
      }
    };
    let active: string | undefined;
    const restoredIds = new Map<string, string>();
    const diffOpeners = new Map<string, string | undefined>();
    let skipped = 0;
    const unreadableIds = new Set(loaded?.unreadableTabs ?? []);
    const opened: string[] = [];
    const usable: string[] = [];
    const notBack: string[] = [];
    this.openingSaved = true;
    for (const tab of loaded?.workspace.tabs ?? []) {
      const placement: Placement = { host: tab.hostId, project: tab.projectId, kind: tab.kind };
      if (tab.kind === "preview") {
        const rule =
          tab.tree.kind === "pane" && tab.tree.launch.kind === "preview"
            ? tab.tree.launch.rule
            : undefined;
        const id = this.#app.workspace.openPreview(placement, rule ?? undefined, {
          restored: true,
          savedId: tab.id,
          name: tab.title,
        });
        if (id) {
          restoredIds.set(tab.id, id);
          opened.push(id);
          if (unreadableIds.has(tab.id)) notBack.push(tab.id);
          else usable.push(id);
          if (tab.id === loaded?.workspace.activeTab) active = id;
        }
        continue;
      }
      if (tab.kind === "diff") {
        if (tab.tree.kind !== "pane" || tab.tree.launch.kind !== "diff") {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        const document = tab.tree.launch;
        const scope = document.scope ?? "head";
        if (scope !== "head" && scope !== "staged" && scope !== "unstaged") {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        const id = this.#app.workspace.openDiff(
          { id: tab.projectId, host: tab.hostId, path: document.root },
          document.path,
          scope,
          document.editorPath ?? undefined,
          {
            restored: true,
            savedId: tab.id,
            name: tab.title,
            ...(document.opener ? { opener: document.opener } : {}),
          },
        );
        if (id === undefined) {
          skipped++;
          notBack.push(tab.id);
          continue;
        }
        restoredIds.set(tab.id, id);
        diffOpeners.set(id, document.opener ?? undefined);
        opened.push(id);
        usable.push(id);
        if (tab.id === loaded?.workspace.activeTab) active = id;
        continue;
      }
      const template = templateOf(tab.tree, (launch, id) => {
        const session = id === undefined ? undefined : live.claim(id, launch);
        if (session === undefined) return { spec: open(launch, placement, tab.folder) };
        // Without a view nobody knows whether it runs; its pane asks.
        const running = session.view ?? {
          runsAgent: launch.kind === "unavailable" && launch.reason === "plainAgent",
          agent: null,
          hostId:
            launch.kind === "unavailable" && launch.conversation
              ? launch.conversation.hostId
              : placement.host,
        };
        const agent =
          running.runsAgent && launch.kind === "unavailable"
            ? this.#liveAgent(running, placement, launch)
            : undefined;
        const spec = agent ?? open(launch, placement, tab.folder);
        // Its session went over SSH, whatever the host speaks now. Nobody
        // knows whether that runs, so nothing else may open in its place.
        const other =
          session.view === undefined &&
          launch.kind === "host" &&
          (launch.transport === "ssh" || launch.transport === "plainSsh") &&
          (spec.kind === "telnet" || spec.kind === "mosh");
        return {
          spec: other
            ? unavailablePane(spec.label, "This host is not connected over SSH any more.", launch)
            : spec,
          session: session.id,
        };
      });
      if (
        this.#app.workspace.openTemplate(
          template,
          placement,
          {
            name: tab.title,
            restored: true,
            savedId: tab.id,
            ...(tab.folder != null ? { folder: tab.folder } : {}),
            focusedPaneIndex: focusedPaneIndex(tab.tree),
          },
          serialPanes
            ? (spec) =>
                spec?.kind === "serial" ? serialPanes.get(serialDevice(spec.port.path)) : undefined
            : undefined,
        ).ok
      ) {
        const id = this.#app.workspace.activeTab?.id;
        if (id !== undefined) {
          restoredIds.set(tab.id, id);
          opened.push(id);
          if (unreadableIds.has(tab.id)) notBack.push(tab.id);
          else usable.push(id);
        }
        if (tab.id === loaded?.workspace.activeTab) active = id;
      } else {
        skipped += 1;
        notBack.push(tab.id);
      }
    }
    for (const [id, opener] of diffOpeners)
      this.#app.workspace.restoreDiffOpener(id, opener ? restoredIds.get(opener) : undefined);
    if (unclaimed) this.#openUnclaimed(live);
    if (active) {
      this.#app.workspace.noteChoice();
      this.#app.workspace.activateTab(active, { chosen: false });
    }
    this.openingSaved = false;
    const shown = this.#app.workspace.activeTab;
    const shownProject = shown ? this.#app.tabs.tabPlace(shown).project : null;
    if (shownProject !== null) this.noteRecent(shownProject);
    let fallback: string | undefined;
    if (this.#app.workspace.getSnapshot().tabs.length === 0) {
      this.#app.workspace.newTab(
        HOME_TERMINAL,
        { kind: "local", project: HOME_PROJECT },
        { chosen: false },
      );
      fallback = this.#app.workspace.getSnapshot().activeTabId;
    }
    const failedTabs = loaded?.failedTabs ?? [];
    notBack.push(...failedTabs.map((f) => f.id));
    const result = (saving: boolean): OpenedSaved => ({
      usable,
      opened,
      missing: notBack,
      notes,
      fallback,
      saving,
    });
    const keptTabs = failedTabs.filter((f) => f.kept).length;
    const droppedTabs = failedTabs.length - keptTabs;
    const unreadable = loaded?.unreadableTabs.length ?? 0;
    const notes = [
      ...(gone.size > 0
        ? [`${gone.size} saved host${gone.size === 1 ? " is" : "s are"} gone`]
        : []),
      ...(unreadable > 0 ? [`${tabCount(unreadable)} could not be read`] : []),
      ...(keptTabs > 0
        ? [`${tabCount(keptTabs)} did not load and ${keptTabs === 1 ? "is" : "are"} kept as saved`]
        : []),
      ...(droppedTabs > 0
        ? [
            `${tabCount(droppedTabs)} could not be kept by the store and ${droppedTabs === 1 ? "stays" : "stay"} as saved`,
          ]
        : []),
      ...(skipped > 0 ? [`${tabCount(skipped)} could not be opened`] : []),
    ];
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    // What did not come back is still in the store. Saving now would replace
    // it, so this window keeps its changes to itself. Unreadable tabs are
    // only those whose placeholder entered the workspace. A failed tab the
    // store can hold is written back by the backend and does not turn saving
    // off; one it refuses (`kept` false) would be dropped by the next save,
    // so it does.
    if (failed !== undefined || unreadable > 0 || skipped > 0 || droppedTabs > 0) {
      const why =
        failed === undefined
          ? `Restored tabs: ${notes.join("; ")}`
          : `The open tabs could not be restored: ${failed}`;
      this.#app.hosts.notify(
        `${why}. Tabs in this window are not saved, so the kept ones stay as they are`,
      );
      return result(false);
    }
    if (notes.length > 0) this.#app.hosts.notify(`Restored tabs: ${notes.join("; ")}`);
    return result(true);
  }

  /** The sessions that run without a pane of this page. */
  async #liveSessions(): Promise<LiveSessions> {
    // A reply may have captured a session before its tab closed. Remember
    // every pane that claimed an ID during this lookup, including panes
    // opened manually or by Restore session while the reply was pending, and
    // those that closed before it and whose sessions are still being ended.
    const claimed = new Set<string>();
    for (const id of this.#app.workspace.getClosingTerminals().values())
      if (id !== undefined) claimed.add(id);
    const watching = new Map<TerminalController, () => void>();
    const watch = () => {
      const terminals = [...this.#terminals(), ...this.#app.workspace.getClosingTerminals().keys()];
      for (const terminal of terminals) {
        if (watching.has(terminal)) continue;
        const remember = () => {
          for (const id of terminal.keptSessions) claimed.add(id);
        };
        remember();
        watching.set(terminal, terminal.subscribe(remember));
      }
    };
    watch();
    const stopWatching = this.#app.workspace.subscribe(watch);
    let list: readonly LiveSessionView[] | undefined = [];
    let complete = true;
    try {
      if (this.#sessions.discovery) {
        const discovered = await this.#sessions.discovery();
        list = discovered.sessions;
        complete = discovered.complete;
      } else if (this.#sessions.list) list = await this.#sessions.list();
    } catch (error) {
      // The tabs still ask for their own sessions by id.
      console.warn("could not list the running sessions", error);
      list = undefined;
    } finally {
      stopWatching();
      for (const [terminal, stop] of watching) {
        for (const id of terminal.keptSessions) claimed.add(id);
        stop();
      }
    }
    const present = new Set(this.#terminals());
    // One that closed before it knew its session leaves an ID in this list
    // that nobody can name. Look again once that session is closed as well.
    const unnamed = [...watching.keys()].filter(
      (terminal) => terminal.creating && !present.has(terminal),
    );
    if (unnamed.length > 0) {
      await Promise.all(unnamed.map((terminal) => terminal.closed));
      return this.#settledSessions();
    }
    const live = new LiveSessions(list, complete);
    for (const id of claimed) live.forget(id);
    this.#forgetShown(live);
    return live;
  }

  /** Takes the sessions that panes of this page have out of `live`. */
  #forgetShown(live: LiveSessions): void {
    // Workers have their own row even before a pane claims the session.
    for (const row of this.#app.agentSessions?.backendRows() ?? [])
      if (row.call) live.forget(row.call.session);
    for (const { keptSessions } of this.#terminals())
      for (const id of keptSessions) live.forget(id);
  }

  /** The terminals of this page, on a tab or kept from another workspace. */
  #terminals(): TerminalController[] {
    const all = this.#app.workspace.getRetainedTerminals().map(({ terminal }) => terminal);
    this.#app.workspace.forEachTerminal((terminal) => all.push(terminal));
    return all;
  }

  /**
   * The same while panes open sessions of their own: one that runs already
   * and whose pane was not told its id yet would look like it had none.
   */
  async #settledSessions(): Promise<LiveSessions> {
    const creating = this.#creating();
    if (creating.length > 0) {
      await Promise.all(creating.map((terminal) => terminal.waitForOpenOrPrompt()));
      return this.#settledSessions();
    }
    const unnamed = [...this.#app.workspace.getClosingTerminals().keys()].filter(
      (terminal) => terminal.creating,
    );
    if (unnamed.length > 0) {
      await Promise.all(unnamed.map((terminal) => terminal.closed));
      return this.#settledSessions();
    }
    const live = await this.#liveSessions();
    return this.#creating().length > 0 ? this.#settledSessions() : live;
  }

  /** The panes that wait for a new session. One that asks something has none yet. */
  #creating(): TerminalController[] {
    return this.#terminals().filter((terminal) => terminal.creating && !terminal.getPrompt());
  }

  /**
   * What a pane is that was saved as `label`, one that cannot be opened again, once its session
   * says that it runs an agent, or ran one, on `hostId`.
   */
  foundAgent(pane: PaneId, hostId: string | null, label: string): PlainAgentSpec {
    const tabs = this.#app.workspace.getSharedSnapshot().tabs;
    const tab = tabs.find((one) => paneIds(one.root).includes(pane));
    const saved = { kind: "unavailable", label, reason: "notRestorable" } as const;
    return this.#liveAgent({ agent: null, hostId }, tab, saved);
  }

  /** What the pane of a running agent opens: nothing new, since the agent runs. */
  #liveAgent(
    live: Pick<LiveSessionView, "agent" | "hostId">,
    placement: Placement | undefined,
    saved?: Extract<PaneLaunchSpec, { kind: "unavailable" }>,
  ): PlainAgentSpec {
    const { agent, hostId } = live;
    const host = this.#app.hosts.getSnapshot().view.hosts.find((one) => one.id === hostId);
    const conversation =
      saved?.conversation ??
      (agent?.conversation && agent.cli
        ? { id: agent.conversation, cli: agent.cli, hostId }
        : undefined);
    return {
      kind: "plain-agent",
      label: saved?.label ?? cliName(agent?.cli ?? null),
      hostId,
      hostLabel: hostId === null ? "This computer" : (host?.label ?? "Deleted host"),
      project: agent?.project ?? placement?.project ?? HOME_PROJECT,
      ...(agent ? { key: agent.key } : {}),
      ...(conversation ? { conversation } : {}),
    };
  }

  /**
   * Opens a tab for each running session no pane showed, so none goes on
   * unseen: its tab was not saved before the page went, or was put aside for
   * another workspace. O(sessions).
   */
  #openUnclaimed(live: LiveSessions, watch = true): void {
    this.#unlisted = live.unknown;
    for (const one of live.unclaimed()) {
      this.#app.workspace.openTemplate(
        { kind: "pane", spec: this.#unclaimedSpec(one), session: one.id },
        one.runsAgent
          ? { host: one.hostId, project: one.agent?.project ?? HOME_PROJECT, kind: "agent" }
          : HOME_TERMINAL,
        { restored: true },
      );
    }
    for (const { id } of live.over())
      this.#sessions.end?.(id).catch((error: unknown) => {
        console.warn("could not close a session that ended", error);
      });
    if (live.unknown && watch) this.#lookAgain();
  }

  /**
   * The sessions could not be listed. Once a pane that asked for its own got
   * an answer, or was closed, they can be, so those without a tab are shown
   * then. O(panes).
   */
  #lookAgain(): void {
    const asking = new Map<TerminalController, () => void>();
    let shownAll = false;
    // The person had a tab for each of these. One they closed stays closed.
    const named = new Set(this.#terminals().flatMap((terminal) => terminal.keptSessions));
    const look = async (answered: TerminalController): Promise<void> => {
      // Each pane is a reason to look once.
      asking.get(answered)?.();
      asking.delete(answered);
      if (asking.size === 0) stopWatching();
      // The session of a closed pane is listed until it ended.
      await answered.closed;
      const live = await this.#settledSessions();
      if (shownAll) return;
      for (const id of named) live.forget(id);
      // Known rows can open even when another holder has not answered. Keep
      // this watcher until discovery is complete rather than nesting watchers.
      if (!this.#heldWorkspace) {
        // A later response can still list a tab opened here and since closed.
        for (const one of live.unclaimed()) named.add(one.id);
        this.#openBehind(live, false);
      }
      if (live.unknown) {
        if (asking.size === 0) this.#sayUnlisted();
        return;
      }
      shownAll = true;
      for (const stop of asking.values()) stop();
      asking.clear();
      stopWatching();
    };
    // A closed pane says nothing more. It leaves its tab before its terminal
    // is closed, so this looks once both are done.
    const stopWatching = this.#app.workspace.subscribe(() =>
      queueMicrotask(() => {
        if (!this.#workspaceClient) return;
        const open = new Set(this.#terminals());
        for (const terminal of asking.keys()) if (!open.has(terminal)) void look(terminal);
      }),
    );
    let first: TerminalController | undefined;
    this.#app.workspace.forEachTerminal((terminal) => {
      if (terminal.keptSession === undefined) return;
      if (hasAnswered(terminal)) {
        // It may say nothing more. One look does for all of these.
        first ??= terminal;
        return;
      }
      const stop = terminal.subscribe(() => {
        if (asking.has(terminal) && hasAnswered(terminal)) void look(terminal);
      });
      asking.set(terminal, stop);
    });
    if (first) void look(first);
    else if (asking.size === 0) {
      stopWatching();
      this.#sayUnlisted();
    }
  }

  /**
   * Opens tabs for the sessions a held workspace kept back, once `closed`
   * settled and the panes that open sessions of their own have them.
   */
  async #openLeft(closed?: Promise<void>): Promise<void> {
    await closed;
    const live = await this.#settledSessions();
    if (!this.#heldWorkspace) this.#openBehind(live);
  }

  /** Opens tabs for sessions that have none, and leaves what is in front there. */
  #openBehind(live: LiveSessions, watch = true): void {
    const front = this.#front();
    // A restore may have opened some since they were listed.
    this.#forgetShown(live);
    this.openingSaved = true;
    this.#keepStart = true;
    try {
      this.#openUnclaimed(live, watch);
      front?.show();
    } finally {
      this.openingSaved = false;
      this.#keepStart = false;
    }
  }

  #sayUnlisted(): void {
    this.#app.hosts.notify(
      "The terminals that go on without the app could not be listed. Reload the window to look again",
    );
  }

  /** What a pane of `live` opens if the person starts it again later. */
  #unclaimedSpec(live: LiveSessionView): SessionSpec {
    if (live.runsAgent) return this.#liveAgent(live, undefined);
    if (live.kind === "local") return { kind: "local", project: HOME_PROJECT };
    const host = this.#app.hosts.getSnapshot().view.hosts.find((one) => one.id === live.hostId);
    const spec = host && (live.kind === "ssh" ? plainSshSpec(host) : specFor(host));
    if (spec !== undefined && typeof spec !== "string") return spec;
    const label = live.kind === "serial" ? "Serial port" : "Deleted host";
    return unavailablePane(label, "This pane cannot be opened again. Choose New tab.", {
      kind: "unavailable",
      label,
      reason: "notRestorable",
    });
  }

  #workspaceSpec(splits?: NamedSplits, sessions = false): WorkspaceSpec {
    const { workspace } = this.#app;
    return workspaceSpecOf(
      workspace.getSharedSnapshot(),
      (pane) => workspace.terminal(pane)?.spec,
      (pane) => workspace.paneName(pane),
      splits,
      sessions ? (pane) => workspace.terminal(pane)?.keptSession : undefined,
    );
  }

  /**
   * Saves the open tabs on every change, from now on. Called once a restore
   * is settled and only when something usable is open: a snapshot held for
   * retry (nothing usable opened, or unreadable) is never written over, and
   * a save is never queued before that is known.
   */
  #startSaving(client: WorkspacesClient): void {
    this.#stopSaving?.();
    this.#stopSaving = undefined;
    const saver = new WorkspaceSaver(
      client,
      () => this.#workspaceSpec(undefined, true),
      (error) => {
        if (this.#drainWorkspace !== drain) return;
        this.#app.toast(
          error instanceof SessionCommandError && error.code === "limit_reached"
            ? "The workspace is too large to save. Shorten a pane name or close a pane to retry."
            : "Workspace changes could not be saved. The next change will retry the save.",
        );
      },
      () => {
        if (this.#drainWorkspace !== drain) return;
        for (const told of this.#untilSaved) told();
      },
    );
    const drain = () => saver.drain();
    this.#drainWorkspace = drain;
    this.#isSaved = () => saver.saved;
    const stop = this.#app.workspace.subscribe(() => saver.changed());
    this.paneSpecChanged = () => saver.changed();
    this.#stopSaving = () => {
      stop();
      this.paneSpecChanged = undefined;
      this.#drainWorkspace = undefined;
      this.#isSaved = undefined;
    };
    saver.changed();
    // A change still on its way when the window closes reaches the backend
    // before its last write.
    client
      .onClose(async () => {
        await Promise.all([saver.drain(), this.#app.workspace.drainPaneRatios()]);
      })
      .catch((error: unknown) => {
        console.warn("could not watch for the window closing", error);
      });
  }

  /**
   * Runs `done` once the open tabs are saved as they are then. A save that fails, or a window that
   * does not save its tabs, leaves it waiting. Returns what stops it.
   */
  whenSaved(done: () => void): () => void {
    const told = () => {
      if (this.#untilSaved.delete(told)) done();
    };
    this.#untilSaved.add(told);
    // A change made in the same turn is not known to the saver yet.
    queueMicrotask(() => {
      if (this.#isSaved?.()) told();
    });
    return () => this.#untilSaved.delete(told);
  }

  get namedWorkspaces(): WorkspacesClient | undefined {
    return this.#workspaceClient;
  }

  setWorkspaceAction(action: WorkspaceAction | undefined): void {
    this.#app.setState({ ...this.#state, workspaceAction: action });
  }

  async saveNamedWorkspace(name: string): Promise<void> {
    const client = this.#workspaceClient;
    if (!client) throw new Error("Workspace storage is unavailable.");
    const splits: NamedSplits = new Map();
    const snapshot = this.#workspaceSpec(splits);
    await this.#app.workspace.captureNamedRatios(splits);
    await client.saveNamed(name, snapshot);
  }

  #switchingNamed = false;

  async openNamedWorkspace(id: string): Promise<boolean> {
    if (this.#switchingNamed) throw new Error("Another workspace is opening.");
    this.#switchingNamed = true;
    try {
      const client = this.#workspaceClient;
      if (!client) throw new Error("Workspace storage is unavailable.");
      const loaded = await client.loadNamed(id);
      if (loaded.failedTabs.length) throw new Error(loaded.failedTabs[0]!.why);
      await this.#drainWorkspace?.();
      if (this.#workspaceClient !== client || this.#state.workspaceAction !== "open") return false;
      this.#planNamedSwitch(loaded);
      // A process can exit or a tab can change while broadcast input is cleared.
      for (
        let pending = this.#app.terminalInput.broadcast.clearForLayoutChange();
        pending;
        pending = this.#app.terminalInput.broadcast.clearForLayoutChange()
      ) {
        // oxlint-disable-next-line no-await-in-loop -- a pane may rejoin while a previous removal is pending.
        await pending;
        if (this.#workspaceClient !== client || this.#state.workspaceAction !== "open")
          return false;
      }
      const reuse = this.#planNamedSwitch(loaded);
      this.#stopSaving?.();
      const held = this.#heldWorkspace !== undefined;
      this.#heldWorkspace = undefined;
      this.#layout += 1;
      // Counted here, as the workspace may have no tab it showed last.
      this.#app.workspace.noteChoice();
      this.#app.workspace.leaveLayout(keepTerminalOnSwitch);
      this.#app.workspace.restoreNamedRatios(loaded.workspace.tabs);
      // A named workspace starts its own sessions.
      const result = this.#openSaved(loaded, undefined, new LiveSessions([]), false, reuse);
      if (result.saving) this.#startSaving(client);
      this.#app.start.setRestore({ kind: "open" });
      this.closeStart(false);
      // The held workspace is gone, and with it the way to what it had running.
      // Not waited for: a host that does not answer would hold the dialog.
      if (held) void this.#openLeft();
      return true;
    } finally {
      this.#switchingNamed = false;
    }
  }

  #planNamedSwitch(loaded: LoadedWorkspaceView): ReadonlyMap<string, PaneId> {
    const ports = new Map<
      string,
      { id: PaneId; port: Extract<SessionSpec, { kind: "serial" }>["port"] }
    >();
    const remember = (id: PaneId, controller: TerminalController) => {
      const spec = controller.spec;
      if (spec.kind === "serial" && keepTerminalOnSwitch(controller)) {
        ports.set(serialDevice(spec.port.path), { id, port: spec.port });
      }
    };
    for (const { paneId, terminal } of this.#app.workspace.getRetainedTerminals())
      remember(paneId, terminal);
    for (const tab of this.#app.workspace.getSharedSnapshot().tabs) {
      for (const id of paneIds(tab.root)) {
        const terminal = this.#app.workspace.terminal(id);
        if (terminal) remember(id, terminal);
      }
    }
    const requested = new Set<string>();
    const reuse = new Map<string, PaneId>();
    const visit = (tree: PaneTreeSpec) => {
      if (tree.kind === "split") {
        tree.children.forEach(visit);
        return;
      }
      if (tree.launch.kind !== "serial") return;
      const port = tree.launch.port;
      const device = serialDevice(port.path);
      if (requested.has(device))
        throw new Error(`The saved workspace opens ${port.path} more than once.`);
      requested.add(device);
      const existing = ports.get(device);
      if (!existing) return;
      const current = existing.port;
      if (
        current.baud !== port.baud ||
        current.dataBits !== port.dataBits ||
        current.parity !== port.parity ||
        current.stopBits !== port.stopBits ||
        current.flow !== port.flow ||
        (current.encoding ?? null) !== (port.encoding ?? null)
      ) {
        throw new Error(
          `The running terminal on ${port.path} uses different settings. Return to that terminal and close it before opening this workspace.`,
        );
      }
      reuse.set(device, existing.id);
    };
    for (const tab of loaded.workspace.tabs)
      if (tab.kind !== "diff" && tab.kind !== "preview") visit(tab.tree);
    return reuse;
  }

  /** A worker has a session before its first pane. Its key can span several output sessions. */
  showWorker(row: AgentRowView, mode: "window" | "tab" | "behind"): void {
    const { workspace } = this.#app;
    const call = row.call;
    if (!call) return;
    const held = this.#app.agentActivity.agentPane(row.key);
    if (held) {
      if (mode !== "behind") this.showAgentPane(held.tab.id, held.pane, () => true);
      return;
    }
    const previous = workspace
      .getRetainedTerminals()
      .find(
        ({ terminal }) =>
          terminal.spec.kind === "plain-agent" && terminal.spec.worker?.session === call.session,
      );
    const project = row.projectId ?? HOME_PROJECT;
    const placement = { host: row.key.hostId, project, kind: "agent" } as const;
    const spec: PlainAgentSpec = {
      ...this.#liveAgent(
        {
          hostId: row.key.hostId,
          agent: { key: row.key, cli: row.cli, project: row.projectId, conversation: null },
        },
        placement,
      ),
      worker: { session: call.session, headless: call.headless },
    };
    if (mode === "window") {
      const pane = previous?.paneId ?? workspace.openDetached(placement, spec, call.session);
      this.#app.setState({ ...this.#app.getState(), workerWindow: pane });
      return;
    }
    const behind = mode === "behind";
    if (previous) {
      if (this.#app.getState().workerWindow === previous.paneId)
        this.#app.setState({ ...this.#app.getState(), workerWindow: undefined });
      workspace.returnRetained(previous.paneId, behind);
    } else {
      const opened = workspace.openTemplate(
        { kind: "pane", spec, session: call.session },
        placement,
        { behind },
      );
      if (!opened.ok) {
        this.#app.toast(`Could not open ${spec.label}: ${opened.reason}`, { kind: "error" });
        return;
      }
    }
    const tab = workspace.activeTab;
    if (!behind && tab) this.showAgentPane(tab.id, tab.focused, () => true);
  }

  /** Shows the tab of the pane that holds the agent `key`. False when no tab has it. O(P). */
  showAgent(key: AgentKeyView, mayFocus: () => boolean = () => true): boolean {
    const held = this.#app.agentActivity.agentPane(key);
    if (held) this.showAgentPane(held.tab.id, held.pane, mayFocus);
    return held !== undefined;
  }

  /**
   * Shows `pane` with the keyboard, if the person is still at the pick: else a tab shown now would
   * hide the place they went to, or take its keys.
   */
  showAgentPane(tabId: string, pane: PaneId, mayFocus: () => boolean): void {
    if (!mayFocus()) return;
    // One that was open before would stay in front while the agent gets its keys.
    dismissFloating();
    // The shared choice puts its project's file behind the tab before focusing its pane.
    this.#app.tabs.showTabPane(tabId, pane, mayFocus);
  }

  /** The agents being given a tab, so a second click waits for the first. */
  readonly #reopening = new Map<string, Promise<boolean | undefined>>();

  /** Counts the layouts given up: one switched away from or closed takes no late tab. */
  #layout = 0;

  /** The request the person asked for last, until something else is picked. */
  #wanted: string | undefined;

  /** The workspace's count of picks when that request was made. */
  #choicesThen = 0;

  /** The question that had the keyboard when that request was made. */
  #questionThen: WeakRef<Element> | undefined;

  /** Whether that request's session may still take the keyboard. */
  #mayFocus: () => boolean = () => true;

  /** Something else was picked to be shown: an agent still looked for gives way, unless it is `picked`. */
  supersede(picked?: AgentKeyView): void {
    if (picked && this.#wanted === this.#request(picked)) return;
    this.#wanted = undefined;
  }

  /** A request belongs to its layout: a pick after a switch does not join it. */
  #request(key: AgentKeyView): string {
    return `${this.#layout} ${agentKeyId(key)}`;
  }

  /**
   * Shows the agent `key`, which no tab has, on the session it runs. Never
   * starts a process. False when it could not, with a toast that says why, or
   * silently when a newer pick, also of a tab or pane, or any input replaced it.
   * While `mayFocus` is false nothing is shown: a session no tab has opens in a tab behind.
   * It does not show at all when a question took the keyboard since. `undefined`,
   * also with a toast, when the sessions could not be listed: it may still run.
   */
  reopenAgent(
    key: AgentKeyView,
    mayFocus: () => boolean = () => true,
  ): Promise<boolean | undefined> {
    const id = this.#request(key);
    this.#wanted = id;
    this.#choicesThen = this.#app.workspace.choices;
    this.#questionThen = this.#app.openQuestion();
    this.#mayFocus = mayFocus;
    let opening = this.#reopening.get(id);
    if (!opening) {
      opening = this.#reopenAgent(key, id).finally(() => this.#reopening.delete(id));
      this.#reopening.set(id, opening);
    }
    return opening;
  }

  async #reopenAgent(key: AgentKeyView, request: string): Promise<boolean | undefined> {
    const layout = this.#layout;
    // Asked before anything moves: a replaced request opens and attaches nothing.
    const wanted = () =>
      layout === this.#layout &&
      this.#wanted === request &&
      this.#app.workspace.choices === this.#choicesThen;
    let list: readonly LiveSessionView[] = [];
    // Said only if no pane took the agent meanwhile.
    let failed: { readonly error: unknown } | undefined;
    try {
      // A pane still opening an agent there does not know its key yet. The list
      // is read after it, so an agent that ended meanwhile is not taken to run.
      await Promise.all(
        this.#creating()
          .filter(({ spec }) => {
            return spec.kind === "plain-agent" && !spec.key && spec.hostId === key.hostId;
          })
          .map((terminal) => terminal.waitForOpenOrPrompt()),
      );
      list = (await this.#sessions.list?.()) ?? [];
    } catch (error) {
      failed = { error };
    }
    if (!wanted()) return false;
    return this.#app.agentActivity.opens(key, () => this.#showListed(key, list, failed));
  }

  /** The rest of {@link reopenAgent}, once the sessions are listed or that `failed`. */
  #showListed(
    key: AgentKeyView,
    list: readonly LiveSessionView[],
    failed: { readonly error: unknown } | undefined,
  ): boolean | undefined {
    const id = agentKeyId(key);
    const own = list.filter((s) => s.agent && agentKeyId(s.agent.key) === id);
    const one = own.find((s) => s.end === null);
    // Another tab would get the keys meant for the question.
    if (
      (one || this.#app.agentActivity.agentPane(key)) &&
      this.#app.questionCame(this.#questionThen)
    )
      return false;
    if (this.showAgent(key, this.#mayFocus)) return true;
    if (failed) {
      this.#app.toast(messageOf(failed.error), { kind: "error" });
      return undefined;
    }
    if (!one) {
      // A lost link says nothing of the process. The list can say so before the row turns stale.
      const stale = this.#app.agentSessions
        ?.backendRows()
        .find((row) => agentKeyId(row.key) === id)?.stale;
      const lost = stale || own.some((s) => s.end?.lost);
      // "Closed" is said only of an end the list confirms.
      const over = own.some((s) => s.end && !s.end.lost);
      this.#app.toast(
        over
          ? "This agent's terminal is closed."
          : lost
            ? "The connection to this agent was lost and it may still run."
            : "No running terminal was found for this agent.",
      );
      return false;
    }
    // A second pane on a session takes it from the first.
    const { workspace } = this.#app;
    for (const tab of workspace.getSnapshot().tabs) {
      const pane = paneIds(tab.root).find((p) => workspace.terminal(p)?.keptSession === one.id);
      if (pane === undefined) continue;
      this.showAgentPane(tab.id, pane, this.#mayFocus);
      return true;
    }
    // Another workspace may have left its pane running.
    const kept = workspace
      .getRetainedTerminals()
      .find(({ terminal }) => terminal.keptSession === one.id);
    const name = kept && workspace.paneName(kept.paneId);
    // A terminal tab's name is not the agent's.
    const tabName = kept?.tab.kind === "agent" ? kept.tab.name : undefined;
    const behind = !this.#mayFocus();
    const opened = workspace.openTemplate(
      {
        kind: "pane",
        spec: this.#liveAgent(one, undefined),
        session: one.id,
        ...(name && { name }),
      },
      { host: one.hostId, project: one.agent?.project ?? HOME_PROJECT, kind: "agent" },
      {
        ...(tabName !== undefined && { name: tabName }),
        ...(kept?.tab.folder !== undefined && { folder: kept.tab.folder }),
        ...(behind && { behind }),
      },
      kept && (() => kept.paneId),
    );
    if (behind && opened.ok) return false;
    const tab = workspace.activeTab;
    if (!opened.ok || !tab) {
      this.#app.say(opened);
      return false;
    }
    this.showAgentPane(tab.id, tab.focused, this.#mayFocus);
    return true;
  }

  dispose(): void {
    this.#layout += 1;
    this.#workspaceClient = undefined;
    this.#stopSaving?.();
  }
  watchStart(): void {
    // Start gives way to the work it led to: another active tab, or a
    // picked project or host. The project shown is noted as recent.
    // O(1) per change, and O(P) to place a newly active tab.
    let startTab = this.#app.workspace.getSnapshot().activeTabId;
    this.#app.workspace.subscribe(() => {
      const active = this.#app.workspace.activeTab;
      if (active?.id === startTab) return;
      startTab = active?.id;
      if (!this.#keepStart) this.closeStart();
      const project = active ? this.#app.tabs.tabPlace(active).project : null;
      if (project !== null && !this.openingSaved) this.noteRecent(project);
    });
    let startPicked = [this.#state.pickedProject, this.#state.pickedHost?.id];
    this.#app.subscribe(() => {
      const picked = [this.#state.pickedProject, this.#state.pickedHost?.id];
      if (picked[0] === startPicked[0] && picked[1] === startPicked[1]) return;
      startPicked = picked;
      if ((picked[0] !== undefined || picked[1] !== undefined) && !this.#keepStart) {
        this.closeStart();
      }
    });
  }
}
