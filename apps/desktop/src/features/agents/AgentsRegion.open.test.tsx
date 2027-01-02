// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Agents rows as the sidebar shows them: a row shows the pane its agent
// runs in, a finished result is marked seen once it is shown, and a row menu
// offers Open, Mark read/unread, Session info and Cancel task. The shell and
// the tree are the real ones; the host and the agents are fakes.

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { cdp, page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";
import { EditorView, lineNumbers } from "@codemirror/view";

import { Workbench } from "@/app/workbench.ts";
import { Root } from "@/app/Root.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { FOCUSABLE, shown as onScreen } from "@/design/focus.ts";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { type FilesClient } from "@/ipc/files.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { EditorStore } from "@/features/editor/editor-store.ts";
import { hostKey, projectKey } from "@/features/hosts/tree-state.ts";
import { FakeAgents, fakeAgents } from "@/ipc/fake-agents.ts";
import type { AgentKeyView } from "@/ipc/agents.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import {
  type LiveSessionView,
  type PromptKind,
  SessionCommandError,
  type TerminalSession,
} from "@/ipc/index.ts";
import type { SessionClient, SessionEvents } from "@/ipc/sessions.ts";
import type { SavedTabSpec } from "@/ipc/workspaces.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import { connectedLink, reconnectingLink } from "@/features/hosts/test-support.ts";
import type { HostLinkClient, LinkView } from "@/ipc/host-links.ts";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { workspaceSpecOf } from "@/features/workspace/persist.ts";
import { activateRun, RUN_GONE } from "./run-activation.ts";

const shells: Workbench[] = [];
beforeEach(() => fakeAgents.reset());
afterEach(async () => {
  // An open the fake host is still answering would log into the next test.
  await new Promise((resolve) => setTimeout(resolve, 60));
  for (const made of shells.splice(0)) made.dispose();
});

/** A host link the test drives by hand, so a host can be shown connected or not. */
class DrivenLinks implements HostLinkClient {
  readonly #watchers = new Set<(link: LinkView) => void>();
  #now: LinkView | undefined;
  subscribe(_id: string, status: (link: LinkView) => void): () => void {
    this.#watchers.add(status);
    if (this.#now) status(this.#now);
    return () => this.#watchers.delete(status);
  }
  emit(link: LinkView): void {
    this.#now = link;
    for (const watcher of this.#watchers) watcher(link);
  }
  reconnect(): Promise<void> {
    return Promise.resolve();
  }
  cancel(): Promise<void> {
    return Promise.resolve();
  }
  disable(): Promise<void> {
    return Promise.resolve();
  }
}

interface SetupOptions {
  readonly files?: FilesClient;
  readonly links?: HostLinkClient;
  readonly agents?: FakeAgents;
  readonly sessions?: SessionClient;
  readonly store?: ReturnType<typeof fakeWorkspace>;
  /** False for New local terminal at launch. */
  readonly restore?: boolean;
}

async function setup(options: SetupOptions = {}) {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "dev", address: "dev.test", tags: [] });
  const saved = (await hosts.list()).hosts;
  const projects = fakeProjects({
    home: "/home/me",
    folders: [{ host: null, path: "/home/me" }],
    hosts: () => saved.map((host) => host.id),
  });
  const agents = options.agents ?? fakeAgents;
  const lifecycle = new FakeLifecycle();
  const app = new Workbench({
    sessions: options.sessions ?? fakeSessions,
    lifecycle,
    projects,
    hosts,
    agentSessions: agents,
    agents: () => Promise.resolve(agents),
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    ...(options.files ? { files: options.files } : {}),
    ...(options.links ? { hostLinks: options.links } : {}),
  });
  shells.push(app);
  await app.hosts.load();
  await app.savedWorkspaces.restoreWorkspace(options.store ?? fakeWorkspace(), options.restore);
  await Promise.all([app.projects.load(), app.tree.load()]);
  const host = app.hosts.getSnapshot().view.hosts[0];
  if (!host) throw new Error("the fake saved a host");
  return { app, agents, host, projects, lifecycle };
}

async function show(app: Workbench, width = 1400, editor?: EditorStore) {
  return render(
    <div style={{ width, height: 700 }}>
      <Root shell={app} {...(editor ? { editor } : {})} />
    </div>,
  );
}

const region = () => page.getByRole("region", { name: "Agents" });
const tabMark = (tabId: string) => document.getElementById(`tab-agent-status-${tabId}`);
const rowButton = (name: string | RegExp) => region().getByRole("button", { name });
const restoreButton = () => page.getByRole("button", { name: "Restore session" });
const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 40));
const waitFor = (check: () => unknown) => vi.waitFor(check, { timeout: 5000 });

const startRequest = {
  hostId: null,
  cli: "claude-code",
  args: [],
  projectId: null,
  folder: null,
  executable: null,
};

/**
 * An agent named "work" that runs in a tab of its own on a connected saved
 * host, shown in the whole window `width` px wide.
 */
async function hostRow({ width, ...options }: SetupOptions & { width?: number } = {}) {
  const links = new DrivenLinks();
  const made = await setup({ links, ...options });
  links.emit(connectedLink());
  const { tabId } = openWork(made.app, made.host.id);
  await show(made.app, width);
  return { ...made, links, tabId, ...(await agentIn(made.app, tabId)) };
}

/** Opens an agent named `name` on the host in a new tab. */
function openWork(app: Workbench, hostId: string, name = "work", projectId: string | null = null) {
  expect(app.tabs.openPlainAgent({ ...startRequest, hostId, projectId }, name, "dev").ok).toBe(
    true,
  );
  return { tabId: app.workspace.activeTab!.id };
}

/** The pane and the key of the agent of `tabId`, once it runs. */
async function agentIn(app: Workbench, tabId: string) {
  const pane = await plainAgentRunning(app, tabId);
  const spec = app.workspace.terminal(pane)?.spec;
  if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
  return { pane, key: spec.key };
}

