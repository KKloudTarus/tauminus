// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { Workbench } from "@/app/workbench.ts";
import type { WorkbenchOptions } from "@/app/window-state.ts";
import type {
  AgentInputConfirmationView,
  AgentInputGuardView,
  AgentRowView,
  AgentsClient,
  DiffNotesClient,
  DiffNoteVersionSpec,
} from "@/ipc/index.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import type { UserSendOutcome } from "@/features/terminal/auto-input.ts";
import { asPaste, defusePaste } from "@/features/terminal/paste.ts";
import { paneIds, type PaneId } from "@/features/workspace/layout.ts";
import { HOME_PROJECT, type Tab } from "@/features/workspace/workspace.ts";

/** An open agent session in a specific project that may receive diff line notes. */
export interface ProjectAgentTarget {
  readonly paneId: PaneId;
  readonly tabId: string;
  readonly sessionId: number | undefined;
  readonly title: string;
  readonly hostLabel: string;
  readonly projectName: string;
  readonly statusLabel: string;
}

const AGENT_ACTIVITY_LABELS: Record<AgentRowView["activity"], string> = {
  starting: "Starting",
  working: "Working",
  needsInput: "Needs input",
  idle: "Idle",
  unknown: "Unknown",
};

export class AgentContext {
  readonly #app: Workbench;
  readonly diffNotes: DiffNotesClient | undefined;
  readonly #gateUserSend: AgentsClient["gateUserSend"];

  constructor(app: Workbench, options: WorkbenchOptions) {
    this.#app = app;
    this.diffNotes = options.diffNotes;
    this.#gateUserSend =
      options.gateUserSend ??
      (async (session, offerConfirmation) =>
        (await app.agents()).gateUserSend(session, offerConfirmation));
  }