/** Splits a shell beside the agent, which takes the focus. */
function shellBeside(app: Workbench): PaneId {
  expect(app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
  return app.workspace.activeTab!.focused;
}

/** Every pane of the active tab holds a running client. */
async function allRunning(app: Workbench, panes: number) {
  await waitFor(() => {
    const tab = app.workspace.activeTab;
    expect(
      tab && paneIds(tab.root).map((p) => app.workspace.terminal(p)?.getStatus().kind),
    ).toEqual(Array.from({ length: panes }, () => "running"));
  });
}

/** Shows another tab, so the agent's is hidden. */
function leave(app: Workbench): string {
  app.workspace.newTab(HOME_TERMINAL);
  return app.workspace.activeTab!.id;
}

/** The pane of the tab `tabId` that holds a plain agent's session. */
function plainPane(app: Workbench, tabId: string): PaneId | undefined {
  const tab = app.workspace.getSnapshot().tabs.find((entry) => entry.id === tabId);
  return (
    tab &&
    paneIds(tab.root).find((pane) => app.workspace.terminal(pane)?.spec.kind === "plain-agent")
  );
}

/** Waits until the plain agent of `tabId` runs, its pane knowing its key. */
async function plainAgentRunning(app: Workbench, tabId: string): Promise<PaneId> {
  let made: PaneId | undefined;
  await waitFor(() => {
    made = plainPane(app, tabId);
    expect(made).toBeDefined();
    const spec = app.workspace.terminal(made!)?.spec;
    expect(spec?.kind === "plain-agent" && spec.key !== undefined).toBe(true);
    expect(app.workspace.terminal(made!)?.getStatus().kind).toBe("running");
  });
  return made!;
}

/**
 * Clicks the plain agent's row: its own pane takes the focus in its own tab,
 * and no second agent starts.
 */
async function clickRowOwnPane(app: Workbench, tabId: string, session: string): Promise<void> {
  const starts = fakeAgents.starts.length;
  await region()
    .getByRole("button", { name: `${session}. Claude Code,`, exact: false })
    .click();
  await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
  const pane = plainPane(app, tabId);
  expect(pane).toBeDefined();
  expect(app.workspace.activeTab?.focused).toBe(pane);
  const view = document.querySelector(`[data-pane-id="${pane}"]`);
  await waitFor(() => expect(view?.contains(document.activeElement)).toBe(true));
  expect(fakeAgents.starts.length).toBe(starts);
}

/** Opens `notes.txt` over the tab in front, as a file picked in the tree does. */
async function openNotes(app: Workbench, editor: EditorStore) {
  const files = new FakeProjectFilesClient();
  await files.create("home", "notes.txt", "file");
  await files.write("home", "notes.txt", "work");
  editor.open({
    projectId: "home",
    projectName: "Home",
    host: "This computer",
    hostId: null,
    scope: { host: null, root: "/home/me", context: "test" },
    files: {
      read: (project, path) => files.read(project, path),
      readRange: (project, path, offset, length) => files.readRange(project, path, offset, length),
      write: (project, _scope, path, body, { expected }) =>
        files.save(project, path, body, expected),
    },
    path: "notes.txt",
  });
  app.tabs.setFileBehind("home", false);
  const text = page.getByRole("textbox", { name: /notes\.txt/ });
  await expect.element(text).toHaveFocus();
  return text;
}

const selectedTab = () =>
  document.querySelector<HTMLElement>('[role="tab"][aria-selected="true"][data-tab-id]')!;

describe("Needs input", () => {
  it.each(["pending", "rejected"] as const)(
    "keeps the count unknown while the initial list is %s",
    async (state) => {
      const agents = new FakeAgents();
      const original = agents.list.bind(agents);
      let deliver!: () => void;
      let fail!: () => void;
      vi.spyOn(agents, "list").mockImplementation(
        (onEvent) =>
          new Promise((resolve, reject) => {
            deliver = () => resolve(original(onEvent));
            fail = () => reject(new Error("Agent list unavailable"));
          }),
      );
      const { app } = await setup({ agents });
      await show(app);
      if (state === "rejected") fail();
      const label = state === "pending" ? "Checking for input…" : "Input status unavailable";
      const trigger = page.getByRole("button", { name: label });
      await expect.element(trigger).toBeVisible();
      await trigger.click();
      const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
      await expect
        .element(dialog.getByRole("heading", { name: "Needs input", exact: true }))
        .toBeVisible();
      await expect
        .element(
          dialog.getByText(
            state === "pending" ? "Loading agent sessions…" : /Agent list unavailable/,
          ),
        )
        .toBeVisible();
      await userEvent.keyboard("{Escape}");
      app.setPaletteOpen(true);
      await page.getByRole("combobox").fill("Needs input");
      await expect.element(page.getByRole("option", { name: new RegExp(label) })).toBeVisible();
      if (state === "pending") deliver();
      await expect
        .element(
          page.getByRole("option", {
            name: state === "pending" ? /Nothing needs attention/ : /Input status unavailable/,
          }),
        )
        .toBeVisible();
    },
  );

  it("returns Escape to the trigger after the focused request disappears", async () => {
    const { app, agents } = await setup();
    const key = agents.openPlain(startRequest);
    const other = agents.openPlain({ ...startRequest, cli: "codex" });
    agents.report(key, { activity: "needsInput", inputKind: "permission", changedMs: 100 });
    agents.report(other, { activity: "needsInput", inputKind: "question", changedMs: 200 });
    await show(app);
    const trigger = page.getByRole("button", { name: "2 need attention", exact: true });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
    await expect.element(dialog.getByRole("button", { name: /permission/ })).toHaveFocus();
    agents.report(key, { activity: "idle", inputKind: null });
    await expect.element(dialog.getByRole("button", { name: /Codex/ })).toHaveFocus();
    agents.report(other, { activity: "idle", inputKind: null });
    await expect.element(dialog).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await expect
      .element(page.getByRole("button", { name: "Nothing needs attention", exact: true }))
      .toHaveFocus();
  });

  it("opens running agent and marked tab events and reveals a lost host without reconnecting", async () => {
    const { app, agents, host, key, links, tabId } = await hostRow();
    agents.report(key, { activity: "working" });
    const shellTab = leave(app);
    const terminalTab = app.workspace.getSnapshot().tabs.find((tab) => tab.id === shellTab)!;
    app.workspace.renameTab(terminalTab.id, "Build log");
    const terminal = app.workspace.terminal(terminalTab.focused)!;
    await allRunning(app, 1);
    const trigger = page.getByRole("button", { name: "Nothing needs attention", exact: true });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
    await dialog
      .getByRole("region", { name: "Running sessions" })
      .getByRole("button", { name: /work/ })
      .click();
    expect(app.workspace.activeTab?.id).toBe(tabId);
    app.windowLayout.setSidebarForm("rail");
    await expect.element(page.getByRole("tree")).not.toBeInTheDocument();
    await trigger.click();
    terminal.type("echo done\r");
    const marked = dialog.getByRole("region", { name: "Tab activity" });
    await expect
      .element(marked.getByRole("button", { name: /Build log.*New output/ }))
      .toBeVisible();
    terminal.type("fail build\r");
    await marked.getByRole("button", { name: /Build log.*Error/ }).click();
    expect(app.workspace.activeTab?.id).toBe(terminalTab.id);
    await expect.poll(terminal.getActivity).toBe("idle");
    await expect
      .poll(() => document.querySelector(`[role="treeitem"][data-key="t:${terminalTab.id}"]`))
      .toBeVisible();
    const reconnect = vi.spyOn(links, "reconnect");
    links.emit(reconnectingLink(1, null));
    app.windowLayout.setSidebarForm("rail");
    app.tree.collapseAll();
    expect(app.commands.run("app.startScreen")).toEqual({ status: "ran" });
    expect(app.start.getSnapshot().open).toBe(true);
    await trigger.click();
    await dialog
      .getByRole("region", { name: "Lost connections" })
      .getByRole("button", { name: /dev/ })
      .click();
    await expect.element(dialog).not.toBeInTheDocument();
    await expect
      .element(
        page
          .getByRole("treeitem")
          .filter({ has: page.getByRole("button", { name: "Add project on dev" }) })
          .first(),
      )
      .toHaveFocus();
    expect(app.tree.isOpen(hostKey(host.id))).toBe(true);
    expect(reconnect).not.toHaveBeenCalled();
  });

  it("shares its count with the Agents region, rail and palette, and sorts questions by their time", async () => {
    const links = new DrivenLinks();
    const { app, agents, host } = await setup({ links });
    const a = agents.openPlain(startRequest);
    const b = agents.openPlain({ ...startRequest, cli: "codex" });
    const c = agents.openPlain({ ...startRequest, cli: "opencode" });
    agents.report(a, { activity: "needsInput", changedMs: null });
    agents.report(b, { activity: "needsInput", inputKind: "permission", changedMs: 200 });
    agents.report(c, {
      activity: "needsInput",
      inputKind: "question",
      question: "Which branch?",
      askedMs: 100,
      changedMs: 300,
    });
    const failed = agents.openPlain({ ...startRequest, cli: "custom" });
    agents.report(failed, { activity: "idle", result: "failed" });
    await show(app);
    await expect
      .element(region().getByRole("button", { name: "Agents", exact: true }))
      .toHaveAccessibleDescription(/4 need attention/u);
    await expect.element(region().getByRole("heading", { name: "Needs input (4)" })).toBeVisible();
    await expect
      .poll(() =>
        region()
          .getByRole("img", { name: /^Needs input/ })
          .elements(),
      )
      .toHaveLength(3);
    const trigger = page.getByRole("button", { name: "4 need attention", exact: true });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
    const rows = dialog.getByRole("button");
    expect(rows.elements().map((row) => row.textContent?.split(" · ")[0])).toEqual([
      "Which branch?",
      "Codex",
      "Custom",
      "Claude Code",
    ]);
    expect(rows.elements()[0]).toBe(document.activeElement);
    await userEvent.keyboard("{ArrowDown}");
    expect(rows.elements()[1]).toBe(document.activeElement);
    links.emit(reconnectingLink(1, null));
    await expect
      .element(
        dialog
          .getByRole("region", { name: "Lost connections" })
          .getByText(host.label, { exact: false }),
      )
      .toBeVisible();
    await expect.element(trigger).toBeVisible();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    expect(document.activeElement).toBe(trigger.element());
    app.windowLayout.setSidebarForm("rail");
    await expect
      .element(page.getByRole("button", { name: "Agents, 4 need attention" }))
      .toBeVisible();
    app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("Needs input");
    const command = page.getByRole("option", { name: /Needs input 4 need attention/i });
    await expect.element(command).toBeVisible();
    await userEvent.keyboard("{Enter}");
    await expect.element(dialog).toBeVisible();
    await userEvent.keyboard("{Escape}");
    expect(document.activeElement).toBe(trigger.element());

    await page.viewport(390, 844);
    try {
      const nav = page.getByRole("navigation", { name: "Workspace views" });
      const badge = nav.getByRole("button", { name: "Agents, 4 need attention" });
      await expect.element(badge).toBeVisible();
      expect(badge.element().querySelector(".tm-phone-count")?.textContent).toBe("4");
      for (const key of [a, b, c, failed]) agents.report(key, { activity: "working" });
      const agentsTab = nav.getByRole("button", { name: "Agents", exact: true });
      await expect.element(agentsTab).toBeVisible();
      expect(agentsTab.element().querySelector(".tm-phone-count")).toBeNull();
    } finally {
      await page.viewport(1280, 720);
    }
  });

  it("shows a failed transfer and a lost host with nothing waiting for input", async () => {
    const files = fakeFiles({ failAlways: ["app.log"], tickMs: 5, steps: 2 });
    const links = new DrivenLinks();
    const { app, host } = await setup({ links, files });
    links.emit(reconnectingLink(1, null));
    const session = await files.open(host.id, async () => ({ kind: "cancel" }));
    await files.download(session.id, "/home/ops/app.log", "/home/me", true);
    await show(app);
    const trigger = page.getByRole("button", { name: "Nothing needs attention" });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
    const failed = dialog
      .getByRole("region", { name: "Failed transfers" })
      .getByRole("button", { name: /app\.log/ });
    await expect.element(failed).toBeVisible();
    await expect.element(dialog.getByRole("region", { name: "Lost connections" })).toBeVisible();
    await expect.element(trigger).toBeVisible();
    await userEvent.keyboard("{End}");
    await expect.element(failed).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect.element(dialog).not.toBeInTheDocument();
    const queue = page.getByRole("region", { name: "Transfer queue" });
    await expect
      .element(queue.getByRole("button", { name: /^Transfers/ }))
      .toHaveAttribute("aria-expanded", "true");
    await expect.element(queue.getByText("app.log", { exact: true })).toBeVisible();
    await expect.element(queue.getByRole("button", { name: "Retry app.log" })).toBeVisible();
  });

  it("uses a replayed failed row as a baseline without marking the hidden pane", async () => {
    const list = fakeAgents.list.bind(fakeAgents);
    let replay!: Parameters<FakeAgents["list"]>[0];
    const listed = vi.spyOn(fakeAgents, "list").mockImplementation((receive) => {
      replay = receive;
      return list(receive);
    });
    try {
      const { app, agents, host, pane: agentPane } = await hostRow();
      const pane = app.workspace.terminal(agentPane)!;
      expect(app.tabs.connectHost(host).ok).toBe(true);
      const failed = {
        ...agents.rows()[0]!,
        activity: "idle",
        result: "failed",
        resultSerial: "7",
        unseen: true,
      } as const;
      replay({ kind: "rows", rows: [failed] });
      expect(pane.getActivity()).toBe("idle");
      replay({ kind: "row", row: { ...failed, resultSerial: "8" }, attention: "failed" });
      await expect.poll(pane.getActivity).toBe("error");
    } finally {
      listed.mockRestore();
    }
  });

  it("marks an offscreen agent pane for fresh input and failure, and clears its mark when shown", async () => {
    const { app, agents, host, key, pane } = await hostRow();
    const tab = app.workspace.activeTab!;
    const terminal = app.workspace.terminal(pane)!;
    openWork(app, host.id, "other");
    const other = app.workspace.activeTab!;
    agents.report(key, { activity: "needsInput", inputKind: "question" }, "needsInput");
    await expect.poll(terminal.getActivity).toBe("waiting");
    await expect.element(page.getByRole("img", { name: "Asks for input" })).toBeVisible();
    app.tabs.showTab(tab.id);
    await expect.poll(terminal.getActivity).toBe("idle");
    app.tabs.showTab(other.id);
    agents.report(key, { activity: "needsInput", inputKind: "question" });
    expect(terminal.getActivity()).toBe("idle");
    agents.report(key, { activity: "idle", result: "failed", unseen: true }, "failed");
    await expect.element(page.getByRole("img", { name: "Error", exact: true })).toBeVisible();
    app.tabs.showTab(tab.id);
    await expect.poll(terminal.getActivity).toBe("idle");
    app.tabs.showTab(other.id);
    agents.report(key, { activity: "working" });
    expect(agents.rows()[0]?.result).toBe("failed");
    expect(terminal.getActivity()).toBe("idle");
    agents.report(key, { activity: "idle", result: "failed", unseen: true }, "failed");
    await expect.element(page.getByRole("img", { name: "Error", exact: true })).toBeVisible();
    app.tabs.showTab(tab.id);
    await expect.poll(terminal.getActivity).toBe("idle");
    app.tabs.showTab(other.id);
    agents.report(key, { activity: "idle", result: "interrupted" }, "failed");
    await expect.poll(terminal.getActivity).toBe("error");
    app.tabs.showTab(tab.id);
    await expect.poll(terminal.getActivity).toBe("idle");
    app.tabs.showTab(other.id);
    agents.report(key, { activity: "idle", result: "completed", unseen: true }, "completed");
    await expect.poll(terminal.getActivity).toBe("unread");
  });

  it.each(["tree", "rail", "closed sheet"] as const)(
    "Enter shows the selected agent and reveals its tab from the %s",
    async (from) => {
      const links = new DrivenLinks();
      const { app, agents, host, projects } = await setup({ links });
      projects.setFolder({ host: host.id, path: "/srv/ops" });
      const { added } = await app.projects.add({ host: host.id, path: "/srv/ops", name: "Ops" });
      links.emit(connectedLink());
      const { tabId } = openWork(app, host.id, "work", added.id);
      app.windowLayout.setSidebarForm(from === "rail" ? "rail" : "tree");
      await show(app, from === "closed sheet" ? 540 : 1400);
      const { pane, key } = await agentIn(app, tabId);
      agents.report(key, { activity: "needsInput", inputKind: "permission" });
      shellBeside(app);
      leave(app);
      await expect.poll(() => page.getByRole("tree").elements().length > 0).toBe(from === "tree");
      app.tree.collapseAll();
      const revealed: string[] = [];
      const off = app.tree.onReveal((id) => revealed.push(id));
      await page.getByRole("button", { name: "1 needs attention", exact: true }).click();
      const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
      const row = dialog.getByRole("button", { name: /Claude Code.*Ops on dev/ });
      await expect.element(row).toBeVisible();
      expect(document.activeElement).toBe(row.element());
      await userEvent.keyboard("{Enter}");
      await expect.element(dialog).not.toBeInTheDocument();
      await allRunning(app, 2);
      await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
      const tab = app.workspace.activeTab!;
      expect(tab.id).toBe(tabId);
      expect(tab.project).toBe(added.id);
      expect(app.tabs.tabPlace(tab).host).toBe(host.id);
      expect(app.tree.isOpen(hostKey(host.id))).toBe(true);
      expect(app.tree.isOpen(projectKey(added.id))).toBe(true);
      expect(revealed).toEqual([tab.id]);
      await expect
        .poll(() => document.querySelector(`[role="treeitem"][data-key="t:${tab.id}"]`))
        .toBeVisible();
      // Start covers an already active destination, so selecting the tab again cannot dismiss it.
      expect(app.commands.run("app.startScreen")).toEqual({ status: "ran" });
      await expect.element(page.getByRole("tree")).not.toBeInTheDocument();
      await page.getByRole("button", { name: "1 needs attention", exact: true }).click();
      await expect.element(row).toHaveFocus();
      await userEvent.keyboard("{Enter}");
      await expect.element(dialog).not.toBeInTheDocument();
      expect(app.workspace.activeTab?.id).toBe(tab.id);
      await expect
        .poll(() => document.querySelector(`[role="treeitem"][data-key="t:${tab.id}"]`))
        .toBeVisible();
      off();
    },
  );
});

describe("opening an Agents row", () => {
  it("labels an agent with its project, also in the palette, and shows it there", async () => {
    const links = new DrivenLinks();
    const { app, host, projects } = await setup({ links });
    projects.setFolder({ host: host.id, path: "/srv/ops" });
    const { added } = await app.projects.add({ host: host.id, path: "/srv/ops", name: "Ops" });
    links.emit(connectedLink());
    const { tabId } = openWork(app, host.id, "work", added.id);
    await show(app);
    await agentIn(app, tabId);
    leave(app);
    const row = rowButton(/^work.*Ops on dev/);
    await expect.element(row).toBeVisible();
    app.setPaletteOpen(true);
    const search = page.getByRole("combobox");
    await search.fill("claude code");
    await expect.element(page.getByRole("option", { name: /work.*Ops on dev/i })).toBeVisible();
    await search.fill("Ops");
    // The agent and its tab.
    await expect
      .poll(() => page.getByRole("option", { name: /work.*Ops on dev/i }).elements())
      .toHaveLength(2);
    app.setPaletteOpen(false);
    await row.click();
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
    expect(app.workspace.activeTab?.project).toBe(added.id);
  });

  it("opens the notified session through the window lifecycle event", async () => {
    const { app, key, lifecycle, tabId } = await hostRow();
    leave(app);
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
  });

  describe("while the pane of a reloaded page attaches", () => {
    const key: AgentKeyView = { hostId: null, runtimeId: "kept", instance: "i" };

    const AGENT = "a".repeat(32);
    const SHELL = "b".repeat(32);

    async function worker(headless = false) {
      const write = vi.fn<TerminalSession["write"]>(async () => {});
      const close = vi.fn<TerminalSession["close"]>(async () => {});
      const end = vi.fn<NonNullable<SessionClient["end"]>>(async () => {});
      let events!: SessionEvents;
      const attach = vi.fn<NonNullable<SessionClient["attach"]>>(async (id, next) => {
        events = next;
        const size = { cols: 80, rows: 24 };
        events.onGrid?.(size);
        events.onScreenSnapshot?.(size, "", [], 0);
        return { ...session(id), write, close };
      });
      const open = vi.fn<SessionClient["open"]>((...args) => fakeSessions.open(...args));
      const made = await setup({ sessions: { open, attach, end } });
      const { app, agents } = made;
      agents.restore(key, "claude-code");
      const call = {
        session: AGENT,
        openedBy: null,
        headless,
        state: "working" as const,
        firstLine: headless ? "Check results" : null,
        branch: "task/check",
        startedMs: 1,
        stoppedMs: null,
        hasHeld: false,
        error: null,
      };
      agents.report(key, { call, activity: "working" });
      await show(app);
      const row = rowButton(headless ? /^Check results/u : /^Claude Code/u);
      await expect.element(row).toBeVisible();
      open.mockClear();
      return { ...made, row, call, attach, open, close, end, write, events: () => events };
    }

    it.each([true, false])(
      "closes only the idle worker through its row menu, headless %s",
      async (headless) => {
        const { app, agents, call, attach, end } = await worker(headless);
        agents.report(key, { call: { ...call, state: "idle" }, activity: "idle" });
        const name = headless ? "Check results" : "Claude Code";
        await page.getByRole("button", { name: "Actions for " + name }).click();
        const menu = page.getByRole("menu");
        await waitFor(() => expect(menu.getByText("Close", { exact: true }).query()).toBeTruthy());
        await menu.getByText("Close", { exact: true }).click();
        const dialog = page.getByRole("dialog", { name: `Close ${name}?` });
        await expect
          .element(
            dialog.getByText(
              headless
                ? "This is a headless worker. Closing it ends the worker."
                : "This is an agent in a local terminal. Closing it ends its process.",
            ),
          )
          .toBeVisible();
        expect(end).not.toHaveBeenCalled();
        await dialog.getByRole("button", { name: "End worker" }).click();
        expect(end.mock.calls).toEqual([[AGENT]]);
        expect(attach).not.toHaveBeenCalled();
        expect(app.agentSessions?.backendRows()).toHaveLength(1);
      },
    );

    it("keeps unclaimed worker output out of workspace restore", async () => {
      fakeAgents.restore(key, "claude-code");
      fakeAgents.report(key, {
        call: {
          session: AGENT,
          openedBy: null,
          headless: true,
          state: "idle",
          firstLine: "Check results",
          branch: null,
          startedMs: 1,
          stoppedMs: 2,
          hasHeld: false,
          error: null,
        },
      });
      const attach = vi.fn<NonNullable<SessionClient["attach"]>>(async (id) => session(id));
      const end = vi.fn<NonNullable<SessionClient["end"]>>(async () => {});
      const live: LiveSessionView = {
        id: AGENT,
        kind: "local",
        hostId: null,
        outlives: false,
        runsAgent: true,
        agent: { key, cli: "claude-code", project: null, conversation: null },
        end: null,
        seen: false,
      };
      const { app } = await setup({
        sessions: {
          open: (...args) => fakeSessions.open(...args),
          attach,
          end,
          list: async () => [live],
        },
      });
      expect(attach).not.toHaveBeenCalled();
      expect(app.agentActivity.agentPane(key)).toBeUndefined();
      expect(end).not.toHaveBeenCalled();
    });

    it("counts a hidden worker with a holder once and reports held messages on quit", async () => {
      const { app, agents, call, row } = await worker();
      agents.report(key, { call: { ...call, hasHeld: true } });
      app.tabs.sessionClient.list = async () => [
        {
          id: AGENT,
          kind: "local",
          hostId: null,
          outlives: true,
          runsAgent: true,
          agent: { key, cli: "claude-code", project: null, conversation: null },
          end: null,
          seen: false,
        },
      ];
      await row.click();
      await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
      app.windowLifecycle.openQuitDialog();
      const quit = page.getByRole("dialog", { name: "Quit tauminus?" });
      await waitFor(() =>
        expect(
          quit.getByText("Agents cannot message each other until you open tauminus again.").query(),
        ).toBeTruthy(),
      );
      await expect.element(quit.getByText("1 message not delivered yet")).toBeVisible();
      expect(app.windowLifecycle.quitImpact().kept.map((item) => item.session)).toEqual([AGENT]);
      expect(app.windowLifecycle.quitImpact().workers).toBe(0);
    });

    it("distinguishes idle worker output from a running follow-up when quitting", async () => {
      const { app, agents, call, row, events } = await worker(true);
      await row.click();
      events().onExit(0);
      agents.report(key, { call: { ...call, state: "idle", stoppedMs: 2 } });
      await page.getByRole("dialog").getByRole("button", { name: "Open in tab" }).click();
      const old = app.workspace.activeTab!;
      const stopped = app.windowLifecycle.quitImpact();
      expect(stopped.headless).toBe(0);
      expect(stopped.localTabs).toBe(1);
      agents.report(key, { call: { ...call, session: SHELL } });
      expect(app.windowLifecycle.quitImpact().headless).toBe(1);
      expect(app.windowLifecycle.quitImpact().localTabs).toBe(1);
      await row.click();
      await expect.element(page.getByRole("dialog", { name: "Check results" })).toBeVisible();
      expect(app.workspace.tab(old.id)).toBeDefined();
    });

    it("toggles worker tabs without moving the selected pane, draft or focus", async () => {
      const { app, agents, row, attach, close, end, open, call } = await worker();
      const settings = fakeSettings();
      const selected = app.workspace.activeTab;
      expect(app.settings.workerTabs).toBe(false);
      const draft = document.createElement("input");
      document.body.append(draft);
      onTestFinished(() => draft.remove());
      draft.value = "draft";
      draft.focus();
      app.settings.take(await settings.set("agents.workerTabs", true));
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
      const other = agents.openPlain({ ...startRequest, cli: "codex" });
      agents.report(other, { call: { ...call, headless: true, session: SHELL } });
      expect(app.workspace.getSnapshot().tabs).toHaveLength(2);
      expect(app.workspace.activeTab?.id).toBe(selected?.id);
      expect(draft).toHaveFocus();
      expect(draft.value).toBe("draft");
      await row.click();
      expect(app.workspace.activeTab?.kind).toBe("agent");
      app.settings.take(await settings.set("agents.workerTabs", false));
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeUndefined());
      await row.click();
      await expect.element(page.getByRole("dialog", { name: "Claude Code" })).toBeVisible();
      expect(attach.mock.calls.map(([id]) => id)).toEqual([AGENT]);
      expect(close).not.toHaveBeenCalled();
      expect(end).not.toHaveBeenCalled();
      expect(open).not.toHaveBeenCalled();
    });

    it("opens headless worker output after nonzero exit and follows the next session", async () => {
      const { app, agents, row, events, call, attach, open, close, end } = await worker(true);
      await row.click();
      const dialog = page.getByRole("dialog", { name: "Check results" });
      await expect.element(dialog.getByText("Read-only output")).toBeVisible();
      await waitFor(() => expect(dialog.getByText("No output yet.").query()).toBeTruthy());
      events().onOutput(new TextEncoder().encode("output"));
      events().onExit(2);
      agents.report(key, {
        call: { ...call, state: "idle" },
        activity: "idle",
        result: "completed",
        unseen: true,
      });
      await waitFor(() => expect(dialog.getByText("No output yet.").query()).toBeNull());
      await waitFor(() => expect(agents.seenCalls).toContainEqual(key));
      await dialog.getByRole("button", { name: "Open in tab" }).click();
      const tab = app.workspace.activeTab!;
      const controller = app.workspace.terminal(tab.focused)!;
      expect(controller.getStatus()).toMatchObject({ kind: "exited", code: 2 });
      expect(controller.inputLocked).toBe(true);
      expect(
        JSON.stringify(
          workspaceSpecOf(app.workspace.getSnapshot(), (id) => app.workspace.specOf(id)),
        ),
      ).not.toContain("Check results");
      expect(
        workspaceSpecOf(app.workspace.getSnapshot(), (id) => app.workspace.specOf(id)).tabs.some(
          (item) => item.id === tab.id,
        ),
      ).toBe(false);
      app.tabs.requestCloseTab(tab.id);
      expect(app.getState().closing).toBeUndefined();
      expect(app.workspace.tab(tab.id)).toBeUndefined();
      agents.report(key, { call: { ...call, session: SHELL }, activity: "working" });
      await row.click();
      await waitFor(() => expect(attach.mock.calls.map(([id]) => id)).toEqual([AGENT, SHELL]));
      await dialog.getByRole("button", { name: "Close", exact: true }).click();
      await expect.element(row).toHaveFocus();
      expect(open).not.toHaveBeenCalled();
      expect(close).not.toHaveBeenCalled();
      expect(end).not.toHaveBeenCalled();
    });

    it.each([true, false])(
      "shows loss of worker session without restarting, headless %s",
      async (headless) => {
        const { row, attach, open } = await worker(headless);
        attach.mockRejectedValueOnce(
          new SessionCommandError({ code: "not_found", message: "Gone" }),
        );
        await row.click();
        await waitFor(() =>
          expect(
            page
              .getByText(
                headless ? "Output is no longer available." : "This agent's terminal is closed.",
              )
              .query(),
          ).toBeTruthy(),
        );
        expect(open).not.toHaveBeenCalled();
      },
    );

    it("keeps shortcuts in the worker window away from the selected tab and closes from its header", async () => {
      const { app, row, close, end } = await worker();
      await row.click();
      const dialog = page.getByRole("dialog", { name: "Claude Code" });
      await expect.element(dialog).toBeVisible();
      const keys = vi.spyOn(app, "handleKey");
      await userEvent.keyboard("{Control>}{Shift>}v{/Shift}{/Control}");
      expect(keys.mock.calls.some(([event]) => event.key.toLowerCase() === "v")).toBe(false);
      await userEvent.keyboard("{F6}{Escape}");
      await expect.element(row).toHaveFocus();
      expect(dialog.query()).toBeNull();
      await row.click();
      await expect.element(dialog).toBeVisible();
      dialog
        .element()
        .parentElement!.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
      await expect.element(row).toHaveFocus();
      expect(close).not.toHaveBeenCalled();
      expect(end).not.toHaveBeenCalled();
    });

    it("closes one interactive worker in a split without ending its neighbor", async () => {
      const { app, row, close, end } = await worker();
      await row.click();
      await page.getByRole("button", { name: "Open in tab" }).click();
      const pane = app.workspace.activeTab!.focused;
      const neighbor = shellBeside(app);
      await page.getByRole("button", { name: /Actions for Claude Code/u }).click();
      await page.getByRole("menu").getByText("Close", { exact: true }).click();
      const dialog = page.getByRole("dialog");
      await expect
        .element(
          dialog.getByText(
            "Tauminus removes the worktree and branch task/check only if nothing changed.",
          ),
        )
        .toBeVisible();
      await dialog.getByRole("button", { name: "End process" }).click();
      expect(app.workspace.terminal(pane)).toBeUndefined();
      expect(app.workspace.terminal(neighbor)).toBeDefined();
      expect(close).toHaveBeenCalledOnce();
      expect(end).not.toHaveBeenCalled();
    });

    it.each([true, false])("routes the worker paste shortcut, headless %s", async (headless) => {
      const { app, row } = await worker(headless);
      const paste = vi.spyOn(app.terminalTools, "pasteClipboard").mockImplementation(() => {});
      await row.click();
      await expect.element(page.getByRole("dialog")).toBeVisible();
      await userEvent.keyboard("{Control>}{Shift>}v{/Shift}{/Control}");
      const target = app.workspace.getRetainedTerminals()[0]!.terminal;
      expect(paste.mock.calls).toEqual(headless ? [] : [[target]]);
    });

    it("shows a worker attach failure at the point of action without starting a process", async () => {
      const { row, attach, open } = await worker();
      attach.mockRejectedValueOnce(new Error("connection refused"));
      await row.click();
      await expect
        .element(page.getByText("Could not open Claude Code: connection refused"))
        .toBeVisible();
      expect(open).not.toHaveBeenCalled();
    });

    it("uses Back and the full viewport for a compact worker window", async () => {
      const { row, close, end } = await worker();
      await row.click();
      const dialog = page.getByRole("dialog", { name: "Claude Code" });
      await expect.element(dialog).toBeVisible();
      onTestFinished(async () => {
        await page.viewport(1280, 900);
      });
      await page.viewport(390, 700);
      const back = dialog.getByRole("button", { name: "Back", exact: true });
      await waitFor(() => expect(back.query()).toBeTruthy());
      await Promise.all(
        dialog
          .element()
          .getAnimations()
          .map((animation) => animation.finished),
      );
      expect(dialog.element().getBoundingClientRect().width).toBe(window.innerWidth);
      expect(dialog.element().getBoundingClientRect().height).toBe(window.innerHeight);
      await back.click();
      expect(close).not.toHaveBeenCalled();
      expect(end).not.toHaveBeenCalled();
    });

    it("opens the existing worker in one window, sends Escape and moves focus with F6", async () => {
      const { app, row, attach, open, close, end, write, lifecycle } = await worker();
      const before = app.workspace.activeTab;
      await row.click();
      const dialog = page.getByRole("dialog", { name: "Claude Code" });
      await expect.element(dialog).toBeVisible();
      await expect.element(dialog.getByText(/task\/check/u)).toBeVisible();
      await waitFor(() => expect(document.activeElement?.tagName).toBe("TEXTAREA"));
      await userEvent.keyboard("{Escape}");
      await waitFor(() => expect(write).toHaveBeenCalledWith("\u001b"));
      await userEvent.keyboard("{F6}");
      const move = dialog.getByRole("button", { name: "Open in tab" });
      await expect.element(move).toHaveFocus();
      await userEvent.keyboard("{F6}");
      await waitFor(() => expect(document.activeElement?.tagName).toBe("TEXTAREA"));
      await userEvent.keyboard("{Control>}{Shift>}w{/Shift}{/Control}");
      await expect.element(row).toHaveFocus();
      expect(dialog.query()).toBeNull();
      expect(app.workspace.activeTab).toBe(before);
      lifecycle.openAgentNotice(key);
      await expect.element(dialog).toBeVisible();
      await move.click();
      await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
      expect(dialog.query()).toBeNull();
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)?.keptSession).toBe(AGENT);
      expect(attach.mock.calls.map(([id]) => id)).toEqual([AGENT]);
      expect(open).not.toHaveBeenCalled();
      expect(close).not.toHaveBeenCalled();
      expect(end).not.toHaveBeenCalled();
    });

    /** What was typed in the agent's terminal since `recordAgent`. */
    const written: string[] = [];
    beforeEach(() => void written.splice(0));
    // The fake session shows no screen, so the keys never get as far as it.
    const recordAgent = (app: Workbench) => {
      const { pane } = app.agentActivity.agentPane(key)!;
      app.workspace.terminal(pane)!.terminal.onData((data) => written.push(data));
    };

    const session = (id = AGENT): TerminalSession => ({
      id,
      ...(id === AGENT ? { agentKey: key } : {}),
      write: () => Promise.resolve(),
      writeBytes: () => Promise.resolve(),
      resize: () => Promise.resolve(),
      acknowledge: () => Promise.resolve(),
      close: () => Promise.resolve(),
    });

    /**
     * The agent's tab, kept for `reason`, behind a shell's. Without a
     * `reason` only the shell's was kept, with its session.
     */
    async function kept(reason?: "plainAgent" | "notRestorable") {
      vi.spyOn(console, "warn").mockImplementation(() => {});
      fakeAgents.restore(key, "claude-code");
      const workspace = fakeWorkspace();
      const tab = { title: "", hostId: null, projectId: "home", folder: null };
      await workspace.save({
        tabs: [
          ...(reason
            ? [
                {
                  ...tab,
                  id: "agent",
                  kind: "agent" as const,
                  tree: {
                    kind: "pane" as const,
                    launch: {
                      kind: "unavailable" as const,
                      label: "work",
                      reason,
                      conversation: null,
                    },
                    session: AGENT,
                  },
                },
              ]
            : []),
          {
            ...tab,
            id: "shell",
            kind: "terminal",
            tree: {
              kind: "pane",
              launch: { kind: "local", folder: null },
              ...(reason ? {} : { session: SHELL }),
            },
          },
        ],
        activeTab: "shell",
        selections: [],
      });
      const answer: {
        resolve?: (session: TerminalSession) => void;
        reject?: (error: Error) => void;
      } = {};
      const attached = new Promise<TerminalSession>((resolve, reject) => {
        Object.assign(answer, { resolve, reject });
      });
      const live: LiveSessionView = {
        id: AGENT,
        kind: "local",
        hostId: null,
        outlives: true,
        runsAgent: true,
        agent: { key, cli: "claude-code", project: null, conversation: null },
        end: null,
        seen: false,
      };
      const list = vi.fn<() => Promise<LiveSessionView[]>>().mockResolvedValue([live]);
      const sessions: SessionClient = {
        open: (...args) => fakeSessions.open(...args),
        list,
        attach: (id) => (reason || id === SHELL ? attached : Promise.resolve(session())),
      };
      return { workspace, sessions, list, answer };
    }

    /**
     * Loads while the sessions cannot be listed, nor when the notice is
     * clicked, but can be the next time. `before` runs before the click.
     */
    async function reload(
      reason?: "plainAgent" | "notRestorable",
      before?: () => Promise<unknown>,
    ) {
      const { workspace, sessions, list, answer } = await kept(reason);
      for (let once = 0; once < 2; once += 1)
        list.mockRejectedValueOnce(new Error("Too many lists"));
      const { app, lifecycle } = await setup({ store: workspace, sessions });
      const tabId = app.workspace.getSnapshot().tabs[0]!.id;
      expect(app.workspace.activeTab?.id === tabId).toBe(reason === undefined);
      const toast = vi.spyOn(app, "toast");
      const showTab = vi.spyOn(app.tabs, "showTab");
      const shown = () => showTab.mock.calls.map(([id]) => id);
      await show(app);
      await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
      await before?.();
      lifecycle.openAgentNotice(key);
      await waitFor(() => expect(app.agentActivity.waitsForPane).toBe(true));
      expect(app.getState().notificationTarget).toEqual(key);
      expect(toast.mock.calls).toEqual([["Too many lists", { kind: "error" }]]);
      toast.mockClear();
      expect(shown()).toEqual([]);
      // A page that reloads now gets the click again.
      expect(lifecycle.doneClicks).toEqual([]);
      return { app, answer, lifecycle, tabId, toast, showTab, shown };
    }

    it.each(["plainAgent", "notRestorable"] as const)(
      "keeps the click, then shows the tab kept as %s once",
      async (reason) => {
        const { app, answer, lifecycle, tabId, toast, shown } = await reload(reason);
        answer.resolve?.(session());
        await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
        expect(app.getState().notificationTarget).toBeUndefined();
        await settle();
        expect(shown()).toEqual([tabId]);
        expect(toast).not.toHaveBeenCalled();
        expect(app.agentActivity.agentPane(key)?.tab.id).toBe(tabId);
        expect(lifecycle.doneClicks).toEqual([1]);
      },
    );

    it("keeps the click until a session without a tab got one", async () => {
      const { app, answer, tabId: shellTab, toast, shown } = await reload();
      answer.resolve?.(session(SHELL));
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      const tabId = app.agentActivity.agentPane(key)?.tab.id;
      expect(tabId).toBeDefined();
      expect(tabId).not.toBe(shellTab);
      expect(app.workspace.activeTab?.id).toBe(tabId);
      await settle();
      expect(shown()).toEqual([tabId]);
      expect(toast).not.toHaveBeenCalled();
    });

    it("drops the click when a session without a tab ended before it got one", async () => {
      const { app, lifecycle, toast, shown } = await reload();
      fakeAgents.remove(key);
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      expect(lifecycle.doneClicks).toEqual([1]);
      expect(toast.mock.calls).toEqual([["This agent session has ended"]]);
      expect(shown()).toEqual([]);
    });

    it("opens a later click at once and drops the one that waits", async () => {
      const { app, answer, lifecycle, toast, showTab, shown } = await reload("plainAgent");
      expect(
        app.tabs.openPlainAgent({ ...startRequest, hostId: null }, "ready", "This computer").ok,
      ).toBe(true);
      const readyTab = app.workspace.activeTab!.id;
      const { key: ready } = await agentIn(app, readyTab);
      leave(app);
      showTab.mockClear();
      lifecycle.openAgentNotice(ready);
      await waitFor(() => expect(app.workspace.activeTab?.id).toBe(readyTab));
      expect(app.getState().notificationTarget).toBeUndefined();
      // The one that waits is between two others here.
      for (const clicked of [ready, key, ready]) lifecycle.openAgentNotice(clicked);
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      answer.resolve?.(session());
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
      await settle();
      expect(app.workspace.activeTab?.id).toBe(readyTab);
      expect(new Set(shown())).toEqual(new Set([readyTab]));
      expect(toast).not.toHaveBeenCalled();
      expect(lifecycle.doneClicks).toEqual([1, 2, 3, 4, 5]);
    });

    /** Lets the agent's pane attach, which must not take the shell's place. */
    async function attachBehind(
      app: Workbench,
      answer: { resolve?: (s: TerminalSession) => void },
    ) {
      const front = app.workspace.activeTab?.id;
      answer.resolve?.(session());
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
      recordAgent(app);
      await settle();
      expect(app.workspace.activeTab?.id).toBe(front);
    }

    it("drops the click once the person types in another terminal", async () => {
      const { app, answer, lifecycle, shown } = await reload("plainAgent");
      const shell = app.workspace.terminal(app.workspace.activeTab!.focused)!.terminal;
      const typed: string[] = [];
      shell.onData((data) => typed.push(data));
      shell.focus();
      await userEvent.keyboard("echo ");
      expect(app.getState().notificationTarget).toBeUndefined();
      expect(lifecycle.doneClicks).toEqual([1]);
      await attachBehind(app, answer);
      await userEvent.keyboard("test{Enter}");
      expect(typed.join("")).toBe("echo test\r");
      expect(written).toEqual([]);
      expect(shown()).toEqual([]);
    });

    it.each([
      ["{Tab}", "More host actions"],
      ["{Shift>}{Tab}{/Shift}", "This computer"],
    ])("drops the click once %s from %s puts the keyboard in Search hosts", async (keys, from) => {
      const search = page.getByRole("searchbox", { name: "Search hosts" });
      const { app, answer, lifecycle, shown } = await reload("plainAgent", async () => {
        await page.getByRole("button", { name: "More host actions" }).click();
        await page.getByRole("menuitem", { name: "Search hosts" }).click();
        await expect.element(search).toHaveFocus();
      });
      const left =
        keys === "{Tab}"
          ? page.getByRole("button", { name: from })
          : page.getByRole("treeitem", { name: new RegExp(from) }).first();
      const element = left.element();
      if (!(element instanceof HTMLElement)) throw new Error("not an HTML element");
      element.focus();
      expect(app.getState().notificationTarget).toEqual(key);
      await userEvent.keyboard(keys);
      await expect.element(search).toHaveFocus();
      expect(app.getState().notificationTarget).toBeUndefined();
      expect(lifecycle.doneClicks).toEqual([1]);
      await attachBehind(app, answer);
      await userEvent.keyboard("dev");
      await expect.element(search).toHaveValue("dev");
      expect(written).toEqual([]);
      expect(shown()).toEqual([]);
    });

    it("drops the click once the person picks the tab in front", async () => {
      const { app, answer } = await reload("plainAgent");
      await page.getByRole("tab", { selected: true }).first().click();
      expect(app.getState().notificationTarget).toBeUndefined();
      await attachBehind(app, answer);
    });

    it("drops the click once the person picks the row of the tab in front", async () => {
      const { app, answer } = await reload("plainAgent");
      app.tree.setOpen(hostKey(null), true);
      app.tree.setOpen(projectKey("home"), true);
      const row = () =>
        document.querySelector(`[role="treeitem"][data-key="t:${app.workspace.activeTab!.id}"]`);
      await expect.poll(row).toBeVisible();
      expect(app.getState().notificationTarget).toEqual(key);
      await userEvent.click(row()!);
      expect(app.getState().notificationTarget).toBeUndefined();
      await attachBehind(app, answer);
    });

    it.each(["click on its row", "Enter on its row", "Enter on its tab", "a pane command"])(
      "leaves the keyboard to the tab in front when the list comes right after %s",
      async (pick) => {
        const { app, answer, lifecycle, showTab } = await reload("plainAgent");
        const front = app.workspace.activeTab!;
        app.tree.setOpen(hostKey(null), true);
        app.tree.setOpen(projectKey("home"), true);
        const selector = pick.endsWith("tab")
          ? `[role="tab"][data-tab-id="${front.id}"]`
          : `[role="treeitem"][data-key="t:${front.id}"]`;
        await expect.poll(() => document.querySelector(selector)).toBeVisible();
        const element = document.querySelector<HTMLElement>(selector)!;
        element.focus();
        const typed: string[] = [];
        app.workspace.terminal(front.focused)!.terminal.onData((data) => typed.push(data));
        showTab.mockClear();
        if (pick.startsWith("click")) element.click();
        else if (pick.startsWith("Enter"))
          element.dispatchEvent(
            new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }),
          );
        else app.commands.run("tab.moveLeft");
        // Before the frame in which the terminal gets the keyboard.
        expect(app.getState().notificationTarget).toBeUndefined();
        expect(lifecycle.doneClicks).toEqual([1]);
        await attachBehind(app, answer);
        // On a busy machine that frame can take a while.
        const shell = app.workspace.terminal(front.focused)!.terminal.element;
        await waitFor(() => expect(shell?.contains(document.activeElement)).toBe(true));
        await userEvent.keyboard("dev");
        expect(typed.join("")).toBe("dev");
        expect(written).toEqual([]);
      },
    );

    it.each(["a press", "a screen reader"])(
      "leaves the keyboard in Find when %s puts it there as the agent opens",
      async (by) => {
        const { app, answer, lifecycle, tabId } = await reload("plainAgent");
        answer.resolve?.(session());
        await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
        await settle();
        recordAgent(app);
        expect(app.commands.run("terminal.find").status).toBe("ran");
        const find = page.getByRole("textbox", { name: "Find", exact: true });
        await expect.element(find).toBeVisible();
        const field = find.element();
        if (!(field instanceof HTMLElement)) throw new Error("not an HTML element");
        app.workspace.terminal(app.workspace.activeTab!.focused)!.focus();
        const focusLater = app.focusActivePane.bind(app);
        const asked = vi.spyOn(app, "focusActivePane").mockImplementation((mayFocus) => {
          focusLater(mayFocus);
          // Before the next frame.
          queueMicrotask(() => {
            if (by === "a press")
              field.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
            field.focus();
          });
        });
        lifecycle.openAgentNotice(key);
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1, 2]));
        expect(asked).toHaveBeenCalled();
        await settle();
        await expect.element(find).toHaveFocus();
        await userEvent.keyboard("dev");
        await expect.element(find).toHaveValue("dev");
        expect(written).toEqual([]);
      },
    );

    it.each(["a click", "Enter"])(
      "shows the file again once a preview picked with %s closes",
      async (pick) => {
        const { workspace, sessions, answer } = await kept("plainAgent");
        answer.resolve?.(session());
        const { app } = await setup({ store: workspace, sessions });
        const editor = new EditorStore();
        await show(app, 1400, editor);
        const front = app.workspace.activeTab!.id;
        app.tabs.openPreview({ id: "home", host: null });
        const preview = app.workspace.activeTab!.id;
        app.tabs.showTab(front);
        await settle();
        const text = await openNotes(app, editor);
        const tab = document.querySelector<HTMLElement>(`[role="tab"][data-tab-id="${preview}"]`)!;
        if (pick === "a click") await userEvent.click(tab);
        else {
          tab.focus();
          await userEvent.keyboard("{Enter}");
        }
        expect(app.workspace.activeTab?.id).toBe(preview);
        await expect.element(text).not.toBeInTheDocument();
        app.workspace.closeTab(preview);
        await expect.element(text).toBeVisible();
        app.tabs.showTab(front);
        await expect.element(text).not.toBeInTheDocument();
      },
    );

    it("keeps the keyboard in Needs input opened while the click waits", async () => {
      const { app, answer, lifecycle, shown } = await reload("plainAgent");
      fakeAgents.report(key, { activity: "needsInput", inputKind: "question", changedMs: 100 });
      await page.getByRole("button", { name: /^1 needs? attention$/ }).click();
      const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
      await expect.element(flyout.getByRole("button").first()).toHaveFocus();
      await attachBehind(app, answer);
      await userEvent.keyboard("{ArrowDown}");
      expect(flyout.element().contains(document.activeElement)).toBe(true);
      expect(shown()).toEqual([]);
      expect(lifecycle.doneClicks).toEqual([1]);
      expect(written).toEqual([]);
    });

    it("keeps the keyboard in Needs input that opens as the agent does", async () => {
      const { app, answer, lifecycle, tabId } = await reload("plainAgent");
      answer.resolve?.(session());
      await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
      await settle();
      recordAgent(app);
      const opener = page.getByRole("button", { name: "Nothing needs attention" }).element();
      if (!(opener instanceof HTMLElement)) throw new Error("not an HTML element");
      opener.focus();
      opener.click();
      lifecycle.openAgentNotice(key);
      const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
      await expect.element(flyout).toBeVisible();
      await settle();
      expect(flyout.element().contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{ArrowDown}");
      expect(lifecycle.doneClicks).toEqual([1, 2]);
      expect(written).toEqual([]);
    });

    it("drops the click once a press that began before it picks the tab in front", async () => {
      const { app, answer, lifecycle } = await reload("plainAgent", async () => {
        selectedTab().dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
      });
      selectedTab().click();
      expect(app.getState().notificationTarget).toBeUndefined();
      expect(lifecycle.doneClicks).toEqual([1]);
      await attachBehind(app, answer);
    });

    it("drops the click once a screen reader moves the keyboard to Search hosts", async () => {
      const search = page.getByRole("searchbox", { name: "Search hosts" });
      const { app, answer, lifecycle } = await reload("plainAgent", async () => {
        await page.getByRole("button", { name: "More host actions" }).click();
        await page.getByRole("menuitem", { name: "Search hosts" }).click();
        await search.fill("dev");
      });
      const field = search.element();
      if (!(field instanceof HTMLElement)) throw new Error("not an HTML element");
      // The window gets the focus back, and with it the field that had it.
      field.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
      expect(app.getState().notificationTarget).toEqual(key);
      const row = document.querySelector<HTMLElement>('[role="treeitem"]')!;
      row.focus();
      expect(app.getState().notificationTarget).toEqual(key);
      field.focus();
      expect(app.getState().notificationTarget).toBeUndefined();
      expect(lifecycle.doneClicks).toEqual([1]);
      await attachBehind(app, answer);
      await expect.element(search).toHaveFocus();
    });

    it("keeps the click for the next page while the sessions cannot be listed", async () => {
      const { workspace, sessions, list, answer } = await kept();
      const listed = await list();
      list.mockRejectedValue(new Error("Too many lists"));
      const first = await setup({ store: workspace, sessions });
      const toast = vi.spyOn(first.app, "toast");
      const page1 = await show(first.app);
      const front = first.app.workspace.activeTab?.id;
      first.lifecycle.openAgentNotice(key);
      answer.resolve?.(session(SHELL));
      await waitFor(() => expect(toast).toHaveBeenCalledOnce());
      fakeAgents.report(key, { activity: "working" });
      await settle();
      expect(toast.mock.calls).toEqual([["Too many lists", { kind: "error" }]]);
      expect(first.app.workspace.activeTab?.id).toBe(front);
      expect(first.lifecycle.doneClicks).toEqual([]);
      await page1.unmount();
      shells.splice(shells.indexOf(first.app), 1);
      first.app.dispose();
      expect(first.lifecycle.doneClicks).toEqual([]);

      list.mockResolvedValue(listed);
      const next = await setup({ store: workspace, sessions });
      await show(next.app);
      next.lifecycle.openAgentNotice(key);
      await waitFor(() => expect(next.lifecycle.doneClicks).toEqual([1]));
      const pane = next.app.agentActivity.agentPane(key);
      expect(pane).toBeDefined();
      expect(next.app.workspace.activeTab?.id).toBe(pane?.tab.id);
    });

    it.each(["typed in it", "clicked its row under Hosts", "did nothing"])(
      "shows the right tab after Restore session when the person %s while it loads",
      async (did) => {
        const stays = did !== "did nothing";
        const typing = did === "typed in it";
        const { workspace, sessions, answer } = await kept("plainAgent");
        const { workspace: saved } = await workspace.load();
        await workspace.save({ ...saved, activeTab: "agent" });
        workspace.relaunch();
        const { app, lifecycle } = await setup({ store: workspace, sessions, restore: false });
        await show(app);
        const front = app.workspace.activeTab!;
        const typed: string[] = [];
        const shell = app.workspace.terminal(front.focused)!.terminal;
        shell.onData((data) => typed.push(data));
        await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
        lifecycle.openAgentNotice(key);
        const load = workspace.load.bind(workspace);
        let go!: () => void;
        const held = new Promise<void>((resolve) => (go = resolve));
        vi.spyOn(workspace, "load").mockImplementation(() => held.then(load));
        await page.getByRole("button", { name: "Restore session" }).click();
        if (typing) {
          await userEvent.click(document.querySelector(`[role="tab"][data-tab-id="${front.id}"]`)!);
        } else if (stays) {
          app.tree.setOpen(hostKey(null), true);
          app.tree.setOpen(projectKey("home"), true);
          const row = await vi.waitUntil(() =>
            document.querySelector(`[role="treeitem"][data-key="t:${front.id}"]`),
          );
          await userEvent.click(row);
        }
        if (stays)
          await waitFor(() => {
            if (!shell.element?.contains(document.activeElement))
              throw new Error("no keyboard yet");
          });
        if (typing) await userEvent.keyboard("echo ");
        go();
        await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
        answer.resolve?.(session());
        recordAgent(app);
        await settle();
        if (stays) await userEvent.keyboard("test{Enter}");
        const agent = app.agentActivity.agentPane(key)?.tab.id;
        expect(app.workspace.activeTab?.id).toBe(stays ? front.id : agent);
        expect(typed.join("")).toBe(`${typing ? "echo " : ""}${stays ? "test\r" : ""}`);
        expect(written).toEqual([]);
        expect(lifecycle.doneClicks).toEqual([1]);
      },
    );

    it.each(["as the agent opens", "with the click"])(
      "leaves the keyboard to a menu that opens %s",
      async (when) => {
        const { app, answer, lifecycle, tabId } = await reload("plainAgent");
        answer.resolve?.(session());
        await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
        await settle();
        recordAgent(app);
        const opener = page.getByRole("button", { name: "More host actions" }).element();
        if (!(opener instanceof HTMLElement)) throw new Error("not an HTML element");
        const press = () => {
          opener.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
          opener.focus();
          opener.click();
        };
        const focusLater = app.focusActivePane.bind(app);
        const asked = vi.spyOn(app, "focusActivePane").mockImplementation((mayFocus) => {
          focusLater(mayFocus);
          if (when === "as the agent opens") press();
        });
        if (when === "with the click") press();
        lifecycle.openAgentNotice(key);
        const menu = page.getByRole("menu");
        await expect.element(menu).toBeVisible();
        await settle();
        const items = menu.getByRole("menuitem");
        await expect.element(items.first()).toHaveFocus();
        await userEvent.keyboard("{ArrowDown}");
        await expect.element(items.nth(1)).toHaveFocus();
        await userEvent.keyboard("{ArrowUp}{Enter}");
        await expect.element(page.getByRole("searchbox", { name: "Search hosts" })).toHaveFocus();
        expect(lifecycle.doneClicks).toEqual([1, 2]);
        expect(asked.mock.calls.length > 0).toBe(when === "as the agent opens");
        await settle();
        expect(written).toEqual([]);
      },
    );

    it.each([
      "a notification",
      "a click on its row",
      "Enter on its row",
      "Open in its menu",
      "its row under Hosts",
      "Needs input",
    ])("shows the agent in place of the file open over its own tab from %s", async (from) => {
      const { workspace, sessions, answer } = await kept("plainAgent");
      answer.resolve?.(session());
      const { app, lifecycle } = await setup({ store: workspace, sessions });
      const editor = new EditorStore();
      await show(app, 1400, editor);
      lifecycle.openAgentNotice(key);
      await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      const tab = app.workspace.activeTab?.id;
      expect(app.agentActivity.agentPane(key)?.tab.id).toBe(tab);
      recordAgent(app);
      await openNotes(app, editor);
      const row = region()
        .getByRole("button", { name: /Claude Code,/ })
        .first();
      if (from === "a notification") lifecycle.openAgentNotice(key);
      else if (from === "a click on its row") await row.click();
      else if (from === "Enter on its row") {
        const element = row.element();
        if (!(element instanceof HTMLElement)) throw new Error("not an HTML element");
        element.focus();
        await userEvent.keyboard("{Enter}");
      } else if (from === "Open in its menu") {
        await region()
          .getByRole("button", { name: /actions/i })
          .first()
          .click();
        await page.getByRole("menuitem", { name: "Open", exact: true }).click();
      } else if (from === "Needs input") {
        fakeAgents.report(key, { activity: "needsInput", inputKind: "question", changedMs: 100 });
        await page.getByRole("button", { name: /^1 needs? attention$/ }).click();
        await page
          .getByRole("dialog", { name: "Needs input", exact: true })
          .getByRole("button", { name: /Claude Code/ })
          .first()
          .click();
      } else {
        app.tree.setOpen(hostKey(null), true);
        app.tree.setOpen(projectKey("home"), true);
        const item = await vi.waitFor(() => {
          const found = document.querySelector(`[role="treeitem"][data-key="t:${tab}"]`);
          if (!found) throw new Error("the row is not there yet");
          return found;
        });
        await userEvent.click(item);
      }
      await waitFor(() =>
        expect(app.activeController()?.terminal.element?.contains(document.activeElement)).toBe(
          true,
        ),
      );
      await userEvent.keyboard("dev");
      expect(written.join("")).toBe("dev");
      expect(app.workspace.activeTab?.id).toBe(tab);
      expect(editor.getSnapshot().docs.get("home")).toMatchObject({ dirty: false });
    });

    it("drops the click once a press opens the palette, which has a field", async () => {
      const { app, answer } = await reload("plainAgent");
      await page.getByRole("button", { name: /Search commands/ }).click();
      await expect.element(page.getByRole("combobox")).toHaveFocus();
      expect(app.getState().notificationTarget).toBeUndefined();
      await attachBehind(app, answer);
      await expect.element(page.getByRole("combobox")).toHaveFocus();
    });

    it("drops the click once the person presses anywhere, not for a tab that opens by itself", async () => {
      const { app, answer } = await reload("plainAgent");
      app.workspace.newTab(HOME_TERMINAL);
      expect(app.getState().notificationTarget).toEqual(key);
      await userEvent.click(document.querySelector("header")!, { position: { x: 2, y: 2 } });
      expect(app.getState().notificationTarget).toBeUndefined();
      await attachBehind(app, answer);
    });

    it.each(["{ArrowDown}{Enter}", "{Escape}"])(
      "leaves the keyboard to a menu opened while the click waits, then takes %s",
      async (keys) => {
        const { app, answer, lifecycle, shown } = await reload("plainAgent");
        await region()
          .getByRole("button", { name: /actions/i })
          .first()
          .click();
        const menu = page.getByRole("menu");
        await expect.element(menu).toBeVisible();
        await attachBehind(app, answer);
        expect(lifecycle.doneClicks).toEqual([1]);
        expect(menu.element().contains(document.activeElement)).toBe(true);
        await userEvent.keyboard(keys);
        await settle();
        expect(shown()).toEqual([]);
        expect(written).toEqual([]);
      },
    );

    it("forgets the click once the person types instead of restoring", async () => {
      const { workspace, sessions } = await kept("plainAgent");
      workspace.relaunch();
      const { app, lifecycle } = await setup({ store: workspace, sessions, restore: false });
      await show(app);
      lifecycle.openAgentNotice(key);
      await expect.element(page.getByRole("button", { name: "Restore session" })).toBeVisible();
      app.workspace.terminal(app.workspace.activeTab!.focused)!.terminal.focus();
      await userEvent.keyboard("ls");
      expect(lifecycle.doneClicks).toEqual([1]);
    });

    it("forgets the click once the person dismisses the offer, but not a later one", async () => {
      const { workspace, sessions } = await kept("plainAgent");
      workspace.relaunch();
      const { app, lifecycle } = await setup({ store: workspace, sessions, restore: false });
      await show(app);
      const offer = page.getByRole("button", { name: "Restore session" });
      const dismiss = page.getByRole("button", { name: "Dismiss" });
      lifecycle.openAgentNotice(key);
      await expect.element(offer).toBeVisible();
      expect(lifecycle.doneClicks).toEqual([]);
      await dismiss.last().click();
      expect(lifecycle.doneClicks).toEqual([1]);
      await expect.element(offer).not.toBeInTheDocument();
      lifecycle.openAgentNotice(key);
      await expect.element(offer).toBeVisible();
      lifecycle.openAgentNotice(key);
      await expect.poll(() => offer.elements().length).toBe(2);
      expect(lifecycle.doneClicks).toEqual([1, 2]);
      await dismiss.nth(dismiss.elements().length - 2).click();
      await expect.poll(() => offer.elements().length).toBe(1);
      expect(lifecycle.doneClicks).toEqual([1, 2]);
      await dismiss.last().click();
      expect(lifecycle.doneClicks).toEqual([1, 2, 3]);
    });

    it("drops the click once the person opens Hosts on a phone", async () => {
      const { app, answer, lifecycle } = await reload("plainAgent");
      try {
        await page.viewport(390, 844);
        const nav = page.getByRole("navigation", { name: "Workspace views" });
        const hosts = nav.getByRole("button", { name: "Hosts" });
        await hosts.click();
        expect(app.getState().notificationTarget).toBeUndefined();
        expect(lifecycle.doneClicks).toEqual([1]);
        await attachBehind(app, answer);
        await expect.element(hosts).toHaveAttribute("aria-current", "page");
      } finally {
        await page.viewport(1200, 760);
      }
    });

    /** A relaunch whose saved workspace shows `front`, its next read held until `go`. */
    async function heldRestore(front: "agent" | "shell" = "agent") {
      const { workspace, sessions, list, answer } = await kept("plainAgent");
      const { workspace: saved } = await workspace.load();
      await workspace.save({ ...saved, activeTab: front });
      workspace.relaunch();
      const made = await setup({ store: workspace, sessions, restore: false });
      const load = workspace.load.bind(workspace);
      let go!: () => void;
      const held = new Promise<void>((resolve) => (go = resolve));
      vi.spyOn(workspace, "load").mockImplementation(() => held.then(load));
      const loaded = () =>
        waitFor(() => expect(made.app.agentSessions?.getSnapshot().loaded).toBe(true));
      return { ...made, workspace, sessions, list, answer, go, loaded };
    }

    it.each([
      ["Search hosts", "the notice"],
      ["Find", "the notice"],
      ["More host actions", "the notice"],
      ["Needs input", "the notice"],
      ["Search hosts", "Start"],
      ["Find", "Start"],
    ] as const)(
      "leaves the keyboard in %s, gone to while Restore session of %s loads",
      async (where, from) => {
        const { app, lifecycle, answer, go, loaded } = await heldRestore();
        await show(app);
        await loaded();
        await searchHostsShown();
        const { focused } = app.workspace.activeTab!;
        app.workspace.terminal(focused)!.focus();
        await focusIn(focused);
        if (where === "Find") {
          app.commands.run("terminal.find");
          const open = page.getByRole("textbox", { name: "Find" });
          await vi.waitUntil(() => open.query()?.contains(document.activeElement));
          app.workspace.terminal(focused)!.focus();
          await focusIn(focused);
        }
        if (from === "the notice") {
          lifecycle.openAgentNotice(key);
          await restoreButton().click();
        } else void app.savedWorkspaces.restoreSession();
        const field = where === "Search hosts" || where === "Find";
        let there: Element | null;
        if (field) {
          // A screen reader moves it with no key or press.
          const input =
            where === "Find" ? page.getByRole("textbox", { name: "Find" }) : searchHosts();
          there = input.element();
          if (there instanceof HTMLElement) there.focus();
        } else {
          if (where === "Needs input")
            fakeAgents.report(key, { activity: "needsInput", inputKind: "question", changedMs: 1 });
          const name = where === "Needs input" ? "1 needs attention" : where;
          await page.getByRole("button", { name, exact: true }).click();
          await vi.waitUntil(() =>
            document.activeElement?.closest('[role="menu"], dialog, [role="dialog"]'),
          );
          there = document.activeElement;
        }
        go();
        await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
        answer.resolve?.(session());
        recordAgent(app);
        await settle();
        await settle();
        expect(document.activeElement).toBe(there);
        await userEvent.keyboard(field ? "dev" : "{ArrowDown}");
        const value = there instanceof HTMLInputElement ? there.value : "";
        expect(value).toBe(field ? "dev" : "");
        expect(written).toEqual([]);
        expect(lifecycle.doneClicks).toEqual(from === "the notice" ? [1] : []);
      },
    );

    it("ends the click at once when the person picks a tab while Restore session loads", async () => {
      const { app, lifecycle, go, loaded } = await heldRestore();
      await show(app);
      await loaded();
      lifecycle.openAgentNotice(key);
      await restoreButton().click();
      expect(lifecycle.doneClicks).toEqual([]);
      const { id } = app.workspace.activeTab!;
      await userEvent.click(document.querySelector(`[role="tab"][data-tab-id="${id}"]`)!);
      // A page that reloads now does not offer it again.
      expect(lifecycle.doneClicks).toEqual([1]);
      go();
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
      await settle();
      expect(app.workspace.activeTab?.id).toBe(id);
    });

    it("offers Restore session once in StrictMode", async () => {
      const { app, lifecycle } = await heldRestore();
      lifecycle.openAgentNotice(key);
      await render(
        <StrictMode>
          <div style={{ width: 1400, height: 700 }}>
            <Root shell={app} />
          </div>
        </StrictMode>,
      );
      await expect.element(restoreButton().first()).toBeVisible();
      await settle();
      expect(restoreButton().elements()).toHaveLength(1);
      expect(lifecycle.doneClicks).toEqual([]);
    });

    it.each([
      ["the workspace is read", "{Enter}"],
      ["the workspace is read", " "],
      ["the pane attaches", "{Enter}"],
      ["the pane attaches", " "],
    ])(
      "keeps the click for a page that reloads while %s, with Restore session pressed by the key %j",
      async (when, press) => {
        const { app, lifecycle, workspace, sessions, list, answer, go, loaded } =
          await heldRestore();
        const listed = await list();
        list.mockRejectedValue(new Error("Too many lists"));
        lifecycle.openAgentNotice(key);
        const page1 = await show(app);
        await loaded();
        await expect.element(restoreButton()).toBeVisible();
        const all = Array.from(document.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(onScreen);
        all[all.findIndex((one) => one === restoreButton().element()) - 1]!.focus();
        await userEvent.keyboard("{Tab}");
        await expect.element(restoreButton()).toHaveFocus();
        await userEvent.keyboard(press);
        await settle();
        const reading = when === "the workspace is read";
        if (!reading) {
          go();
          await vi.waitUntil(() => app.workspace.getSnapshot().tabs.length > 1);
          await vi.waitUntil(() => workspace.saves > 1);
        }
        expect(lifecycle.doneClicks).toEqual([]);
        await page1.unmount();
        shells.splice(shells.indexOf(app), 1);
        app.dispose();
        expect(lifecycle.doneClicks).toEqual([]);

        go();
        list.mockResolvedValue(listed);
        const next = await setup({ store: workspace, sessions, restore: false });
        next.lifecycle.openAgentNotice(key);
        await show(next.app);
        if (reading) {
          await restoreButton().click();
          await vi.waitUntil(() => next.app.agentActivity.agentPane(key) !== undefined);
        }
        answer.resolve?.(session());
        await waitFor(() => {
          const pane = next.app.agentActivity.agentPane(key);
          expect(pane).toBeDefined();
          expect(next.app.workspace.activeTab?.id).toBe(pane?.tab.id);
        });
        await settle();
        expect(next.lifecycle.doneClicks).toEqual([1]);
      },
    );

    /** The page after a reload gets the click, shows the agent and is done with it once. */
    async function opensOnNextPage(
      workspace: ReturnType<typeof fakeWorkspace>,
      sessions: SessionClient,
      attach: () => void,
    ) {
      const next = await setup({ store: workspace, sessions, restore: false });
      expect(next.app.workspace.activeTab?.id).not.toBe(
        next.app.agentActivity.agentPane(key)?.tab.id,
      );
      next.lifecycle.openAgentNotice(key);
      await show(next.app);
      await waitFor(() => {
        const pane = next.app.agentActivity.agentPane(key);
        expect(pane).toBeDefined();
        expect(next.app.workspace.activeTab?.id).toBe(pane?.tab.id);
      });
      await settle();
      expect(next.lifecycle.doneClicks).toEqual([]);
      attach();
      await waitFor(() => expect(next.lifecycle.doneClicks).toEqual([1]));
      await settle();
      expect(next.lifecycle.doneClicks).toEqual([1]);
    }

    it.each(["attaches", "is saved in front"])(
      "keeps the click for a page that reloads before the agent it shows %s",
      async (until) => {
        const { workspace, sessions, answer } = await kept("plainAgent");
        const save = holdFirstAnswer(workspace);
        const first = await setup({ store: workspace, sessions });
        first.lifecycle.openAgentNotice(key);
        const page1 = await show(first.app);
        await waitFor(() => {
          const pane = first.app.agentActivity.agentPane(key);
          expect(pane).toBeDefined();
          expect(first.app.workspace.activeTab?.id).toBe(pane?.tab.id);
        });
        if (until === "is saved in front") {
          answer.resolve?.(session());
          const { focused } = first.app.workspace.activeTab!;
          await vi.waitUntil(
            () => first.app.workspace.terminal(focused)?.getStatus().kind === "running",
          );
        }
        await settle();
        expect(first.lifecycle.doneClicks).toEqual([]);
        await leavePage(first, page1);
        save.mockRestore();

        let attached = false;
        const attach = sessions.attach!.bind(sessions);
        const again = new Promise<TerminalSession>((resolve) => {
          answer.resolve = (one) => {
            attached = true;
            resolve(one);
          };
        });
        sessions.attach = (id, ...rest) => (id === AGENT ? again : attach(id, ...rest));
        await opensOnNextPage(workspace, sessions, () => answer.resolve?.(session()));
        expect(attached).toBe(true);
      },
    );

    /**
     * A shell in front of the running agent, in a window that cannot save the agent in front: the
     * saves are rejected, or a third tab cannot be read. The agent's notice is clicked, and it
     * attached.
     */
    async function attachedUnsaved(why: string, when = "before the page appears", width?: number) {
      const { workspace, sessions, answer } = await kept("plainAgent");
      const refused = { on: why === "the saves are rejected" };
      if (!refused.on) {
        const { workspace: saved } = await workspace.load();
        const broken: SavedTabSpec = { ...saved.tabs[1]!, id: "broken" };
        Object.assign(broken, { tree: { kind: "split", children: [] } });
        await workspace.save({ ...saved, tabs: [...saved.tabs, broken] });
      }
      const ends: { agent?: (code: number) => void } = {};
      const old = sessions.attach!.bind(sessions);
      sessions.attach = (id, events, ...rest) => {
        if (id === AGENT) ends.agent = (code) => events.onExit(code);
        return old(id, events, ...rest);
      };
      const save = workspace.save.bind(workspace);
      const asked = vi
        .spyOn(workspace, "save")
        .mockImplementation((spec) =>
          refused.on && spec.activeTab !== "shell"
            ? Promise.reject(new Error("disk full"))
            : save(spec),
        );
      const made = await setup({ store: workspace, sessions });
      const { app, lifecycle } = made;
      if (when === "before the page appears") lifecycle.openAgentNotice(key);
      const shownPage = await show(app, width);
      if (when !== "before the page appears") {
        await settle();
        lifecycle.openAgentNotice(key);
      }
      const inFront = () => {
        const pane = app.agentActivity.agentPane(key);
        return pane !== undefined && app.workspace.activeTab?.id === pane.tab.id;
      };
      await vi.waitUntil(inFront);
      answer.resolve?.(session());
      const { focused } = app.workspace.activeTab!;
      const terminal = app.workspace.terminal(focused)!;
      await vi.waitUntil(() => terminal.getStatus().kind === "running");
      await settle();
      expect(inFront()).toBe(true);
      expect(workspace.saved?.activeTab).toBe("shell");
      expect(lifecycle.doneClicks).toEqual([]);
      const opened = { shownPage, terminal, focused, ends };
      return { ...made, workspace, sessions, asked, refused, ...opened };
    }

    /** The next page can save again: it opens the agent and is done with the click once. */
    async function recovers(workspace: ReturnType<typeof fakeWorkspace>, sessions: SessionClient) {
      let attach!: (one: TerminalSession) => void;
      const held = new Promise<TerminalSession>((resolve) => (attach = resolve));
      const old = sessions.attach!.bind(sessions);
      sessions.attach = (id, ...rest) => (id === AGENT ? held : old(id, ...rest));
      await opensOnNextPage(workspace, sessions, () => attach(session()));
      expect(workspace.saved?.activeTab).toBe("agent");
    }

    it.each(["before the page appears", "while the agent attaches"])(
      "keeps the click for the next page when the saves are rejected, clicked %s",
      async (when) => {
        const first = await attachedUnsaved("the saves are rejected", when);
        expect(first.asked).toHaveBeenCalled();
        await leavePage(first, first.shownPage);
        first.asked.mockRestore();
        await recovers(first.workspace, first.sessions);
      },
    );

    it.each(["before the page appears", "while the agent attaches"])(
      "keeps the click for each next page while another tab cannot be read, clicked %s",
      async (when) => {
        const first = await attachedUnsaved("another tab cannot be read", when);
        const { workspace, sessions } = first;
        await leavePage(first, first.shownPage);

        const second = await setup({ store: workspace, sessions });
        second.lifecycle.openAgentNotice(key);
        const page2 = await show(second.app);
        await waitFor(() =>
          expect(second.app.workspace.activeTab?.id).toBe(
            second.app.agentActivity.agentPane(key)?.tab.id,
          ),
        );
        await settle();
        expect(second.lifecycle.doneClicks).toEqual([]);
        await leavePage(second, page2);
        expect(first.asked).not.toHaveBeenCalled();
        const saved = workspace.saved!;
        expect(saved.tabs[2]).toMatchObject({
          id: "broken",
          tree: { kind: "split", children: [] },
        });

        await workspace.save({ ...saved, tabs: saved.tabs.slice(0, 2) });
        await recovers(workspace, sessions);
      },
    );

    it("ends the click on the same page once a later save succeeds", async () => {
      const { app, lifecycle, workspace, refused, focused } =
        await attachedUnsaved("the saves are rejected");
      refused.on = false;
      app.workspace.renamePane(focused, "work");
      await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      expect(workspace.saved?.activeTab).toBe("agent");
    });

    it.each(["the saves are rejected", "another tab cannot be read"])(
      "keeps the click while the person types in its agent, and ends it for another tab, when %s",
      async (why) => {
        const { app, lifecycle, terminal, focused } = await attachedUnsaved(why);
        terminal.focus();
        await focusIn(focused);
        await userEvent.click(document.querySelector(`[data-pane-id="${focused}"]`)!);
        await userEvent.keyboard("dev");
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        const shell = app.workspace.getSnapshot().tabs[1]!.id;
        await userEvent.click(document.querySelector(`[role="tab"][data-tab-id="${shell}"]`)!);
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        expect(app.workspace.activeTab?.id).toBe(shell);
      },
    );

    /** As {@link attachedUnsaved}, on a phone. */
    async function attachedUnsavedOnPhone(why: string) {
      await page.viewport(490, 844);
      onTestFinished(() => page.viewport(1200, 760));
      const made = await attachedUnsaved(why, undefined, 490);
      const command = page.getByRole("textbox", { name: "Command" });
      await expect.element(command).toBeEnabled();
      // The notice that the save failed is over the input for a while, longer under the pointer.
      await page.getByRole("button", { name: "New tab" }).hover();
      await vi.waitUntil(() => document.querySelector(".tm-toast") === null, { timeout: 9000 });
      return { ...made, command };
    }

    it.each(
      ["the saves are rejected", "another tab cannot be read"].flatMap((why) =>
        ["Send", "a terminal key", "the expanded input"].map((how) => [why, how] as const),
      ),
    )(
      "keeps the click while the person uses Command of its agent on a phone, when %s, with %s",
      async (why, how) => {
        const first = await attachedUnsavedOnPhone(why);
        const { lifecycle, command, workspace, sessions, app, focused } = first;
        await command.click();
        await userEvent.keyboard("dev");
        await expect.element(command).toHaveValue("dev");
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        if (how === "a terminal key")
          await page.getByRole("toolbar", { name: "Terminal keys" }).getByText("Tab").click();
        if (how === "the expanded input") {
          await page.getByRole("button", { name: "Expand input" }).click();
          await settle();
          await userEvent.keyboard("x");
        }
        const send = how === "the expanded input" ? "Send to terminal" : "Send";
        await page.getByRole("button", { name: send, exact: true }).click();
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        expect(app.workspace.activeTab?.focused).toBe(focused);

        await leavePage(first, first.shownPage);
        first.asked.mockRestore();
        const saved = workspace.saved!;
        await workspace.save({ ...saved, tabs: saved.tabs.slice(0, 2) });
        await recovers(workspace, sessions);
      },
    );

    it.each(["Find", "Hosts", "New tab"])(
      "ends the click when the person goes from Command of its agent on a phone to %s",
      async (where) => {
        const { app, lifecycle, command } = await attachedUnsavedOnPhone(
          "another tab cannot be read",
        );
        await command.click();
        await userEvent.keyboard("dev");
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        if (where === "Find") app.commands.run("terminal.find");
        else await page.getByRole("button", { name: where, exact: true }).click();
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      },
    );

    it.each(["closed", "open already"])(
      "shows Find with the keyboard from the expanded Command on a phone, with Find %s before",
      async (before) => {
        const { app, lifecycle, command, terminal } = await attachedUnsavedOnPhone(
          "another tab cannot be read",
        );
        const shell = app.workspace.getSnapshot().tabs.find((tab) => tab.id === "shell")!;
        const terminals = [terminal, app.workspace.terminal(shell.focused)!];
        const sent: string[][] = terminals.map(() => []);
        const pasted = terminals.map((one, index) => {
          const data = one.terminal.onData((text) => sent[index]!.push(text));
          onTestFinished(() => data.dispose());
          return vi.spyOn(one, "inputToPane");
        });
        if (before === "open already") terminal.find.open();
        const find = page.getByRole("textbox", { name: "Find", exact: true });
        await settle();
        expect(lifecycle.doneClicks).toEqual(before === "closed" ? [] : [1]);
        await command.click();
        await userEvent.keyboard("dev");
        await page.getByRole("button", { name: "Expand input" }).click();
        await settle();

        await userEvent.keyboard("{Control>}{Shift>}F{/Shift}{/Control}q");

        await expect.element(find).toBeVisible();
        await expect.element(find).toHaveFocus();
        await expect.element(find).toHaveValue("q");
        await expect.element(command).toHaveValue("dev");
        await settle();
        expect(sent).toEqual([[], []]);
        for (const paste of pasted) expect(paste).not.toHaveBeenCalled();
        // A bar that was open took the keyboard then, which ended the click.
        expect(lifecycle.doneClicks).toEqual([1]);

        // The input can be expanded again while Find is open.
        await page.getByRole("button", { name: "Expand input" }).click();
        const expanded = page.getByPlaceholder("Message the agent");
        await expect.element(expanded).toHaveFocus();
        await expect.element(expanded).toHaveValue("dev");
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
        expect(sent).toEqual([[], []]);
        for (const paste of pasted) expect(paste).not.toHaveBeenCalled();
      },
    );

    it.each(["Search hosts", "More host actions", "Start", "its tab closed"])(
      "ends the click that waits for a save for %s",
      async (newer) => {
        const { app, lifecycle, terminal, focused } = await attachedUnsaved(
          "another tab cannot be read",
        );
        await searchHostsShown();
        expect(lifecycle.doneClicks).toEqual([1]);
        lifecycle.openAgentNotice(key);
        await settle();
        terminal.focus();
        await focusIn(focused);
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
        if (newer === "Start") app.savedWorkspaces.openStart();
        else if (newer === "its tab closed") app.workspace.closeTab(app.workspace.activeTab!.id);
        else await goTo(newer);
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1, 2]));
      },
    );

    it.each([
      ["the saves are rejected", "before the page appears"],
      ["the saves are rejected", "while the agent attaches"],
      ["another tab cannot be read", "before the page appears"],
      ["another tab cannot be read", "while the agent attaches"],
    ])(
      "ends the click once the person used its agent and went to Find, when %s, clicked %s",
      async (why, when) => {
        const first = await attachedUnsaved(why, when);
        const { app, lifecycle, workspace, sessions, terminal, focused } = first;
        const typed: string[] = [];
        terminal.terminal.onData((data) => typed.push(data));
        await userEvent.click(terminal.terminal.element!);
        await focusIn(focused);
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        await userEvent.keyboard("{Control>}{Shift>}f{/Shift}{/Control}");
        const find = page.getByRole("textbox", { name: "Find" });
        await userEvent.click(find);
        await userEvent.keyboard("dev");
        await expect.element(find).toHaveValue("dev");
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        expect(typed).toEqual([]);
        expect(app.workspace.activeTab?.focused).toBe(focused);
        await leavePage(first, first.shownPage);

        first.asked.mockRestore();
        const next = await setup({ store: workspace, sessions });
        await show(next.app);
        await settle();
        expect(next.app.workspace.activeTab?.id).toBe("shell");
        const agent = next.app.agentActivity.agentPane(key);
        expect(agent?.tab.id).toBe("agent");
        expect(next.app.workspace.terminal(agent!.pane)?.getStatus().kind).toBe("running");
        expect(next.lifecycle.doneClicks).toEqual([]);
      },
    );

    it.each(["Find", "the command palette", "a button of the pane", "Hosts by a key"])(
      "ends the click that waits for a save when the person goes from its agent to %s",
      async (where) => {
        const { app, lifecycle, terminal, focused } = await attachedUnsaved(
          "another tab cannot be read",
        );
        terminal.focus();
        await focusIn(focused);
        await userEvent.keyboard("d");
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        if (where === "Find") app.commands.run("terminal.find");
        else if (where === "the command palette") app.commands.run("palette.open");
        else if (where === "a button of the pane") {
          const pane = document.querySelector(`[data-pane-id="${focused}"]`)!;
          const button = Object.assign(document.createElement("button"), { textContent: "Extra" });
          pane.append(button);
          onTestFinished(() => button.remove());
          await userEvent.click(button);
        } else document.querySelector<HTMLElement>('[role="treeitem"][tabindex="0"]')!.focus();
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      },
    );

    it.each(["at once", "after a scroll"])(
      "keeps the click when the person, with the keyboard nowhere, presses its agent %s",
      async (how) => {
        const { app, lifecycle, terminal, focused } = await attachedUnsaved(
          "another tab cannot be read",
        );
        const { activeElement } = document;
        if (activeElement instanceof HTMLElement) activeElement.blur();
        expect(document.activeElement).toBe(document.body);
        const { element } = terminal.terminal;
        if (how === "after a scroll")
          element!.dispatchEvent(new WheelEvent("wheel", { deltaY: 10, bubbles: true }));
        await settle();
        const typed: string[] = [];
        terminal.terminal.onData((data) => typed.push(data));
        expect(lifecycle.doneClicks).toEqual([]);
        await userEvent.click(element!);
        await focusIn(focused);
        await userEvent.keyboard("dev");
        await settle();
        expect(typed.join("")).toBe("dev");
        expect(app.workspace.activeTab?.focused).toBe(focused);
        expect(lifecycle.doneClicks).toEqual([]);
      },
    );

    it.each([
      ["More host actions", "is there"],
      ["Needs input", "is there"],
      ["Search hosts", "is there"],
      ["More host actions", "expired"],
    ])(
      "ends the click once the person goes to %s while the offer of Restore session %s",
      async (where, offer) => {
        const { app, lifecycle, answer, go, loaded } = await heldRestore();
        await show(app);
        await loaded();
        await searchHostsShown();
        const { focused } = app.workspace.activeTab!;
        app.workspace.terminal(focused)!.focus();
        await focusIn(focused);
        lifecycle.openAgentNotice(key);
        await expect.element(restoreButton()).toBeVisible();
        const there = offer === "is there" ? 1 : 0;
        await vi.waitUntil(() => restoreButton().elements().length === there, { timeout: 9000 });
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        await goTo(where);
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        // The offer still works, for no click.
        await settle();
        expect(restoreButton().elements()).toHaveLength(there);
        go();
        await userEvent.keyboard("{Escape}");
        if (there === 1) await restoreButton().click();
        answer.resolve?.(session());
        const opened = () =>
          app.workspace.activeTab?.id === app.agentActivity.agentPane(key)?.tab.id;
        await vi.waitUntil(() => there === 0 || opened());
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
      },
      20_000,
    );

    it("keeps the click while Tab passes Search hosts on the way to Restore session", async () => {
      const { app, lifecycle, answer, go, loaded } = await heldRestore();
      await show(app);
      await loaded();
      await searchHostsShown();
      const { focused } = app.workspace.activeTab!;
      app.workspace.terminal(focused)!.focus();
      await focusIn(focused);
      lifecycle.openAgentNotice(key);
      await expect.element(restoreButton()).toBeVisible();
      await tabTo(searchHosts().element());
      await settle();
      expect(lifecycle.doneClicks).toEqual([]);
      // A press on what the offer says is no press elsewhere.
      await userEvent.click(
        restoreButton().element().closest(".tm-toast")!.querySelector(".tm-toast-text")!,
      );
      await tabTo(restoreButton().element());
      await userEvent.keyboard("{Enter}");
      go();
      await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
      await settle();
      expect(lifecycle.doneClicks).toEqual([]);
      answer.resolve?.(session());
      await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      expect(app.workspace.activeTab?.id).toBe(app.agentActivity.agentPane(key)?.tab.id);
    });

    it("ends the click that waits for a save once its agent ended", async () => {
      const { lifecycle, terminal, ends } = await attachedUnsaved("another tab cannot be read");
      ends.agent?.(1);
      await vi.waitUntil(() => terminal.getStatus().kind === "exited");
      await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
    });

    it.each(["{Enter}", " ", "the mouse"])(
      "keeps the click for a page that reloads while the agent of Restore session, accepted with %j, attaches",
      async (press) => {
        const { app, lifecycle, workspace, sessions, answer, go, loaded } =
          await heldRestore("shell");
        const save = holdFirstAnswer(workspace);
        lifecycle.openAgentNotice(key);
        const page1 = await show(app);
        await loaded();
        if (press === "the mouse") await restoreButton().click();
        else {
          const button = restoreButton().element();
          if (button instanceof HTMLElement) button.focus();
          await userEvent.keyboard(press);
        }
        go();
        await waitFor(() => {
          const pane = app.agentActivity.agentPane(key);
          expect(pane).toBeDefined();
          expect(app.workspace.activeTab?.id).toBe(pane?.tab.id);
        });
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        await leavePage({ app, lifecycle }, page1);
        save.mockRestore();
        await opensOnNextPage(workspace, sessions, () => answer.resolve?.(session()));
      },
    );

    it.each(["another tab", "a key", "Search hosts", "More host actions"])(
      "ends the click at once for %s while the agent in front attaches",
      async (newer) => {
        const { workspace, sessions } = await kept("plainAgent");
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        await show(app);
        await searchHostsShown();
        const shell = app.workspace.activeTab!.id;
        lifecycle.openAgentNotice(key);
        await waitFor(() => expect(app.workspace.activeTab?.id).not.toBe(shell));
        // Search hosts still has the keyboard until then, and going to it would be no move.
        await focusIn(app.workspace.activeTab!.focused);
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        if (newer === "another tab")
          await userEvent.click(document.querySelector(`[role="tab"][data-tab-id="${shell}"]`)!);
        else if (newer === "a key") await userEvent.keyboard("d");
        else await goTo(newer);
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      },
    );

    it.each(["nowhere", "Search hosts", "More host actions", "Needs input"])(
      "tells the app at once that the click is over when the person goes to %s while it is looked up",
      async (where) => {
        const { workspace, sessions, list } = await kept();
        list.mockRejectedValueOnce(new Error("Too many lists"));
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        await show(app);
        await searchHostsShown();
        const { focused } = app.workspace.activeTab!;
        app.workspace.terminal(focused)!.focus();
        await focusIn(focused);
        await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
        const calls = list.mock.calls.length;
        list.mockImplementation(() => new Promise(() => {}));
        lifecycle.openAgentNotice(key);
        await waitFor(() => expect(list.mock.calls.length).toBeGreaterThan(calls));
        await goTo(where);
        await settle();
        expect(lifecycle.doneClicks).toEqual(where === "nowhere" ? [] : [1]);
      },
    );

    it.each(["nowhere", "Search hosts", "Find", "More host actions", "Needs input"])(
      "tells the app at once that the click is over when the person goes to %s while Restore session loads",
      async (where) => {
        const { app, lifecycle, loaded } = await heldRestore();
        await show(app);
        await loaded();
        await searchHostsShown();
        const { focused } = app.workspace.activeTab!;
        app.workspace.terminal(focused)!.focus();
        await focusIn(focused);
        if (where === "Find") {
          app.commands.run("terminal.find");
          const find = page.getByRole("textbox", { name: "Find" });
          await vi.waitUntil(() => find.query()?.contains(document.activeElement));
          app.workspace.terminal(focused)!.focus();
          await focusIn(focused);
        }
        lifecycle.openAgentNotice(key);
        await restoreButton().click();
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        await goTo(where);
        await settle();
        expect(lifecycle.doneClicks).toEqual(where === "nowhere" ? [] : [1]);
      },
    );

    it.each([
      ["a project with no tab", "the mouse"],
      ["a project with no tab", "Enter"],
      ["Start", "the mouse"],
    ])(
      "leaves the keyboard in %s, picked with %s while Restore session loads",
      async (place, by) => {
        const { app, projects, lifecycle, answer, go, loaded } = await heldRestore();
        await show(app);
        await loaded();
        projects.setFolder({ host: null, path: "/srv/bare" });
        const { added } = await app.projects.add({ host: null, path: "/srv/bare", name: "Bare" });
        app.tree.setOpen(hostKey(null), true);
        lifecycle.openAgentNotice(key);
        await restoreButton().click();
        const typed: string[] = [];
        app.workspace
          .terminal(app.workspace.activeTab!.focused)!
          .terminal.onData((data) => typed.push(data));
        if (place === "Start") {
          app.savedWorkspaces.openStart();
          await vi.waitUntil(() => document.activeElement?.closest("[data-pane-id]") === null);
        } else {
          const row = await vi.waitUntil(() =>
            document.querySelector<HTMLElement>(
              `[role="treeitem"][data-key="${projectKey(added.id)}"]`,
            ),
          );
          if (by === "Enter") {
            row.focus();
            await userEvent.keyboard("{Enter}");
          } else await userEvent.click(row);
          await vi.waitUntil(() => app.getState().pickedProject === added.id);
        }
        const there = document.activeElement;
        go();
        await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
        answer.resolve?.(session());
        recordAgent(app);
        await settle();
        await settle();
        expect(document.activeElement).toBe(there);
        expect(app.start.getSnapshot().open).toBe(place === "Start");
        expect(app.getState().pickedProject).toBe(place === "Start" ? undefined : added.id);
        expect(app.workspace.activeTab === undefined).toBe(place !== "Start");
        await userEvent.keyboard("{ArrowDown}{Enter}");
        await settle();
        expect(written).toEqual([]);
        expect(typed).toEqual([]);
        expect(lifecycle.doneClicks).toEqual([1]);
      },
    );

    it.each(["{Enter}", " "])(
      "keeps the newer of two clicks when the older offer is dismissed with the key %j",
      async (press) => {
        const { app, lifecycle, loaded } = await heldRestore();
        await show(app);
        await loaded();
        lifecycle.openAgentNotice(key);
        await expect.element(restoreButton()).toBeVisible();
        lifecycle.openAgentNotice(key);
        await expect.poll(() => restoreButton().elements().length).toBe(2);
        expect(lifecycle.doneClicks).toEqual([1]);
        const dismiss = page.getByRole("button", { name: "Dismiss" });
        const offers = () =>
          dismiss
            .elements()
            .filter((one) => one.closest(".tm-toast")?.textContent?.includes("Restore"));
        const dismissBy = async (one: Element) => {
          if (one instanceof HTMLElement) one.focus();
          await userEvent.keyboard(press);
        };
        await dismissBy(offers()[0]!);
        await expect.poll(() => restoreButton().elements().length).toBe(1);
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
        await dismissBy(offers()[0]!);
        await expect.element(restoreButton()).not.toBeInTheDocument();
        expect(lifecycle.doneClicks).toEqual([1, 2]);
      },
    );

    it.each([
      "the older offer is",
      "both offers are",
      "both offers, the second as the agent attaches, are",
    ])("keeps the newer of two clicks when %s accepted", async (accepted) => {
      const { app, lifecycle, answer, go, loaded } = await heldRestore();
      await show(app);
      await loaded();
      lifecycle.openAgentNotice(key);
      await expect.element(restoreButton()).toBeVisible();
      lifecycle.openAgentNotice(key);
      await expect.poll(() => restoreButton().elements().length).toBe(2);
      await restoreButton().first().click();
      await expect.poll(() => restoreButton().elements().length).toBe(1);
      if (accepted === "both offers are") await restoreButton().click();
      await settle();
      expect(lifecycle.doneClicks).toEqual([1]);
      go();
      await waitFor(() => {
        const pane = app.agentActivity.agentPane(key);
        expect(pane).toBeDefined();
        expect(app.workspace.activeTab?.id).toBe(pane?.tab.id);
      });
      await settle();
      if (accepted.includes("second")) await restoreButton().click();
      await settle();
      expect(lifecycle.doneClicks).toEqual([1]);
      answer.resolve?.(session());
      await waitFor(() => expect(lifecycle.doneClicks).toEqual([1, 2]));
    });

    it.each(["a tab", "no tab"])(
      "keeps the click until the agent, with %s at first, attached in StrictMode",
      async (what) => {
        const { workspace, sessions, list } = await kept(
          what === "no tab" ? undefined : "plainAgent",
        );
        if (what === "no tab") list.mockRejectedValueOnce(new Error("Too many lists"));
        let attach!: (one: TerminalSession) => void;
        const held = new Promise<TerminalSession>((resolve) => (attach = resolve));
        const old = sessions.attach!.bind(sessions);
        sessions.attach = (id, ...rest) => (id === AGENT ? held : old(id, ...rest));
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        expect(app.agentActivity.agentPane(key) === undefined).toBe(what === "no tab");
        lifecycle.openAgentNotice(key);
        await render(
          <StrictMode>
            <div style={{ width: 1400, height: 700 }}>
              <Root shell={app} />
            </div>
          </StrictMode>,
        );
        await waitFor(() => expect(app.agentActivity.agentPane(key)).toBeDefined());
        await waitFor(() =>
          expect(app.workspace.activeTab?.id).toBe(app.agentActivity.agentPane(key)?.tab.id),
        );
        await settle();
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        attach(session());
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
      },
    );

    it("keeps the click on a phone until the agent it shows over Hosts attached", async () => {
      const { workspace, sessions, answer } = await kept("plainAgent");
      try {
        await page.viewport(390, 844);
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        await show(app, 390);
        const nav = page.getByRole("navigation", { name: "Workspace views" });
        await nav.getByRole("button", { name: "Hosts" }).click();
        lifecycle.openAgentNotice(key);
        await waitFor(() =>
          expect(app.workspace.activeTab?.id).toBe(app.agentActivity.agentPane(key)?.tab.id),
        );
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        answer.resolve?.(session());
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        expect(app.agentActivity.phoneTerminalVisible).toBe(true);
      } finally {
        await page.viewport(1200, 760);
      }
    });

    it("ends the click once the person opens Hosts on a phone while the agent attaches", async () => {
      const { workspace, sessions } = await kept("plainAgent");
      try {
        await page.viewport(390, 844);
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        await show(app, 390);
        const nav = page.getByRole("navigation", { name: "Workspace views" });
        lifecycle.openAgentNotice(key);
        await waitFor(() =>
          expect(app.workspace.activeTab?.id).toBe(app.agentActivity.agentPane(key)?.tab.id),
        );
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        await nav.getByRole("button", { name: "Hosts" }).click();
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
      } finally {
        await page.viewport(1200, 760);
      }
    });

    it.each(["the agent", "a project with no tab picked meanwhile"])(
      "shows %s once Restore session opened the sessions it could not list before",
      async (front) => {
        const idle = front === "the agent";
        const { workspace, sessions, list } = await kept("plainAgent");
        const listed = await list();
        workspace.relaunch();
        list.mockRejectedValue(new Error("Too many lists"));
        const { app, projects, lifecycle } = await setup({
          store: workspace,
          sessions,
          restore: false,
        });
        await show(app);
        await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
        projects.setFolder({ host: null, path: "/srv/bare" });
        const { added } = await app.projects.add({ host: null, path: "/srv/bare", name: "Bare" });
        const load = workspace.load.bind(workspace);
        let go!: () => void;
        const held = new Promise<void>((resolve) => (go = resolve));
        vi.spyOn(workspace, "load").mockImplementation(() => held.then(load));
        lifecycle.openAgentNotice(key);
        await restoreButton().click();
        if (!idle) app.tabs.selectProject(added);
        list.mockResolvedValue([
          ...listed,
          { ...listed[0]!, id: "c".repeat(32), kind: "local", runsAgent: false, agent: null },
        ]);
        go();
        await waitFor(() => expect(app.workspace.getSnapshot().tabs.length).toBeGreaterThan(2));
        await settle();
        await settle();
        const agent = app.agentActivity.agentPane(key)?.tab.id;
        expect(agent).toBeDefined();
        expect(app.workspace.activeTab?.id).toBe(idle ? agent : undefined);
        expect(app.getState().pickedProject).toBe(idle ? undefined : added.id);
        expect(lifecycle.doneClicks).toEqual(idle ? [] : [1]);
      },
    );

    it.each(["Search hosts", "More host actions", "Needs input"])(
      "ends the click when its last lookup fails after the person went to %s",
      async (where) => {
        const { workspace, sessions, list } = await kept();
        list.mockRejectedValueOnce(new Error("Too many lists"));
        const { app, lifecycle } = await setup({ store: workspace, sessions });
        await show(app);
        await searchHostsShown();
        const { focused } = app.workspace.activeTab!;
        app.workspace.terminal(focused)!.focus();
        await focusIn(focused);
        await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
        let fail!: () => void;
        const calls = list.mock.calls.length;
        list.mockImplementation(
          () =>
            new Promise((_resolve, reject) => {
              fail = () => reject(new Error("Too many lists"));
            }),
        );
        lifecycle.openAgentNotice(key);
        await waitFor(() => expect(list.mock.calls.length).toBeGreaterThan(calls));
        if (where === "Search hosts") {
          const field = searchHosts().element();
          if (field instanceof HTMLElement) field.focus();
        } else {
          const name = where === "Needs input" ? "Nothing needs attention" : where;
          await page.getByRole("button", { name, exact: true }).click();
        }
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        fail();
        await settle();
        expect(lifecycle.doneClicks).toEqual([1]);
        expect(app.agentActivity.waitsForPane).toBe(false);
      },
    );

    it.each([true, false])(
      "offers Restore session for an agent held since launch, listed: %s",
      async (listed) => {
        const { workspace, sessions, list, answer } = await kept("plainAgent");
        workspace.relaunch();
        if (!listed) list.mockRejectedValue(new Error("Too many lists"));
        const open = vi.spyOn(sessions, "open");
        const { app, lifecycle } = await setup({ store: workspace, sessions, restore: false });
        await show(app);
        await waitFor(() => expect(app.agentSessions?.getSnapshot().loaded).toBe(true));
        const opened = open.mock.calls.length;
        lifecycle.openAgentNotice(key);
        await expect
          .element(
            page.getByText(
              `This agent's terminal ${listed ? "is" : "may be"} in the last workspace.`,
            ),
          )
          .toBeVisible();
        // A page that reloads before the agent is shown gets the click again.
        expect(lifecycle.doneClicks).toEqual([]);
        await page.getByRole("button", { name: "Restore session" }).click();
        await waitFor(() => expect(app.workspace.getSnapshot().tabs.length).toBeGreaterThan(1));
        await settle();
        expect(lifecycle.doneClicks).toEqual([]);
        answer.resolve?.(session());
        await waitFor(() => {
          const pane = app.agentActivity.agentPane(key);
          expect(pane).toBeDefined();
          expect(app.workspace.activeTab?.id).toBe(pane?.tab.id);
        });
        expect(app.getState().notificationTarget).toBeUndefined();
        await waitFor(() => expect(lifecycle.doneClicks).toEqual([1]));
        // Only the shell of the last workspace started.
        expect(open.mock.calls.length - opened).toBeLessThanOrEqual(1);
        expect(open.mock.calls.some(([spec]) => spec.kind === "plain-agent")).toBe(false);
      },
    );

    it("opens the agent once after a reload during Restore session, and not after the next", async () => {
      const { workspace, sessions, list, answer } = await kept("plainAgent");
      workspace.relaunch();
      const listed = await list();
      list.mockRejectedValue(new Error("Too many lists"));
      const first = await setup({ store: workspace, sessions, restore: false });
      const page1 = await show(first.app);
      await waitFor(() => expect(first.app.agentSessions?.getSnapshot().loaded).toBe(true));
      first.lifecycle.openAgentNotice(key);
      await page.getByRole("button", { name: "Restore session" }).click();
      await waitFor(() => expect(first.app.workspace.getSnapshot().tabs.length).toBeGreaterThan(1));
      await waitFor(() => expect(workspace.saves).toBeGreaterThan(1));
      // The page reloads while the pane attaches, so the app sends the click again.
      expect(first.lifecycle.doneClicks).toEqual([]);
      await page1.unmount();
      shells.splice(shells.indexOf(first.app), 1);
      first.app.dispose();
      expect(first.lifecycle.doneClicks).toEqual([]);

      list.mockResolvedValue(listed);
      const next = await setup({ store: workspace, sessions, restore: false });
      const shown = vi.spyOn(next.app.tabs, "showTab");
      await show(next.app);
      next.lifecycle.openAgentNotice(key);
      answer.resolve?.(session());
      await waitFor(() => {
        const pane = next.app.agentActivity.agentPane(key);
        expect(pane).toBeDefined();
        expect(next.app.workspace.activeTab?.id).toBe(pane?.tab.id);
      });
      await settle();
      expect(shown).toHaveBeenCalledTimes(1);
      // Done with, so the page after this one does not get it.
      expect(next.lifecycle.doneClicks).toEqual([1]);
    });

    it("drops the click of a session that ended meanwhile", async () => {
      const { app, answer, toast, shown } = await reload("plainAgent");
      fakeAgents.remove(key);
      answer.reject?.(new SessionCommandError({ code: "not_found", message: "no session" }));
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      expect(toast.mock.calls).toEqual([["This agent session has ended"]]);
      expect(shown()).toEqual([]);
    });

    it("keeps the click and says nothing more when the pane could not attach", async () => {
      const { app, answer, lifecycle, toast, shown } = await reload("plainAgent");
      answer.reject?.(new SessionCommandError({ code: "unavailable", message: "It may run." }));
      await settle();
      await settle();
      expect(toast).not.toHaveBeenCalled();
      expect(app.getState().notificationTarget).toEqual(key);
      expect(lifecycle.doneClicks).toEqual([]);
      expect(shown()).toEqual([]);
    });
  });

  it("opens the newer of two notified sessions", async () => {
    const { app, host, key: first, lifecycle } = await hostRow();
    const { tabId } = openWork(app, host.id, "review");
    const { key: second } = await agentIn(app, tabId);
    leave(app);
    lifecycle.openAgentNotice(first);
    lifecycle.openAgentNotice(second);
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
    await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
    expect(app.workspace.activeTab?.id).toBe(tabId);
  });

  it("reports the selected pane in order and waits for window focus to mark a result seen", async () => {
    const { app, agents, key } = await hostRow();
    leave(app);
    await settle();
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const noticePane = vi
      .fn<(key: AgentKeyView | null, session?: string) => Promise<void>>()
      .mockResolvedValue(undefined)
      .mockReturnValueOnce(pending);
    Object.assign(agents, { noticePane });
    const focused = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    try {
      await rowButton(/^work/).click();
      await waitFor(() => expect(noticePane.mock.calls).toEqual([[key]]));
      agents.report(key, { activity: "idle", result: "completed", unseen: true });
      expect(agents.seenCalls).toEqual([]);
      focused.mockReturnValue(true);
      window.dispatchEvent(new Event("focus"));
      await waitFor(() => expect(agents.seenCalls).toEqual([key]));
      app.workspace.newTab(HOME_TERMINAL);
      await settle();
      expect(noticePane.mock.calls).toEqual([[key]]);
      release();
      // The new tab's pane runs no agent: its session is told instead.
      const shell = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.sessionId;
      await waitFor(() => expect(noticePane.mock.calls.at(-1)).toEqual([null, shell()]));
      expect(noticePane.mock.calls[0]).toEqual([key]);
      expect(noticePane.mock.calls.slice(1).every(([agent]) => agent === null)).toBe(true);
    } finally {
      release();
      focused.mockRestore();
      Reflect.deleteProperty(agents, "noticePane");
    }
  });

  it("focuses a row's pane and leaves the tree's open state unchanged", async () => {
    const { app, agents, key, tabId, pane } = await hostRow();
    agents.report(key, { activity: "working" });
    const saved = workspaceSpecOf(
      app.workspace.getSnapshot(),
      (id) => app.workspace.terminal(id)?.spec,
    );
    await expect(fakeWorkspace().save(saved)).resolves.toBeUndefined();
    // Another tab becomes the active one.
    leave(app);
    await settle();
    const treeBefore = app.tree.getSnapshot();
    const tabsBefore = app.workspace.getSnapshot().tabs.length;
    // Click the row: it shows its own tab again and starts nothing.
    await rowButton(/^work/).click();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(tabId);
    expect(app.workspace.activeTab?.focused).toBe(pane);
    expect(app.workspace.getSnapshot().tabs.length).toBe(tabsBefore);
    expect(agents.starts).toHaveLength(1);
    expect(app.tree.getSnapshot()).toEqual(treeBefore);
  });

  it("focuses the agent's own pane when a sibling pane of its tab had the focus", async () => {
    const { app, tabId, pane } = await hostRow();
    // The person works in the shell beside the agent, then in another tab.
    expect(shellBeside(app)).not.toBe(pane);
    leave(app);
    await settle();
    const treeBefore = app.tree.getSnapshot();
    await rowButton(/^work/).click();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
    expect(app.workspace.activeTab?.id).toBe(tabId);
    // The keyboard reaches the agent: its terminal holds the document focus.
    const view = document.querySelector(`[data-pane-id="${pane}"]`);
    await waitFor(() => expect(view?.contains(document.activeElement)).toBe(true));
    expect(app.tree.getSnapshot()).toEqual(treeBefore);
  });

  it("focuses the agent's pane while its tab is already the one shown", async () => {
    const { app, pane } = await hostRow();
    shellBeside(app);
    expect(app.workspace.activeTab?.focused).not.toBe(pane);
    app.workspace.renamePane(pane, "Release review");
    const renamed = rowButton(/^Release review\./u);
    await expect.element(renamed.getByText("Release review", { exact: true })).toBeVisible();
    await renamed.click();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
  });

  it("focuses the agent's pane from the Open item of the row menu", async () => {
    const { app, pane } = await hostRow();
    shellBeside(app);
    leave(app);
    await settle();
    await region()
      .getByRole("button", { name: /^Actions for/ })
      .click();
    await page.getByRole("menuitem", { name: "Open" }).click();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
  });

  it("runs in an agent tab whose strip shows the agent's status", async () => {
    const { app, agents, key, tabId } = await hostRow();
    agents.report(key, { activity: "working" });
    expect(app.workspace.activeTab).toMatchObject({ id: tabId, kind: "agent" });
    await waitFor(() => expect(tabMark(tabId)?.textContent).toBe("Working"));
  });

  it("shows one tab on a double click and starts nothing", async () => {
    const { app, agents, tabId } = await hostRow();
    leave(app);
    const button = rowButton(/^work/);
    const treeBefore = app.tree.getSnapshot();
    const tabsBefore = app.workspace.getSnapshot().tabs.length;
    await button.click();
    await button.click();
    expect(app.workspace.activeTab?.id).toBe(tabId);
    expect(agents.starts).toHaveLength(1);
    expect(app.workspace.getSnapshot().tabs.length).toBe(tabsBefore);
    expect(app.tree.getSnapshot()).toEqual(treeBefore);
  });

  it("keeps the row of an agent whose connection was lost and shows its pane", async () => {
    const { app, agents, links, tabId, pane } = await hostRow();
    app.workspace.terminal(pane)!.type("drop\r");
    links.emit(reconnectingLink(1, null));
    await waitFor(() => expect(agents.rows()[0]).toMatchObject({ stale: true, attached: false }));
    leave(app);
    const row = region().getByRole("listitem");
    await expect.element(row.getByText("last known").first()).toBeVisible();
    const toasts: string[] = [];
    const off = app.onToast((m) => toasts.push(m));
    await rowButton(/^work/).click();
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
    await settle();
    off();
    expect(app.workspace.activeTab?.focused).toBe(pane);
    expect(toasts).toEqual([]);
    expect(agents.starts).toHaveLength(1);
    await expect.element(row).toBeVisible();
  });

  it("drops the row of an agent whose terminal ended", async () => {
    const { app, agents, pane } = await hostRow();
    await expect.element(rowButton(/^work/)).toBeVisible();
    app.workspace.terminal(pane)!.type("exit\r");
    await waitFor(() => expect(agents.rows()).toEqual([]));
    await expect.element(region().getByRole("listitem")).not.toBeInTheDocument();
  });

  it("says no terminal was found when nothing lists the agent, and starts nothing", async () => {
    const { app, agents } = await setup();
    // Another window holds its terminal.
    agents.openPlain(startRequest);
    await show(app);
    const before = app.workspace.getSnapshot().tabs.length;
    const toasts: string[] = [];
    const off = app.onToast((m) => toasts.push(m));
    await rowButton(/^Claude Code\./u).click();
    await settle();
    off();
    expect(toasts).toEqual(["No running terminal was found for this agent."]);
    expect(app.workspace.getSnapshot().tabs.length).toBe(before);
    expect(agents.starts).toHaveLength(1);
    await expect.element(rowButton(/^Claude Code\./u)).toBeVisible();
  });
});

describe("opening a plain agent's row", () => {
  it("focuses a running local plain agent's pane while another tab is active", async () => {
    const { app } = await setup({ agents: fakeAgents });
    expect(app.tabs.openPlainAgent(startRequest, "claude-code", "This computer").ok).toBe(true);
    const agentTab = app.workspace.activeTab!.id;
    await show(app);
    const pane = await plainAgentRunning(app, agentTab);
    app.workspace.renameTab(agentTab, "Review compiler");
    const spec = app.workspace.terminal(pane)?.spec;
    if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
    // The person moves to another tab while the agent keeps running.
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(app.workspace.activeTab?.id).not.toBe(agentTab);
    expect(spec.key.hostId).toBe(null);
    fakeAgents.report(spec.key, { activity: "idle", result: "completed", unseen: true });
    expect(fakeAgents.seenCalls).toEqual([]);
    await clickRowOwnPane(app, agentTab, "Review compiler");
    await region().getByRole("button", { name: "Actions for Review compiler" }).click();
    await page.getByRole("menuitem", { name: "Session info" }).click();
    expect(app.getState().sessionInfo).toBe(agentTab);
    await settle();
    expect(fakeAgents.seenCalls).toEqual([spec.key]);
    expect(
      app.agentSessions!.backendRows().find((row) => row.key.runtimeId === "pty")?.unseen,
    ).toBe(false);
  });

  it("focuses a running saved host's plain agent's pane while another tab is active", async () => {
    const links = new DrivenLinks();
    const { app, host } = await setup({ links, agents: fakeAgents });
    links.emit(connectedLink());
    expect(
      app.tabs.openPlainAgent({ ...startRequest, hostId: host.id }, "claude-code", host.label).ok,
    ).toBe(true);
    const agentTab = app.workspace.activeTab!.id;
    await show(app);
    const pane = await plainAgentRunning(app, agentTab);
    const spec = app.workspace.terminal(pane)?.spec;
    if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    expect(app.workspace.activeTab?.id).not.toBe(agentTab);
    expect(spec.key.hostId).toBe(host.id);
    fakeAgents.report(spec.key, { activity: "idle", result: "failed", unseen: true });
    expect(fakeAgents.seenCalls).toEqual([]);
    await clickRowOwnPane(app, agentTab, "claude-code");
    await settle();
    expect(fakeAgents.seenCalls).toEqual([spec.key]);
    expect(
      app.agentSessions!.backendRows().find((row) => row.key.runtimeId === "pty")?.unseen,
    ).toBe(false);
  });

  it("keeps the plain agent's row named for its own pane across a split", async () => {
    const { app } = await setup({ agents: fakeAgents });
    expect(app.tabs.openPlainAgent(startRequest, "claude", "This computer").ok).toBe(true);
    const agentTab = app.workspace.activeTab!.id;
    await show(app);
    const pane = await plainAgentRunning(app, agentTab);
    const list = region();
    const expectName = async (name: string) => {
      const row = list.getByRole("button", { name: `${name}. Claude Code,`, exact: false });
      await expect.element(row.getByText(name, { exact: true })).toBeVisible();
    };
    await expectName("claude");
    const spec = app.workspace.terminal(pane)!.spec;
    if (spec.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
    fakeAgents.report(spec.key, { activity: "needsInput", inputKind: "permission" });
    await expect.element(list.getByRole("img", { name: "Needs input: permission" })).toBeVisible();
    await page.getByRole("button", { name: "Pane layout", exact: true }).click();
    await page.getByRole("menuitem", { name: "Split Right" }).click();
    const shellPane = app.workspace.activeTab!.focused;
    expect(shellPane).not.toBe(pane);
    app.workspace.terminal(shellPane)!.terminal.write("\u001b]0;cmd\u0007");
    await expect.poll(() => app.tabNames.nameOf(agentTab)).toBe("cmd");
    await expectName("claude");

    await page.getByRole("button", { name: "1 needs attention", exact: true }).click();
    const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
    await expect.element(flyout.getByText("Claude Code · claude", { exact: true })).toBeVisible();
    app.workspace.terminal(pane)!.terminal.write("\u001b]0;Review parser\u0007");
    await flyout.getByRole("button", { name: /Claude Code · Review parser/u }).click();
    await expect.element(flyout).not.toBeInTheDocument();
    expect(app.workspace.activeTab?.focused).toBe(pane);
    app.workspace.focusPane(shellPane);
    await expectName("Review parser");
    await clickRowOwnPane(app, agentTab, "Review parser");
    app.workspace.focusPane(shellPane);
    app.workspace.renamePane(pane, "Parser task");
    await expectName("Parser task");
    expect(app.commands.run("pane.close").status).toBe("ran");
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.poll(() => paneIds(app.workspace.activeTab!.root)).toEqual([pane]);
    await expectName("Parser task");
    app.workspace.renamePane(pane, "");
    await expectName("Review parser");
  });

  it("distinguishes plain agents with the same title and keeps their names across focus changes", async () => {
    const { app } = await setup({ agents: fakeAgents });
    expect(app.tabs.openPlainAgent(startRequest, "claude", "This computer").ok).toBe(true);
    const firstTab = app.workspace.activeTab!.id;
    await show(app);
    const first = await plainAgentRunning(app, firstTab);
    expect(app.tabs.openPlainAgent(startRequest, "claude", "This computer").ok).toBe(true);
    const secondTab = app.workspace.activeTab!.id;
    const second = await plainAgentRunning(app, secondTab);
    const list = region();
    const expectBoth = () =>
      Promise.all(
        ["claude", "claude (2)"].map(async (name) => {
          const row = list.getByRole("button", { name: `${name}. Claude Code,`, exact: false });
          await expect.element(row.getByText(name, { exact: true })).toBeVisible();
          await expect
            .element(list.getByRole("button", { name: `Actions for ${name}`, exact: true }))
            .toBeInTheDocument();
        }),
      );
    await expectBoth();
    await page.getByRole("button", { name: "Pane layout", exact: true }).click();
    await page.getByRole("menuitem", { name: "Split Right" }).click();
    const shell = app.workspace.activeTab!.focused;
    expect(shell).not.toBe(second);
    app.workspace.terminal(shell)!.terminal.write("\u001b]0;cmd\u0007");
    await expect.poll(() => app.tabNames.nameOf(secondTab)).toBe("cmd");
    await expectBoth();

    app.workspace.renameTab(firstTab, "Release work");
    app.workspace.terminal(second)!.terminal.write("\u001b]0;Review parser\u0007");
    await expect.element(rowButton(/^Review parser\./u)).toBeVisible();
    await rowButton(/^Release work\./u).click();
    expect(app.workspace.activeTab?.focused).toBe(first);
    await rowButton(/^Review parser\./u).click();
    expect(app.workspace.activeTab?.focused).toBe(second);
  });

  it("renames the agent when it is the only pane left after closing a shell", async () => {
    const { app } = await setup({ agents: fakeAgents });
    const shell = app.workspace.activeTab!;
    expect(app.tabs.openPlainAgent(startRequest, "claude", "This computer").ok).toBe(true);
    const agentTab = app.workspace.activeTab!.id;
    await show(app);
    const pane = await plainAgentRunning(app, agentTab);
    const spec = app.workspace.terminal(pane)!.spec;
    if (spec.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
    fakeAgents.report(spec.key, { activity: "needsInput", inputKind: "permission" });

    expect(app.workspace.split("row", app.workspace.terminal(shell.focused)!.spec).ok).toBe(true);
    app.workspace.renameTab(agentTab, "Shell work");
    expect(app.commands.run("pane.close").status).toBe("ran");
    await page.getByRole("dialog").getByRole("button", { name: "End process" }).click();
    await expect.poll(() => paneIds(app.workspace.activeTab!.root)).toEqual([pane]);
    await expect.element(rowButton(/^Shell work\./u)).toBeVisible();

    await page.getByRole("button", { name: "More actions for Shell work" }).click();
    await page.getByRole("menuitem", { name: "Rename Tab…" }).click();
    await page.getByRole("textbox", { name: "Tab name" }).fill("Release");
    await userEvent.keyboard("{Enter}");
    await expect.element(page.getByRole("tab", { name: "Release", exact: true })).toBeVisible();
    await expect
      .element(rowButton(/^Release\./u).getByText("Release", { exact: true }))
      .toBeVisible();
    await expect
      .element(region().getByRole("button", { name: "Actions for Release" }))
      .toBeInTheDocument();
    await page.getByRole("button", { name: "1 needs attention", exact: true }).click();
    const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
    await flyout.getByRole("button", { name: /Claude Code · Release/u }).click();
    await expect.element(flyout).not.toBeInTheDocument();
    expect(app.workspace.activeTab?.focused).toBe(pane);
  });
});

describe("the seen watcher", () => {
  it("opens a phone row in Terminal and only marks the result seen on the phone", async () => {
    const { app, agents, key, tabId } = await hostRow();
    leave(app);
    const seen = vi.spyOn(agents, "seen");
    try {
      await page.viewport(390, 844);
      const nav = page.getByRole("navigation", { name: "Workspace views" });
      await nav.getByRole("button", { name: /^Agents/ }).click();
      agents.report(key, { activity: "idle", result: "completed", unseen: true });
      const list = page.getByRole("main", { name: "Agents" });
      const target = list.getByRole("button", { name: /^work\./ });
      await expect.element(target).toBeVisible();
      expect(seen.mock.calls).toEqual([]);
      await target.click();
      await expect
        .element(nav.getByRole("button", { name: "Terminal" }))
        .toHaveAttribute("aria-current", "page");
      expect(app.workspace.activeTab?.id).toBe(tabId);
      await waitFor(() => expect(seen.mock.calls).toEqual([[key, "phone", expect.any(String)]]));
      expect(agents.rows()[0]).toMatchObject({
        unseen: true,
        phoneUnseen: false,
      });
    } finally {
      seen.mockRestore();
      await page.viewport(1200, 760);
    }
  });

  it("records a result behind the phone Agents screen only on the desktop where it becomes visible", async () => {
    const { app, agents, key } = await hostRow();
    const sent = vi.spyOn(agents, "seen");
    try {
      await page.viewport(390, 844);
      const nav = page.getByRole("navigation", { name: "Workspace views" });
      await nav.getByRole("button", { name: "Agents", exact: true }).click();
      agents.report(key, { activity: "idle", result: "completed", unseen: true });
      const serial = app.agentSessions!.backendRows()[0]!.resultSerial;
      expect(sent.mock.calls).toEqual([]);
      await page.viewport(1200, 760);
      await waitFor(() => expect(sent.mock.calls).toEqual([[key, "desktop", serial]]));
      expect(app.agentSessions!.backendRows()[0]?.phoneUnseen).toBe(true);
    } finally {
      sent.mockRestore();
      await page.viewport(1200, 760);
    }
  });

  it("keeps a result unread behind a maximized shell until the agent's row shows its pane", async () => {
    const { app, agents, key, pane } = await hostRow();
    shellBeside(app);
    app.tabs.toggleMaximize();
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    expect(agents.seenCalls).toEqual([]);

    await rowButton(/^work/).click();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
    expect(agents.seenCalls).toEqual([key]);
  });

  it("distinguishes matching project names on different hosts without opening either", async () => {
    const { app, agents, host, projects } = await setup({ links: new DrivenLinks() });
    for (const hostId of [null, host.id]) {
      projects.setFolder({ host: hostId, path: "/srv/ops" });
      // oxlint-disable-next-line no-await-in-loop -- each save updates the project snapshot
      const { added } = await app.projects.add({ host: hostId, path: "/srv/ops", name: "Ops" });
      const key = { hostId, instance: "plain:9", runtimeId: "pty" };
      agents.restore(key, "codex");
      agents.report(key, { projectId: added.id, activity: "working" });
    }
    await show(app);
    await expect.element(region().getByText("Ops on This computer")).toBeVisible();
    await expect.element(region().getByText("Ops on " + host.label)).toBeVisible();
  });

  it("cancels an agent from its tab menu, and not once its connection was lost", async () => {
    const { app, agents, key, tabId, pane } = await hostRow();
    agents.report(key, { activity: "working" });
    const openCancel = async () => {
      await page
        .getByRole("tablist")
        .getByRole("button", { name: `More actions for ${app.tabNames.nameOf(tabId)}` })
        .click();
      await page.getByRole("menuitem", { name: "Agent", exact: true }).click();
      return page.getByRole("menuitem", { name: "Cancel Agent Task" });
    };
    await (await openCancel()).click();
    expect(agents.cancels).toEqual([key]);
    agents.report(key, { activity: "needsInput", inputKind: "permission" });
    app.workspace.terminal(pane)!.type("drop\r");
    await waitFor(() =>
      expect(tabMark(tabId)?.getAttribute("aria-label")).toBe("Unknown. Needs input (last known)"),
    );
    const cancel = await openCancel();
    await expect.element(cancel).toHaveAttribute("aria-disabled", "true");
    expect(cancel.element().textContent).toContain("no longer attached");
    expect(agents.cancels).toEqual([key]);
  });

  it("keeps a result unseen in a hidden phone split until that pane receives focus", async () => {
    const { app, agents, key, pane } = await hostRow();
    app.windowLayout.setFrameMode("narrow", "phone");
    app.workspace.split("row", { kind: "local", project: "home" });
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await settle();
    expect(agents.seenCalls).toEqual([]);
    app.workspace.focusPane(pane);
    await waitFor(() => expect(agents.seenCalls).toEqual([key]));
  });

  it("keeps the result unread behind Start until its terminal is shown", async () => {
    const { app, agents, key } = await hostRow();
    app.savedWorkspaces.openStart();
    agents.report(key, { activity: "idle", result: "failed", unseen: true });
    expect(agents.seenCalls).toHaveLength(0);
    app.savedWorkspaces.closeStart();
    await waitFor(() => expect(agents.seenCalls).toEqual([key]));
  });
  it("marks a result seen once its tab is the visible active tab", async () => {
    const { agents, key } = await hostRow();
    // The result arrives while the tab is being looked at.
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await waitFor(() => expect(agents.seenCalls).toHaveLength(1));
    expect(agents.seenCalls[0]).toEqual(key);
    // It stays active: the result is not sent twice.
    await settle();
    expect(agents.seenCalls).toHaveLength(1);
  });

  it("shows a watched agent as Idle until a rejected seen restores its result", async () => {
    const { app, agents, key } = await hostRow();
    let fail!: (error: Error) => void;
    const pending = new Promise<void>((_, reject) => {
      fail = reject;
    });
    const seen = vi.spyOn(agents, "seen").mockReturnValueOnce(pending);
    agents.report(key, { activity: "working" });
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await waitFor(() => expect(seen).toHaveBeenCalledTimes(1));
    const group = () => app.agentSessions!.getSnapshot().groups[0]?.id;
    expect(group()).toBe("idle");
    fail(new Error("offline"));
    await waitFor(() => expect(group()).toBe("done"));
    expect(seen).toHaveBeenCalledTimes(1);
    seen.mockRestore();
  });

  it("marks a second result that arrives during a pending seen, with exactly two calls", async () => {
    const { app, agents, key } = await hostRow();
    // Hold the seen call open so a second result can land while it is pending.
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const seen = vi.spyOn(agents, "seen").mockImplementation((k) => {
      agents.seenCalls.push(k);
      return gate;
    });
    // The first result: one seen, held pending.
    agents.now = 1_700_000_000_000;
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await waitFor(() => expect(seen).toHaveBeenCalledTimes(1));
    // The second mark waits for the first reply, but the pane is already watched.
    agents.report(key, { activity: "working" });
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await settle();
    expect(seen).toHaveBeenCalledTimes(1);
    expect(app.agentSessions!.getSnapshot().groups[0]?.id).toBe("idle");
    expect(region().getByRole("heading", { name: "Done (1)" }).elements()).toHaveLength(0);
    release();
    await waitFor(() => expect(seen).toHaveBeenCalledTimes(2));
    expect(agents.seenCalls).toHaveLength(2);
    // It does not loop once nothing more changed.
    await settle();
    expect(seen).toHaveBeenCalledTimes(2);
    expect(app.agentSessions!.getSnapshot().groups[0]?.id).toBe("idle");
    seen.mockRestore();
  });

  it("does not mark a result seen while its tab is not active", async () => {
    const { app, agents, key } = await hostRow();
    leave(app);
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await settle();
    expect(agents.seenCalls).toHaveLength(0);
  });

  it("marks a completed and a failed result seen as each row shows its pane, once each", async () => {
    const { app, agents, host, key: keyA } = await hostRow();
    const { tabId } = openWork(app, host.id, "beta");
    const { key: keyB } = await agentIn(app, tabId);
    leave(app);
    // Both results are unseen before any click.
    agents.report(keyA, { activity: "idle", result: "completed", unseen: true });
    agents.report(keyB, { activity: "idle", result: "failed", unseen: true });
    await settle();
    expect(agents.seenCalls).toHaveLength(0);
    // Open the completed row: its result is seen once.
    await rowButton(/^work/).click();
    await waitFor(() => expect(agents.seenCalls).toHaveLength(1));
    expect(agents.seenCalls[0]).toEqual(keyA);
    // Open the failed row: its result is seen once.
    await rowButton(/^beta/).click();
    await waitFor(() => expect(agents.seenCalls).toHaveLength(2));
    expect(agents.seenCalls[1]).toEqual(keyB);
    await settle();
    expect(agents.seenCalls).toHaveLength(2);
  });

  it("keeps a result unseen when the pane's connection was lost", async () => {
    const { app, agents, key, tabId, pane } = await hostRow();
    leave(app);
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    app.workspace.terminal(pane)!.type("drop\r");
    await waitFor(() => expect(agents.rows()[0]?.attached).toBe(false));
    await rowButton(/^work/).click();
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(tabId));
    await settle();
    // With no live terminal the result stays unseen.
    expect(agents.seenCalls).toHaveLength(0);
  });

  it("keeps a result unread while its tab stays active, and clears it on return", async () => {
    const { app, agents, key, tabId } = await hostRow();
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await waitFor(() => expect(agents.seenCalls).toHaveLength(1));
    // Mark it unread on this device.
    app.agentSessions!.markUnread(key);
    await waitFor(() =>
      expect(
        region()
          .getByRole("button", { name: /Not opened yet/u })
          .elements(),
      ).toHaveLength(1),
    );
    // Another event of the same result keeps it unread and sends no seen.
    agents.report(key, { activity: "idle", result: "completed" });
    await settle();
    expect(
      region()
        .getByRole("button", { name: /Not opened yet/u })
        .elements(),
    ).toHaveLength(1);
    expect(agents.seenCalls).toHaveLength(1);
    // Switching away and back clears the unread override.
    app.workspace.newTab(HOME_TERMINAL);
    await settle();
    app.tabs.showTab(tabId);
    await waitFor(() =>
      expect(
        region()
          .getByRole("button", { name: /Not opened yet/u })
          .elements(),
      ).toHaveLength(0),
    );
    expect(agents.seenCalls).toHaveLength(1);
  });

  it("does not mark a result seen while the document is hidden, then once on return", async () => {
    const { agents, key } = await hostRow();
    // The document is hidden while the result arrives.
    let hidden = true;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
    try {
      agents.report(key, { activity: "idle", result: "completed", unseen: true });
      await settle();
      expect(agents.seenCalls).toHaveLength(0);
      // The document becomes visible again: exactly one seen.
      hidden = false;
      document.dispatchEvent(new Event("visibilitychange"));
      await waitFor(() => expect(agents.seenCalls).toHaveLength(1));
      expect(agents.seenCalls[0]).toEqual(key);
    } finally {
      Reflect.deleteProperty(document, "hidden");
    }
  });

  it("does not repeat a rejected seen for further events of the same result", async () => {
    const { agents, key } = await hostRow();
    // The backend rejects the seen call.
    const seen = vi.spyOn(agents, "seen").mockRejectedValue(new Error("nope"));
    agents.report(key, { activity: "idle", result: "completed", unseen: true });
    await waitFor(() => expect(seen).toHaveBeenCalledTimes(1));
    // Further events of the same result do not retry it.
    agents.report(key, { activity: "idle", result: "completed" });
    await settle();
    expect(seen).toHaveBeenCalledTimes(1);
    seen.mockRestore();
  });
});

describe("the row menu", () => {
  it.each(["desktop", "phone"] as const)(
    "changes the session mute from the %s row actions",
    async (device) => {
      let muted = true;
      const change = vi.fn<(key: AgentKeyView, value: boolean | null) => Promise<boolean>>(
        (_key, value) => {
          if (value !== null) muted = value;
          return Promise.resolve(muted);
        },
      );
      let releaseRead!: (value: boolean) => void;
      change.mockImplementationOnce(
        () =>
          new Promise<boolean>((resolve) => {
            releaseRead = resolve;
          }),
      );
      const agents = Object.assign(new FakeAgents(), { muteNotices: change });
      const { app } = await setup({ agents });
      const key = agents.openPlain(startRequest);
      const original = { width: window.innerWidth, height: window.innerHeight };
      try {
        await page.viewport(device === "phone" ? 390 : 1200, 844);
        await show(app);
        if (device === "phone") {
          await page
            .getByRole("navigation", { name: "Workspace views" })
            .getByRole("button", { name: /^Agents/u })
            .click();
        }
        const actions = (
          device === "phone" ? page.getByRole("main", { name: "Agents" }) : region()
        ).getByRole("button", { name: "Actions for Claude Code" });
        const role = device === "phone" ? "button" : "menuitem";
        await actions.click();
        const pending = page.getByRole(role, { name: /^Session notifications/u });
        await expect.element(pending).toHaveAttribute("aria-disabled", "true");
        // A DOM click still reaches an aria-disabled button.
        pending.element().dispatchEvent(new MouseEvent("click", { bubbles: true }));
        expect(change.mock.calls).toEqual([[key, null]]);
        releaseRead(muted);
        await page.getByRole(role, { name: "Unmute session notifications" }).click();
        expect(change).toHaveBeenCalledWith(key, null);
        expect(change).toHaveBeenCalledWith(key, false);
        expect(muted).toBe(false);
        await actions.click();
        await page.getByRole(role, { name: "Mute session notifications" }).click();
        expect(change).toHaveBeenCalledWith(key, true);
        expect(muted).toBe(true);
      } finally {
        await page.viewport(original.width, original.height);
      }
    },
  );

  it("marks a finished result unread then read, and drops unread on a status change", async () => {
    const { app, agents } = await setup();
    const key = agents.openPlain(startRequest);
    agents.report(key, { activity: "idle", result: "completed", unseen: false });
    // The seen watcher must not fire: the row is on This computer, with no tab.
    await show(app);
    const more = region().getByRole("button", { name: /^Actions for/ });
    await more.click();
    await page.getByRole("menuitem", { name: "Mark as unread" }).click();
    await waitFor(() => expect(app.agentSessions!.getSnapshot().rows[0]?.unseen).toBe(true));
    await waitFor(() =>
      expect(
        region()
          .getByRole("button", { name: /Not opened yet/u })
          .elements(),
      ).toHaveLength(1),
    );
    // A status change drops the unread override.
    agents.report(key, { activity: "working", result: null });
    await settle();
    expect(
      region()
        .getByRole("button", { name: /Not opened yet/u })
        .elements(),
    ).toHaveLength(0);
    // Mark as read now that it is finished again.
    agents.report(key, { activity: "idle", result: "failed", unseen: true });
    await settle();
    await more.click();
    await page.getByRole("menuitem", { name: "Mark as read" }).click();
    await settle();
    expect(agents.seenCalls).toHaveLength(1);
  });

  it("enables Cancel task while working and calls the client once", async () => {
    const { agents, key } = await hostRow();
    agents.report(key, { activity: "working" });
    const more = region().getByRole("button", { name: /^Actions for/ });
    await more.click();
    const cancel = page.getByRole("menuitem", { name: "Cancel task" });
    await expect.element(cancel).not.toHaveAttribute("aria-disabled", "true");
    await cancel.click();
    await settle();
    expect(agents.cancels).toEqual([key]);
    await expect.element(region().getByRole("img", { name: "Working. Cancelling…" })).toBeVisible();
    await more.click();
    await expect.element(cancel).toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    agents.report(key, { activity: "idle", result: "cancelled" });
    await expect.element(region().getByRole("img", { name: "Idle", exact: true })).toBeVisible();
  });

  it("disables Cancel task with a reason when idle and when not connected", async () => {
    const { app, links, agents, key, pane } = await hostRow();
    agents.report(key, { activity: "idle", result: "completed", unseen: false });
    const more = region().getByRole("button", { name: /^Actions for/ });
    await more.click();
    let cancel = page.getByRole("menuitem", { name: "Cancel task" });
    await expect.element(cancel).toHaveAttribute("aria-disabled", "true");
    expect(cancel.element().textContent).toContain("Nothing to cancel");
    await userEvent.keyboard("{Escape}");
    await settle();
    // The connection drops while the row works.
    agents.report(key, { activity: "working" });
    app.workspace.terminal(pane)!.type("drop\r");
    links.emit(reconnectingLink(1, null));
    await settle();
    await more.click();
    cancel = page.getByRole("menuitem", { name: "Cancel task" });
    await expect.element(cancel).toHaveAttribute("aria-disabled", "true");
    expect(cancel.element().textContent).toContain("terminal is no longer attached");
  });

  it("disables Session info while no pane here holds the agent", async () => {
    const { app, agents } = await setup();
    agents.report(agents.openPlain(startRequest), { activity: "working" });
    await show(app);
    const more = region().getByRole("button", { name: /^Actions for/ });
    await more.click();
    const info = page.getByRole("menuitem", { name: "Session info" });
    await expect.element(info).toHaveAttribute("aria-disabled", "true");
    expect(info.element().textContent).toContain("Open the session first");
  });

  it("opens Session info for the chosen agent and shows its bounded screen evidence", async () => {
    const { app, agents, key, tabId } = await hostRow();
    const body = "📝".repeat(508) + "秋";
    agents.report(key, {
      activity: "working",
      source: "screen",
      explanation: {
        confirmed: {
          source: "screen",
          rule: "working",
          version: "3",
          observedMs: 100,
          text: "Été\u200e" + body + "suite",
        },
        cause: null,
        disagreement: null,
      },
    });
    const more = region().getByRole("button", { name: /^Actions for/ });
    await more.click();
    const info = page.getByRole("menuitem", { name: "Session info" });
    await expect.element(info).not.toHaveAttribute("aria-disabled", "true");
    await info.click();
    await expect.poll(() => app.getState().sessionInfo).toBe(tabId);
    const evidence = page.getByRole("region", { name: "Agent status" }).getByLabelText("Evidence");
    await expect.element(evidence).toBeVisible();
    expect(evidence.element().textContent).toBe("Été" + body);
  });

  it("shows each row's menu button on hover or focus, as the reference does", async () => {
    const { app, agents } = await setup();
    const a = agents.openPlain(startRequest);
    const b = agents.openPlain(startRequest);
    agents.report(a, { activity: "working" });
    agents.report(b, { activity: "idle", result: "completed", unseen: false });
    await show(app);
    // A fine pointer, as on a desktop.
    expect(matchMedia("(pointer: fine)").matches).toBe(true);
    const buttons = region().getByRole("button", { name: /^Actions for/ });
    await waitFor(() => expect(buttons.elements()).toHaveLength(2));
    for (const button of buttons.elements()) {
      const row = button.closest("li")!;
      const holder = button.closest<HTMLElement>("[data-row-actions]")!;
      expect(row.matches(":hover")).toBe(false);
      expect(getComputedStyle(holder).opacity).toBe("0");
      // Focus on the row brings the button in.
      row.querySelector<HTMLElement>("button")!.focus();
      expect(getComputedStyle(holder).opacity).toBe("1");
      expect(getComputedStyle(holder).backgroundColor).toBe("rgba(0, 0, 0, 0)");
    }
  });

  it("opens the menu from the visible button by keyboard", async () => {
    const { app, agents } = await setup();
    agents.openPlain(startRequest);
    await show(app);
    const row = rowButton(/^Claude Code\./u);
    row.element().focus();
    await userEvent.keyboard("{Tab}");
    const more = region().getByRole("button", { name: /^Actions for/ });
    await expect.element(more).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => document.body.querySelector('[role="menu"]')).not.toBeNull();
  });
});