  showAgentContext(project: string, title: string, payload: string): void {
    const targets = this.projectAgentTargets(project);
    this.#app.setState({
      ...this.#app.getState(),
      agentContext: { project, title, payload, targets },
    });
  }

  showAgentPath(project: string, path: string): void {
    if (/\p{Cc}/u.test(path)) {
      this.#app.toast("The path contains control characters and cannot be pasted into the agent.");
      return;
    }
    this.showAgentContext(project, "Send path to agent", path);
  }

  closeAgentContext(): void {
    this.#app.setState({ ...this.#app.getState(), agentContext: undefined });
  }

  showAgentUpload(project: string, target: ProjectAgentTarget): void {
    const place = this.#resolveTargetProject(project);
    if (!place?.path || target.sessionId === undefined) {
      this.#app.toast("Open an agent in a saved project first.");
      return;
    }
    this.#app.setState({
      ...this.#app.getState(),
      agentContext: {
        project,
        title: "Upload file for agent",
        payload: "",
        targets: [target],
        upload: { host: place.host, root: place.path },
      },
    });
  }

  async sendAgentContext(
    project: string,
    target: ProjectAgentTarget,
    payload: string,
    confirmed?: AgentInputConfirmationView,
  ): Promise<UserSendOutcome> {
    if (
      target.sessionId === undefined ||
      this.#app.workspace.terminal(target.paneId)?.sessionId !== target.sessionId
    ) {
      return Promise.resolve({ ok: false, reason: "The selected agent session changed." });
    }
    return this.sendDiffNotes(project, target.paneId, payload, [], confirmed, true);
  }

  /**
   * Lists open agent sessions belonging strictly to `projectId` (verifying each
   * pane individually, plus non-Home project existence and matching host/path).
   * Plain terminals, non-agent split panes, and agents in other projects are
   * never offered.
   */
  projectAgentTargets(projectId: string): ProjectAgentTarget[] {
    const targetProject = this.#resolveTargetProject(projectId);
    if (!targetProject) return [];
    const hosts = this.#app.hosts.getSnapshot().view.hosts;
    const names = this.#app.tabNames.getSnapshot();
    const hostLabel =
      targetProject.host === null
        ? "This computer"
        : (hosts.find((h) => h.id === targetProject.host)?.label ?? "Saved host");
    const out: ProjectAgentTarget[] = [];
    for (const tab of this.#app.workspace.getSnapshot().tabs) {
      if (tab.kind === "diff" || tab.kind === "preview") continue;
      const panes = paneIds(tab.root);
      const baseTitle = names.get(tab.id) ?? tab.name;
      for (const paneId of panes) {
        const controller = this.#app.workspace.terminal(paneId);
        if (
          !controller ||
          !this.#isProjectAgentPane(tab, paneId, controller, projectId, targetProject)
        ) {
          continue;
        }
        const paneTitle = controller.title || controller.defaultTitle;
        const title =
          panes.length > 1
            ? tab.name
              ? `${baseTitle ?? tab.name} (${paneTitle})`
              : baseTitle && baseTitle !== paneTitle
                ? `${baseTitle} (${paneTitle})`
                : paneTitle
            : (baseTitle ?? paneTitle);
        out.push({
          paneId,
          tabId: tab.id,
          sessionId: controller.sessionId,
          title,
          hostLabel,
          projectName: targetProject.name,
          statusLabel: this.#agentStatusLabel(controller),
        });
      }
    }
    return out;
  }

  /**
   * Sends formatted diff line notes into `targetPaneId` as one bracketed paste
   * without appending Enter (`\r` or `\n`), routed through the user-send gate
   * and the target host's command guard. Requires verified bracketed paste mode
   * both at admission and immediately before writing bytes. Consumes only the
   * exact `(id, revision)` note versions when full delivery succeeds, and treats
   * post-delivery cleanup errors as non-retryable.
   */
  async sendDiffNotes(
    projectId: string,
    targetPaneId: string,
    payload: string,
    sentNotes: readonly DiffNoteVersionSpec[],
    confirmed?: AgentInputConfirmationView,
    offerConfirmation = false,
  ): Promise<UserSendOutcome> {
    if (payload.length === 0) {
      return { ok: false, reason: "No notes to send" };
    }
    // Never append or transmit a trailing newline or carriage return on a diff-note send.
    const cleanPayload = payload.replace(/[\r\n]+$/u, "");
    if (cleanPayload.length === 0) {
      return { ok: false, reason: "No notes to send" };
    }
    const verifyTarget = (): string | undefined => {
      const targetProject = this.#resolveTargetProject(projectId);
      if (!targetProject) {
        return "Target session is not an agent in this project";
      }
      const owner = this.#app.workspace
        .getSnapshot()
        .tabs.find((tab) => paneIds(tab.root).includes(targetPaneId));
      const paneController = this.#app.workspace.terminal(targetPaneId);
      if (
        !owner ||
        !paneController ||
        !this.#isProjectAgentPane(owner, targetPaneId, paneController, projectId, targetProject)
      ) {
        return "Target session is not an agent in this project";
      }
      if (!this.#app.terminalInput.takesKeys(paneController)) {
        return "Session unavailable";
      }
      if (this.#app.terminalInput.atSecretPrompt(targetPaneId, paneController)) {
        return "the terminal is asking for a password or another secret";
      }
      return paneController.agentPasteProblem(sentNotes.length > 0);
    };
    const initialProblem = verifyTarget();
    if (initialProblem) {
      return { ok: false, reason: initialProblem };
    }
    const controller = this.#app.workspace.terminal(targetPaneId);
    const session = controller?.sessionId;
    if (!controller || session === undefined) {
      return { ok: false, reason: "Session unavailable" };
    }
    const guards: AgentInputGuardView[] = [{ session, epoch: controller.inputEpoch, seen: null }];
    const outcome = await this.#app.terminalInput.automaticInput.sendUser(
      controller,
      (sessionId) =>
        confirmed
          ? this.#app.agents().then((agents) => agents.gateInput(sessionId, confirmed))
          : this.#gateUserSend(sessionId, offerConfirmation),
      () => {
        const pasted = defusePaste(asPaste(cleanPayload, true));
        controller.type(pasted, { paste: true, pasteConfirmed: true });
      },
      () => (controller.sessionId === session ? verifyTarget() : "Session unavailable"),
      guards,
      confirmed,
      offerConfirmation,
    );
    if (outcome.ok && this.diffNotes && sentNotes.length > 0) {
      try {
        await this.diffNotes.consume(projectId, sentNotes);
      } catch (failure) {
        const detail = failure instanceof Error ? failure.message : "Could not clear sent notes.";
        return {
          ok: true,
          cleanupError: `Notes were sent, but sent notes could not be cleared: ${detail}`,
        };
      }
    }
    return outcome;
  }

  #resolveTargetProject(
    projectId: string,
  ):
    | { readonly host: string | null; readonly path: string | undefined; readonly name: string }
    | undefined {
    const projectView = this.#app.projects.getSnapshot().projects.find((p) => p.id === projectId);
    if (projectId === HOME_PROJECT) {
      if (projectView && (projectView.host !== null || projectView.path.trim().length === 0)) {
        return undefined;
      }
      return {
        host: null,
        path: projectView?.path,
        name: projectView?.name ?? "Home",
      };
    }
    if (!projectView || !projectView.hostKnown || projectView.path.trim().length === 0) {
      return undefined;
    }
    return {
      host: projectView.host,
      path: projectView.path,
      name: projectView.name,
    };
  }

  #isProjectAgentPane(
    tab: Tab,
    paneId: PaneId,
    controller: TerminalController,
    projectId: string,
    targetProject: { readonly host: string | null; readonly path: string | undefined },
  ): boolean {
    if (tab.kind === "diff" || tab.kind === "preview") return false;
    if (
      tab.folder !== undefined &&
      targetProject.path !== undefined &&
      tab.folder !== targetProject.path
    ) {
      return false;
    }
    const spec = controller.spec;
    if (spec.kind === "plain-agent") {
      if (spec.hostId !== targetProject.host) return false;
      const specProject =
        spec.project ?? (tab.kind === "agent" ? this.#app.tabs.tabPlace(tab).project : null);
      if (specProject !== projectId) return false;
      if (
        spec.folder !== undefined &&
        targetProject.path !== undefined &&
        spec.folder !== targetProject.path
      ) {
        return false;
      }
      const startingOwnLaunch =
        controller.getStatus().kind === "starting" &&
        (controller.hasPlainAgentRequest || spec.hasRequest?.() !== false);
      if (spec.key === undefined && !startingOwnLaunch) return false;
      if (spec.key !== undefined) {
        if (spec.key.hostId !== targetProject.host) return false;
        const row = this.#app.agentSessions?.backendRow(spec.key);
        if (
          row &&
          (row.key.hostId !== targetProject.host || (row.projectId ?? HOME_PROJECT) !== projectId)
        ) {
          return false;
        }
      }
      return true;
    }
    if (spec.kind === "runtime") {
      if (spec.hostId !== targetProject.host) return false;
      if (spec.project !== undefined && spec.project !== projectId) return false;
      if (this.#app.runtimeTabs.isSecondaryControlPane(paneId)) return false;
      const row = this.#app.agentSessions?.backendRow({
        hostId: spec.hostId,
        instance: spec.key.instance,
        runtimeId: spec.key.runtimeId,
      });
      if (row) {
        return (
          row.key.hostId === targetProject.host && (row.projectId ?? HOME_PROJECT) === projectId
        );
      }
      if (this.#app.agentSessions?.getSnapshot().loaded) return false;
      return tab.kind === "agent" && tab.host === targetProject.host && tab.project === projectId;
    }
    return false;
  }

  #agentStatusLabel(controller: TerminalController): string {
    const spec = controller.spec;
    const key =
      spec.kind === "plain-agent"
        ? spec.key
        : spec.kind === "runtime"
          ? { hostId: spec.hostId, instance: spec.key.instance, runtimeId: spec.key.runtimeId }
          : undefined;
    const row = key ? this.#app.agentSessions?.backendRow(key) : undefined;
    if (row) {
      const base = AGENT_ACTIVITY_LABELS[row.activity];
      return row.stale ? `${base} (cached)` : base;
    }
    const status = controller.getStatus().kind;
    return status === "starting" ? "Starting" : "Unknown";
  }
}