const SIZE = { cols: 80, rows: 24 };
const CLOSED = "This agent's terminal is closed.";
const NOT_FOUND = "No running terminal was found for this agent.";
const UNLISTED =
  "The terminals that go on without the app could not be listed. This one may still run.";
const codex = { ...startRequest, cli: "codex" };
const LOST = "The connection to this agent was lost and it may still run.";
const ENDED = "This agent session has ended";
const ANSWER_FIRST = "Answer the question first, then open the agent again.";

/** The session of the agent `key` as the backend lists it. */
function running(id: string, key: AgentKeyView): LiveSessionView {
  return {
    id,
    kind: "local",
    hostId: key.hostId,
    outlives: false,
    runsAgent: true,
    agent: { key, cli: "codex", project: null, conversation: null },
    end: null,
    seen: false,
  };
}

/** A backend with sessions that no pane of this page may have; a held list answers late. */
class Listed {
  readonly live: LiveSessionView[] = [];
  readonly attached: string[] = [];
  lists = 0;
  failure: Error | undefined;
  #held: Promise<void> = Promise.resolve();
  /** What the attached sessions were sent. */
  readonly written: string[] = [];
  /** Of the session attached last. */
  events: SessionEvents | undefined;
  /** A pane opened meanwhile asks this, a password unless said, once `asks` resolves. */
  asks: Promise<void> | undefined;
  question: PromptKind = { kind: "password", endpoint: "me@dev" };

  /** Holds every later answer until the returned function runs. */
  hold(): () => void {
    let release!: () => void;
    this.#held = new Promise<void>((resolve) => (release = resolve));
    return release;
  }

  readonly client: SessionClient = {
    ...fakeSessions,
    open: async (spec, size, events) => {
      const asks = this.asks;
      this.asks = undefined;
      if (asks) {
        await asks;
        await events.onPrompt!(this.question);
      }
      return fakeSessions.open(spec, size, events);
    },
    list: async () => {
      this.lists += 1;
      await this.#held;
      if (this.failure) throw this.failure;
      return [...this.live];
    },
    attach: async (id, events) => {
      this.attached.push(id);
      this.events = events;
      events.onGrid?.(SIZE);
      events.onAttached?.({
        size: SIZE,
        at: 0,
        inputEpoch: 0,
        shell: {
          title: null,
          folder: null,
          program: null,
          firstFolder: null,
          prompted: false,
          numbered: 0,
          marks: [],
        },
      });
      events.onScreenSnapshot?.(SIZE, "Allow this command?", [], 0);
      return {
        id,
        write: async (data) => void this.written.push(data),
        writeBytes: async () => {},
        resize: async () => {},
        acknowledge: async () => {},
        close: async () => {},
      };
    },
  };
}

/** A page with a Codex session, "session-1", that no pane shows. */
async function paneless({ width, ...options }: SetupOptions & { width?: number } = {}) {
  const backend = new Listed();
  const made = await setup({ ...options, sessions: backend.client });
  const key = made.agents.openPlain(codex);
  backend.live.push(running("session-1", key));
  await show(made.app, width);
  backend.lists = 0;
  const toasts: string[] = [];
  made.app.onToast((message) => toasts.push(message));
  const tabs = () => made.app.workspace.getSnapshot().tabs;
  return { ...made, backend, key, toasts, tabs, before: tabs().length };
}

const codexRow = () => rowButton(/^Codex\./u);
const paneWithKeyboard = () => document.activeElement?.closest("[data-pane-id]") ?? undefined;

/** A second agent, "work", running in a tab of its own that is not the shown one. */
async function openedWork(app: Workbench) {
  expect(app.tabs.openPlainAgent(startRequest, "work", "This computer").ok).toBe(true);
  const tabId = app.workspace.activeTab!.id;
  const agent = await agentIn(app, tabId);
  leave(app);
  return { tabId, ...agent };
}

function screen(app: Workbench, pane: PaneId): string {
  const { active } = app.workspace.terminal(pane)!.terminal.buffer;
  return Array.from(
    { length: active.length },
    (_, y) => active.getLine(y)?.translateToString(true) ?? "",
  ).join("\n");
}

/**
 * Two restored tabs with the Home terminal shown. The agent's saved pane still
 * attaches, and its restore had no list to learn the agent's key from. The
 * list asked for by a pick is held, and fails. An agent with no conversation
 * is saved as `notRestorable`. With `ends` it ends before the attach answers,
 * which does not name it if it was gone before.
 */
async function restoredAttaching(
  reason: "plainAgent" | "notRestorable" = "plainAgent",
  ends?: "named" | "gone",
) {
  const backend = new Listed();
  const key = fakeAgents.openPlain(codex);
  backend.live.push(running("session-1", key));
  backend.failure = new SessionCommandError({ code: "unavailable", message: UNLISTED });
  vi.spyOn(console, "warn").mockImplementation(() => {});
  onTestFinished(() => vi.mocked(console.warn).mockRestore());
  let answer!: () => void;
  const answered = new Promise<void>((resolve) => (answer = resolve));
  const store = fakeWorkspace();
  const tab = { title: "", hostId: null, projectId: "home", folder: null };
  await store.save({
    tabs: [
      {
        ...tab,
        id: "shell",
        kind: "terminal",
        tree: { kind: "pane", launch: { kind: "local" } },
      },
      {
        ...tab,
        id: "codex",
        kind: "agent",
        tree: {
          kind: "pane",
          launch: { kind: "unavailable", label: "Codex", reason },
          session: "session-1",
        },
      },
    ],
    activeTab: "shell",
  });
  const made = await setup({
    store,
    sessions: {
      ...backend.client,
      attach: async (id, events, kind) => {
        await answered;
        const attached = await backend.client.attach!(id, events, kind);
        if (ends) {
          events.onExit(0);
          // The reply comes well after the end.
          await settle();
        }
        return { ...attached, agentHost: null, ...(ends === "gone" ? {} : { agentKey: key }) };
      },
    },
  });
  await show(made.app);
  const [shell, agent] = made.app.workspace.getSnapshot().tabs;
  expect(made.app.workspace.activeTab?.id).toBe(shell!.id);
  expect(made.app.agentActivity.agentPane(key)).toBeUndefined();
  const toasts: string[] = [];
  made.app.onToast((message) => toasts.push(message));
  backend.lists = 0;
  const release = backend.hold();
  /** Once the pick waits for its list, the pane attaches and learns the key. */
  const attach = async () => {
    await waitFor(() => expect(backend.lists).toBe(1));
    answer();
    await waitFor(() => {
      expect(made.app.workspace.terminal(agent!.focused)?.spec.kind).toBe("plain-agent");
      expect(made.app.agentActivity.agentPane(key) === undefined).toBe(ends === "gone");
    });
  };
  const tabs = () => made.app.workspace.getSnapshot().tabs;
  return { ...made, backend, key, toasts, tabs, shell: shell!, agent: agent!, attach, release };
}

describe("opening a row whose agent has no pane", () => {
  it("shows its running session in one tab after two quick clicks", async () => {
    const { app, agents, backend, tabs, before } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    await codexRow().click();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(backend.lists).toBe(1);
    expect(tabs()).toHaveLength(before + 1);
    const tab = app.workspace.activeTab!;
    expect(tab).toMatchObject({ kind: "agent", host: null, project: "home" });
    expect(app.workspace.terminal(tab.focused)!.spec).toMatchObject({
      kind: "plain-agent",
      label: "Codex",
      key: agents.rows()[0]!.key,
    });
    await waitFor(() => expect(screen(app, tab.focused)).toContain("Allow this command?"));
    const view = document.querySelector(`[data-pane-id="${tab.focused}"]`);
    await waitFor(() => expect(view?.contains(document.activeElement)).toBe(true));
    // It opened a view of the session, never a second agent.
    expect(agents.starts).toHaveLength(1);
    await codexRow().click();
    expect(backend.lists).toBe(1);
    expect(tabs()).toHaveLength(before + 1);
  });

  it.each(["its row", "a notice"])(
    "brings back the pane kept from another workspace, with its name and output, from %s",
    async (from) => {
      const backend = new Listed();
      const store = fakeWorkspace();
      await store.saveNamed("Empty", { tabs: [], activeTab: null });
      const { app, agents, lifecycle } = await setup({ sessions: backend.client, store });
      const request = { ...codex, folder: "/home/me" };
      expect(app.tabs.openPlainAgent(request, "Codex", "This computer").ok).toBe(true);
      const agentTab = app.workspace.activeTab!.id;
      await show(app);
      const { pane, key } = await agentIn(app, agentTab);
      const controller = app.workspace.terminal(pane)!;
      app.workspace.renameTab(agentTab, "Release review");
      app.workspace.renamePane(pane, "Reviewer");
      controller.type("echo walnut\r");
      await waitFor(() => expect(screen(app, pane)).toContain("walnut"));
      app.savedWorkspaces.setWorkspaceAction("open");
      const [empty] = await store.listNamed();
      expect(await app.savedWorkspaces.openNamedWorkspace(empty!.id)).toBe(true);
      app.savedWorkspaces.setWorkspaceAction(undefined);
      expect(app.workspace.getRetainedTerminals().map(({ paneId }) => paneId)).toEqual([pane]);
      backend.live.push(running(controller.sessionId!, key));
      // Without a tab it is called what its CLI is.
      if (from === "its row") await codexRow().click();
      else lifecycle.openAgentNotice(key);
      await waitFor(() => expect(app.workspace.terminal(pane)).toBe(controller));
      expect(app.workspace.getRetainedTerminals()).toEqual([]);
      expect(app.workspace.activeTab).toMatchObject({
        name: "Release review",
        folder: "/home/me",
        focused: pane,
      });
      expect(app.workspace.paneName(pane)).toBe("Reviewer");
      expect(screen(app, pane)).toContain("walnut");
      expect(backend.attached).toEqual([]);
      expect(agents.starts).toHaveLength(1);
      await focusIn(pane);
      const typed: string[] = [];
      controller.terminal.onData((data) => typed.push(data));
      await userEvent.keyboard("dev");
      expect(typed.join("")).toBe("dev");
      expect(lifecycle.doneClicks).toEqual(from === "its row" ? [] : [1]);
      await expect.element(rowButton(/^Reviewer\./u)).toBeVisible();
    },
  );

  it("does not give the agent the name of the terminal tab it was in", async () => {
    const store = fakeWorkspace();
    await store.saveNamed("Empty", { tabs: [], activeTab: null });
    const { app, key, backend, tabs } = await paneless({ store });
    const spec = {
      kind: "plain-agent",
      label: "Codex",
      hostId: null,
      hostLabel: "This computer",
      key,
    } as const;
    expect(
      app.workspace.openTemplate({ kind: "pane", spec, session: "session-1" }, HOME_TERMINAL).ok,
    ).toBe(true);
    const pane = app.workspace.activeTab!.focused;
    app.workspace.renameTab(app.workspace.activeTab!.id, "Build");
    await waitFor(() => expect(app.workspace.terminal(pane)!.getStatus().kind).toBe("running"));
    app.savedWorkspaces.setWorkspaceAction("open");
    const [empty] = await store.listNamed();
    expect(await app.savedWorkspaces.openNamedWorkspace(empty!.id)).toBe(true);
    app.savedWorkspaces.setWorkspaceAction(undefined);
    await codexRow().click();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(pane));
    expect(app.workspace.activeTab).toMatchObject({ kind: "agent" });
    expect(app.workspace.activeTab?.name).toBeUndefined();
    expect(tabs().filter((tab) => tab.focused === pane)).toHaveLength(1);
    expect(backend.attached).toEqual(["session-1"]);
  });

  it.each([
    ["has left the list", NOT_FOUND],
    ["is listed as ended", CLOSED],
  ] as const)(
    "says what is known when the agent %s between the click and the answer",
    async (how, said) => {
      const { backend, toasts, tabs, before } = await paneless();
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      expect(toasts).toEqual([]);
      const ended = { ...backend.live[0]!, end: { exitCode: 0, lost: false } };
      backend.live.splice(0, 1, ...(how === "is listed as ended" ? [ended] : []));
      release();
      await waitFor(() => expect(toasts).toEqual([said]));
      expect(backend.attached).toEqual([]);
      expect(tabs()).toHaveLength(before);
    },
  );

  it.each([
    ["has left the list", undefined, LOST],
    ["is listed as ended with its link lost", { exitCode: null, lost: true }, LOST],
    ["is listed as ended", { exitCode: 0, lost: false }, CLOSED],
  ] as const)("goes by what is known of a stale row whose session %s", async (_, end, said) => {
    const { agents, backend, key, toasts, tabs, before } = await paneless();
    agents.detach(key);
    backend.live.splice(0, 1, ...(end ? [{ ...backend.live[0]!, end }] : []));
    await codexRow().click();
    await waitFor(() => expect(toasts).toEqual([said]));
    expect(backend.attached).toEqual([]);
    expect(tabs()).toHaveLength(before);
  });

  it.each([
    ["says a lost link may still run before the row turns stale", [true], LOST],
    ["says closed when the list also confirms an end", [true, false], CLOSED],
  ] as const)("%s", async (_, ends, said) => {
    const { backend, toasts, tabs, before } = await paneless();
    const [one] = backend.live.splice(0);
    backend.live.push(...ends.map((lost) => ({ ...one!, end: { exitCode: null, lost } })));
    await codexRow().click();
    await waitFor(() => expect(toasts).toEqual([said]));
    expect(backend.attached).toEqual([]);
    expect(tabs()).toHaveLength(before);
  });

  it("says no terminal was found once the app dropped a lost session", async () => {
    const { backend, toasts } = await paneless();
    // The row is not stale yet, and nothing ties the session to it any more.
    const end = { exitCode: null, lost: true };
    backend.live.splice(0, 1, { ...backend.live[0]!, agent: null, end });
    await codexRow().click();
    await waitFor(() => expect(toasts).toEqual([NOT_FOUND]));
  });

  it.each([
    ["turns stale", false, LOST],
    ["is current again", true, NOT_FOUND],
  ] as const)("takes the row as it is when the list answers: it %s", async (_, stale, said) => {
    const { agents, backend, key, toasts } = await paneless();
    if (stale) agents.detach(key);
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    if (stale) agents.report(key, { activity: "working" });
    else agents.detach(key);
    backend.live.splice(0);
    release();
    await waitFor(() => expect(toasts).toEqual([said]));
  });

  it("says why the list failed, and opens the session on the next try", async () => {
    const { backend, toasts, tabs, before } = await paneless();
    backend.failure = new SessionCommandError({ code: "unavailable", message: UNLISTED });
    await codexRow().click();
    await waitFor(() => expect(toasts).toEqual([UNLISTED]));
    expect(tabs()).toHaveLength(before);
    backend.failure = undefined;
    await codexRow().click();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    expect(tabs()).toHaveLength(before + 1);
    expect(toasts).toEqual([UNLISTED]);
  });

  it.each(["host", "instance"] as const)(
    "takes no session whose key differs only in its %s",
    async (part) => {
      const { backend, key, toasts, tabs, before } = await paneless();
      const other =
        part === "host" ? { ...key, hostId: "elsewhere" } : { ...key, instance: "plain:other" };
      backend.live.splice(0, 1, running("session-9", other));
      await codexRow().click();
      await waitFor(() => expect(toasts).toEqual([NOT_FOUND]));
      expect(backend.attached).toEqual([]);
      expect(tabs()).toHaveLength(before);
      backend.live.push(running("session-1", key));
      await codexRow().click();
      await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    },
  );

  it("focuses a pane that took the session while the list ran", async () => {
    const { app, backend, tabs, before, toasts } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    // Nobody told this pane which agent it shows.
    expect(
      app.workspace.openTemplate(
        { kind: "pane", spec: { kind: "local", project: "home" }, session: "session-1" },
        HOME_TERMINAL,
      ).ok,
    ).toBe(true);
    const taken = app.workspace.activeTab!.focused;
    leave(app);
    release();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(taken));
    await settle();
    expect(tabs()).toHaveLength(before + 2);
    expect(backend.attached).toEqual(["session-1"]);
    expect(toasts).toEqual([]);
  });

  it.each(
    (["plainAgent", "notRestorable"] as const).flatMap((reason) =>
      (["row", "palette", "Needs input", "notice"] as const).map((from) => [reason, from] as const),
    ),
  )(
    "shows the pane saved as %s that attached while the list failed, picked from the %s",
    async (reason, from) => {
      const made = await restoredAttaching(reason);
      const { app, agents, key, lifecycle, backend, toasts, tabs, agent } = made;
      if (from === "row") await codexRow().click();
      else if (from === "notice") lifecycle.openAgentNotice(key);
      else if (from === "palette") {
        app.setPaletteOpen(true);
        await page.getByRole("combobox").fill("codex");
        // The other "Codex" option is the tab.
        await page.getByRole("option", { name: "Codex This computer" }).click();
      } else {
        agents.report(key, { activity: "needsInput", inputKind: "permission" });
        await trigger().click();
        await flyout()
          .getByRole("button", { name: /^Codex/u })
          .click();
      }
      await made.attach();
      made.release();
      await waitFor(() => expect(app.workspace.activeTab?.id).toBe(agent.id));
      await settle();
      expect(toasts).toEqual([]);
      expect(backend.attached).toEqual(["session-1"]);
      expect(tabs()).toHaveLength(2);
    },
  );

  it.each([
    ["after the attach", undefined],
    ["before the attach answers", "named"],
    ["before anything asked for it", "gone"],
  ] as const)(
    "keeps the last screen of an agent with no conversation that ends %s",
    async (_when, ends) => {
      const { app, backend, attach, release, tabs, agent } = await restoredAttaching(
        "notRestorable",
        ends,
      );
      await codexRow().click();
      await attach();
      release();
      if (!ends) backend.events!.onExit(0);
      const terminal = app.workspace.terminal(agent.focused)!;
      await waitFor(() => expect(terminal.getStatus()).toEqual({ kind: "exited", code: 0 }));
      await settle();
      expect(tabs().map((tab) => tab.id)).toContain(agent.id);
      expect(screen(app, agent.focused)).toContain("Allow this command?");
      expect(terminal.spec).toMatchObject({ kind: "plain-agent", label: "Codex", exited: true });
      expect(backend.attached).toEqual(["session-1"]);
    },
  );

  it("leaves a newer pick shown though the pane attached while the list failed", async () => {
    const made = await restoredAttaching();
    const { app, backend, toasts, shell } = made;
    await codexRow().click();
    await made.attach();
    app.tabs.showTabFromPalette(shell.id);
    made.release();
    await settle();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(shell.id);
    expect(toasts).toEqual([]);
    expect(backend.attached).toEqual(["session-1"]);
  });

  it("leaves a question its keyboard though the pane attached while the list failed", async () => {
    const made = await restoredAttaching();
    const { app, backend, toasts, shell } = made;
    await codexRow().click();
    await made.attach();
    await askOutside();
    const field = page.getByLabelText("Password");
    await expect.element(field).toHaveFocus();
    made.release();
    await waitFor(() => expect(toasts).toEqual([ANSWER_FIRST]));
    await settle();
    await expect.element(field).toHaveFocus();
    expect(app.workspace.activeTab?.id).toBe(shell.id);
    expect(backend.attached).toEqual(["session-1"]);
  });

  it("leaves a dialog its keyboard when the pane attached while the list failed", async () => {
    const made = await restoredAttaching();
    const { app, agents, backend, toasts, shell } = made;
    agents.report(agents.openPlain(startRequest), {
      activity: "needsInput",
      inputKind: "permission",
    });
    await codexRow().click();
    await made.attach();
    await trigger().click();
    await keepsFocus(shownFlyout, made.release);
    // Its tab is not shown behind the flyout: showing a tab is a handoff too.
    expect(app.workspace.activeTab?.id).toBe(shell.id);
    expect(toasts).toEqual([]);
    expect(backend.attached).toEqual(["session-1"]);
  });

  it("focuses a pane of the agent that appeared, though the list says it ended", async () => {
    const { app, backend, key, toasts } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    const spec = {
      kind: "plain-agent",
      label: "Codex",
      hostId: null,
      hostLabel: "This computer",
      key,
    } as const;
    expect(
      app.workspace.openTemplate({ kind: "pane", spec, session: "session-1" }, HOME_TERMINAL).ok,
    ).toBe(true);
    const taken = app.workspace.activeTab!.focused;
    leave(app);
    backend.live.splice(0);
    release();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(taken));
    expect(toasts).toEqual([]);
  });

  it("waits for a pane that is still opening the agent instead of making a second", async () => {
    const backend = new Listed();
    let release!: () => void;
    const answered = new Promise<void>((resolve) => (release = resolve));
    const { app, agents } = await setup({
      sessions: {
        ...backend.client,
        open: async (spec, size, events) => {
          const session = await fakeSessions.open(spec, size, events);
          if (spec.kind !== "plain-agent") return session;
          // The backend lists it before the pane hears its key.
          backend.live.push(running(session.id, session.agentKey!));
          await answered;
          return session;
        },
      },
    });
    await show(app);
    expect(app.tabs.openPlainAgent(codex, "Codex", "This computer").ok).toBe(true);
    const agentTab = app.workspace.activeTab!.id;
    await waitFor(() => expect(agents.rows()).toHaveLength(1));
    leave(app);
    const tabs = app.workspace.getSnapshot().tabs.length;
    backend.lists = 0;
    await codexRow().click();
    await settle();
    // The list is read once that pane has its answer.
    expect(backend.lists).toBe(0);
    expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs);
    release();
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(agentTab));
    expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs);
    expect(backend.attached).toEqual([]);
  });

  it.each(["disposed", "switched to another workspace"] as const)(
    "opens nothing and says nothing once the window is %s",
    async (how) => {
      const store = fakeWorkspace();
      await store.saveNamed("Empty", { tabs: [], activeTab: null });
      const { app, backend, toasts, tabs } = await paneless({ store });
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      const switchAway = async () => {
        app.savedWorkspaces.setWorkspaceAction("open");
        const [empty] = await store.listNamed();
        return app.savedWorkspaces.openNamedWorkspace(empty!.id);
      };
      if (how === "disposed") app.dispose();
      else await switchAway();
      const after = tabs().length;
      release();
      await settle();
      expect(tabs()).toHaveLength(after);
      expect(backend.attached).toEqual([]);
      expect(toasts).toEqual([]);
    },
  );

  it("goes by the sessions there are once a pane still opening has its answer", async () => {
    const backend = new Listed();
    let release!: () => void;
    const answered = new Promise<void>((resolve) => (release = resolve));
    const { app, agents } = await setup({
      sessions: {
        ...backend.client,
        open: async (spec, size, events) => {
          const session = await fakeSessions.open(spec, size, events);
          if (spec.kind === "plain-agent") await answered;
          return session;
        },
      },
    });
    backend.live.push(running("session-1", agents.openPlain(startRequest)));
    await show(app);
    expect(app.tabs.openPlainAgent(codex, "Codex", "This computer").ok).toBe(true);
    await waitFor(() => expect(agents.rows()).toHaveLength(2));
    leave(app);
    const tabs = app.workspace.getSnapshot().tabs.length;
    const toasts: string[] = [];
    app.onToast((message) => toasts.push(message));
    await rowButton(/^Claude Code\./u).click();
    await settle();
    // The agent ends while the other pane still opens.
    backend.live.splice(0);
    release();
    await waitFor(() => expect(toasts).toEqual([NOT_FOUND]));
    expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs);
    expect(backend.attached).toEqual([]);
  });

  it("takes a pick made after a workspace switch as its own", async () => {
    const store = fakeWorkspace();
    await store.saveNamed("Empty", { tabs: [], activeTab: null });
    const { app, backend, toasts } = await paneless({ store });
    const releaseOld = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    app.savedWorkspaces.setWorkspaceAction("open");
    const [empty] = await store.listNamed();
    expect(await app.savedWorkspaces.openNamedWorkspace(empty!.id)).toBe(true);
    app.savedWorkspaces.setWorkspaceAction(undefined);
    const tabs = app.workspace.getSnapshot().tabs.length;
    const releaseNew = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(2));
    releaseOld();
    await settle();
    // The old pick is done; the new one still takes a second click as its own.
    await codexRow().click();
    await settle();
    expect(backend.lists).toBe(2);
    releaseNew();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs + 1);
    expect(toasts).toEqual([]);
  });

  it("leaves a palette opened since the pick open", async () => {
    const { app, backend } = await paneless();
    const release = backend.hold();
    app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("codex");
    await page.getByRole("option", { name: /^Codex/u }).click();
    await expect.element(page.getByRole("combobox")).not.toBeInTheDocument();
    await waitFor(() => expect(backend.lists).toBe(1));
    app.setPaletteOpen(true);
    await expect.element(page.getByRole("combobox")).toBeVisible();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(app.getState().paletteOpen).toBe(true);
  });

  it.each([
    ["closes the sidebar sheet it was picked from", false],
    ["leaves a sidebar sheet opened since the pick open", true],
  ] as const)("%s", async (_, reopened) => {
    const { app, backend } = await paneless({ width: 540 });
    const openAnother = async () => {
      app.windowLayout.setNavSheet(false);
      await expect.element(codexRow()).not.toBeInTheDocument();
      app.windowLayout.setNavSheet(true);
      await expect.element(codexRow()).toBeVisible();
    };
    const release = backend.hold();
    app.windowLayout.setNavSheet(true);
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    if (reopened) await openAnother();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(app.getState().navSheet).toBe(reopened);
  });

  it.each([
    ["goes from the phone's Agents screen to the agent", [], "Terminal"],
    ["leaves the phone screen gone to since the pick", ["More"], "More"],
    ["leaves a later visit to the phone's Agents screen open", ["More", "Agents"], "Agents"],
  ] as const)("%s", async (_, visits, shown) => {
    const original = { width: window.innerWidth, height: window.innerHeight };
    try {
      await page.viewport(390, 844);
      const { backend } = await paneless({ width: 390 });
      const views = page.getByRole("navigation", { name: "Workspace views" });
      const view = (name: string) =>
        views.getByRole("button", { name: new RegExp(`^${name}`, "u") });
      await view("Agents").click();
      const release = backend.hold();
      await page
        .getByRole("main", { name: "Agents" })
        .getByRole("button", { name: /^Codex\./u })
        .click();
      await waitFor(() => expect(backend.lists).toBe(1));
      for (const name of visits) {
        // oxlint-disable-next-line no-await-in-loop -- one screen after the other
        await view(name).click();
      }
      release();
      await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
      await settle();
      await expect.element(view(shown)).toHaveAttribute("aria-current", "page");
    } finally {
      await page.viewport(original.width, original.height);
    }
  });

  it.each([
    "another agent's row",
    "a notice for another agent",
    "a tab picked in the palette or Needs input",
    "a run picked in the list",
  ] as const)("gives way to %s picked while the sessions are listed", async (newer) => {
    const { app, backend, key, lifecycle, toasts, tabs } = await paneless();
    const work = await openedWork(app);
    const count = tabs().length;
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    const picks = {
      "another agent's row": () => rowButton(/^work\./u).click(),
      "a notice for another agent": async () => lifecycle.openAgentNotice(work.key),
      "a tab picked in the palette or Needs input": async () =>
        app.tabs.showTabFromPalette(work.tabId),
      "a run picked in the list": async () => {
        activateRun(app, { kind: "managed", key: work.key });
      },
    };
    await picks[newer]();
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(work.tabId));
    release();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(work.tabId);
    expect(tabs()).toHaveLength(count);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual([]);
  });

  it.each([
    ["a notice for an agent with no row", ["This agent session has ended"]],
    ["a run that is gone", [RUN_GONE]],
    ["a tab that is gone", []],
    ["a project with no tab", []],
  ] as const)("gives way to %s, though the pick finds nothing", async (newer, said) => {
    const { app, projects, backend, key, lifecycle, toasts, tabs } = await paneless();
    projects.setFolder({ host: null, path: "/srv/bare" });
    const { added } = await app.projects.add({ host: null, path: "/srv/bare", name: "Bare" });
    const gone = { hostId: null, instance: "plain:gone", runtimeId: "pty" };
    const picks = {
      "a notice for an agent with no row": () => lifecycle.openAgentNotice(gone),
      "a run that is gone": () => activateRun(app, { kind: "managed", key: gone }),
      "a tab that is gone": () => app.tabs.showTabFromPalette("gone"),
      "a project with no tab": () => app.tabs.selectProject(added),
    };
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    picks[newer]();
    await settle();
    const count = tabs().length;
    const shown = app.workspace.activeTab?.id;
    release();
    await settle();
    expect(tabs()).toHaveLength(count);
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual(said);
  });

  it.each(["older", "newer"] as const)(
    "shows the newer of two agents looked for when the %s list answers first",
    async (first) => {
      const { app, agents, backend, toasts, tabs, before } = await paneless();
      backend.live.push(running("session-2", agents.openPlain(startRequest)));
      const releaseOlder = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      const releaseNewer = backend.hold();
      await rowButton(/^Claude Code\./u).click();
      await waitFor(() => expect(backend.lists).toBe(2));
      const releases = [releaseOlder, releaseNewer];
      if (first === "newer") releases.reverse();
      releases[0]!();
      await settle();
      releases[1]!();
      await waitFor(() => expect(backend.attached).toEqual(["session-2"]));
      await settle();
      expect(tabs()).toHaveLength(before + 1);
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)!.spec).toMatchObject({
        key: agents.rows()[1]!.key,
      });
      expect(toasts).toEqual([]);
    },
  );

  // Steps within one task: from the list for the older pick, over its tab, to the row's surface.
  it.each([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])(
    "shows the agent of a notice that comes %i steps after the list for an older pick",
    async (steps) => {
      const { app, agents, backend, lifecycle, toasts } = await paneless();
      const newer = agents.openPlain(startRequest);
      backend.live.push(running("session-2", newer));
      await expect.element(rowButton(/^Claude Code\./u)).toBeVisible();
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      release();
      let step = Promise.resolve();
      for (let i = 1; i < steps; i += 1) step = step.then(() => {});
      await step;
      lifecycle.openAgentNotice(newer);
      await waitFor(() => expect(backend.attached.at(-1)).toBe("session-2"));
      await settle();
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)!.spec).toMatchObject({
        key: newer,
      });
      expect(toasts).toEqual([]);
    },
  );

  it("shows the agent picked last when a notice for it comes with its list", async () => {
    const { backend, key, lifecycle, tabs, before } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    release();
    await Promise.resolve();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(backend.attached).toEqual(["session-1"]);
    expect(tabs()).toHaveLength(before + 1);
  });

  it("shows the agent of a notice clicked before the pane of a pick in the sheet has the keyboard", async () => {
    const { app, agents, backend, lifecycle, toasts } = await paneless({ width: 540 });
    const newer = agents.openPlain(startRequest);
    backend.live.push(running("session-2", newer));
    app.windowLayout.setNavSheet(true);
    await expect.element(codexRow()).toBeVisible();
    const frames: FrameRequestCallback[] = [];
    const later = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((run) => frames.push(run));
    onTestFinished(() => later.mockRestore());
    await codexRow().click();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    // The sheet has closed, and the pane takes the keyboard in the next frame.
    expect(paneWithKeyboard()).toBeUndefined();
    const release = backend.hold();
    lifecycle.openAgentNotice(newer);
    await waitFor(() => expect(backend.lists).toBe(2));
    later.mockRestore();
    for (const run of frames) run(performance.now());
    await waitFor(() => expect(paneWithKeyboard()).toBeDefined());
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1", "session-2"]));
    await settle();
    expect(app.workspace.terminal(app.workspace.activeTab!.focused)!.spec).toMatchObject({
      key: newer,
    });
    expect(toasts).toEqual([]);
  });

  it("shows an agent picked again after another one", async () => {
    const { app, backend, tabs } = await paneless();
    await openedWork(app);
    const count = tabs().length;
    const release = backend.hold();
    await codexRow().click();
    await rowButton(/^work\./u).click();
    await codexRow().click();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(tabs()).toHaveLength(count + 1);
    expect(app.workspace.terminal(app.workspace.activeTab!.focused)!.spec).toMatchObject({
      label: "Codex",
    });
  });

  it.each(["fails", "has no such session"] as const)(
    "says nothing for a replaced pick whose list %s",
    async (how) => {
      const { app, backend, toasts } = await paneless();
      const work = await openedWork(app);
      const release = backend.hold();
      await codexRow().click();
      await rowButton(/^work\./u).click();
      if (how === "fails") backend.failure = new Error("The list did not come.");
      else backend.live.splice(0);
      release();
      await settle();
      expect(app.workspace.activeTab?.id).toBe(work.tabId);
      expect(toasts).toEqual([]);
    },
  );

  it("leaves the sheet a replaced pick was made in alone", async () => {
    const { app, backend, tabs } = await paneless({ width: 540 });
    const work = await openedWork(app);
    const count = tabs().length;
    const release = backend.hold();
    app.windowLayout.setNavSheet(true);
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    app.tabs.showTabFromPalette(work.tabId);
    release();
    await settle();
    expect(app.getState().navSheet).toBe(true);
    expect(tabs()).toHaveLength(count);
  });

  it("shows why the tab was refused", async () => {
    const { app, backend, toasts, tabs, before } = await paneless();
    const refused = vi
      .spyOn(app.workspace, "openTemplate")
      .mockReturnValue({ ok: false, reason: "There is no room" });
    await codexRow().click();
    await waitFor(() => expect(toasts).toEqual(["There is no room"]));
    refused.mockRestore();
    expect(backend.attached).toEqual([]);
    expect(tabs()).toHaveLength(before);
  });

  it("opens the session a notice names", async () => {
    const { key, backend, lifecycle } = await paneless();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it.each([0, 1])(
    "shows the last screen of the agent a notice names, which exited with %i",
    async (code) => {
      const { app, agents, backend, lifecycle, toasts } = await paneless();
      const work = await openedWork(app);
      const terminal = app.workspace.terminal(work.pane)!;
      terminal.type("juniper\r");
      terminal.type(code === 0 ? "exit\r" : `exit ${code}\r`);
      await waitFor(() => expect(terminal.getStatus()).toMatchObject({ kind: "exited", code }));
      await waitFor(() => expect(agents.rows().map((row) => row.key)).not.toContainEqual(work.key));
      expect(app.workspace.activeTab?.id).not.toBe(work.tabId);
      const starts = agents.starts.length;
      lifecycle.openAgentNotice(work.key);
      await waitFor(() => expect(app.workspace.activeTab?.id).toBe(work.tabId));
      await focusIn(work.pane);
      expect(screen(app, work.pane)).toContain("juniper");
      expect(toasts).toEqual([]);
      expect(backend.attached).toEqual([]);
      expect(agents.starts).toHaveLength(starts);
    },
  );
});

/** Lists no agent before the returned function runs, as a first list still on its way. It may fail. */
function holdFirstList(fails = false): () => void {
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  const list = fakeAgents.list.bind(fakeAgents);
  let failing = fails;
  const spy = vi.spyOn(fakeAgents, "list").mockImplementation(async (onEvent) => {
    await held;
    if (failing) {
      failing = false;
      throw new Error("Agent list unavailable");
    }
    return list(onEvent);
  });
  onTestFinished(() => spy.mockRestore());
  return release;
}

/** The keyboard in the agent "work", with no agent listed yet. */
async function beforeFirstList({ fails, ...options }: SetupOptions & { fails?: boolean } = {}) {
  const listAgents = holdFirstList(fails);
  const made = await paneless(options);
  expect(made.app.tabs.openPlainAgent(startRequest, "review", "This computer").ok).toBe(true);
  const review = await agentIn(made.app, made.app.workspace.activeTab!.id);
  const work = await openedWork(made.app);
  await page.getByRole("tab", { name: /^work/u }).click();
  await focusIn(work.pane);
  // The pick hands the pane the keyboard once more in this frame, which comes late on a busy machine.
  await new Promise((resolve) => requestAnimationFrame(resolve));
  window.tauminusSentToHost = [];
  return { ...made, listAgents, review, work };
}

/** The agents are listed at last, after a failure that Retry follows if `fails`. */
async function listedAtLast(app: Workbench, listAgents: () => void, fails: boolean) {
  listAgents();
  if (fails) {
    await vi.waitUntil(() => app.agentSessions!.getSnapshot().error !== undefined);
    app.agentSessions!.retry();
  }
  await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
  await settle();
  await settle();
}

/** A notice whose agent waits for Retry, which the keyboard can reach from beside it. */
async function atRetry() {
  const made = await beforeFirstList({ fails: true });
  made.lifecycle.openAgentNotice(made.key);
  made.listAgents();
  const retry = region().getByRole("button", { name: "Retry" });
  await expect.element(retry).toBeVisible();
  const button = retry.element();
  const beside = (step: 1 | -1) => {
    const all = Array.from(document.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(onScreen);
    all[all.findIndex((one) => one === button) + step]!.focus();
  };
  return { ...made, retry, button, beside };
}

/** As the system repeats a key held down: the test's own keyboard lets go of it after each call. */
function repeatEnter() {
  const enter = { key: "Enter", code: "Enter", keyCode: 13, repeat: true };
  document.activeElement!.dispatchEvent(
    new KeyboardEvent("keydown", { ...enter, bubbles: true, cancelable: true }),
  );
}

/** Agents with and without a pane. One with a pane needs no list that works. */
const WAITING = [
  ["no pane", "the first list", false],
  ["a pane", "the first list", false],
  ["no pane", "Retry", true],
  ["a pane", "no list", true],
] as const;

describe("a notice that arrives before the first list of agents", () => {
  it.each(["More host actions", "Retry"])(
    "tells the app at once that the click at Retry is over only for another place, pressed: %s",
    async (where) => {
      const { lifecycle } = await atRetry();
      expect(lifecycle.doneClicks).toEqual([]);
      vi.spyOn(fakeAgents, "list").mockImplementation(() => new Promise(() => {}));
      await page.getByRole("button", { name: where, exact: true }).first().click();
      await settle();
      expect(lifecycle.doneClicks).toEqual(where === "Retry" ? [] : [1]);
    },
  );

  it.each(["More host actions", "nowhere"])(
    "tells the app at once that the click is over when the person goes to %s before the first list",
    async (where) => {
      const { lifecycle, key } = await beforeFirstList();
      lifecycle.openAgentNotice(key);
      if (where !== "nowhere") await page.getByRole("button", { name: where, exact: true }).click();
      await settle();
      expect(lifecycle.doneClicks).toEqual(where === "nowhere" ? [] : [1]);
    },
  );

  it.each(WAITING)(
    "leaves the keys to Needs input opened since, for an agent with %s that %s lists",
    async (where, _by, fails) => {
      const { app, listAgents, backend, key, review, work, lifecycle } = await beforeFirstList({
        fails,
      });
      lifecycle.openAgentNotice(where === "no pane" ? key : review.key);
      await page.getByRole("button", { name: "Checking for input…" }).click();
      await waitFor(() => expect(shownFlyout()?.contains(document.activeElement)).toBe(true));
      await listedAtLast(app, listAgents, fails);
      expect(app.workspace.activeTab?.id).toBe(work.tabId);
      expect(shownFlyout()?.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{ArrowDown}{Enter}");
      await settle();
      expect([...backend.written, ...window.tauminusSentToHost!]).toEqual([]);
    },
  );

  it.each([
    ["an empty workspace", "open"],
    ["a workspace that shows none of its tabs", "open"],
    ["the last session again", "restore"],
  ] as const)("is dropped once the person opened %s", async (what, action) => {
    const store = fakeWorkspace();
    const tab = { title: "", hostId: null, projectId: "home", folder: null };
    const tree = { kind: "pane", launch: { kind: "local" } } as const;
    const kept = {
      tabs:
        what === "an empty workspace" ? [] : [{ ...tab, id: "a", kind: "terminal", tree } as const],
      activeTab: null,
    };
    const { app, listAgents, backend, key, lifecycle } = await beforeFirstList({ store });
    const last = fakeWorkspace();
    if (action === "open") {
      await store.saveNamed("Other", kept);
      app.savedWorkspaces.setWorkspaceAction("open");
    } else {
      await last.save(kept);
      last.relaunch();
      const live = backend.live.splice(0);
      await app.savedWorkspaces.restoreWorkspace(last, false);
      backend.live.push(...live);
    }
    lifecycle.openAgentNotice(key);
    const before = app.workspace.activeTab?.id;
    if (action === "open") {
      const [other] = await store.listNamed();
      await app.savedWorkspaces.openNamedWorkspace(other!.id);
      app.savedWorkspaces.setWorkspaceAction(undefined);
    } else await app.savedWorkspaces.restoreSession();
    const shown = app.workspace.activeTab!;
    expect(shown.id).not.toBe(before);
    // As the dialog does when it closes.
    await waitFor(() => {
      app.finishPick(() => app.focusShownPane());
      expect(paneView(shown.focused)?.contains(document.activeElement)).toBe(true);
    });
    window.tauminusSentToHost = [];
    await listedAtLast(app, listAgents, false);
    await userEvent.keyboard("q");
    await waitFor(() => expect([...backend.written, ...window.tauminusSentToHost!]).toEqual(["q"]));
    expect(backend.written).toEqual([]);
    expect(backend.attached).toEqual([]);
    expect(app.workspace.activeTab?.id).toBe(shown.id);
  });

  it.each(["no pane", "a pane"] as const)(
    "is dropped once the person typed, for an agent with %s",
    async (where) => {
      const { app, listAgents, backend, key, review, work, lifecycle, tabs } =
        await beforeFirstList();
      const count = tabs().length;
      lifecycle.openAgentNotice(where === "no pane" ? key : review.key);
      await userEvent.keyboard("x");
      listAgents();
      await settle();
      await settle();
      await userEvent.keyboard("y");
      await waitFor(() =>
        expect([...backend.written, ...window.tauminusSentToHost!]).toEqual(["x", "y"]),
      );
      expect(backend.written).toEqual([]);
      expect(backend.attached).toEqual([]);
      expect(tabs()).toHaveLength(count);
      expect(app.workspace.activeTab?.id).toBe(work.tabId);
      expect(app.getState().notificationTarget).toBeUndefined();
    },
  );

  it("leaves the keyboard in Find, gone to with no key or press", async () => {
    const { app, listAgents, work, lifecycle } = await beforeFirstList();
    expect(app.commands.run("terminal.find").status).toBe("ran");
    const find = page.getByRole("textbox", { name: "Find", exact: true });
    await expect.element(find).toHaveFocus();
    app.workspace.terminal(work.pane)!.focus();
    await focusIn(work.pane);
    window.tauminusSentToHost = [];
    lifecycle.openAgentNotice(work.key);
    const field = find.element();
    if (!(field instanceof HTMLElement)) throw new Error("not an HTML element");
    field.focus();
    await listedAtLast(app, listAgents, false);
    await userEvent.keyboard("dev");
    await expect.element(find).toHaveValue("dev");
    expect(window.tauminusSentToHost).toEqual([]);
    expect(lifecycle.doneClicks).toEqual([1]);
  });

  it("opens one that arrived after the typing, though an older one is stale", async () => {
    const { listAgents, backend, key, review, lifecycle } = await beforeFirstList();
    lifecycle.openAgentNotice(review.key);
    await userEvent.keyboard("x");
    lifecycle.openAgentNotice(key);
    listAgents();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it.each([
    ["opens its agent once Retry lists it", true, ["session-1"], []],
    ["says the agent has ended once Retry lists none", false, [], [ENDED]],
  ] as const)("waits while that list fails, and %s", async (_what, runs, attached, said) => {
    let fail!: () => void;
    const spy = vi.spyOn(fakeAgents, "list").mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          fail = () => reject(new Error("Agent list unavailable"));
        }),
    );
    onTestFinished(() => spy.mockRestore());
    const { app, backend, key, lifecycle, toasts } = await paneless();
    const target = runs ? key : { ...key, instance: "gone" };
    lifecycle.openAgentNotice(target);
    fail();
    await waitFor(() => expect(app.agentSessions!.getSnapshot().error).toBeDefined());
    await settle();
    expect(toasts).toEqual([]);
    expect(app.getState().notificationTarget).toEqual(target);
    app.agentSessions!.retry();
    await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
    await settle();
    await waitFor(() => expect(backend.attached).toEqual(attached));
    expect(toasts).toEqual(said);
  });

  it.each([
    ["Tab and Enter", -1, "{Tab}", "{Enter}"],
    ["Tab and Space", -1, "{Tab}", " "],
    ["Shift+Tab and Enter", 1, "{Shift>}{Tab}{/Shift}", "{Enter}"],
    ["Tab and a click", -1, "{Tab}", undefined],
    ["a click", undefined, undefined, undefined],
    ["Control pressed alone in a pane", "pane", "{Control}", "{Enter}"],
  ] as const)("waits for Retry reached with %s", async (_what, from, way, press) => {
    const { app, backend, retry, button, beside, toasts, work } = await atRetry();
    if (from === "pane") await focusIn(work.pane);
    else if (from !== undefined) beside(from);
    if (way !== undefined) await userEvent.keyboard(way);
    if (typeof from !== "number") button.focus();
    expect(document.activeElement).toBe(button);
    if (press === undefined) await retry.click();
    else await userEvent.keyboard(press);
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
    await focusIn(app.workspace.activeTab!.focused);
    await settle();
    expect(backend.attached).toEqual(["session-1"]);
    expect([...backend.written, ...window.tauminusSentToHost!]).toEqual([]);
    expect(toasts).toEqual([]);
  });

  it.each([
    ["Tab went to a pane", "pane", "Tab", {}],
    ["Enter went to a pane", "pane", "Enter", {}],
    ["Enter pressed another button", "elsewhere", "Enter", {}],
    ["a letter was typed", "retry", "x", {}],
    ["a shortcut was pressed", "retry", "Tab", { ctrlKey: true }],
  ] as const)("is dropped though Retry follows, once %s", async (_what, where, key, more) => {
    const { app, backend, retry, button, work } = await atRetry();
    if (where === "pane") await focusIn(work.pane);
    else if (where === "elsewhere")
      page.getByRole("button", { name: "Search commands" }).element().focus();
    else button.focus();
    document.activeElement!.dispatchEvent(
      new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...more }),
    );
    const shown = app.workspace.activeTab?.id;
    await retry.click();
    await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
    await settle();
    expect(backend.attached).toEqual([]);
    expect(app.workspace.activeTab?.id).toBe(shown);
  });

  it("waits for a second Retry, once the first one failed too", async () => {
    const { app, backend, retry, button } = await atRetry();
    let fail!: () => void;
    vi.spyOn(fakeAgents, "list").mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          fail = () => reject(new Error("Agent list unavailable"));
        }),
    );
    button.focus();
    await userEvent.keyboard("{Enter}");
    await expect.element(retry).not.toBeInTheDocument();
    await userEvent.keyboard("{Shift}");
    fail();
    await expect.element(retry).toBeVisible();
    await userEvent.keyboard("{Tab}");
    expect(app.getState().notificationTarget).toBeDefined();
    await retry.click();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await focusIn(app.workspace.activeTab!.focused);
  });

  it("opens its agent for Retry in the rail's flyout, all by keyboard", async () => {
    const { app, backend, key, lifecycle, listAgents } = await beforeFirstList({ fails: true });
    app.windowLayout.setSidebar({ form: "rail", width: 256 });
    lifecycle.openAgentNotice(key);
    listAgents();
    await waitFor(() => expect(app.agentSessions!.getSnapshot().error).toBeDefined());
    const rail = page.getByRole("navigation", { name: "Hosts (collapsed)" });
    rail
      .getByRole("button", { name: /^Agents/u })
      .element()
      .focus();
    await userEvent.keyboard("{Enter}");
    const agents = page.getByRole("dialog", { name: "Agent sessions on all hosts" });
    const retry = agents.getByRole("button", { name: "Retry" });
    await expect.element(retry).toBeVisible();
    for (let step = 0; step < 6 && document.activeElement !== retry.query(); step++) {
      // oxlint-disable-next-line no-await-in-loop -- one step after the other
      await userEvent.keyboard("{Tab}");
    }
    expect(document.activeElement).toBe(retry.query());
    await userEvent.keyboard("{Enter}");
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
    await focusIn(app.workspace.activeTab!.focused);
    await expect.element(agents).not.toBeInTheDocument();
    await settle();
    await focusIn(app.workspace.activeTab!.focused);
    expect([...backend.written, ...window.tauminusSentToHost!]).toEqual([]);
  });

  it.each(["Retry", "its row"] as const)(
    "does not get the Enter that is still held down from %s",
    async (from) => {
      const { app, backend, button } =
        from === "Retry" ? await atRetry() : { ...(await paneless()), button: undefined };
      window.tauminusSentToHost = [];
      (button ?? codexRow().element()).focus();
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
      await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
      await focusIn(app.workspace.activeTab!.focused);
      repeatEnter();
      // Another key pressed meanwhile does not let go of it.
      await userEvent.keyboard("{Shift}");
      repeatEnter();
      await settle();
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
      await userEvent.keyboard("{Enter}");
      repeatEnter();
      await waitFor(() => expect(backend.written).toEqual(["\r", "\r"]));
    },
  );

  it.each([
    ["still opens", ["session-1"]],
    ["is dropped for a key typed", []],
  ] as const)("%s after the page showed its own tabs", async (_what, attached) => {
    const { app, listAgents, backend, key, lifecycle } = await beforeFirstList();
    const store = fakeWorkspace();
    await store.save(
      workspaceSpecOf(app.workspace.getSnapshot(), (id) => app.workspace.terminal(id)?.spec),
    );
    lifecycle.openAgentNotice(key);
    const { choices } = app.workspace;
    // Not listed yet, or the page would show it by itself.
    const live = backend.live.splice(0);
    await app.savedWorkspaces.restoreWorkspace(store);
    backend.live.push(...live);
    expect(app.workspace.choices).toBeGreaterThan(choices);
    expect(backend.attached).toEqual([]);
    if (attached.length === 0) await userEvent.keyboard("x");
    listAgents();
    await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
    await settle();
    await waitFor(() => expect(backend.attached).toEqual(attached));
  });

  it.each(["no pane", "a pane"] as const)(
    "is dropped once a pane's question took the keyboard, for an agent with %s",
    async (where) => {
      const { app, listAgents, backend, key, review, lifecycle, toasts } = await beforeFirstList();
      let ask!: () => void;
      backend.asks = new Promise<void>((resolve) => (ask = resolve));
      expect(app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
      const shown = app.workspace.activeTab?.id;
      lifecycle.openAgentNotice(where === "no pane" ? key : review.key);
      ask();
      const field = page.getByLabelText("Password");
      await expect.element(field).toHaveFocus();
      listAgents();
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      await settle();
      await settle();
      await userEvent.keyboard("z");
      await expect.element(field).toHaveValue("z");
      expect(app.workspace.activeTab?.id).toBe(shown);
      expect(backend.attached).toEqual([]);
      expect(toasts).toEqual([ANSWER_FIRST]);
    },
  );
});

describe("what a session is called", () => {
  it("is its tab name, else its CLI, in the region, the palette and Needs input", async () => {
    const { app, agents } = await setup();
    // A pane starts its agent once it is shown.
    await show(app);
    expect(app.tabs.openPlainAgent(codex, "work", "This computer").ok).toBe(true);
    await agentIn(app, app.workspace.activeTab!.id);
    expect(app.tabs.openPlainAgent(codex, "work", "This computer").ok).toBe(true);
    await agentIn(app, app.workspace.activeTab!.id);
    // Two sessions no tab shows, and one whose CLI nobody knows.
    const lost = agents.openPlain(codex);
    agents.openPlain(codex);
    agents.restore({ hostId: null, instance: "found", runtimeId: "pty" }, null);
    agents.report(lost, { activity: "needsInput", inputKind: "permission" });
    await expect.element(rowButton(/^work\./u)).toBeVisible();
    await expect.element(rowButton(/^work \(2\)\./u)).toBeVisible();
    await waitFor(() => expect(codexRow().elements()).toHaveLength(2));
    await expect.element(rowButton(/^Agent\./u)).toBeVisible();
    await expect.element(rowButton(/\bpty\b/u)).not.toBeInTheDocument();

    await page.getByRole("button", { name: "1 needs attention", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Needs input", exact: true });
    await expect
      .element(dialog.getByRole("button", { name: /^Codex \u00b7 Codex Needs input/u }))
      .toBeVisible();
    await userEvent.keyboard("{Escape}");

    app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("agent session codex");
    await expect
      .poll(() => page.getByRole("option", { name: /^Codex/u }).elements())
      .not.toEqual([]);
    await page.getByRole("combobox").fill("pty");
    await expect.element(page.getByRole("option")).not.toBeInTheDocument();
  });

  it("is the pane's own name in the palette, not its tab's", async () => {
    const { app } = await hostRow();
    const tab = app.workspace.activeTab!;
    const agent = tab.focused;
    shellBeside(app);
    app.workspace.renameTab(tab.id, "Split work");
    app.workspace.renamePane(agent, "Reviewer");
    app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("claude code");
    await expect.element(page.getByRole("option", { name: /^Reviewer/u })).toBeVisible();
    app.workspace.renamePane(agent, "Second reader");
    await expect.element(page.getByRole("option", { name: /^Second reader/u })).toBeVisible();
    await expect
      .element(page.getByRole("option", { name: /^Split work/u }))
      .not.toBeInTheDocument();
  });

  it("is its tab's name in the palette once it exited and the pane stayed", async () => {
    const { app, agents, pane, key, tabId } = await hostRow();
    app.workspace.renameTab(tabId, "Reviewer");
    const controller = app.workspace.terminal(pane)!;
    controller.type("exit\r");
    await waitFor(() => expect(controller.getStatus().kind).toBe("exited"));
    await waitFor(() => expect(agents.rows()).toEqual([]));
    agents.restore(key, "claude-code");
    app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("agent session");
    // The tab's own entry and the agent's.
    await expect
      .poll(() => page.getByRole("option", { name: /^Reviewer/u }).elements())
      .toHaveLength(2);
  });
});

it("keeps the last screen of an agent that ended cleanly with nothing to resume", async () => {
  const { app, agents, pane, tabId } = await hostRow();
  const controller = app.workspace.terminal(pane)!;
  controller.type("echo APPLE\r");
  await waitFor(() => expect(screen(app, pane)).toMatch(/^APPLE/mu));
  controller.type("exit\r");
  await waitFor(() => expect(controller.getStatus()).toMatchObject({ kind: "exited", code: 0 }));
  await waitFor(() => expect(agents.rows()).toEqual([]));
  await settle();
  expect(controller.lostConversation).toBeUndefined();
  expect(app.workspace.activeTab?.id).toBe(tabId);
  expect(app.workspace.terminal(pane)).toBe(controller);
  expect(screen(app, pane)).toMatch(/^APPLE/mu);
});

/** The element of the pane `pane`. */
const paneView = (pane: PaneId) => document.querySelector<HTMLElement>(`[data-pane-id="${pane}"]`)!;

/** Waits until the keyboard is in the pane `pane`. */
async function focusIn(pane: PaneId) {
  await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
}

/** Splits the shown tab and goes back to its first pane. */
async function splitShown(app: Workbench) {
  const first = app.workspace.activeTab!.focused;
  const second = shellBeside(app);
  await allRunning(app, 2);
  app.workspace.focusPane(first);
  await focusIn(first);
  return { first, second };
}

/** The list comes now, and the pick made meanwhile stands. */
async function givesWay(
  { app, backend, toasts, tabs }: Awaited<ReturnType<typeof paneless>>,
  release: () => void,
) {
  await settle();
  const count = tabs().length;
  const shown = app.workspace.activeTab?.id;
  release();
  await settle();
  expect(backend.attached).toEqual([]);
  expect(tabs()).toHaveLength(count);
  expect(app.workspace.activeTab?.id).toBe(shown);
  expect(toasts).toEqual([]);
}

const searchHosts = () => page.getByRole("searchbox", { name: "Search hosts" });

/** Goes to `where`, a field as a screen reader does and the others with a press. */
async function goTo(where: string) {
  if (where === "nowhere") return;
  if (where === "Search hosts" || where === "Find") {
    const field = where === "Find" ? page.getByRole("textbox", { name: "Find" }) : searchHosts();
    const input = field.element();
    if (input instanceof HTMLElement) input.focus();
    return;
  }
  const name = where === "Needs input" ? "Nothing needs attention" : where;
  await page.getByRole("button", { name, exact: true }).click();
}

/** Goes to `target` with Tab, from the element before it. */
async function tabTo(target: Element) {
  const all = Array.from(document.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(onScreen);
  all[all.findIndex((one) => one === target) - 1]!.focus();
  await userEvent.keyboard("{Tab}");
  expect(document.activeElement).toBe(target);
}

/** Closes the page as a reload does, with nothing said about the click by that. */
async function leavePage(
  { app, lifecycle }: Pick<Awaited<ReturnType<typeof setup>>, "app" | "lifecycle">,
  shownPage: Awaited<ReturnType<typeof show>>,
) {
  const done = [...lifecycle.doneClicks];
  await shownPage.unmount();
  shells.splice(shells.indexOf(app), 1);
  app.dispose();
  expect(lifecycle.doneClicks).toEqual(done);
}

/** The first save keeps its workspace, but the answer to it never comes. */
function holdFirstAnswer(workspace: ReturnType<typeof fakeWorkspace>) {
  const save = workspace.save.bind(workspace);
  return vi.spyOn(workspace, "save").mockImplementation(async (spec) => {
    await save(spec);
    await new Promise(() => {});
  });
}

async function searchHostsShown() {
  await page.getByRole("button", { name: "More host actions" }).click();
  await page.getByRole("menuitem", { name: "Search hosts" }).click();
  // The field takes the keyboard a frame later. After a click on a notice that would be a newer choice.
  await waitFor(() => expect(document.activeElement).toBe(searchHosts().element()));
}

/** "dev" typed in Search hosts, and every host that was asked to connect. */
async function searchedDev(app: Workbench): Promise<string[]> {
  const asked: string[] = [];
  vi.spyOn(app.tabs, "connectHost").mockImplementation((host) => {
    asked.push(host.label);
    return { ok: false, reason: "Not in this test" };
  });
  await searchHostsShown();
  await userEvent.type(searchHosts(), "dev");
  return asked;
}

/** An agent asked for from there, with "dev" typed in Search hosts before. */
async function askedFrom(from: "a row" | "a notice" | "Retry") {
  if (from === "Retry") {
    const made = await atRetry();
    const connected = await searchedDev(made.app);
    // Clicked after the search, as a key typed later would drop it.
    made.lifecycle.openAgentNotice(made.key);
    let release!: () => void;
    const held = new Promise<void>((resolve) => (release = resolve));
    vi.spyOn(fakeAgents, "list").mockImplementationOnce(async (onEvent) => {
      await held;
      return fakeAgents.list(onEvent);
    });
    await made.retry.click();
    await vi.waitUntil(() => made.retry.query() === null);
    return { ...made, connected, release };
  }
  const made = await paneless();
  const connected = await searchedDev(made.app);
  const release = made.backend.hold();
  if (from === "a row") await codexRow().click();
  else made.lifecycle.openAgentNotice(made.key);
  await vi.waitUntil(() => made.backend.lists === 1);
  return { ...made, connected, release };
}

const TO_SEARCH = {
  "a click": () => searchHosts().click(),
  "Shift+Tab": async () => {
    for (let step = 0; step < 12 && document.activeElement !== searchHosts().query(); step++) {
      // oxlint-disable-next-line no-await-in-loop -- one step after the other
      await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
    }
  },
  // Its press alone does not count, as it may be about to scroll.
  "a finger": async () => {
    const field = searchHosts().element();
    if (!(field instanceof HTMLElement)) return;
    field.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch" }));
    field.focus();
    field.click();
  },
  "its menu": () => searchHostsShown(),
  // With no key and no press of the pointer.
  "a screen reader": async () => {
    const field = searchHosts().element();
    if (field instanceof HTMLElement) field.focus();
  },
};

describe("another place that takes the keyboard while an agent is looked for", () => {
  it.each([
    ["a row", "a click", []],
    ["a notice", "a click", []],
    ["Retry", "a click", []],
    ["a row", "a finger", []],
    ["Retry", "Shift+Tab", []],
    // The agent shows behind it.
    ["a row", "its menu", ["session-1"]],
    ["a notice", "its menu", ["session-1"]],
    ["Retry", "its menu", ["session-1"]],
    ["a row", "a screen reader", ["session-1"]],
    ["Retry", "a screen reader", ["session-1"]],
  ] as const)(
    "leaves Enter to Search hosts, after %s and back there with %s",
    async (from, way, attached) => {
      const { app, backend, connected, release } = await askedFrom(from);
      await TO_SEARCH[way]();
      await expect.element(searchHosts()).toHaveFocus();
      window.tauminusSentToHost = [];
      release();
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      await waitFor(() => expect(backend.attached).toEqual(attached));
      await settle();
      await settle();
      await expect.element(searchHosts()).toHaveFocus();
      await userEvent.keyboard("{Enter}");
      await settle();
      expect(connected).toEqual(["dev"]);
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
      expect(backend.attached).toEqual(attached);
    },
  );

  it.each([
    ["the dev row", "sessions"],
    ["the dev row", "agents"],
    ["More host actions", "sessions"],
    ["More host actions", "agents"],
  ] as const)(
    "leaves Enter to Search hosts, left for %s and gone back to without a click while a notice waits for the %s",
    async (via, list) => {
      let listAgents: (() => void) | undefined;
      if (list === "agents") {
        const held = new Promise<void>((resolve) => (listAgents = resolve));
        const all = fakeAgents.list.bind(fakeAgents);
        const spy = vi.spyOn(fakeAgents, "list").mockImplementation(async (onEvent) => {
          await held;
          return all(onEvent);
        });
        onTestFinished(() => spy.mockRestore());
      }
      const { app, backend, key, lifecycle } = await paneless();
      const connected = await searchedDev(app);
      const release = listAgents ?? backend.hold();
      lifecycle.openAgentNotice(key);
      if (list === "sessions") await vi.waitUntil(() => backend.lists === 1);
      else await settle();
      const field = searchHosts().element();
      const other = (
        via === "the dev row"
          ? page.getByRole("treeitem", { name: /^dev/u })
          : page.getByRole("button", { name: "More host actions" })
      ).element();
      if (!(field instanceof HTMLElement && other instanceof HTMLElement))
        throw new Error("not on the page");
      other.focus();
      field.focus();
      window.tauminusSentToHost = [];
      release();
      await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
      await settle();
      await settle();
      await expect.element(searchHosts()).toHaveFocus();
      await expect.element(searchHosts()).toHaveValue("dev");
      await userEvent.keyboard("{Enter}");
      await settle();
      expect(connected).toEqual(["dev"]);
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
    },
  );

  it.each([
    ["its row", "no pane", "a click"],
    ["its row", "no pane", "a screen reader"],
    ["its row", "a pane", "a click"],
    ["its row", "a pane", "a screen reader"],
    ["a notice", "a pane", "a click"],
    ["a notice", "a pane", "a screen reader"],
  ] as const)(
    "leaves Enter to Search hosts, gone to before the next frame, after %s for an agent with %s, with %s",
    async (from, where, way) => {
      const { app, backend, key, lifecycle } = await paneless();
      const work = where === "a pane" ? await openedWork(app) : undefined;
      const connected = await searchedDev(app);
      const field = searchHosts().element();
      const row = (work ? rowButton(/^work\./u) : codexRow()).element();
      if (!(field instanceof HTMLElement && row instanceof HTMLElement))
        throw new Error("no field");
      window.tauminusSentToHost = [];
      let went = false;
      // Once the tab of the agent is shown, and before its pane takes the keyboard in the next frame.
      const stop = app.workspace.subscribe(() => {
        if (app.workspace.activeTab?.kind !== "agent") return;
        stop();
        queueMicrotask(() => {
          went = true;
          if (way === "a click")
            field.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
          // Also where the field had the keyboard: it leaves and comes back.
          else row.focus();
          field.focus();
        });
      });
      onTestFinished(stop);
      if (from === "a notice") lifecycle.openAgentNotice(work?.key ?? key);
      else {
        row.focus();
        row.click();
      }
      await waitFor(() => expect(went).toBe(true));
      await settle();
      await settle();
      await expect.element(searchHosts()).toHaveFocus();
      // The notice showed the tab in the host tree, which empties the search.
      if (from === "a notice") await userEvent.keyboard("dev");
      await userEvent.keyboard("{Enter}");
      await settle();
      expect(connected).toEqual(["dev"]);
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
      expect(backend.attached).toEqual(work ? [] : ["session-1"]);
    },
  );

  it.each(["input", "textarea", "div"])("gives way to a click into a plain %s", async (kind) => {
    const made = await paneless();
    const field = document.createElement(kind);
    if (kind === "div") {
      field.contentEditable = "true";
      field.textContent = "Some text";
    }
    field.setAttribute("role", "textbox");
    field.setAttribute("aria-label", "Some other field");
    // Over the pane, which would get the click.
    field.style.cssText = "position: fixed; inset: 0 auto auto 0; z-index: 1000";
    document.body.append(field);
    onTestFinished(() => field.remove());
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await page.getByRole("textbox", { name: "Some other field" }).click();
    await givesWay(made, release);
    expect(document.activeElement).toBe(field);
  });

  it("leaves the next Enter to a row of the host tree clicked meanwhile", async () => {
    const made = await paneless();
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    window.tauminusSentToHost = [];
    const row = page.getByRole("treeitem", { name: /^dev/u });
    await row.click();
    await givesWay(made, release);
    await expect.element(row).toHaveFocus();
    const open = row.element().getAttribute("aria-expanded");
    await userEvent.keyboard("{Enter}");
    await waitFor(() => expect(row.element().getAttribute("aria-expanded")).not.toBe(open));
    expect([...made.backend.written, ...window.tauminusSentToHost]).toEqual([]);
  });

  it("keeps the field in which a tab is renamed meanwhile", async () => {
    const made = await paneless();
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await page
      .getByRole("tablist")
      .getByRole("button", { name: /^More actions for/u })
      .click();
    await page.getByRole("menuitem", { name: "Rename Tab…" }).click();
    const name = page.getByRole("textbox", { name: "Tab name" });
    await expect.element(name).toHaveFocus();
    await givesWay(made, release);
    await expect.element(name).toHaveFocus();
  });

  it("drops a notice from before the first list once the person clicked into a field", async () => {
    const release = holdFirstList();
    const { app, backend, key, lifecycle, toasts } = await paneless();
    const shown = app.workspace.activeTab?.id;
    lifecycle.openAgentNotice(key);
    await searchHostsShown();
    await searchHosts().click();
    release();
    await waitFor(() => expect(app.getState().notificationTarget).toBeUndefined());
    await settle();
    await settle();
    await expect.element(searchHosts()).toHaveFocus();
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual([]);
  });

  // The search gets the keyboard back as the list closes, before the pane is handed it.
  it.each([
    ["Needs input", "no pane"],
    ["Needs input", "a pane"],
    ["the palette", "no pane"],
    ["the palette", "a pane"],
  ] as const)(
    "opens the agent picked in %s over Search hosts, with the keyboard, for one with %s",
    async (from, where) => {
      const { app, agents, backend, key } = await paneless();
      const work = where === "a pane" ? await openedWork(app) : undefined;
      if (from === "Needs input")
        agents.report(work?.key ?? key, { activity: "needsInput", inputKind: "permission" });
      await searchedDev(app);
      const release = work ? undefined : backend.hold();
      const list = page.getByRole("dialog");
      if (from === "Needs input") {
        app.agentActivity.setNeedsInputOpen(true);
        await list.getByRole("button", { name: work ? /work/u : /Codex/u }).click();
      } else {
        app.setPaletteOpen(true);
        await page.getByRole("combobox").fill(work ? "work" : "codex");
        await page
          .getByRole("option", { name: work ? /work/u : /^Codex/u })
          .first()
          .click();
      }
      await vi.waitUntil(() => work || backend.lists === 1);
      release?.();
      await waitFor(() => expect(backend.attached).toEqual(work ? [] : ["session-1"]));
      await expect.element(list).not.toBeInTheDocument();
      await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
      await focusIn(app.workspace.activeTab!.focused);
    },
  );

  it("keeps the keyboard in a new field that takes it by itself, the agent opening behind", async () => {
    const { app, backend } = await paneless();
    const shown = app.workspace.activeTab?.id;
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    const field = document.body.appendChild(document.createElement("input"));
    onTestFinished(() => field.remove());
    field.focus();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(app.workspace.getSnapshot().tabs.some((tab) => tab.kind === "agent")).toBe(true);
    expect(document.activeElement).toBe(field);
  });

  it("gives way to a click in a read-only editor", async () => {
    const made = await paneless();
    const place = document.body.appendChild(document.createElement("div"));
    place.style.cssText = "position: fixed; inset: 0 0 auto auto; width: 200px; z-index: 9";
    const extensions = [EditorView.editable.of(false), lineNumbers()];
    const editor = new EditorView({ parent: place, doc: "one\ntwo", extensions });
    onTestFinished(() => {
      editor.destroy();
      place.remove();
    });
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await userEvent.click(place.querySelector(".cm-gutters")!);
    await givesWay(made, release);
  });

  it("keeps the keyboard in Search hosts when the shown tab goes by itself", async () => {
    const { app } = await paneless();
    await openedWork(app);
    await searchedDev(app);
    const shown = app.workspace.activeTab!.id;
    app.workspace.closeTab(shown);
    await waitFor(() => expect(app.workspace.activeTab?.id).not.toBe(shown));
    await waitFor(() => expect(paneView(app.workspace.activeTab!.focused)).not.toBeNull());
    await settle();
    await expect.element(searchHosts()).toHaveFocus();
  });

  it("still opens the agent when a finger scrolls the host tree", async () => {
    const { backend } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    const row = page.getByRole("treeitem", { name: /^dev/u }).element();
    row.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch" }));
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it("still opens the agent of a notice when the window comes back to a field", async () => {
    const { app, backend, key, lifecycle } = await paneless();
    await searchedDev(app);
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    // As a window does: the same element gets the focus again, from no other.
    const field = document.activeElement;
    expect(field).toBe(searchHosts().query());
    if (field instanceof HTMLElement) {
      field.blur();
      field.focus();
    }
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
    await focusIn(app.workspace.activeTab!.focused);
  });
});

describe("a tab or pane picked while an agent is looked for", () => {
  it.each([
    "a click on a tab",
    "a click in the pane already active",
    "the next-tab key",
    "the next-pane key",
    "the Tab key",
  ] as const)("gives way to %s", async (pick) => {
    const made = await paneless();
    const { app, backend } = made;
    await openedWork(app);
    const { first, second } = await splitShown(app);
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    const picks = {
      "a click on a tab": () => page.getByRole("tab", { name: /^work/u }).click(),
      "a click in the pane already active": () => userEvent.click(paneView(first)),
      "the next-tab key": () => userEvent.keyboard("{Control>}{Tab}{/Control}"),
      "the next-pane key": async () => {
        await userEvent.keyboard("{Alt>}{ArrowRight}{/Alt}");
        expect(app.workspace.activeTab?.focused).toBe(second);
      },
      "the Tab key": () => userEvent.keyboard("{Tab}"),
    };
    await picks[pick]();
    await givesWay(made, release);
  });

  it.each([
    "the shown tab chosen again",
    "the active pane chosen again",
    "the keyboard handed back to the pane",
    "a diff tab opened",
    "a file tab picked",
  ] as const)("gives way to %s, with the keyboard in a pane already", async (pick) => {
    const made = await paneless();
    const { app, backend, key, lifecycle } = made;
    const tab = app.workspace.activeTab!;
    await userEvent.click(paneView(tab.focused));
    await focusIn(tab.focused);
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    const picks = {
      "the shown tab chosen again": () => app.workspace.activateTab(tab.id),
      "the active pane chosen again": () =>
        app.workspace.focusPane(tab.focused, { focusTerminal: false }),
      "the keyboard handed back to the pane": () => app.focusActivePane(),
      "a diff tab opened": () =>
        app.workspace.openDiff({ id: "home", host: null, path: "/home/me" }, "a.txt"),
      "a file tab picked": () => app.tabs.setFileBehind("home", false),
    };
    picks[pick]();
    await givesWay(made, release);
  });

  it.each(["the active pane", "another pane"] as const)(
    "gives way to the keyboard moved into %s",
    async (where) => {
      const made = await paneless();
      const { app, backend } = made;
      const { first, second } = await splitShown(app);
      // The app has moved the keyboard once by itself.
      app.focusActivePane();
      await settle();
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      const pane = where === "the active pane" ? first : second;
      app.workspace.terminal(pane)!.focus();
      await focusIn(pane);
      await givesWay(made, release);
    },
  );

  it("leaves the keyboard and the next key in the pane picked meanwhile", async () => {
    const { app, backend } = await paneless();
    const work = await openedWork(app);
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    await page.getByRole("tab", { name: /^work/u }).click();
    await focusIn(work.pane);
    release();
    await settle();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(work.tabId);
    await focusIn(work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("y");
    await waitFor(() => expect([...backend.written, ...window.tauminusSentToHost!]).toEqual(["y"]));
    expect(backend.written).toEqual([]);
  });

  it("gives way to a tab picked on the phone", async () => {
    const original = { width: window.innerWidth, height: window.innerHeight };
    try {
      await page.viewport(390, 844);
      const made = await paneless({ width: 390 });
      const { app, backend } = made;
      await openedWork(app);
      const views = page.getByRole("navigation", { name: "Workspace views" });
      await views.getByRole("button", { name: /^Agents/u }).click();
      const release = backend.hold();
      await page
        .getByRole("main", { name: "Agents" })
        .getByRole("button", { name: /^Codex\./u })
        .click();
      await waitFor(() => expect(backend.lists).toBe(1));
      await views.getByRole("button", { name: /^Terminal/u }).click();
      await page.getByRole("button", { name: /^Show \d+ tabs$/u }).click();
      await page.getByRole("dialog").getByRole("button", { name: /^work/u }).click();
      await givesWay(made, release);
    } finally {
      await page.viewport(original.width, original.height);
    }
  });

  it("opens the agent picked again after a tab", async () => {
    const { app, backend, tabs } = await paneless();
    await openedWork(app);
    const count = tabs().length;
    const release = backend.hold();
    await codexRow().click();
    await page.getByRole("tab", { name: /^work/u }).click();
    await codexRow().click();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await settle();
    expect(backend.lists).toBe(1);
    expect(tabs()).toHaveLength(count + 1);
  });

  it("still opens the agent after the window lost the focus and got it back", async () => {
    const { app, backend, key, lifecycle } = await paneless();
    const pane = app.workspace.activeTab!.focused;
    await userEvent.click(paneView(pane));
    await focusIn(pane);
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    // As a window does: the same element gets the focus again, from no other.
    const input = app.workspace.terminal(pane)!.terminal.textarea!;
    expect(document.activeElement).toBe(input);
    input.blur();
    input.focus();
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it.each(["the active pane", "another pane"] as const)(
    "leaves the keyboard in a question %s asked by itself",
    async (where) => {
      const { app, backend, toasts } = await paneless();
      let ask!: () => void;
      backend.asks = new Promise<void>((resolve) => (ask = resolve));
      const first = app.workspace.activeTab!.focused;
      expect(app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
      const asking = app.workspace.activeTab!.focused;
      if (where === "another pane") app.workspace.focusPane(first);
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      ask();
      await focusIn(asking);
      const field = page.getByLabelText("Password");
      await expect.element(field).toHaveFocus();
      const shown = app.workspace.activeTab?.id;
      release();
      await settle();
      await settle();
      await userEvent.keyboard("z");
      await expect.element(field).toHaveValue("z");
      expect(app.workspace.activeTab?.id).toBe(shown);
      expect(backend.written).toEqual([]);
      expect(backend.attached).toEqual([]);
      expect(toasts).toEqual([ANSWER_FIRST]);
    },
  );
});

/** A password question outside every pane, in a corner that leaves the Agents rows free. */
const askOutside = () =>
  render(
    <div style={{ position: "relative", width: 300, height: 240 }}>
      <PromptDialog
        prompt={{ kind: "password", endpoint: "me@dev" }}
        onAnswer={vi.fn<() => void>()}
      />
    </div>,
  );

/** A question with the keyboard, then a Codex notice whose session list is held. */
async function heldAfterQuestion() {
  const made = await paneless();
  await askOutside();
  await expect.element(page.getByLabelText("Password")).toHaveFocus();
  const release = made.backend.hold();
  made.lifecycle.openAgentNotice(made.key);
  await waitFor(() => expect(made.backend.lists).toBe(1));
  return { ...made, release };
}

describe("a question of a connection while an agent is looked for", () => {
  it("keeps the keyboard outside the panes too, as in the Inspector", async () => {
    const { app, backend, toasts } = await paneless();
    const shown = app.workspace.activeTab?.id;
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    await askOutside();
    const field = page.getByLabelText("Password");
    await expect.element(field).toHaveFocus();
    release();
    await settle();
    await settle();
    await userEvent.keyboard("z");
    await expect.element(field).toHaveValue("z");
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual([ANSWER_FIRST]);
  });

  it("keeps the keyboard when it was asked before and gets it meanwhile", async () => {
    const { app, backend, toasts } = await paneless();
    await askOutside();
    const shown = app.workspace.activeTab?.id;
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    const field = page.getByLabelText("Password");
    await field.click();
    await expect.element(field).toHaveFocus();
    release();
    await settle();
    await settle();
    await userEvent.keyboard("z");
    await expect.element(field).toHaveValue("z");
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    // The click was the person's own pick, so nothing is said.
    expect(toasts).toEqual([]);
  });

  it("gives way to a press on its text, before the click", async () => {
    const { app, backend, release, toasts } = await heldAfterQuestion();
    const shown = app.workspace.activeTab?.id;
    const text = page.getByText("Password for me@dev").element().getBoundingClientRect();
    const mouse = (type: "mousePressed" | "mouseReleased") =>
      cdp().send("Input.dispatchMouseEvent", {
        type,
        x: text.x + 4,
        y: text.y + text.height / 2,
        button: "left",
        clickCount: 1,
      });
    await mouse("mousePressed");
    onTestFinished(async () => {
      await mouse("mouseReleased");
    });
    // The button is still held, as by a person who copies the text.
    release();
    await settle();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual([]);
  });

  it("gives way to a click without a press, as a screen reader can make it", async () => {
    const { app, backend, release, toasts } = await heldAfterQuestion();
    const shown = app.workspace.activeTab?.id;
    const text = page.getByText("Password for me@dev").element();
    if (text instanceof HTMLElement) text.click();
    release();
    await settle();
    await settle();
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
    expect(toasts).toEqual([]);
  });

  it("stops a notice clicked after it was asked in a modal", async () => {
    const { app, backend, key, lifecycle, toasts } = await paneless();
    const shown = app.workspace.activeTab?.id;
    await render(
      <Dialog title="Add project" onClose={vi.fn<() => void>()}>
        <input data-autofocus aria-label="Folder" />
        <PromptDialog
          prompt={{ kind: "password", endpoint: "me@dev" }}
          onAnswer={vi.fn<() => void>()}
        />
      </Dialog>,
    );
    const field = page.getByLabelText("Password");
    field.element().focus();
    await expect.element(field).toHaveFocus();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(toasts).toEqual([ANSWER_FIRST]));
    await settle();
    await userEvent.keyboard("z");
    await expect.element(field).toHaveValue("z");
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
  });

  it("does not hide that the agent of a notice has ended, also with a question in a modal", async () => {
    const { lifecycle, toasts } = await paneless();
    await render(
      <Dialog title="Add project" onClose={vi.fn<() => void>()}>
        <PromptDialog
          prompt={{ kind: "password", endpoint: "me@dev" }}
          onAnswer={vi.fn<() => void>()}
        />
      </Dialog>,
    );
    await expect.element(page.getByLabelText("Password")).toHaveFocus();
    lifecycle.openAgentNotice({ hostId: null, instance: "plain:gone", runtimeId: "pty" });
    await waitFor(() => expect(toasts).toEqual(["This agent session has ended"]));
  });

  it("does not hide that the agent has ended", async () => {
    const { backend, toasts } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    await askOutside();
    await expect.element(page.getByLabelText("Password")).toHaveFocus();
    backend.live.splice(0);
    release();
    await waitFor(() => expect(toasts).toEqual(["No running terminal was found for this agent."]));
  });

  it("does not stop a notice clicked after it was asked", async () => {
    const { app, backend, key, lifecycle } = await paneless();
    backend.asks = Promise.resolve();
    expect(app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
    await expect.element(page.getByLabelText("Password")).toHaveFocus();
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });
});

/** Types into the shown password question, and gives its field without keeping it. */
async function typedSecret(): Promise<WeakRef<Element>> {
  const field = document.querySelector('[data-connect-question] input[type="password"]')!;
  await waitFor(() => expect(document.activeElement === field).toBe(true));
  await userEvent.keyboard("dummy");
  expect(field).toHaveValue("dummy");
  return new WeakRef(field);
}

/** Takes a question down. React itself keeps a text field that goes while it has the keyboard. */
async function cancelled(asked: { unmount: () => Promise<void> }): Promise<void> {
  if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  await asked.unmount();
}

/** Waits until nothing holds the field any more. */
const isGone = (field: WeakRef<Element>) =>
  waitFor(async () => {
    await cdp().send("HeapProfiler.collectGarbage");
    expect(field.deref() === undefined).toBe(true);
  });

describe("a question cancelled after a notice was clicked", () => {
  it("is not kept, with what was typed, when it stopped the notice", async () => {
    const { backend, key, lifecycle, toasts } = await paneless();
    const asked = await render(
      <Dialog title="Add project" onClose={vi.fn<() => void>()}>
        <PromptDialog
          prompt={{ kind: "password", endpoint: "me@dev" }}
          onAnswer={vi.fn<() => void>()}
        />
      </Dialog>,
    );
    const field = await typedSecret();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(toasts).toEqual([ANSWER_FIRST]));
    await cancelled(asked);
    await isGone(field);
    expect(backend.attached).toEqual([]);
  });

  it("is not kept, with what was typed, when the agent opened", async () => {
    const { backend, key, lifecycle } = await paneless();
    const asked = await askOutside();
    const field = await typedSecret();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await cancelled(asked);
    await isGone(field);
  });

  it("is not kept while the agent is still looked for, and a newer one keeps its first key", async () => {
    const { app, backend, key, lifecycle, toasts } = await paneless();
    const shown = app.workspace.activeTab?.id;
    const asked = await askOutside();
    const field = await typedSecret();
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    await cancelled(asked);
    await isGone(field);
    await askOutside();
    const newer = page.getByLabelText("Password");
    await expect.element(newer).toHaveFocus();
    release();
    await waitFor(() => expect(toasts).toEqual([ANSWER_FIRST]));
    await settle();
    await userEvent.keyboard("z");
    await expect.element(newer).toHaveValue("z");
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.attached).toEqual([]);
  });
});

/** A Codex notice whose session list is held, with the keyboard already in the shown pane. */
async function heldFromPane() {
  const made = await paneless();
  const pane = made.app.workspace.activeTab!.focused;
  await allRunning(made.app, 1);
  made.app.workspace.terminal(pane)!.focus();
  await focusIn(pane);
  const release = made.backend.hold();
  made.lifecycle.openAgentNotice(made.key);
  await waitFor(() => expect(made.backend.lists).toBe(1));
  const input = made.app.workspace.terminal(pane)!.terminal.textarea!;
  return { ...made, pane, input, release };
}

/** A pane beside the shown one asks `question`, then the held Codex row is clicked. */
async function heldWithQuestion(question?: PromptKind) {
  const made = await paneless();
  if (question) made.backend.question = question;
  let ask!: () => void;
  made.backend.asks = new Promise<void>((resolve) => (ask = resolve));
  expect(made.app.workspace.split("row", { kind: "local", project: "home" }).ok).toBe(true);
  const asking = made.app.workspace.activeTab!.focused;
  const release = made.backend.hold();
  await codexRow().click();
  await waitFor(() => expect(made.backend.lists).toBe(1));
  ask();
  // The question takes the keyboard by itself.
  await waitFor(() => expect(document.activeElement?.closest("dialog")).toBeTruthy());
  return { ...made, asking, release };
}

describe("what the person does in a pane while an agent is looked for", () => {
  it("keeps both keys of a word in the pane typed into", async () => {
    const { app, backend, key, lifecycle } = await paneless();
    const work = await openedWork(app);
    await page.getByRole("tab", { name: /^work/u }).click();
    await focusIn(work.pane);
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    window.tauminusSentToHost = [];
    await userEvent.keyboard("x");
    release();
    await settle();
    await settle();
    await userEvent.keyboard("y");
    await waitFor(() =>
      expect([...backend.written, ...window.tauminusSentToHost!]).toEqual(["x", "y"]),
    );
    expect(backend.written).toEqual([]);
    expect(backend.attached).toEqual([]);
    expect(app.workspace.activeTab?.id).toBe(work.tabId);
  });

  it("keeps both keys of a password in the prompt that took the keyboard itself", async () => {
    const { backend, release } = await heldWithQuestion();
    const field = page.getByLabelText("Password");
    await expect.element(field).toHaveFocus();
    await userEvent.keyboard("x");
    release();
    await settle();
    await settle();
    await userEvent.keyboard("y");
    await expect.element(field).toHaveValue("xy");
    expect(backend.written).toEqual([]);
    expect(backend.attached).toEqual([]);
  });

  it("gives way to a key in a host key question", async () => {
    const made = await heldWithQuestion({
      kind: "unknownHostKey",
      host: "dev.test",
      port: 22,
      algorithm: "ssh-ed25519",
      fingerprint: "SHA256:abc",
      certificateExpected: false,
    });
    await userEvent.keyboard("{Tab}");
    await givesWay(made, made.release);
    expect(document.activeElement?.closest("dialog")).toBeTruthy();
  });

  it("gives way to a key in a paste question", async () => {
    const made = await paneless();
    const { app, backend, key, lifecycle } = made;
    const pane = app.workspace.activeTab!.focused;
    await allRunning(app, 1);
    app.workspace.terminal(pane)!.type("one\ntwo\n", { paste: true });
    await expect.element(page.getByTestId("paste-dialog")).toBeVisible();
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    await userEvent.keyboard("a");
    await givesWay(made, release);
  });

  it.each([
    [
      "a paste",
      () => {
        const clipboardData = new DataTransfer();
        clipboardData.setData("text/plain", "ls");
        return new ClipboardEvent("paste", { bubbles: true, clipboardData });
      },
    ],
    ["an IME composition", () => new CompositionEvent("compositionstart", { bubbles: true })],
    ["a drop", () => new DragEvent("drop", { bubbles: true, cancelable: true })],
    ["a turn of the wheel", () => new WheelEvent("wheel", { bubbles: true, deltaY: 100 })],
  ] as const)("gives way to %s", async (_, input) => {
    const made = await heldFromPane();
    made.input.dispatchEvent(input());
    await givesWay(made, made.release);
    expect(made.backend.written).toEqual([]);
  });

  it("gives way to a key in a pane that types to the others too", async () => {
    const made = await paneless();
    const { app, backend, key, lifecycle } = made;
    const { first, second } = await splitShown(app);
    app.terminalInput.broadcast.set([first, second]);
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    await userEvent.keyboard("a");
    await givesWay(made, release);
  });

  it("cancels nothing for what the terminal answers by itself", async () => {
    const { app, backend, pane, input, release } = await heldFromPane();
    const { terminal } = app.workspace.terminal(pane)!;
    window.tauminusSentToHost = [];
    // Focus reports on, then the queries a program makes.
    await new Promise<void>((done) => terminal.write("\u001b[?1004h\u001b[c", done));
    input.blur();
    input.focus();
    await waitFor(() => {
      const sent = window.tauminusSentToHost!.join("");
      expect(sent).toContain("\u001b[I");
      expect(sent).toContain("\u001b[?");
    });
    const cols = terminal.cols;
    const frame = document
      .querySelector("[data-pane-id]")!
      .closest<HTMLElement>("body > div > div");
    frame!.style.width = "900px";
    await waitFor(() => expect(terminal.cols).toBeLessThan(cols));
    release();
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it.each(["{Enter}", " "])("still opens the agent picked with the key %j", async (press) => {
    const { backend } = await paneless();
    codexRow().element().focus();
    await userEvent.keyboard(press);
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
  });

  it.each([
    ["a key of the bar", () => page.getByRole("button", { name: "Tab", exact: true }).click()],
    ["a word in the command field", () => page.getByLabelText("Command").fill("ls")],
  ] as const)("gives way on the phone to %s", async (_, act) => {
    const original = { width: window.innerWidth, height: window.innerHeight };
    try {
      await page.viewport(390, 844);
      const made = await paneless({ width: 390 });
      const { backend } = made;
      const views = page.getByRole("navigation", { name: "Workspace views" });
      await views.getByRole("button", { name: /^Agents/u }).click();
      const release = backend.hold();
      await page
        .getByRole("main", { name: "Agents" })
        .getByRole("button", { name: /^Codex\./u })
        .click();
      await waitFor(() => expect(backend.lists).toBe(1));
      await views.getByRole("button", { name: /^Terminal/u }).click();
      await act();
      await givesWay(made, release);
    } finally {
      await page.viewport(original.width, original.height);
    }
  });
});

/** A page in a narrow window or, at 390 px, on the phone, with one agent in a pane and one without. */
async function narrow(width: 390 | 540, waits: boolean, fails = false) {
  const original = { width: window.innerWidth, height: window.innerHeight };
  onTestFinished(() => page.viewport(original.width, original.height));
  if (width === 390) await page.viewport(390, 844);
  const listAgents = waits ? holdFirstList(fails) : () => {};
  const made = await paneless({ width });
  const work = await openedWork(made.app);
  window.tauminusSentToHost = [];
  const click = (where: "no pane" | "a pane") =>
    made.lifecycle.openAgentNotice(where === "no pane" ? made.key : work.key);
  /** The agent of the notice is shown and takes the next key. */
  const takesKeys = async (where: "no pane" | "a pane") => {
    await waitFor(() =>
      expect(
        made.app.workspace.terminal(made.app.workspace.activeTab!.focused)?.spec,
      ).toMatchObject({ key: where === "no pane" ? made.key : work.key }),
    );
    await focusIn(made.app.workspace.activeTab!.focused);
    await userEvent.keyboard("y");
    const sent = where === "no pane" ? made.backend.written : window.tauminusSentToHost!;
    await waitFor(() => expect(sent).toEqual(["y"]));
    expect(made.backend.attached).toEqual(where === "no pane" ? ["session-1"] : []);
  };
  return { ...made, work, listAgents, click, takesKeys };
}

const views = () => page.getByRole("navigation", { name: "Workspace views" });
const view = (name: string) => views().getByRole("button", { name: new RegExp(`^${name}`, "u") });

describe("a notice clicked behind the navigation", () => {
  it.each([
    ["no pane", "at once", false, false],
    ["a pane", "at once", false, false],
    ["no pane", "with the first list", true, false],
    ["a pane", "with the first list", true, false],
    ["no pane", "with Retry", true, true],
    ["a pane", "though the first list fails", true, true],
  ] as const)(
    "puts the sidebar sheet away for an agent with %s, %s",
    async (where, _when, waits, fails) => {
      const { app, listAgents, click, takesKeys } = await narrow(540, waits, fails);
      app.windowLayout.setNavSheet(true);
      const sheet = page.getByRole("dialog", { name: "Sidebar" });
      await expect.element(sheet).toBeVisible();
      click(where);
      if (waits) await listedAtLast(app, listAgents, fails);
      await takesKeys(where);
      expect(app.getState().navSheet).toBe(false);
      await expect.element(sheet).not.toBeInTheDocument();
    },
  );

  it.each(["no pane", "a pane"] as const)(
    "puts the sidebar sheet away with the keyboard in its Search hosts, for an agent with %s",
    async (where) => {
      const { app, click, takesKeys } = await narrow(540, false);
      app.windowLayout.setNavSheet(true);
      const sheet = page.getByRole("dialog", { name: "Sidebar" });
      await expect.element(sheet).toBeVisible();
      await searchHostsShown();
      await expect.element(searchHosts()).toHaveFocus();
      click(where);
      await takesKeys(where);
      expect(app.getState().navSheet).toBe(false);
      await expect.element(sheet).not.toBeInTheDocument();
    },
  );

  it.each([
    ["the sidebar sheet", 540],
    ["the phone's Agents", 390],
  ] as const)("opens its agent for Retry in %s, by keyboard", async (_where, width) => {
    const { app, listAgents, click, takesKeys } = await narrow(width, true, true);
    click("no pane");
    listAgents();
    await waitFor(() => expect(app.agentSessions!.getSnapshot().error).toBeDefined());
    const way = width === 540 ? page.getByRole("button", { name: "Show hosts" }) : view("Agents");
    way.element().focus();
    await userEvent.keyboard("{Enter}");
    const retry = page.getByRole("button", { name: "Retry", exact: true });
    await expect.element(retry).toBeVisible();
    retry.element().focus();
    await userEvent.keyboard("{Enter}");
    await takesKeys("no pane");
    expect(app.getState().navSheet).toBe(false);
    expect(app.agentActivity.phoneTerminalVisible).toBe(true);
  });

  it.each(["no pane", "a pane"] as const)(
    "leaves a sidebar sheet opened since the click open, for an agent with %s",
    async (where) => {
      const { app, backend, listAgents, click } = await narrow(540, true);
      click(where);
      app.windowLayout.setNavSheet(true);
      const sheet = page.getByRole("dialog", { name: "Sidebar" });
      await waitFor(() => expect(sheet.query()?.contains(document.activeElement)).toBe(true));
      await listedAtLast(app, listAgents, false);
      expect(app.getState().navSheet).toBe(true);
      expect(sheet.query()?.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("y");
      await settle();
      expect([...backend.written, ...window.tauminusSentToHost!]).toEqual([]);
    },
  );

  it.each(
    (["Agents", "More", "Hosts", "New tab"] as const).flatMap((from) =>
      (["no pane", "a pane"] as const).map((where) => [from, where] as const),
    ),
  )("goes from the phone's %s to the terminal, for an agent with %s", async (from, where) => {
    const { app, click, takesKeys } = await narrow(390, false);
    if (from === "New tab")
      await page.getByRole("button", { name: "New tab", exact: true }).click();
    else await view(from).click();
    await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(false));
    click(where);
    await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(true));
    await expect.element(view("Terminal")).toHaveAttribute("aria-current", "page");
    await takesKeys(where);
  });

  it.each([
    ["More", ["More"]],
    ["Agents", ["More", "Agents"]],
    ["Hosts", ["Hosts"]],
  ] as const)("leaves the phone's %s open, gone to since the click", async (shown, visits) => {
    const { app, listAgents, click } = await narrow(390, true);
    await view("Agents").click();
    click("a pane");
    for (const name of visits) {
      // oxlint-disable-next-line no-await-in-loop -- one screen after the other
      await view(name).click();
    }
    await listedAtLast(app, listAgents, false);
    await expect.element(view(shown)).toHaveAttribute("aria-current", "page");
    expect(app.agentActivity.phoneTerminalVisible).toBe(false);
  });
});

describe("a notice clicked on the phone", () => {
  it("leaves New tab open, gone to since", async () => {
    const { app, listAgents, click } = await narrow(390, true);
    click("a pane");
    await page.getByRole("button", { name: "New tab", exact: true }).click();
    await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(false));
    await listedAtLast(app, listAgents, false);
    expect(app.agentActivity.phoneTerminalVisible).toBe(false);
  });

  it("leaves Hosts open, shown since for a lost connection", async () => {
    const { app, listAgents, click } = await narrow(390, true);
    click("a pane");
    app.windowLayout.showTree();
    await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(false));
    await listedAtLast(app, listAgents, false);
    expect(app.agentActivity.phoneTerminalVisible).toBe(false);
    expect(app.getState().navSheet).toBe(true);
  });

  it("opens its agent behind for a person who went to Hosts and back to Terminal", async () => {
    const { app, backend, listAgents, click } = await narrow(390, true);
    const shown = app.workspace.activeTab?.id;
    click("no pane");
    await view("Hosts").click();
    await view("Terminal").click();
    await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(true));
    await listedAtLast(app, listAgents, false);
    // Those presses were newer choices: the agent's tab is not shown and takes no key.
    expect(backend.attached).toEqual(["session-1"]);
    expect(app.workspace.activeTab?.id).toBe(shown);
    await userEvent.keyboard("y");
    await settle();
    expect(backend.written).toEqual([]);
  });
});

/** Of the first list, which comes once the person did something else. */
async function dropped(
  { app, listAgents, backend }: Awaited<ReturnType<typeof beforeFirstList>>,
  tabId: string | undefined,
) {
  await listedAtLast(app, listAgents, false);
  expect(app.workspace.activeTab?.id).toBe(tabId);
  expect(backend.attached).toEqual([]);
}

describe("a notice that waits", () => {
  it("opens the pane its agent is in, though the list fails", async () => {
    const { app, listAgents, review, work, lifecycle } = await beforeFirstList({ fails: true });
    lifecycle.openAgentNotice(review.key);
    await settle();
    expect(app.workspace.activeTab?.id).toBe(work.tabId);
    listAgents();
    await waitFor(() => expect(app.workspace.activeTab?.focused).toBe(review.pane));
    await focusIn(review.pane);
    expect(app.agentSessions!.getSnapshot().error).toBeDefined();
    expect(app.getState().notificationTarget).toBeUndefined();
  });

  it("gives way to Start opened since", async () => {
    const made = await beforeFirstList();
    const { app, key, lifecycle, work } = made;
    lifecycle.openAgentNotice(key);
    app.savedWorkspaces.openStart();
    await dropped(made, work.tabId);
    expect(app.start.getSnapshot().open).toBe(true);
  });

  it("gives way to a project with no tab picked since", async () => {
    const made = await beforeFirstList();
    const { app, projects, key, lifecycle } = made;
    projects.setFolder({ host: null, path: "/srv/bare" });
    const { added } = await app.projects.add({ host: null, path: "/srv/bare", name: "Bare" });
    lifecycle.openAgentNotice(key);
    app.tabs.selectProject(added);
    await dropped(made, undefined);
    expect(app.getState().pickedProject).toBe(added.id);
  });

  it.each(["before", "while"] as const)(
    "gives way to Restore session, clicked %s it loads",
    async (when) => {
      const made = await beforeFirstList();
      const { app, backend, key, lifecycle } = made;
      const last = fakeWorkspace();
      const tab = { title: "", hostId: null, projectId: "home", folder: null };
      const tree = { kind: "pane", launch: { kind: "local" } } as const;
      await last.save({ tabs: [{ ...tab, id: "a", kind: "terminal", tree }], activeTab: "a" });
      last.relaunch();
      const live = backend.live.splice(0);
      await app.savedWorkspaces.restoreWorkspace(last, false);
      backend.live.push(...live);
      const shown = app.workspace.activeTab?.id;
      const release = backend.hold();
      if (when === "before") lifecycle.openAgentNotice(key);
      const restoring = app.savedWorkspaces.restoreSession();
      if (when === "before") await dropped(made, shown);
      else lifecycle.openAgentNotice(key);
      release();
      await restoring;
      const restored = app.workspace.activeTab?.id;
      if (when === "while") await dropped(made, restored);
      await settle();
      expect(backend.attached).toEqual([]);
      expect(app.workspace.activeTab?.id).not.toBe(shown);
      expect(app.workspace.activeTab?.kind).toBe("terminal");
    },
  );

  it("leaves a screen opened from the phone's More since", async () => {
    const { app, listAgents, click } = await narrow(390, true);
    await view("More").click();
    click("a pane");
    await page.getByRole("button", { name: "Transfers", exact: true }).click();
    const heading = page.getByRole("heading", { level: 1, name: "Transfers" });
    await expect.element(heading).toBeVisible();
    await listedAtLast(app, listAgents, false);
    await expect.element(heading).toBeVisible();
    expect(app.agentActivity.phoneTerminalVisible).toBe(false);
  });
});

const openMenu = () => document.querySelector('[role="menu"]');

/** The dialog holds the keyboard, before and after the late session came. */
async function keepsFocus(dialog: () => Element | null | undefined, release: () => void) {
  await waitFor(() => expect(dialog()?.contains(document.activeElement)).toBe(true));
  release();
  await settle();
  await settle();
  expect(dialog()?.contains(document.activeElement)).toBe(true);
}

/** A second agent that asks for something, so Needs input has a flyout to open. */
async function withFlyout() {
  const made = await paneless();
  made.agents.report(made.agents.openPlain(startRequest), {
    activity: "needsInput",
    inputKind: "permission",
  });
  return made;
}

const trigger = () => page.getByRole("button", { name: "1 needs attention", exact: true });
const flyout = () => page.getByRole("dialog", { name: "Needs input", exact: true });
const shownFlyout = () => flyout().query();

describe("a menu that was open before a notice", () => {
  it.each([
    ["an agent", "no pane"],
    ["an agent", "a pane"],
    ["This computer", "no pane"],
    ["This computer", "a pane"],
  ] as const)(
    "closes as the keyboard goes to the pane, for the menu of %s and an agent with %s",
    async (row, where) => {
      const { app, backend, key, lifecycle } = await paneless();
      const work = await openedWork(app);
      if (row === "an agent") await rowButton(/^Codex\./u).click({ button: "right" });
      else await page.getByRole("button", { name: `More actions for ${row}` }).click();
      await waitFor(() => expect(openMenu()?.contains(document.activeElement)).toBe(true));
      window.tauminusSentToHost = [];
      lifecycle.openAgentNotice(where === "no pane" ? key : work.key);
      await waitFor(() => expect(app.workspace.activeTab?.kind).toBe("agent"));
      const { focused } = app.workspace.activeTab!;
      expect(focused === work.pane).toBe(where === "a pane");
      await focusIn(focused);
      await waitFor(() => expect(openMenu()).toBeNull());
      await settle();
      await focusIn(focused);
      expect(backend.attached).toEqual(where === "no pane" ? ["session-1"] : []);
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
    },
  );
});

describe("a dialog opened while an agent is looked for", () => {
  it("keeps the keyboard when the session gets a new tab", async () => {
    const { app, backend, tabs, before } = await withFlyout();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    await trigger().click();
    await keepsFocus(shownFlyout, release);
    expect(backend.attached).toEqual(["session-1"]);
    expect(tabs()).toHaveLength(before + 1);
    expect(app.workspace.activeTab?.kind).not.toBe("agent");
    await expect.element(flyout()).toBeVisible();
  });

  it("keeps the keyboard when the shown pane took the session meanwhile", async () => {
    const { app, backend } = await withFlyout();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    expect(
      app.workspace.openTemplate(
        { kind: "pane", spec: { kind: "local", project: "home" }, session: "session-1" },
        HOME_TERMINAL,
      ).ok,
    ).toBe(true);
    const taken = app.workspace.activeTab!.focused;
    await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
    await trigger().click();
    await keepsFocus(shownFlyout, release);
    expect(app.workspace.activeTab?.focused).toBe(taken);
    await expect.element(flyout()).toBeVisible();
  });

  it.each(["a new tab", "the pane that attached while the list failed"] as const)(
    "keeps the keys when it is a menu and the session gets %s",
    async (where) => {
      const made =
        where === "the pane that attached while the list failed"
          ? await restoredAttaching()
          : { ...(await paneless()), attach: undefined };
      const { app, agents, backend } = made;
      agents.openPlain(startRequest);
      const release = made.attach ? made.release : backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      await made.attach?.();
      await rowButton(/^Claude Code\./u).click({ button: "right" });
      window.tauminusSentToHost = [];
      await keepsFocus(openMenu, release);
      expect(app.workspace.activeTab?.kind).not.toBe("agent");
      await userEvent.keyboard("{ArrowDown}");
      expect(openMenu()?.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{Enter}");
      await settle();
      expect([...backend.written, ...window.tauminusSentToHost]).toEqual([]);
      expect(backend.attached).toEqual(["session-1"]);
    },
  );

  it("keeps the keys when it is a menu over Start", async () => {
    const { app, backend, key, lifecycle } = await paneless();
    app.savedWorkspaces.openStart();
    const release = backend.hold();
    lifecycle.openAgentNotice(key);
    await waitFor(() => expect(backend.lists).toBe(1));
    await page.getByRole("button", { name: "tauminus", exact: true }).click();
    await keepsFocus(openMenu, release);
    await settle();
    // No tab is shown behind it, so Start stays.
    expect(app.start.getSnapshot().open).toBe(true);
    await userEvent.keyboard("{ArrowDown}");
    expect(openMenu()?.contains(document.activeElement)).toBe(true);
    expect(backend.attached).toEqual(["session-1"]);
    expect(backend.written).toEqual([]);
  });

  it.each(["no pane", "a pane"] as const)(
    "keeps the keyboard when it opens as a notice shows the phone's terminal, for an agent with %s",
    async (where) => {
      const { app, backend, click } = await narrow(390, false);
      await view("Agents").click();
      await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(false));
      const dialog = document.createElement("div");
      dialog.setAttribute("role", "dialog");
      const button = dialog.appendChild(document.createElement("button"));
      // Runs once the terminal is shown, and before the next frame.
      const shown = new MutationObserver(() => {
        if (view("Terminal").element().getAttribute("aria-current") !== "page") return;
        shown.disconnect();
        document.body.append(dialog);
        button.focus();
      });
      onTestFinished(() => {
        shown.disconnect();
        dialog.remove();
      });
      shown.observe(document.body, { attributes: true, childList: true, subtree: true });
      click(where);
      await waitFor(() => expect(dialog.isConnected).toBe(true));
      await waitFor(() => expect(app.agentActivity.phoneTerminalVisible).toBe(true));
      await settle();
      await settle();
      expect(dialog.contains(document.activeElement)).toBe(true);
      expect(backend.attached).toEqual(where === "no pane" ? ["session-1"] : []);
    },
  );

  it("keeps the keyboard when it opens once the tab is shown, before the next frame", async () => {
    const { app, backend } = await paneless();
    const release = backend.hold();
    await codexRow().click();
    await waitFor(() => expect(backend.lists).toBe(1));
    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    const button = dialog.appendChild(document.createElement("button"));
    const stop = app.workspace.subscribe(() => {
      if (app.workspace.activeTab?.kind !== "agent") return;
      stop();
      queueMicrotask(() => {
        document.body.append(dialog);
        button.focus();
      });
    });
    try {
      release();
      await waitFor(() => expect(dialog.isConnected).toBe(true));
      await settle();
      await settle();
      expect(dialog.contains(document.activeElement)).toBe(true);
    } finally {
      dialog.remove();
    }
  });
});
