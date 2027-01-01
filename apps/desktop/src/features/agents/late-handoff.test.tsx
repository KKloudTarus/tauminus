// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// An agent asked for, and the person goes on before it shows: the next Enter goes where they went,
// never to the agent, which may wait for a permission. Host and agents are fakes, the rest is real.

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";
import { EditorView } from "@codemirror/view";

import { Workbench } from "@/app/workbench.ts";
import { Root } from "@/app/Root.tsx";
import { EditorStore, type EditorFiles } from "@/features/editor/editor-store.ts";
import { AUTO_SAVE_DELAY_MS } from "@/features/editor/save-state.ts";
import { InspectorStore } from "@/features/inspector/inspector-store.ts";
import { tauriInspector } from "@/ipc/inspector.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { FakeObservedAgents } from "@/ipc/fake-observed-agents.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { fakeAgents, fakeStartOrder } from "@/ipc/fake-agents.ts";
import { agentKeyId, type AgentKeyView } from "@/ipc/agents.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import type { LiveSessionView } from "@/ipc/index.ts";
import { type SessionClient, SessionCommandError } from "@/ipc/sessions.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import { type PaneId, paneIds } from "@/features/workspace/layout.ts";
import { HOME_TERMINAL, MAX_PANES_PER_TAB } from "@/features/workspace/workspace.ts";
import { sharesOf } from "@/features/workspace/share.ts";

const shells: Workbench[] = [];
beforeEach(() => fakeAgents.reset());
afterEach(async () => {
  // An open the fake host is still answering would log into the next test.
  await new Promise((resolve) => setTimeout(resolve, 60));
  for (const made of shells.splice(0)) made.dispose();
});

const SIZE = { cols: 80, rows: 24 };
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
const codex = { ...startRequest, cli: "codex" };

/** The session of the agent `key` as the backend lists it, in `project` (Home when null). */
function running(id: string, key: AgentKeyView, project: string | null = null): LiveSessionView {
  return {
    id,
    kind: "local",
    hostId: key.hostId,
    outlives: false,
    runsAgent: true,
    agent: { key, cli: "codex", project, conversation: null },
    end: null,
    seen: false,
  };
}

/** A backend with sessions that no pane of this page has; a held list answers late. */
class Listed {
  readonly live: LiveSessionView[] = [];
  readonly attached: string[] = [];
  lists = 0;
  #held: Promise<void> = Promise.resolve();
  /** What the attached sessions were sent. */
  readonly written: string[] = [];

  /** Holds every later answer until the returned function runs. */
  hold(): () => void {
    let release!: () => void;
    this.#held = new Promise<void>((resolve) => (release = resolve));
    return release;
  }

  readonly client: SessionClient = {
    ...fakeSessions,
    list: async () => {
      this.lists += 1;
      await this.#held;
      return [...this.live];
    },
    attach: async (id, events) => {
      this.attached.push(id);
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

/** Everything any terminal of the page was sent since the test began to count. */
const sentToTerminals = (backend: Listed) => [
  ...backend.written,
  ...(window.tauminusSentToHost ?? []),
];

/** The editor's files: `notes.txt` in Home. */
async function homeNotes(autoSave = false) {
  const files = new FakeProjectFilesClient();
  await files.write("home", "notes.txt", "list (\nlist two\n");
  await files.write("home", "plans.txt", "later plan\n");
  const client: EditorFiles = {
    read: (project, path) => files.read(project, path),
    readRange: (project, path, offset, length) => files.readRange(project, path, offset, length),
    write: (project, _scope, path, text, options) =>
      files.save(project, path, text, options.expected),
  };
  const editor = new EditorStore(undefined, { autoSave: () => autoSave });
  editor.open({
    projectId: "home",
    projectName: "Home",
    host: "This computer",
    hostId: null,
    scope: { host: null, root: "/home/me", context: "test" },
    files: client,
    path: "notes.txt",
  });
  return { editor, files, client };
}

/**
 * A page with host `dev`, project `shop` and a Codex session "session-1" no pane shows, in Home or
 * in `shop`. With `notes`, Home's `notes.txt` is open in the editor.
 */
async function paneless({
  agentIn = "Home",
  notes = false,
  startupNotice = false,
  strict = false,
  inspectNotes = false,
  autoSave = false,
  remoteShop = false,
  width = 1400,
}: {
  agentIn?: "Home" | "shop";
  notes?: boolean;
  startupNotice?: boolean;
  strict?: boolean;
  inspectNotes?: boolean;
  autoSave?: boolean;
  remoteShop?: boolean;
  width?: number;
} = {}) {
  const backend = new Listed();
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "dev", address: "dev.test", tags: [] });
  const saved = (await hosts.list()).hosts;
  const dev = saved[0]!;
  const projects = fakeProjects({
    home: "/home/me",
    folders: remoteShop
      ? [
          { host: null, path: "/home/me" },
          { host: dev.id, path: "/srv/shop" },
        ]
      : [
          { host: null, path: "/home/me" },
          { host: null, path: "/home/me/shop" },
        ],
    hosts: () => saved.map((host) => host.id),
  });
  const { added: shop } = await projects.add(
    remoteShop
      ? { host: dev.id, path: "/srv/shop", name: "shop" }
      : { path: "/home/me/shop", name: "shop" },
  );
  const lifecycle = new FakeLifecycle();
  const observed = new FakeObservedAgents();
  const app = new Workbench({
    sessions: backend.client,
    lifecycle,
    observedAgents: observed,
    projects,
    hosts,
    agentSessions: fakeAgents,
    agents: () => Promise.resolve(fakeAgents),
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  const project = agentIn === "shop" ? shop.id : null;
  const addAgent = () => {
    const key = fakeAgents.openPlain({ ...codex, projectId: project });
    backend.live.push(running("session-1", key, project));
    return key;
  };
  const earlyKey = startupNotice ? addAgent() : undefined;
  const savedLayout = fakeWorkspace();
  if (startupNotice) {
    await savedLayout.save({
      tabs: [
        {
          id: "restored-shell",
          title: "Saved shell",
          hostId: null,
          projectId: "home",
          kind: "terminal",
          tree: { kind: "pane", launch: { kind: "local", folder: null } },
        },
      ],
      activeTab: "restored-shell",
      selections: [],
    });
    savedLayout.relaunch();
  }
  if (earlyKey) lifecycle.openAgentNotice(earlyKey);
  await app.savedWorkspaces.restoreWorkspace(savedLayout);
  await Promise.all([app.projects.load(), app.tree.load()]);
  const key = earlyKey ?? addAgent();
  const note = notes ? await homeNotes(autoSave) : undefined;
  const editor = note?.editor;
  const inspector =
    inspectNotes && note
      ? new InspectorStore({
          ...tauriInspector,
          ...note.client,
          context: async () => "test",
          list: (projectId, path) => note.files.list(projectId, path),
        })
      : undefined;
  const content = (
    <div style={{ width, height: 700 }}>
      <Root shell={app} {...(editor ? { editor } : {})} {...(inspector ? { inspector } : {})} />
    </div>
  );
  await render(strict ? <StrictMode>{content}</StrictMode> : content);
  backend.lists = 0;
  window.tauminusSentToHost = [];
  return { app, backend, key, lifecycle, editor, inspector, observed, files: note?.files };
}

const region = () => page.getByRole("region", { name: "Agents" });
const rowButton = (name: string | RegExp) => region().getByRole("button", { name });
const codexRow = () => rowButton(/^Codex\./u);
const devRow = () => page.getByRole("treeitem", { name: /^dev/u });
const find = () => page.getByRole("textbox", { name: "Find", exact: true });
const notesText = () => page.getByRole("textbox", { name: "Edit notes.txt" });
const currentHostsRow = () =>
  page
    .getByRole("treeitem")
    .elements()
    .find((el) => el.getAttribute("aria-current") === "page");
const paneWithKeyboard = () => document.activeElement?.closest("[data-pane-id]") ?? undefined;
const paneView = (pane: PaneId) => document.querySelector<HTMLElement>(`[data-pane-id="${pane}"]`);
/** Waits until `pane` has the keyboard, which it takes in a later frame than the one that shows it. */
const keyboardInPane = (pane: PaneId) =>
  waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));

/** What the terminal of `pane` shows. */
function screen(app: Workbench, pane: PaneId): string {
  const { active } = app.workspace.terminal(pane)!.terminal.buffer;
  return Array.from(
    { length: active.length },
    (_, y) => active.getLine(y)?.translateToString(true) ?? "",
  ).join("\n");
}

/** Waits until the plain agent of `tabId` runs, its pane knowing its key. */
async function plainAgentRunning(app: Workbench, tabId: string): Promise<PaneId> {
  let made: PaneId | undefined;
  await waitFor(() => {
    const tab = app.workspace.getSnapshot().tabs.find((entry) => entry.id === tabId);
    made =
      tab &&
      paneIds(tab.root).find((pane) => app.workspace.terminal(pane)?.spec.kind === "plain-agent");
    expect(made).toBeDefined();
    const spec = app.workspace.terminal(made!)?.spec;
    expect(spec?.kind === "plain-agent" && spec.key !== undefined).toBe(true);
    expect(app.workspace.terminal(made!)?.getStatus().kind).toBe("running");
  });
  return made!;
}

/** A second agent, "work", running in a tab of its own that is not the shown one. */
async function openedWork(app: Workbench) {
  expect(app.tabs.openPlainAgent(startRequest, "work", "This computer").ok).toBe(true);
  const tabId = app.workspace.activeTab!.id;
  const pane = await plainAgentRunning(app, tabId);
  await new Promise<void>((done) =>
    app.workspace.terminal(pane)!.terminal.write("retained-open-agent-output\r\n", done),
  );
  const spec = app.workspace.terminal(pane)?.spec;
  if (spec?.kind !== "plain-agent" || !spec.key) throw new Error("missing plain agent key");
  app.workspace.newTab(HOME_TERMINAL);
  await settle();
  window.tauminusSentToHost = [];
  return { tabId, pane, key: spec.key };
}

async function backgroundRun(kind: "managed" | "observed", strict = false) {
  const { app, backend, lifecycle, observed } = await paneless({ notes: true, strict });
  const work = kind === "managed" ? await openedWork(app) : undefined;
  if (!work) app.workspace.newTab(HOME_TERMINAL);
  app.tabs.setFileBehind("home", true);
  const pane = work?.pane ?? app.workspace.activeTab!.focused;
  const tabId = work?.tabId ?? app.workspace.activeTab!.id;
  await waitFor(() => expect(app.workspace.terminal(pane)?.getStatus().kind).toBe("running"));
  const sessionId = app.workspace.terminal(pane)!.sessionId!;
  if (!work) app.workspace.newTab(HOME_TERMINAL);
  await settle();
  expect(app.workspace.activeTab?.id).not.toBe(tabId);
  const report = (state: "working" | "permission" | "completed" | "failed") => {
    const result = state === "completed" || state === "failed" ? state : null;
    const change = {
      activity: result ? "idle" : state === "permission" ? "needsInput" : "working",
      inputKind: state === "permission" ? "permission" : null,
      result,
    } as const;
    if (work) fakeAgents.report(work.key, change);
    else
      observed.put({
        observationId: "live",
        generation: 1,
        sessionId,
        cliId: "claude-code",
        ...change,
        resultSerial: result ? "1" : "0",
        unseen: result !== null,
        source: null,
        rule: null,
        stale: false,
        revision: (observed.getRows()[0]?.revision ?? 0) + 1,
        startOrder: fakeStartOrder(1, fakeAgents.now),
      });
  };
  report("working");
  const notice = () => {
    if (work) lifecycle.openAgentNotice(work.key);
    else lifecycle.openObservedNotice("live", 1);
  };
  const edit = async () => {
    app.tabs.showTab(tabId);
    await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
    app.tabs.setFileBehind("home", false);
    await expect.element(notesText()).toBeVisible();
    const content = notesText().element();
    const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
    if (!view) throw new Error("no editor view");
    view.dispatch({
      changes: { from: 0, to: view.state.doc.length, insert: "draftwork" },
      selection: { anchor: 5 },
    });
    view.focus();
    await waitFor(() => expect(app.workAreaCovered()).toBe(true));
    await expect.element(notesText()).toHaveFocus();
    window.tauminusSentToHost = [];
    return view;
  };
  const unseen = () => {
    if (!work) return observed.getRows()[0]?.unseen;
    const rows = app.agentSessions!.backendRows();
    return rows.find((row) => agentKeyId(row.key) === agentKeyId(work.key))?.unseen;
  };
  const shown = work ? [work.key] : [null, sessionId];
  return { app, backend, pane, report, notice, edit, unseen, shown };
}

describe.each(["managed", "observed"] as const)("%s terminal under notes.txt", (kind) => {
  it.each(["permission", "failed"] as const)(
    "a %s notice puts typing in the selected terminal and preserves the draft",
    async (state) => {
      const run = await backgroundRun(kind);
      run.report(state);
      const view = await run.edit();
      run.notice();
      await waitFor(() => expect(paneWithKeyboard()).toBe(paneView(run.pane)));
      await userEvent.keyboard("dev");
      await waitFor(() => expect(sentToTerminals(run.backend).join("")).toBe("dev"));
      expect(view.state.doc.toString()).toBe("draftwork");
    },
  );

  it.each(["completed", "failed"] as const)(
    "keeps a %s result unseen and its pane hidden from the notice gate until revealed",
    async (state) => {
      const gate = vi.spyOn(fakeAgents, "noticePane");
      onTestFinished(() => gate.mockRestore());
      const run = await backgroundRun(kind);
      await run.edit();
      await waitFor(() => expect(gate.mock.calls.at(-1)).toEqual([null]));
      run.report(state);
      await settle();
      expect(run.unseen()).toBe(true);
      expect(gate.mock.calls.at(-1)).toEqual([null]);
      run.app.tabs.setFileBehind("home", true);
      await waitFor(() => expect(gate.mock.calls.at(-1)).toEqual(run.shown));
      await waitFor(() => expect(run.unseen()).toBe(false));
    },
  );
});

/**
 * Holds every animation frame asked for from now on, as a busy machine does,
 * until the returned function runs them.
 */
function holdFrames(): () => void {
  const frames: FrameRequestCallback[] = [];
  const held = vi
    .spyOn(window, "requestAnimationFrame")
    .mockImplementation((run) => frames.push(run));
  onTestFinished(() => held.mockRestore());
  return () => {
    held.mockRestore();
    for (const run of frames.splice(0)) run(performance.now());
  };
}

/** `dev` takes one Enter: its row opens or closes, once. */
async function enterTogglesDev() {
  expect(keyboardAt(() => devRow().element())).toBe("there");
  const open = devRow().element().getAttribute("aria-expanded");
  await userEvent.keyboard("{Enter}");
  await waitFor(() => expect(devRow().element().getAttribute("aria-expanded")).not.toBe(open));
  await settle();
  expect(devRow().element().getAttribute("aria-expanded")).not.toBe(open);
}

/** Narrower than a docked sidebar needs, and wider than a phone. */
const NARROW_WIDTH = 540;

type From = "its row" | "a notice";
type Where = "a pane" | "no pane";

/** Asks for the agent from `from`; with `a pane` it runs in "work", else it has none. */
async function ask(made: Awaited<ReturnType<typeof paneless>>, from: From, where: Where) {
  const work = where === "a pane" ? await openedWork(made.app) : undefined;
  return {
    work,
    pick: async () => {
      if (from === "a notice") made.lifecycle.openAgentNotice(work?.key ?? made.key);
      else await (work ? rowButton(/^work\./u) : codexRow()).click();
    },
  };
}

/** The agent's tab is the shown one and its pane is on the page. */
async function agentTabShown(app: Workbench, backend: Listed, where: Where) {
  const attached = where === "no pane" ? ["session-1"] : [];
  await waitFor(() => expect(backend.attached).toEqual(attached));
  await waitFor(() => {
    const tab = app.workspace.activeTab;
    expect(tab?.kind).toBe("agent");
    expect(paneView(tab!.focused)).not.toBeNull();
  });
}

const PICKS = [
  ["its row", "a pane"],
  ["its row", "no pane"],
  ["a notice", "a pane"],
  ["a notice", "no pane"],
] as const satisfies readonly (readonly [From, Where])[];

describe("the host row dev, clicked while an agent is opened", () => {
  it.each(PICKS)(
    "takes the next Enter when clicked after the tab changed, before the frame, from %s with %s",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      const frames = holdFrames();
      await pick();
      await agentTabShown(made.app, made.backend, where);
      await devRow().click();
      frames();
      await settle();
      await settle();
      await enterTogglesDev();
      expect(sentToTerminals(made.backend)).toEqual([]);
    },
  );

  it.each(PICKS.filter(([, where]) => where === "no pane"))(
    "takes the next Enter when clicked before the list came, from %s with %s",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      const release = made.backend.hold();
      await pick();
      await waitFor(() => expect(made.backend.lists).toBe(1));
      await devRow().click();
      release();
      await waitFor(() => expect(made.app.getState().notificationTarget).toBeUndefined());
      await settle();
      await settle();
      await enterTogglesDev();
      expect(sentToTerminals(made.backend)).toEqual([]);
    },
  );

  it.each(PICKS)(
    "takes the next Enter when clicked after the frame, from %s with %s",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      await pick();
      await agentTabShown(made.app, made.backend, where);
      await waitFor(() =>
        expect(
          paneView(made.app.workspace.activeTab!.focused)?.contains(document.activeElement),
        ).toBe(true),
      );
      await settle();
      await devRow().click();
      await settle();
      await settle();
      await enterTogglesDev();
      expect(sentToTerminals(made.backend)).toEqual([]);
    },
  );

  it.each(PICKS)(
    "control: with nothing done meanwhile, from %s with %s, the agent gets the keyboard and the Enter",
    async (from, where) => {
      const made = await paneless();
      const { pick, work } = await ask(made, from, where);
      await pick();
      await agentTabShown(made.app, made.backend, where);
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      await settle();
      expect(paneView(pane)?.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["\r"]));
      expect(made.backend.written).toEqual(work ? [] : ["\r"]);
    },
  );
});

type Project = "Home" | "shop";

/** Home's notes.txt open with "list" typed in its Find, which has the keyboard. */
async function findingList(agentIn: Project) {
  const made = await paneless({ agentIn, notes: true });
  await expect.element(notesText()).toBeVisible();
  const content = notesText().element();
  const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  view.focus();
  await userEvent.keyboard("{Control>}f{/Control}");
  await expect.element(find()).toHaveFocus();
  await userEvent.keyboard("list");
  await expect.element(find()).toHaveValue("list");
  window.tauminusSentToHost = [];
  return { ...made, view };
}

/** Moves the keyboard with no key and no press of the pointer, as a screen reader does. */
function moveTo(element: Element | null) {
  if (!(element instanceof HTMLElement)) throw new Error("not on the page");
  element.focus();
  expect(document.activeElement).toBe(element);
}

/** Where the keyboard is, said for a failure: in a pane, at `place`, or elsewhere, as `place` is hidden or gone. */
function keyboardAt(place: () => Element | null): string {
  const pane = paneWithKeyboard();
  if (pane) return `in the pane ${pane.getAttribute("data-pane-id")}`;
  const element = place();
  if (!element?.isConnected) return "elsewhere: the place left the page";
  if (element instanceof HTMLElement && (!element.checkVisibility() || element.closest("[inert]")))
    return "elsewhere: the place was hidden";
  return document.activeElement === element ? "there" : "elsewhere";
}

const selected = (view: EditorView) =>
  view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to);

describe("Find in Home's editor, gone back to while an agent is opened", () => {
  it.each(["shop", "Home"] as const)(
    "keeps Find and the next Enter, reached without a click, for an agent in %s",
    async (agentIn) => {
      const { backend, view } = await findingList(agentIn);
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      moveTo(find().element());
      const before = view.state.selection.main;
      release();
      await settle();
      await settle();
      await settle();
      expect(keyboardAt(() => document.querySelector('input[name="search"]'))).toBe("there");
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(view.state.selection.main).not.toEqual(before));
      expect(selected(view)).toBe("list");
      expect(sentToTerminals(backend)).toEqual([]);
    },
  );

  it.each(["shop", "Home"] as const)(
    "keeps the editor itself and the next Enter, reached without a click, for an agent in %s",
    async (agentIn) => {
      const { backend, view } = await findingList(agentIn);
      const text = view.state.doc.toString();
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      moveTo(view.contentDOM);
      release();
      await settle();
      await settle();
      await settle();
      expect(keyboardAt(() => view.contentDOM)).toBe("there");
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(view.state.doc.toString()).not.toBe(text));
      expect(view.state.doc.length).toBe(text.length + 1);
      expect(sentToTerminals(backend)).toEqual([]);
    },
  );

  it.each(["shop", "Home"] as const)(
    "control: keeps Find and the next Enter, clicked, for an agent in %s",
    async (agentIn) => {
      const { backend, view } = await findingList(agentIn);
      const release = backend.hold();
      await codexRow().click();
      await waitFor(() => expect(backend.lists).toBe(1));
      await find().click();
      const before = view.state.selection.main;
      release();
      await settle();
      await settle();
      await settle();
      await expect.element(find()).toHaveFocus();
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(view.state.selection.main).not.toEqual(before));
      expect(selected(view)).toBe("list");
      expect(sentToTerminals(backend)).toEqual([]);
    },
  );

  it.each(["shop", "Home"] as const)(
    "control: with nothing done meanwhile, the agent in %s gets the keyboard and the Enter",
    async (agentIn) => {
      const { app, backend, view } = await findingList(agentIn);
      const text = view.state.doc.toString();
      await codexRow().click();
      await waitFor(() => expect(backend.attached).toEqual(["session-1"]));
      const pane = () => paneView(app.workspace.activeTab!.focused);
      await waitFor(() => expect(pane()?.contains(document.activeElement)).toBe(true));
      await settle();
      await settle();
      expect(pane()?.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(backend.written).toEqual(["\r"]));
      expect(view.state.doc.toString()).toBe(text);
    },
  );
});

describe("Find or the editor, left and gone back to without a click while a notice's agent is looked for", () => {
  it.each([
    ["Find", "shop", "agents"],
    ["Find", "shop", "sessions"],
    ["Find", "Home", "agents"],
    ["Find", "Home", "sessions"],
    ["the editor", "shop", "agents"],
    ["the editor", "shop", "sessions"],
    ["the editor", "Home", "agents"],
    ["the editor", "Home", "sessions"],
  ] as const)(
    "keeps the next Enter in %s, for an agent in %s, while the list of %s is on its way",
    async (place, agentIn, list) => {
      const listAgents = list === "agents" ? holdFirstList() : undefined;
      const { backend, key, lifecycle, view } = await findingList(agentIn);
      const at = place === "Find" ? find().element() : view.contentDOM;
      moveTo(at);
      const [text, before] = [view.state.doc.toString(), view.state.selection.main];
      const release = listAgents ?? backend.hold();
      lifecycle.openAgentNotice(key);
      await vi.waitUntil(() => list === "agents" || backend.lists === 1);
      await settle();
      moveTo(devRow().element());
      moveTo(at);
      release();
      await settle();
      await settle();
      await settle();
      expect(keyboardAt(() => at)).toBe("there");
      await userEvent.keyboard("{Enter}");
      // Find selects the next "list"; the editor takes a new line.
      const took = () =>
        place === "Find"
          ? !view.state.selection.main.eq(before) && selected(view) === "list"
          : view.state.doc.length === text.length + 1;
      await waitFor(() => expect(took()).toBe(true));
      expect(sentToTerminals(backend)).toEqual([]);
    },
  );
});

describe("Home's open file, with shop shown, when a Home agent is picked", () => {
  it.each([
    ["its row", "no pane"],
    ["the palette", "no pane"],
    ["Needs input", "no pane"],
    ["a notice", "no pane"],
    ["its row", "a pane"],
    ["the palette", "a pane"],
    ["Needs input", "a pane"],
    ["a notice", "a pane"],
  ] as const)(
    "shows the agent in front of the file, picked from %s with %s",
    async (from, where) => {
      const made = await paneless({ notes: true });
      const work = where === "a pane" ? await openedWork(made.app) : undefined;
      const key = work?.key ?? made.key;
      made.app.tabs.setFileBehind("home", false);
      await expect.element(notesText()).toBeVisible();
      const content = notesText().element();
      const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
      if (!view) throw new Error("no editor view");
      const text = view.state.doc.toString();
      await page.getByRole("treeitem", { name: /^shop/u }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      window.tauminusSentToHost = [];
      const name = work ? /^work/u : /^Codex/u;
      if (from === "a notice") made.lifecycle.openAgentNotice(key);
      else if (from === "its row") await rowButton(new RegExp(`${name.source}\\.`, "u")).click();
      else if (from === "the palette") {
        made.app.setPaletteOpen(true);
        await page.getByRole("combobox").fill(work ? "work" : "codex");
        // The agent, not the tab, which lists its folder too.
        const option = `${work ? "work" : "Codex"} This computer`;
        await page.getByRole("option", { name: option, exact: true }).click();
      } else {
        fakeAgents.report(key, { activity: "needsInput", inputKind: "permission" });
        await page.getByRole("button", { name: /need.? attention/u }).click();
        const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
        const asks = work ? /Claude Code/u : name;
        await flyout.getByRole("button", { name: asks }).first().click();
      }
      await waitFor(() => expect(made.app.workspace.activeTab?.kind).toBe("agent"));
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      expect(paneView(pane)?.checkVisibility()).toBe(true);
      expect(screen(made.app, pane)).toContain(
        work ? "retained-open-agent-output" : "Allow this command?",
      );
      expect(notesText().query()?.checkVisibility() ?? false).toBe(false);
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
      expect(view.state.doc.toString()).toBe(text);
      expect(made.backend.attached).toEqual(work ? [] : ["session-1"]);
    },
  );

  it("leaves the file in front for a pick no longer current", async () => {
    const made = await paneless({ notes: true });
    await expect.element(notesText()).toBeVisible();
    await page.getByRole("treeitem", { name: /^shop/u }).click();
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await page.getByRole("treeitem", { name: /^Home/u }).click();
    await expect.element(notesText()).toBeVisible();
    release();
    await settle();
    await settle();
    await settle();
    expect(notesText().element().checkVisibility()).toBe(true);
  });
});

async function notesOverReleaseReview(
  inspectNotes = false,
  strict = false,
  autoSave = false,
  width = 1400,
) {
  const made = await paneless({ notes: true, inspectNotes, strict, autoSave, width });
  const work = await openedWork(made.app);
  made.app.workspace.renameTab(work.tabId, "Release review");
  made.app.tabs.showTab(work.tabId);
  await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(work.tabId));
  made.app.tabs.setFileBehind("home", false);
  await expect.element(notesText()).toBeVisible();
  const content = notesText().element();
  const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  return { ...made, work, view, text: view.state.doc.toString() };
}

async function chooseReleaseReviewTab(app: Workbench) {
  await page.getByRole("combobox").fill("Release review");
  await page
    .getByRole("option", { name: /^Release review.*\/home\/me on This computer$/u })
    .click();
  await waitFor(() => expect(app.getState().paletteOpen).toBe(false));
  await settle();
  await settle();
}

/** Holds the next save until the returned release runs. */
function holdFileSave(files: FakeProjectFilesClient) {
  const saveFile = files.save.bind(files);
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  const save = vi.spyOn(files, "save").mockImplementation(async (project, path, text, expected) => {
    await held;
    return saveFile(project, path, text, expected);
  });
  onTestFinished(() => save.mockRestore());
  return { release, save };
}

/** Edits notes.txt, holds its save, then selects plans.txt and lets the lookup resolve. */
async function plansSelectedBehindSave(
  strict = false,
  secondEdit = true,
  first = "x",
  second = "y",
) {
  const made = await notesOverReleaseReview(true, strict);
  made.app.tabs.fileTab("home", "plans.txt", "keep");
  made.view.dispatch({ selection: { anchor: made.view.state.doc.length } });
  made.view.focus();
  await userEvent.keyboard(first);
  const saving = holdFileSave(made.files!);
  await userEvent.keyboard("{Control>}s{/Control}");
  await waitFor(() => expect(saving.save).toHaveBeenCalled());
  if (secondEdit) await userEvent.keyboard(second);
  const text = made.view.state.doc.toString();
  expect(text).toBe(`${made.text}${first}${secondEdit ? second : ""}`);
  let releaseLookup!: () => void;
  const lookup = new Promise<string>((resolve) => {
    releaseLookup = () => resolve("test");
  });
  const context = vi.spyOn(made.inspector!.client, "context").mockReturnValue(lookup);
  onTestFinished(() => context.mockRestore());
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("tab", { name: "plans.txt, file", exact: true }).click();
  await waitFor(() => expect(context).toHaveBeenCalled());
  releaseLookup();
  await waitFor(() =>
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
  return { ...made, saving, text };
}

async function openedText(files: FakeProjectFilesClient, path: string) {
  const file = await files.read("home", path);
  if (file.kind !== "text") throw new Error(`${path} is no text file`);
  return file;
}

describe("a terminal tab chosen by name in the palette, with Home's notes.txt in front", () => {
  it.each([
    ["tab", false],
    ["agent", false],
    ["tab", true],
    ["agent", true],
  ] as const)(
    "cancels the kept-file lookup for the %s result (already behind: %s)",
    async (result, behind) => {
      const made = await notesOverReleaseReview(true);
      made.view.focus();
      await userEvent.keyboard("x");
      const text = made.view.state.doc.toString();
      made.app.tabs.fileTab("home", "plans.txt", "keep");
      made.app.tabs.setFileBehind("home", behind);
      await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(!behind));
      let release!: () => void;
      const held = new Promise<string>((resolve) => {
        release = () => resolve("test");
      });
      const context = vi.spyOn(made.inspector!.client, "context").mockReturnValue(held);
      onTestFinished(() => context.mockRestore());
      await page.getByRole("tab", { name: "plans.txt, file", exact: true }).click();
      await waitFor(() => expect(context).toHaveBeenCalled());
      made.app.setPaletteOpen(true);
      await page.getByRole("combobox").fill("Release review");
      const name =
        result === "tab"
          ? /^Release review.*\/home\/me on This computer$/u
          : /^Release review(?!.* on This computer).*This computer$/u;
      await page.getByRole("option", { name }).click();
      await waitFor(() => expect(made.app.getState().paletteOpen).toBe(false));
      release();
      await Promise.all(context.mock.results.map((call) => call.value));
      await settle();
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      await expect
        .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
        .not.toBeInTheDocument();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: true,
      });
      expect(made.view.state.doc.toString()).toBe(text);
      await keyboardInPane(made.work.pane);
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    },
  );

  it.each([false, true])("cancels a pending file lookup when chosen (dirty: %s)", async (dirty) => {
    const made = await notesOverReleaseReview();
    if (dirty) {
      made.view.focus();
      await userEvent.keyboard("x");
    }
    const source = made.editor!.getSnapshot().docs.get("home")!;
    let release!: () => void;
    const opened = vi.spyOn(made.editor!, "open");
    onTestFinished(() => opened.mockRestore());
    const pending = made.editor!.openTab(
      "home",
      "later.txt",
      () =>
        new Promise((resolve) => {
          release = () =>
            resolve({
              projectId: "home",
              projectName: "Home",
              host: "This computer",
              hostId: null,
              scope: { host: null, root: "/home/me", context: "test" },
              files: {
                read: vi.fn<EditorFiles["read"]>(),
                readRange: vi.fn<EditorFiles["readRange"]>(),
                write: vi.fn<EditorFiles["write"]>(),
              },
              path: "later.txt",
            });
        }),
    );
    made.app.setPaletteOpen(true);
    await chooseReleaseReviewTab(made.app);
    release();
    await pending;
    expect(opened).not.toHaveBeenCalled();
    expect(made.editor!.getSnapshot().docs.get("home")).toEqual(source);
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .not.toBeInTheDocument();
    await keyboardInPane(made.work.pane);
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it.each(["tab", "agent", "click"] as const)(
    "cancels the queued file open for the %s terminal choice while a save is pending",
    async (choice) => {
      const made = await plansSelectedBehindSave();
      if (choice === "click") {
        await page.getByRole("tab", { name: /^Release review/u }).click();
      } else {
        made.app.setPaletteOpen(true);
        await page.getByRole("combobox").fill("Release review");
        const name =
          choice === "tab"
            ? /^Release review.*\/home\/me on This computer$/u
            : /^Release review(?!.* on This computer).*This computer$/u;
        await page.getByRole("option", { name }).click();
      }
      await waitFor(() => expect(made.app.getState().paletteOpen).toBe(false));
      await settle();
      await settle();
      made.saving.release();
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
      await settle();
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      await expect
        .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
        .not.toBeInTheDocument();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: true,
      });
      expect(made.view.state.doc.toString()).toBe(made.text);
      await keyboardInPane(made.work.pane);
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    },
  );

  it.each([false, true])(
    "asks before replacing notes.txt when the person stays on plans.txt (StrictMode: %s)",
    async (strict) => {
      const made = await plansSelectedBehindSave(strict);
      made.saving.release();
      await waitFor(() => expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt"));
      const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
      await expect.element(dialog).toBeVisible();
      await expect.element(dialog.getByRole("heading", { name: "Save changes?" })).toBeVisible();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: true,
      });
      expect(made.view.state.doc.toString()).toBe(made.text);
    },
  );

  it("drops the queued file open when another project is visited before the terminal", async () => {
    const made = await plansSelectedBehindSave();
    await page.getByRole("treeitem", { name: /^shop/u }).click();
    await expect.element(notesText()).not.toBeInTheDocument();
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    made.app.setPaletteOpen(true);
    await chooseReleaseReviewTab(made.app);
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    expect(made.view.state.doc.toString()).toBe(made.text);
    await keyboardInPane(made.work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it.each([
    ["the save alone", false],
    ["a second edit", true],
  ] as const)(
    "keeps a file tab closed that was selected behind a save, with %s",
    async (_, secondEdit) => {
      const made = await plansSelectedBehindSave(false, secondEdit);
      await page.getByRole("button", { name: "Close plans.txt", exact: true }).click();
      await notesText().click();
      made.saving.release();
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
      await settle();
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      expect(made.app.tabs.openFiles("home")).toEqual(["notes.txt"]);
      const before = made.view.state.doc.length;
      await userEvent.keyboard("j");
      expect(made.view.state.doc.length).toBe(before + 1);
      expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("notes.txt");
      expect(new TextDecoder().decode((await openedText(made.files!, "plans.txt")).bytes)).toBe(
        "later plan\n",
      );
    },
  );

  it("leaves the keyboard with a terminal chosen while Save and close still writes", async () => {
    const made = await plansSelectedBehindSave();
    made.saving.release();
    await expect.element(page.getByRole("heading", { name: "Save changes?" })).toBeVisible();
    made.saving.save.mockRestore();
    const saving = holdFileSave(made.files!);
    await page.getByRole("button", { name: "Save and close" }).click();
    await waitFor(() => expect(saving.save).toHaveBeenCalled());
    await page.getByRole("tab", { name: /^Release review/u }).click();
    await settle();
    saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    await settle();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: false,
    });
    await keyboardInPane(made.work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it("still opens the file selected behind a save when another file tab closes", async () => {
    const made = await plansSelectedBehindSave(false, false);
    made.app.tabs.fileTab("home", "other.txt", "keep");
    await page.getByRole("button", { name: "Close other.txt", exact: true }).click();
    made.saving.release();
    await waitFor(() =>
      expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("plans.txt"),
    );
  });

  it("puts the file behind the agent tab already selected", async () => {
    const made = await notesOverReleaseReview();
    made.app.setPaletteOpen(true);
    await chooseReleaseReviewTab(made.app);
    expect(notesText().query()?.checkVisibility() ?? false).toBe(false);
    await keyboardInPane(made.work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await settle();
    expect(made.view.state.doc.toString()).toBe(made.text);
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it("puts the file behind the agent tab after visiting another project", async () => {
    const made = await notesOverReleaseReview();
    await page.getByRole("treeitem", { name: /^shop/u }).click();
    await expect.element(notesText()).not.toBeInTheDocument();
    made.app.setPaletteOpen(true);
    await chooseReleaseReviewTab(made.app);
    await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId));
    expect(notesText().query()?.checkVisibility() ?? false).toBe(false);
    await keyboardInPane(made.work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await settle();
    expect(made.view.state.doc.toString()).toBe(made.text);
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it.each(["preview", "diff"] as const)(
    "leaves the file state alone for a %s tab chosen by name",
    async (kind) => {
      const made = await paneless({ notes: true });
      await expect.element(notesText()).toBeVisible();
      const home = made.app.projects
        .getSnapshot()
        .projects.find((project) => project.id === "home")!;
      const name = kind === "preview" ? "Review preview" : "Review diff";
      const id =
        kind === "preview"
          ? made.app.workspace.openPreview(HOME_TERMINAL, undefined, { name })
          : made.app.workspace.openDiff(home, "notes.txt", "head", undefined, { name });
      expect(id).toBeDefined();
      await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(id));
      made.app.setPaletteOpen(true);
      await page.getByRole("combobox").fill(name);
      await page.getByRole("option", { name: new RegExp(`^${name}`, "u") }).click();
      await waitFor(() => expect(made.app.getState().paletteOpen).toBe(false));
      expect(made.app.workspace.activeTab?.id).toBe(id);
      expect(made.app.workspace.activeTab?.kind).toBe(kind);
      expect(made.app.getState().filesBehind.has("home")).toBe(false);
    },
  );
});

/** A place outside the panes and dialogs, over the pane, that the person may go to. */
function placeOutside(kind: "button" | "contenteditable" | "select") {
  const made: HTMLElement =
    kind === "button"
      ? Object.assign(document.createElement("button"), { type: "button", textContent: "Other" })
      : kind === "select"
        ? document.createElement("select")
        : document.createElement("div");
  if (kind === "contenteditable") {
    made.contentEditable = "true";
    made.textContent = "Some text";
    made.setAttribute("role", "textbox");
  }
  if (made instanceof HTMLSelectElement)
    for (const value of ["one", "two"]) made.append(new Option(value, value));
  made.setAttribute("aria-label", "Somewhere else");
  // Over the pane, which would get the click, in a corner that leaves the rows free.
  made.style.cssText = "position: fixed; inset: auto 0 0 auto; z-index: 1000";
  const keys: string[] = [];
  made.addEventListener("keydown", ({ key }) => keys.push(key));
  document.body.append(made);
  onTestFinished(() => made.remove());
  return { element: made, keys };
}

type Way =
  | "a click on a button"
  | "a click on a select"
  | "a screen reader to a contenteditable"
  | "a screen reader to the dev row"
  | "a screen reader to a button";

/** Goes there by `way`; the element that should take the next Enter. */
async function goBy(
  way: Way,
): Promise<{ target: () => Element | null; keys: () => string[] | undefined }> {
  if (way === "a screen reader to the dev row") {
    moveTo(devRow().element());
    const keys: string[] = [];
    const row = devRow().element();
    row.addEventListener("keydown", (event) => {
      if (event instanceof KeyboardEvent) keys.push(event.key);
    });
    return { target: () => devRow().element(), keys: () => keys };
  }
  const kind = way.endsWith("contenteditable")
    ? "contenteditable"
    : way.endsWith("select")
      ? "select"
      : "button";
  const place = placeOutside(kind);
  // A select clicked stays open over the page, and its list takes the Enter.
  if (way.startsWith("a click")) await userEvent.click(place.element);
  else moveTo(place.element);
  return {
    target: () => place.element,
    keys: () => (kind === "select" && way.startsWith("a click") ? undefined : place.keys),
  };
}

/** The next Enter goes to `target` and to no terminal. */
async function enterStaysAt(
  backend: Listed,
  { target, keys }: { target: () => Element | null; keys: () => string[] | undefined },
): Promise<void> {
  await settle();
  await settle();
  expect(keyboardAt(target)).toBe("there");
  await userEvent.keyboard("{Enter}");
  await settle();
  const pressed = keys();
  expect(pressed ?? ["Enter"]).toEqual(["Enter"]);
  expect(document.activeElement).toBe(target());
  expect(sentToTerminals(backend)).toEqual([]);
}

const WAYS = [
  "a click on a button",
  "a click on a select",
  "a screen reader to a contenteditable",
  "a screen reader to the dev row",
  "a screen reader to a button",
] as const satisfies readonly Way[];

describe("another place gone to while an agent with no pane is opened from its row", () => {
  it.each(WAYS)("keeps the next Enter there, gone to by %s before the list came", async (way) => {
    const made = await paneless();
    const release = made.backend.hold();
    await codexRow().click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    const went = await goBy(way);
    release();
    await enterStaysAt(made.backend, went);
  });

  it.each(WAYS)(
    "keeps the next Enter there, gone to by %s after the tab changed, before the frame",
    async (way) => {
      const made = await paneless();
      const frames = holdFrames();
      await codexRow().click();
      await agentTabShown(made.app, made.backend, "no pane");
      expect(made.backend.attached).toEqual(["session-1"]);
      const went = await goBy(way);
      frames();
      await enterStaysAt(made.backend, went);
    },
  );

  it.each(WAYS)("keeps the next Enter there, gone to by %s after the frame", async (way) => {
    const made = await paneless();
    await codexRow().click();
    await agentTabShown(made.app, made.backend, "no pane");
    const pane = made.app.workspace.activeTab!.focused;
    await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
    await settle();
    const went = await goBy(way);
    await enterStaysAt(made.backend, went);
  });

  it("control: a tab clicked after the tab changed, before the frame, keeps the keyboard", async () => {
    const made = await paneless();
    const work = await openedWork(made.app);
    const frames = holdFrames();
    await codexRow().click();
    await agentTabShown(made.app, made.backend, "no pane");
    await page.getByRole("tab", { name: /^work/u }).click();
    frames();
    await settle();
    await settle();
    expect(made.app.workspace.activeTab?.id).toBe(work.tabId);
    await waitFor(() => expect(paneView(work.pane)?.contains(document.activeElement)).toBe(true));
    await userEvent.keyboard("y");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["y"]));
    expect(made.backend.written).toEqual([]);
  });
});

describe("keys pressed once the agent's tab shows, before the frame", () => {
  // Arrow keys and Tab start where the keyboard is: in the agent's pane once its tab shows.
  it.each([
    ["its row", "a pane"],
    ["its row", "no pane"],
    ["a notice", "a pane"],
    ["a notice", "no pane"],
  ] as const)(
    "control: from %s with %s, go to the agent, which has the keyboard",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      const frames = holdFrames();
      await pick();
      await agentTabShown(made.app, made.backend, where);
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await userEvent.keyboard("{ArrowDown}");
      frames();
      await waitFor(() => expect(sentToTerminals(made.backend)).toHaveLength(1));
      expect(["\u001b[B", "\u001bOB"]).toContain(sentToTerminals(made.backend)[0]);
    },
  );
});

/** Lists no agent before the returned function runs, as a first list still on its way. */
function holdFirstList(): () => void {
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  const list = fakeAgents.list.bind(fakeAgents);
  const spy = vi.spyOn(fakeAgents, "list").mockImplementation(async (onEvent) => {
    await held;
    return list(onEvent);
  });
  onTestFinished(() => spy.mockRestore());
  return release;
}

describe("another place gone to while a notice waits for the first list of agents", () => {
  it.each([false, true])(
    "delivers the first key after a startup notice (list held: %s)",
    async (held) => {
      const release = held ? holdFirstList() : () => {};
      const made = await paneless({ startupNotice: true });
      release();
      await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
      await waitFor(() => expect(made.app.workspace.activeTab?.kind).toBe("agent"));
      await settle();
      await settle();
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
      expect(screen(made.app, made.app.workspace.activeTab!.focused)).toContain(
        "Allow this command?",
      );
    },
  );

  it("keeps a shell typed in while the startup notification waits", async () => {
    const release = holdFirstList();
    const made = await paneless({ startupNotice: true });
    const tab = made.app.workspace.activeTab!;
    await waitFor(() => expect(paneView(tab.focused)?.contains(document.activeElement)).toBe(true));
    await userEvent.keyboard("x");
    release();
    await waitFor(() => expect(made.app.getState().notificationTarget).toBeUndefined());
    await settle();
    expect(made.app.workspace.activeTab?.id).toBe(tab.id);
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["x", "j"]));
    expect(made.backend.written).toEqual([]);
  });

  it("keeps a field chosen while the startup notification waits", async () => {
    const release = holdFirstList();
    const made = await paneless({ startupNotice: true });
    const went = await goBy("a screen reader to a contenteditable");
    release();
    await waitFor(() => expect(made.app.getState().notificationTarget).toBeUndefined());
    await enterStaysAt(made.backend, went);
  });

  it.each(WAYS)("keeps the next Enter there, gone to by %s", async (way) => {
    const listAgents = holdFirstList();
    const made = await paneless();
    made.lifecycle.openAgentNotice(made.key);
    await settle();
    const went = await goBy(way);
    listAgents();
    await waitFor(() => expect(made.app.getState().notificationTarget).toBeUndefined());
    await enterStaysAt(made.backend, went);
  });

  it("control: with nothing done meanwhile, the agent gets the keyboard and the Enter", async () => {
    const listAgents = holdFirstList();
    const made = await paneless();
    made.lifecycle.openAgentNotice(made.key);
    await settle();
    listAgents();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    const pane = () => paneView(made.app.workspace.activeTab!.focused);
    await waitFor(() => expect(pane()?.contains(document.activeElement)).toBe(true));
    await settle();
    await userEvent.keyboard("{Enter}");
    await waitFor(() => expect(made.backend.written).toEqual(["\r"]));
  });
});

describe("Startup notice handoff under StrictMode", () => {
  it.each([false, true])(
    "delivers the first key after a startup notice under StrictMode (list held: %s)",
    async (held) => {
      const release = held ? holdFirstList() : () => {};
      const made = await paneless({ startupNotice: true, strict: true });
      release();
      await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
      await waitFor(() => expect(made.app.workspace.activeTab?.kind).toBe("agent"));
      await settle();
      await settle();
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
      expect(made.backend.written).toEqual(["j"]);
      const tabs = made.app.workspace.getSnapshot().tabs;
      expect(tabs.filter((tab) => tab.kind === "agent")).toHaveLength(1);
      expect(tabs).toHaveLength(2);
      const panes = tabs.flatMap((tab) => paneIds(tab.root));
      expect(
        panes.filter((id) => made.app.workspace.terminal(id)?.sessionId === "session-1"),
      ).toHaveLength(1);
      expect(screen(made.app, made.app.workspace.activeTab!.focused)).toContain(
        "Allow this command?",
      );
    },
  );
});

/**
 * Runs each frame asked for from now on in the next task, the earliest it can come, and notes
 * whether the agent's pane was drawn by then.
 */
function framesAtOnce(app: Workbench): { kind: string | undefined; drawn: boolean }[] {
  const seen: { kind: string | undefined; drawn: boolean }[] = [];
  const held = vi.spyOn(window, "requestAnimationFrame").mockImplementation((run) => {
    const task = new MessageChannel();
    task.port1.addEventListener(
      "message",
      () => {
        const tab = app.workspace.activeTab;
        seen.push({ kind: tab?.kind, drawn: !!tab && paneView(tab.focused) !== null });
        run(performance.now());
      },
      { once: true },
    );
    task.port1.start();
    task.port2.postMessage(undefined);
    return 0;
  });
  onTestFinished(() => held.mockRestore());
  return seen;
}

describe("the frame that hands an agent's pane the keyboard", () => {
  // The frame forgets the question of its pick, also when it said no. A pane drawn after it would
  // take the keyboard unasked; none is: the store's change draws the pane before the frame.
  it.each(PICKS)("comes after the pane is drawn, from %s with %s", async (from, where) => {
    const made = await paneless();
    const { pick } = await ask(made, from, where);
    const seen = framesAtOnce(made.app);
    await pick();
    await agentTabShown(made.app, made.backend, where);
    await settle();
    const agent = seen.filter(({ kind }) => kind === "agent");
    expect(agent.length).toBeGreaterThan(0);
    expect(agent).toEqual(agent.map(() => ({ kind: "agent", drawn: true })));
  });
});

describe("Start open when the agent's tab shows", () => {
  // Start gives way to the tab shown and hands the keyboard on with a question of its own.
  it.each(PICKS.filter(([from]) => from === "a notice"))(
    "leaves the keyboard on the dev row clicked before the frame, from %s with %s",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      made.app.savedWorkspaces.openStart();
      await settle();
      const frames = holdFrames();
      await pick();
      await agentTabShown(made.app, made.backend, where);
      expect(made.app.start.getSnapshot().open).toBe(false);
      await devRow().click();
      frames();
      await settle();
      await settle();
      await enterTogglesDev();
      expect(sentToTerminals(made.backend)).toEqual([]);
    },
  );

  it.each(PICKS.filter(([from]) => from === "a notice"))(
    "control: with nothing done meanwhile, from %s with %s, the agent gets the keyboard",
    async (from, where) => {
      const made = await paneless();
      const { pick, work } = await ask(made, from, where);
      made.app.savedWorkspaces.openStart();
      await settle();
      await pick();
      await agentTabShown(made.app, made.backend, where);
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["\r"]));
      expect(made.backend.written).toEqual(work ? [] : ["\r"]);
    },
  );
});

describe("a click on what does not take the keyboard, while an agent with no pane is opened", () => {
  // The keyboard stays where it was at the pick, but the click is a choice of the person's too.
  it.each(PICKS.filter(([, where]) => where === "no pane"))(
    "opens the agent behind and leaves the keyboard, picked from %s with %s",
    async (from, where) => {
      const made = await paneless();
      const { pick } = await ask(made, from, where);
      const release = made.backend.hold();
      await pick();
      await waitFor(() => expect(made.backend.lists).toBe(1));
      const shown = made.app.workspace.activeTab!.id;
      const before = document.activeElement;
      const place = placeOutside("button");
      place.element.addEventListener("mousedown", (event) => event.preventDefault());
      await userEvent.click(place.element);
      expect(document.activeElement).toBe(before);
      release();
      await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
      await settle();
      await settle();
      expect(made.app.workspace.activeTab!.id).toBe(shown);
      expect(made.app.workspace.getSnapshot().tabs.some((tab) => tab.kind === "agent")).toBe(true);
      expect(document.activeElement).toBe(before);
      expect(sentToTerminals(made.backend)).toEqual([]);
    },
  );
});

describe("a pane the app draws by itself while the agent's tab waits for its frame", () => {
  // As a restore that opens a Home terminal: the person went on since the pick, so it waits too.
  it("leaves the keyboard on the dev row clicked before the frame", async () => {
    const made = await paneless();
    const frames = holdFrames();
    await codexRow().click();
    await agentTabShown(made.app, made.backend, "no pane");
    await devRow().click();
    made.app.workspace.newTab(HOME_TERMINAL);
    const drawn = made.app.workspace.activeTab!;
    await waitFor(() => expect(paneView(drawn.focused)).not.toBeNull());
    await settle();
    frames();
    await settle();
    await settle();
    await enterTogglesDev();
    expect(sentToTerminals(made.backend)).toEqual([]);
  });
});

describe("an agent with no pane picked with Open in its row's menu", () => {
  // The menu gives the keyboard back to the button that opened it before Open runs: that is the pick.
  it("control: with nothing done meanwhile, the agent gets the keyboard and the Enter", async () => {
    const made = await paneless();
    const more = region().getByRole("button", { name: /^Actions for/u });
    await more.click();
    const release = made.backend.hold();
    await page.getByRole("menuitem", { name: "Open" }).click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await expect.element(page.getByRole("menu")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(more.element());
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    const pane = () => paneView(made.app.workspace.activeTab!.focused);
    await waitFor(() => expect(pane()?.contains(document.activeElement)).toBe(true));
    await settle();
    await userEvent.keyboard("{Enter}");
    await waitFor(() => expect(made.backend.written).toEqual(["\r"]));
  });
});

/** A phone, 390 by 844, for this test. */
async function onPhone() {
  const original = { width: window.innerWidth, height: window.innerHeight };
  onTestFinished(() => page.viewport(original.width, original.height));
  await page.viewport(390, 844);
}

const phoneView = (name: string) =>
  page
    .getByRole("navigation", { name: "Workspace views" })
    .getByRole("button", { name: new RegExp(`^${name}`, "u") });

async function phonePermission() {
  const run = await backgroundRun("observed", true);
  run.report("permission");
  await onPhone();
  await phoneView("Agents").click();
  await waitFor(() => expect(run.app.agentActivity.phoneTerminalVisible).toBe(false));
  window.tauminusSentToHost = [];
  return run;
}

describe("an observed permission notice on the phone's Agents screen", () => {
  it("gives the run's terminal the first key exactly once", async () => {
    const run = await phonePermission();
    const frames = holdFrames();
    run.notice();
    const input = run.app.workspace.terminal(run.pane)!.terminal.textarea!;
    expect(document.activeElement).toBe(input);
    await userEvent.keyboard("x");
    frames();
    await waitFor(() => expect(sentToTerminals(run.backend)).toEqual(["x"]));
  });

  it.each(["a click on a button", "a screen reader to a button"] as const)(
    "leaves the keyboard with %s after the notice",
    async (way) => {
      expect.hasAssertions();
      const run = await phonePermission();
      const frames = holdFrames();
      run.notice();
      const went = await goBy(way);
      frames();
      await enterStaysAt(run.backend, went);
    },
  );
});

/** On the phone's Agents screen, the agent asked for from `from`; with `a pane` it runs in "work". */
async function askOnPhone(from: From, where: Where, strict = false, notes = false) {
  await onPhone();
  const made = await paneless({ strict, notes, inspectNotes: notes });
  const work = where === "a pane" ? await openedWork(made.app) : undefined;
  await phoneView("Agents").click();
  await waitFor(() => expect(made.app.agentActivity.phoneTerminalVisible).toBe(false));
  window.tauminusSentToHost = [];
  const row = work ? /^work\./u : /^Codex\./u;
  return {
    ...made,
    work,
    pick: async () => {
      if (from === "a notice") made.lifecycle.openAgentNotice(work?.key ?? made.key);
      else
        await page.getByRole("main", { name: "Agents" }).getByRole("button", { name: row }).click();
    },
  };
}

/**
 * Holds the frames asked for until the phone is told to show Terminal, then runs them before React's
 * next task, as a busy page may, and presses a button outside the panes.
 */
function pressAfterPhoneFrame(app: Workbench) {
  const place = placeOutside("button");
  const frames: FrameRequestCallback[] = [];
  let state: "holding" | "told" | "pressed" = "holding";
  const real = window.requestAnimationFrame.bind(window);
  const held = vi.spyOn(window, "requestAnimationFrame").mockImplementation((run) => {
    if (state === "pressed") return real(run);
    frames.push(run);
    return 0;
  });
  onTestFinished(() => held.mockRestore());
  const setNavSheet = app.windowLayout.setNavSheet.bind(app.windowLayout);
  const told = vi.spyOn(app.windowLayout, "setNavSheet").mockImplementation((open) => {
    setNavSheet(open);
    if (open || state !== "holding") return;
    state = "told";
    queueMicrotask(() => {
      for (const run of frames.splice(0)) run(performance.now());
      state = "pressed";
      place.element.dispatchEvent(
        new PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse", button: 0 }),
      );
      place.element.focus();
      place.element.click();
    });
  });
  onTestFinished(() => told.mockRestore());
  return { ...place, pressed: () => state === "pressed" };
}

const PHONE_PICKS = PICKS.filter(([, where]) => where === "no pane").concat([
  ["a notice", "a pane"],
]);

describe("an agent shown on the phone's Terminal", () => {
  it.each(PHONE_PICKS)(
    "leaves the keyboard on a button pressed after the frame, from %s with %s",
    async (from, where) => {
      const made = await askOnPhone(from, where);
      const release = made.backend.hold();
      const place = pressAfterPhoneFrame(made.app);
      await made.pick();
      release();
      await waitFor(() => expect(place.pressed()).toBe(true));
      await settle();
      await enterStaysAt(made.backend, { target: () => place.element, keys: () => place.keys });
    },
  );

  it.each(PHONE_PICKS)(
    "control: with nothing done meanwhile, from %s with %s, the agent gets the keyboard",
    async (from, where) => {
      const made = await askOnPhone(from, where);
      await made.pick();
      await agentTabShown(made.app, made.backend, where);
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["\r"]));
      expect(made.backend.written).toEqual(made.work ? [] : ["\r"]);
    },
  );

  it.each(PHONE_PICKS)(
    "draws the agent's pane before its frame, from %s with %s",
    async (from, where) => {
      const made = await askOnPhone(from, where);
      const seen = framesAtOnce(made.app);
      await made.pick();
      await agentTabShown(made.app, made.backend, where);
      await settle();
      const agent = seen.filter(({ kind }) => kind === "agent");
      expect(agent.length).toBeGreaterThan(0);
      expect(agent).toEqual(agent.map(() => ({ kind: "agent", drawn: true })));
    },
  );
});

/** On the phone's Agents screen, Codex picked in the palette; with `a pane` it is "work" instead. */
async function paletteOnPhone(where: Where) {
  const made = await askOnPhone("its row", where);
  return {
    ...made,
    pick: async () => {
      made.app.setPaletteOpen(true);
      await page.getByRole("combobox").fill(made.work ? "work" : "codex");
      // The agent, not its tab, which says "/home/me on This computer".
      const label = made.work ? "work" : "Codex";
      const name = new RegExp(`^${label}(?!.* on This computer).*This computer$`, "u");
      await page.getByRole("option", { name }).click();
    },
  };
}

async function releaseReviewOnPhone() {
  const made = await askOnPhone("its row", "a pane", true);
  const work = made.work!;
  made.app.workspace.renameTab(work.tabId, "Release review");
  const terminal = made.app.workspace.terminal(work.pane)!.terminal;
  await new Promise<void>((done) => terminal.write("retained-release-output\r\n", done));
  made.app.setPaletteOpen(true);
  await page.getByRole("combobox").fill("Release review");
  return {
    ...made,
    work,
    choose: async (what: "the tab" | "the agent") => {
      if (what === "the tab")
        await page
          .getByRole("option", { name: /^Release review.*\/home\/me on This computer$/u })
          .click();
      else
        await page
          .getByRole("option", {
            name: /^Release review(?!.* on This computer).*This computer$/u,
          })
          .click();
    },
  };
}

describe("an agent picked in the palette from the phone's Agents", () => {
  it("reveals the phone terminal when its named tab result is chosen", async () => {
    const made = await askOnPhone("its row", "a pane");
    const work = made.work!;
    made.app.workspace.renameTab(work.tabId, "Release review");
    const terminal = made.app.workspace.terminal(work.pane)!.terminal;
    await new Promise<void>((done) => terminal.write("retained-release-output\r\n", done));
    const tabsBefore = made.app.workspace.getSnapshot().tabs.length;
    made.app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("Release review");
    await page.getByRole("option").first().click();
    await waitFor(() => expect(made.app.agentActivity.phoneTerminalVisible).toBe(true));
    await waitFor(() => expect(paneView(work.pane)?.contains(document.activeElement)).toBe(true));
    expect(screen(made.app, work.pane)).toContain("retained-release-output");
    expect(made.app.workspace.getSnapshot().tabs).toHaveLength(tabsBefore);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });

  it("leaves the project's edited file under More when a terminal tab is chosen", async () => {
    const made = await askOnPhone("its row", "a pane", false, true);
    const openNotes = async () => {
      await phoneView("More").click();
      await page.getByRole("button", { name: "Files", exact: true }).click();
      await expect.element(notesText()).toBeVisible();
    };
    await openNotes();
    await notesText().click();
    await userEvent.keyboard("{Control>}{Home}{/Control}u");
    const edited = "ulist (\nlist two\n";
    const text = () => {
      const content = notesText().element();
      return content instanceof HTMLElement
        ? EditorView.findFromDOM(content)?.state.doc.toString()
        : undefined;
    };
    expect(text()).toBe(edited);
    const tab = made.app.workspace.getSnapshot().tabs.find(({ id }) => id === made.work!.tabId)!;
    expect(made.app.tabs.tabPlace(tab).project).toBe("home");
    made.app.workspace.renameTab(tab.id, "Release review");
    made.app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("Release review");
    await page.getByRole("option").first().click();
    await waitFor(() => expect(made.app.agentActivity.phoneTerminalVisible).toBe(true));
    // Only the desktop sends the file behind the terminal: on the phone it is under More.
    expect(made.app.getState().filesBehind.has("home")).toBe(false);
    window.tauminusSentToHost = [];
    await waitFor(() =>
      expect(paneView(made.work!.pane)?.contains(document.activeElement)).toBe(true),
    );
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    await openNotes();
    expect(text()).toBe(edited);
    expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(true);
  });

  describe("under StrictMode, choosing Release review in the palette", () => {
    it.each(["the tab", "the agent"] as const)(
      "delivers one key to the chosen terminal, choosing %s",
      async (what) => {
        const made = await releaseReviewOnPhone();
        await made.choose(what);
        await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId));
        await waitFor(() =>
          expect(paneView(made.work.pane)?.contains(document.activeElement)).toBe(true),
        );
        expect(made.app.agentActivity.phoneTerminalVisible).toBe(true);
        expect(screen(made.app, made.work.pane)).toContain("retained-release-output");
        window.tauminusSentToHost = [];
        await userEvent.keyboard("j");
        await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
        expect(window.tauminusSentToHost).toEqual(["j"]);
        expect(made.backend.written).toEqual([]);
      },
    );

    it.each(["the tab", "the agent"] as const)(
      "keeps Hosts, chosen after choosing %s",
      async (what) => {
        const made = await releaseReviewOnPhone();
        const frames = holdFrames();
        await made.choose(what);
        await phoneView("Hosts").click();
        frames();
        await settle();
        await settle();
        expect(made.app.agentActivity.phoneTerminalVisible).toBe(false);
        expect(made.app.getState().navSheet).toBe(true);
        expect(paneWithKeyboard()).toBeUndefined();
      },
    );
  });

  it.each(["no pane", "a pane"] as const)(
    "shows it on Terminal with the keyboard right after the lookup, with %s",
    async (where) => {
      const made = await paletteOnPhone(where);
      const release = made.backend.hold();
      await made.pick();
      await vi.waitUntil(() => where === "a pane" || made.backend.lists === 1);
      release();
      await agentTabShown(made.app, made.backend, where);
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      expect(made.app.agentActivity.phoneTerminalVisible).toBe(true);
      expect(paneView(pane)?.checkVisibility()).toBe(true);
      expect(screen(made.app, pane)).toContain(
        where === "a pane" ? "retained-open-agent-output" : "Allow this command?",
      );
      await settle();
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    },
  );

  it.each(["no pane", "a pane"] as const)(
    "draws the agent's pane before its frame, with %s",
    async (where) => {
      const made = await paletteOnPhone(where);
      const seen = framesAtOnce(made.app);
      await made.pick();
      await agentTabShown(made.app, made.backend, where);
      await settle();
      const agent = seen.filter(({ kind }) => kind === "agent");
      expect(agent.length).toBeGreaterThan(0);
      expect(agent).toEqual(agent.map(() => ({ kind: "agent", drawn: true })));
    },
  );

  it("keeps Hosts, chosen while the agent is looked for", async () => {
    const made = await paletteOnPhone("no pane");
    const release = made.backend.hold();
    await made.pick();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await phoneView("Hosts").click();
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    await settle();
    await settle();
    expect(made.app.agentActivity.phoneTerminalVisible).toBe(false);
    expect(made.app.getState().navSheet).toBe(true);
    expect(paneWithKeyboard()).toBeUndefined();
  });
});

/** On the phone's Agents screen, "work" shown before, and Codex's Actions open. */
async function codexActionsOverWork() {
  await onPhone();
  const made = await paneless();
  const work = await openedWork(made.app);
  made.app.tabs.showTab(work.tabId);
  await waitFor(() => expect(paneView(work.pane)?.contains(document.activeElement)).toBe(true));
  await phoneView("Agents").click();
  await waitFor(() => expect(made.app.agentActivity.phoneTerminalVisible).toBe(false));
  window.tauminusSentToHost = [];
  const agents = page.getByRole("main", { name: "Agents" });
  const row = agents.getByRole("button", { name: /^Codex\./u });
  await agents.getByRole("button", { name: /^Actions for Codex/u }).click();
  const open = page
    .getByRole("dialog", { name: /^Actions for Codex/u })
    .getByRole("button", { name: /^Open/u });
  return { ...made, work, open, row };
}

describe("Open in the phone's Actions for Codex, with another agent shown before", () => {
  it.each(["Open", "control: its row"] as const)(
    "shows Codex on Terminal with the keyboard, and sends the other agent nothing, by %s",
    async (by) => {
      const made = await codexActionsOverWork();
      if (by === "Open") await made.open.click();
      else {
        await userEvent.keyboard("{Escape}");
        await made.row.click();
      }
      await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
      await waitFor(() => expect(made.app.agentActivity.phoneTerminalVisible).toBe(true));
      const pane = made.app.workspace.activeTab!.focused;
      expect(pane).not.toBe(made.work.pane);
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      await userEvent.keyboard("j");
      await waitFor(() => expect(made.backend.written).toEqual(["j"]));
      expect(window.tauminusSentToHost).toEqual([]);
    },
  );

  it("keeps Hosts, chosen while Codex is looked for", async () => {
    const made = await codexActionsOverWork();
    const release = made.backend.hold();
    await made.open.click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    await phoneView("Hosts").click();
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    await settle();
    await settle();
    expect(made.app.agentActivity.phoneTerminalVisible).toBe(false);
    expect(made.app.getState().navSheet).toBe(true);
    expect(paneWithKeyboard()).toBeUndefined();
  });
});
describe("a terminal turned inert behind its repair field while a notice waits", () => {
  // The keyboard falls to the page with nothing done: the person is still at the notice.
  it("gives the agent the keyboard", async () => {
    const made = await paneless();
    let fail!: () => void;
    const open = vi.spyOn(made.backend.client, "open").mockImplementation(
      () =>
        new Promise((_, reject) => {
          fail = () =>
            reject(new SessionCommandError({ code: "folder_unavailable", message: "No folder" }));
        }),
    );
    onTestFinished(() => open.mockRestore());
    made.app.workspace.newTab(HOME_TERMINAL);
    made.app.focusActivePane();
    const opening = made.app.workspace.activeTab!.focused;
    await waitFor(() => expect(paneView(opening)?.contains(document.activeElement)).toBe(true));
    const release = made.backend.hold();
    made.lifecycle.openAgentNotice(made.key);
    await waitFor(() => expect(made.backend.lists).toBe(1));
    fail();
    await waitFor(() =>
      expect(made.app.workspace.terminal(opening)?.getStatus()).toMatchObject({
        projectFolder: true,
      }),
    );
    await waitFor(() => expect(document.activeElement).toBe(document.body));
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    const pane = () => paneView(made.app.workspace.activeTab!.focused);
    await waitFor(() => expect(pane()?.contains(document.activeElement)).toBe(true));
    await settle();
    await userEvent.keyboard("{Enter}");
    await waitFor(() => expect(made.backend.written).toEqual(["\r"]));
  });
});

/** Needs input opened over the page, with Codex and, with `second`, a second agent asking. */
async function needsInputAsking(second = false) {
  const made = await paneless();
  fakeAgents.report(made.key, { activity: "needsInput", inputKind: "permission", changedMs: 100 });
  const other = second ? fakeAgents.openPlain(startRequest) : undefined;
  if (other) fakeAgents.report(other, { activity: "needsInput", inputKind: "permission" });
  await page.getByRole("button", { name: /need.? attention/u }).click();
  const flyout = page.getByRole("dialog", { name: "Needs input", exact: true });
  const codexAsks = flyout.getByRole("button", { name: /Codex/u }).first();
  await expect.element(codexAsks).toBeVisible();
  window.tauminusSentToHost = [];
  return { ...made, other, flyout, codexAsks };
}

/** Answered elsewhere, as from the phone: no input on this page. */
const answered = (key: AgentKeyView) =>
  fakeAgents.report(key, { activity: "working", inputKind: null });

describe("an agent picked in Needs input whose row leaves before the list", () => {
  // The flyout puts the keyboard on its first row by itself: no newer place of the person's.
  it.each(["leaves the questions", "stays"] as const)(
    "gives the agent the keyboard when its row %s",
    async (change) => {
      const made = await needsInputAsking();
      const release = made.backend.hold();
      await made.codexAsks.click();
      await waitFor(() => expect(made.backend.lists).toBe(1));
      if (change !== "stays") answered(made.key);
      await settle();
      release();
      await agentTabShown(made.app, made.backend, "no pane");
      const pane = made.app.workspace.activeTab!.focused;
      await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
      await settle();
      await userEvent.keyboard("{Enter}");
      await waitFor(() => expect(made.backend.written).toEqual(["\r"]));
    },
  );

  it("leaves the keyboard in the flyout when the row the person went to leaves", async () => {
    const made = await needsInputAsking(true);
    const release = made.backend.hold();
    await made.codexAsks.click();
    await waitFor(() => expect(made.backend.lists).toBe(1));
    const went = made.flyout
      .getByRole("button", { name: /Claude Code/u })
      .first()
      .element();
    moveTo(went);
    answered(made.key);
    await settle();
    answered(made.other!);
    await waitFor(() => expect(went.isConnected).toBe(false));
    await settle();
    expect(made.flyout.element().contains(document.activeElement)).toBe(true);
    const there = document.activeElement;
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    await settle();
    await settle();
    expect(made.app.workspace.activeTab?.kind).not.toBe("agent");
    expect(document.activeElement).toBe(there);
    expect(sentToTerminals(made.backend)).toEqual([]);
  });
});

/**
 * Home's notes.txt with "u" being saved and "v" typed since, then plans.txt chosen from Hosts.
 * `beforeV` runs after the first held "u" save starts and before "v" is typed.
 */
async function chosenBehindAutoSave(beforeV?: () => { run: () => void }) {
  await onPhone();
  const made = await paneless({ notes: true, inspectNotes: true, autoSave: true });
  await phoneView("More").click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await expect.element(notesText()).toBeVisible();
  const saving = holdFileSave(made.files!);
  await notesText().click();
  await userEvent.keyboard("u");
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  const timers = beforeV?.();
  await userEvent.keyboard("v");
  const text = notesText().element().textContent;
  await phoneView("Hosts").click();
  await page.getByRole("button", { name: "More actions for Home" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Files", exact: true }).click();
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("treeitem", { name: /^plans\.txt/u }).click();
  await waitFor(() =>
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
  return { ...made, saving, text, timers };
}

describe("a file chosen from Hosts on a phone while notes.txt saves by itself", () => {
  it("saves both edits and asks nothing after leaving for shop", async () => {
    const made = await chosenBehindAutoSave();
    await phoneView("Hosts").click();
    await page.getByRole("button", { name: /^shop/u }).click();
    await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("shop"));
    made.saving.release();
    await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    const saved = await openedText(made.files!, "notes.txt");
    expect(new TextDecoder().decode(saved.bytes)).toMatch(/uv/u);
    // Neither a question nor the chosen file came up while shop was shown.
    await settle();
    expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("notes.txt");
  });

  it("keeps the chosen file when the person goes on to Files", async () => {
    const made = await chosenBehindAutoSave();
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await expect.element(notesText()).toBeVisible();
    made.saving.release();
    // It asks while "v" is unsaved, and just opens once that saved by itself.
    await waitFor(() => {
      const { asking, docs } = made.editor!.getSnapshot();
      expect(asking?.next ?? docs.get("home")?.path).toBe("plans.txt");
    });
  });
});

/** Holds the auto save timer until run; a cancelled timer stays cancelled. */
function holdAutoSave() {
  const realSet = window.setTimeout;
  const realClear = window.clearTimeout;
  const held = new Map<number, () => void>();
  let next = 1_000_000;
  vi.stubGlobal(
    "setTimeout",
    (handler: (...values: unknown[]) => void, timeout?: number, ...args: unknown[]) => {
      if (timeout === AUTO_SAVE_DELAY_MS) {
        const id = next++;
        held.set(id, () => handler(...args));
        return id;
      }
      return realSet(handler, timeout, ...args);
    },
  );
  vi.stubGlobal("clearTimeout", (id?: number) => {
    if (id !== undefined && held.delete(id)) return;
    realClear(id);
  });
  onTestFinished(() => {
    vi.stubGlobal("setTimeout", realSet);
    vi.stubGlobal("clearTimeout", realClear);
  });
  return {
    run: () => {
      const runs = [...held.values()];
      held.clear();
      for (const run of runs) run();
    },
  };
}

describe("a file chosen from Hosts on a phone while notes.txt saves by itself, then left", () => {
  it("saves both edits and leaves no question when leaving for shop after the write returned", async () => {
    const made = await chosenBehindAutoSave(() => holdAutoSave());
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await phoneView("Hosts").click();
    await page.getByRole("button", { name: /^shop/u }).click();
    await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("shop"));
    made.timers?.run();
    await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    const saved = await openedText(made.files!, "notes.txt");
    expect(new TextDecoder().decode(saved.bytes)).toMatch(/uv/u);
    await settle();
    expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("notes.txt");
    // Home -> More -> Files shows no question.
    await phoneView("Hosts").click();
    await page.getByRole("button", { name: /^Home/u }).click();
    await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("Home"));
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await settle();
    await settle();
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: false,
    });
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .not.toBeInTheDocument();
  });

  it("saves an edit when plans.txt is picked and the project is left before the first auto save", async () => {
    await onPhone();
    const timers = holdAutoSave();
    const made = await paneless({ notes: true, inspectNotes: true, autoSave: true });
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await expect.element(notesText()).toBeVisible();
    await notesText().click();
    await userEvent.keyboard("k");
    await phoneView("Hosts").click();
    await page.getByRole("button", { name: "More actions for Home" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "Files", exact: true }).click();
    const opened = vi.spyOn(made.editor!, "open");
    onTestFinished(() => opened.mockRestore());
    await page.getByRole("treeitem", { name: /^plans\.txt/u }).click();
    await waitFor(() =>
      expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
    );
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await phoneView("Hosts").click();
    await page.getByRole("button", { name: /^shop/u }).click();
    await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("shop"));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    timers.run();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
    const saved = await openedText(made.files!, "notes.txt");
    expect(new TextDecoder().decode(saved.bytes)).toMatch(/k/u);
  });
});

/** Home's notes.txt saving "u" (held) with "v" typed, plans.txt chosen from Hosts, and Release review in Home. */
async function behindSaveWithReleaseReview({ releaseReviewActive = false } = {}) {
  await onPhone();
  const made = await paneless({ notes: true, inspectNotes: true, autoSave: true });
  const work = await openedWork(made.app);
  const homeTerminal = made.app.workspace.activeTab?.id ?? "";
  made.app.workspace.renameTab(work.tabId, "Release review");
  made.app.tabs.setFileBehind("home", true);
  if (releaseReviewActive) made.app.tabs.showTab(work.tabId);
  await waitFor(() =>
    expect(made.app.workspace.activeTab?.id).toBe(releaseReviewActive ? work.tabId : homeTerminal),
  );
  await phoneView("More").click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await expect.element(notesText()).toBeVisible();
  const saving = holdFileSave(made.files!);
  await notesText().click();
  await userEvent.keyboard("u");
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  const timers = holdAutoSave();
  await userEvent.keyboard("v");
  await phoneView("Hosts").click();
  await page.getByRole("button", { name: "More actions for Home" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Files", exact: true }).click();
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("treeitem", { name: /^plans\.txt/u }).click();
  await waitFor(() =>
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
  return { ...made, work, saving, timers };
}

async function chooseReleaseReviewOnPhone(app: Workbench, what: "the tab" | "the agent") {
  app.setPaletteOpen(true);
  await page.getByRole("combobox").fill("Release review");
  const name =
    what === "the tab"
      ? /^Release review.*\/home\/me on This computer$/u
      : /^Release review(?!.* on This computer).*This computer$/u;
  await page.getByRole("option", { name }).click();
  await waitFor(() => expect(app.getState().paletteOpen).toBe(false));
}

async function chooseReleaseReviewBeforeRelease(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  what: "the tab" | "the agent",
) {
  await chooseReleaseReviewOnPhone(made.app, what);
  made.saving.release();
}

async function chooseReleaseReviewAfterRelease(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  what: "the tab" | "the agent",
) {
  made.saving.release();
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
  await settle();
  expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
  await chooseReleaseReviewOnPhone(made.app, what);
}

describe("Release review chosen in the phone's palette while notes.txt waits behind an auto save", () => {
  it.each([
    ["the tab", "before"],
    ["the tab", "after"],
    ["the agent", "before"],
    ["the agent", "after"],
  ] as const)(
    "saves v and gives the terminal the key choosing %s %s the write returns",
    async (what, when) => {
      const made = await behindSaveWithReleaseReview();
      if (when === "before") await chooseReleaseReviewBeforeRelease(made, what);
      else await chooseReleaseReviewAfterRelease(made, what);
      await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId));
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
      made.timers.run();
      await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      const saved = await openedText(made.files!, "notes.txt");
      expect(new TextDecoder().decode(saved.bytes)).toMatch(/uv/u);
      await waitFor(() =>
        expect(paneView(made.work.pane)?.contains(document.activeElement)).toBe(true),
      );
      await settle();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    },
  );

  it("cancels a pending open when a tab is chosen in Terminal", async () => {
    const made = await behindSaveWithReleaseReview();
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await page.getByRole("button", { name: /^Show \d+ tabs/u }).click();
    const sheet = page.getByRole("dialog", { name: "Tabs in Home" });
    await expect.element(sheet).toBeVisible();
    await sheet.getByRole("button", { name: "Release review" }).click();
    await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId));
    made.timers.run();
    await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
  });
});

describe("an automatic return to Terminal and questions the person can see on the phone", () => {
  it("keeps the chosen file and its question after the automatic return to Terminal", async () => {
    const made = await chosenBehindAutoSave(() => holdAutoSave());
    await expect
      .element(
        page
          .getByRole("navigation", { name: "Workspace views" })
          .getByRole("button", { name: /^Terminal/u }),
      )
      .toHaveAttribute("aria-current", "page");
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog)
      .toMatchTextContent("Opening plans.txt without saving drops your edits.");
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: true,
    });
  });

  it("keeps a question the person can see when leaving is requested", async () => {
    const made = await chosenBehindAutoSave(() => holdAutoSave());
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
    await expect.element(dialog).toBeVisible();
    made.editor!.cancelTabOpen("home");
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await expect.element(dialog).toBeVisible();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: true,
    });
  });

  it("keeps a close waiting behind a save when leaving is requested", async () => {
    await onPhone();
    const made = await paneless({ notes: true, inspectNotes: true });
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await expect.element(notesText()).toBeVisible();
    const saving = holdFileSave(made.files!);
    await notesText().click();
    await userEvent.keyboard("q");
    await userEvent.keyboard("{Control>}s{/Control}");
    await waitFor(() => expect(saving.save).toHaveBeenCalled());
    const closing = made.editor!.close("home");
    await settle();
    made.editor!.cancelTabOpen("home");
    saving.release();
    expect(await closing).toBe(true);
    expect(made.editor!.getSnapshot().docs.get("home")).toBeUndefined();
  });
});

async function chooseReleaseReviewTerminal(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  how: "agent row" | "Previous tab",
) {
  if (how === "agent row") {
    await phoneView("Agents").click();
    await page
      .getByRole("main", { name: "Agents" })
      .getByRole("button", { name: /^Release review\./u })
      .click();
    return;
  }
  made.app.setPaletteOpen(true);
  await page.getByRole("combobox").fill("Previous tab");
  await page.getByRole("option", { name: /^Previous tab/u }).click();
  await waitFor(() => expect(made.app.getState().paletteOpen).toBe(false));
}

async function expectSavedNotesAfterTerminalChoice(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
) {
  await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId));
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
  await waitFor(() =>
    expect(paneView(made.work.pane)?.contains(document.activeElement)).toBe(true),
  );
  await settle();
  window.tauminusSentToHost = [];
  await userEvent.keyboard("j");
  await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  made.timers.run();
  await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  const saved = await openedText(made.files!, "notes.txt");
  expect(new TextDecoder().decode(saved.bytes)).toMatch(/uv/u);
  await phoneView("More").click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await settle();
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
    path: "notes.txt",
    dirty: false,
  });
  await expect
    .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
    .not.toBeInTheDocument();
}

async function chooseTerminalAfterWrite(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  how: "agent row" | "Previous tab",
) {
  made.saving.release();
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
  await settle();
  expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
  await chooseReleaseReviewTerminal(made, how);
}

async function chooseTerminalBeforeWrite(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  how: "agent row" | "Previous tab",
) {
  await chooseReleaseReviewTerminal(made, how);
  made.saving.release();
}

describe("a terminal chosen from the phone after a file request waits behind notes.txt", () => {
  it.each([
    ["agent row", "before"],
    ["agent row", "after"],
    ["Previous tab", "before"],
    ["Previous tab", "after"],
  ] as const)(
    "saves v and gives the chosen session one key with %s %s the write returns",
    async (how, when) => {
      const made = await behindSaveWithReleaseReview();
      if (when === "after") await chooseTerminalAfterWrite(made, how);
      else await chooseTerminalBeforeWrite(made, how);
      await expectSavedNotesAfterTerminalChoice(made);
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
    },
  );

  it("cancels the unseen question when the agent is already selected", async () => {
    const made = await behindSaveWithReleaseReview({ releaseReviewActive: true });
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId);
    await chooseReleaseReviewTerminal(made, "agent row");
    await expectSavedNotesAfterTerminalChoice(made);
  });
});

/** Home's notes.txt with "u" saving (held), then left for shop and plans.txt chosen from Hosts. */
async function homeSaveWhileLeavingForShop({ behind, dirty }: { behind: boolean; dirty: boolean }) {
  await onPhone();
  const made = await paneless({ notes: true, inspectNotes: true, autoSave: true });
  const work = await openedWork(made.app);
  made.app.workspace.renameTab(work.tabId, "Release review");
  await waitFor(() => expect(made.app.workspace.activeTab?.id).not.toBe(work.tabId));
  made.app.tabs.setFileBehind("home", behind);
  await phoneView("More").click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await expect.element(notesText()).toBeVisible();
  const saving = holdFileSave(made.files!);
  await notesText().click();
  await userEvent.keyboard("u");
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  const timers = dirty ? holdAutoSave() : undefined;
  if (dirty) await userEvent.keyboard("v");
  await phoneView("Hosts").click();
  await page.getByRole("button", { name: /^shop/u }).click();
  await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("shop"));
  await phoneView("Hosts").click();
  await page.getByRole("button", { name: "More actions for Home" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Files", exact: true }).click();
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("treeitem", { name: /^plans\.txt/u }).click();
  await waitFor(() =>
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
  await waitFor(() => expect(made.app.tabs.selectedProject()?.name).toBe("Home"));
  await expect
    .element(
      page
        .getByRole("navigation", { name: "Workspace views" })
        .getByRole("button", { name: /^Terminal/u }),
    )
    .toHaveAttribute("aria-current", "page");
  return { ...made, work, saving, timers };
}

describe("a file chosen from Hosts after leaving Home for shop", () => {
  it.each([false, true])(
    "opens plans.txt once the clean save returns (file already behind: %s)",
    async (behind) => {
      const made = await homeSaveWhileLeavingForShop({ behind, dirty: false });
      made.saving.release();
      await waitFor(() =>
        expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("plans.txt"),
      );
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      await phoneView("More").click();
      await page.getByRole("button", { name: "Files", exact: true }).click();
      await expect.element(page.getByRole("textbox", { name: "Edit plans.txt" })).toBeVisible();
    },
  );

  it.each([false, true])(
    "keeps the save question and chosen file for a second edit (file already behind: %s)",
    async (behind) => {
      const made = await homeSaveWhileLeavingForShop({ behind, dirty: true });
      made.saving.release();
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
      await settle();
      expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: true,
      });
      await phoneView("More").click();
      await page.getByRole("button", { name: "Files", exact: true }).click();
      const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
      await expect.element(dialog).toBeVisible();
      await expect
        .element(dialog)
        .toMatchTextContent("Opening plans.txt without saving drops your edits.");
    },
  );
});

async function choosePaletteCommand(app: Workbench, label: RegExp) {
  app.setPaletteOpen(true);
  await page.getByRole("combobox").fill(label.source.replace(/^\^/u, "").replace(/\$$/u, ""));
  await page.getByRole("option", { name: label }).click();
  await waitFor(() => expect(app.getState().paletteOpen).toBe(false));
}

async function chooseHomeFileFromHosts(name: string) {
  await phoneView("Hosts").click();
  await page.getByRole("button", { name: "More actions for Home" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Files", exact: true }).click();
  await page.getByRole("treeitem", { name: new RegExp(`^${name.replace(/\./gu, "\\.")}`) }).click();
}

async function expectPhoneNotesSavedAndVisible(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
) {
  made.timers.run();
  await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  const saved = await openedText(made.files!, "notes.txt");
  expect(new TextDecoder().decode(saved.bytes)).toMatch(/uv/u);
  await phoneView("More").click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await settle();
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
    path: "notes.txt",
    dirty: false,
  });
  await expect
    .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
    .not.toBeInTheDocument();
}

type MadeWithEditor = Pick<Awaited<ReturnType<typeof behindSaveWithReleaseReview>>, "editor">;

async function expectSaveSettled(made: MadeWithEditor) {
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
}

function expectPlansQuestion(made: MadeWithEditor) {
  expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
}

async function expectQuestionAfter(
  act: (made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>) => void,
) {
  const made = await behindSaveWithReleaseReview();
  act(made);
  made.saving.release();
  await expectSaveSettled(made);
  await settle();
  expectPlansQuestion(made);
  expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
    path: "notes.txt",
    dirty: true,
  });
}

async function createTerminalFromPhonePalette(
  made: Awaited<ReturnType<typeof behindSaveWithReleaseReview>>,
  command: "New local terminal" | "Split pane down",
  when: "before" | "after",
) {
  const oldTab = made.app.workspace.activeTab!;
  const oldPanes = paneIds(oldTab.root);
  if (when === "after") {
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    expectPlansQuestion(made);
  }
  await choosePaletteCommand(made.app, new RegExp(`^${command}`, "u"));
  const active = made.app.workspace.activeTab!;
  const createdPane =
    command === "Split pane down"
      ? paneIds(active.root).find((id) => !oldPanes.includes(id))
      : active.focused;
  if (!createdPane) throw new Error("the command opened no pane");
  await waitFor(() => expect(paneView(createdPane)?.contains(document.activeElement)).toBe(true));
  if (when === "before") made.saving.release();
  await expectSaveSettled(made);
  await settle();
  await settle();
  window.tauminusSentToHost = [];
  await userEvent.keyboard("j");
  await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  await expectPhoneNotesSavedAndVisible(made);
  expect(made.app.workspace.activeTab?.id).toBe(active.id);
}

describe("a terminal created on a phone while plans.txt waits behind notes.txt", () => {
  it.each([
    ["New local terminal", "before"],
    ["New local terminal", "after"],
    ["Split pane down", "before"],
    ["Split pane down", "after"],
  ] as const)(
    "saves edits and gives only the new pane one key with %s %s the write returns",
    async (command, when) => {
      expect.hasAssertions();
      const made = await behindSaveWithReleaseReview();
      await createTerminalFromPhonePalette(made, command, when);
    },
  );
});

describe("the current notes.txt chosen on a phone while plans.txt waits behind a save", () => {
  it.each(["before", "after"] as const)(
    "saves the newer edit and leaves no stale question (%s the write returns)",
    async (when) => {
      const made = await behindSaveWithReleaseReview();
      if (when === "after") {
        made.saving.release();
        await expectSaveSettled(made);
        await settle();
        expectPlansQuestion(made);
      }
      const opened = vi.spyOn(made.editor!, "open");
      onTestFinished(() => opened.mockRestore());
      await chooseHomeFileFromHosts("notes.txt");
      await waitFor(() =>
        expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "notes.txt" })),
      );
      if (when === "before") {
        made.saving.release();
        await expectSaveSettled(made);
        await settle();
      }
      await expectPhoneNotesSavedAndVisible(made);
    },
  );
});

describe("New local terminal on the desktop while a kept plans.txt waits behind notes.txt", () => {
  it("keeps the manual edit, the new pane's focus and its one key", async () => {
    const made = await plansSelectedBehindSave(false, true, "u", "v");
    await choosePaletteCommand(made.app, /^New local terminal/u);
    const tab = made.app.workspace.activeTab!;
    const pane = tab.focused;
    await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    await settle();
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .not.toBeInTheDocument();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: true,
    });
    expect(made.view.state.doc.toString()).toBe(made.text);
    expect(made.app.workspace.activeTab?.id).toBe(tab.id);
    expect(paneView(pane)?.contains(document.activeElement)).toBe(true);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  });
});

/** Starts notes.txt's automatic save and holds its next timer. */
async function startAutoNotesSave(saving: ReturnType<typeof holdFileSave>) {
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  return holdAutoSave();
}

/** Starts notes.txt's manual save. */
async function startManualNotesSave(saving: ReturnType<typeof holdFileSave>) {
  await userEvent.keyboard("{Control>}s{/Control}");
  await waitFor(() => expect(saving.save).toHaveBeenCalled());
  return undefined;
}

/** Home's notes.txt over a local terminal; `panes` 2 splits it to the right once. */
async function desktopNotesBehindTerminal(autoSave: boolean, panes = 1, inactive = false) {
  const made = await paneless({ notes: true, inspectNotes: true, autoSave });
  expect(made.app.workspace.newTab(HOME_TERMINAL).ok).toBe(true);
  const terminalId = made.app.workspace.activeTab?.id;
  expect(terminalId).toBeDefined();
  await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(terminalId));
  for (let pane = 1; pane < panes; pane += 1)
    expect(made.app.workspace.split(pane % 2 ? "row" : "column").ok).toBe(true);
  const tab = made.app.workspace.activeTab!;
  await waitFor(() => {
    for (const pane of paneIds(tab.root))
      expect(made.app.workspace.terminal(pane)?.getStatus().kind).toBe("running");
  });
  expect(!inactive || made.app.workspace.newTab(HOME_TERMINAL).ok).toBe(true);
  made.app.tabs.setFileBehind("home", false);
  await expect.element(notesText()).toBeVisible();
  return {
    ...made,
    tabId: tab.id,
    oldPanes: paneIds(tab.root),
    focusedBefore: tab.focused,
  };
}

/** Edits notes.txt ("u" then "v"), holds its save, and clicks kept plans.txt with its lookup held. */
async function desktopKeptPlansBehindSave(autoSave: boolean, panes = 1, inactive = false) {
  const made = await desktopNotesBehindTerminal(autoSave, panes, inactive);
  made.app.tabs.fileTab("home", "plans.txt", "keep");
  const content = notesText().element();
  const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  const base = view.state.doc.toString();
  view.dispatch({ selection: { anchor: view.state.doc.length } });
  view.focus();
  const saving = holdFileSave(made.files!);
  await userEvent.keyboard("u");
  const timers = autoSave ? await startAutoNotesSave(saving) : await startManualNotesSave(saving);
  await userEvent.keyboard("v");
  expect(view.state.doc.toString()).toBe(`${base}uv`);
  let releaseLookup!: () => void;
  const lookup = new Promise<string>((resolve) => {
    releaseLookup = () => resolve("test");
  });
  const context = vi.spyOn(made.inspector!.client, "context").mockReturnValue(lookup);
  onTestFinished(() => context.mockRestore());
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("tab", { name: "plans.txt, file", exact: true }).click();
  await waitFor(() => expect(context).toHaveBeenCalled());
  return { ...made, view, base, saving, timers, releaseLookup, opened };
}

/** Runs a desktop pane command from the palette and says which panes it chose. */
async function chooseDesktopPane(
  app: Workbench,
  made: { oldPanes: readonly PaneId[]; focusedBefore: PaneId },
  command: "Split pane down" | "Split pane right" | "Focus pane on the left",
) {
  const before = app.workspace.activeTab!;
  await choosePaletteCommand(app, new RegExp(`^${command}`, "u"));
  const after = app.workspace.activeTab!;
  expect(after.id).toBe(before.id);
  const chosen =
    command === "Focus pane on the left"
      ? made.oldPanes.find((pane) => pane !== made.focusedBefore)!
      : paneIds(after.root).find((pane) => !made.oldPanes.includes(pane))!;
  const other = command === "Focus pane on the left" ? made.focusedBefore : made.oldPanes[0]!;
  expect(after.focused).toBe(chosen);
  return { chosen, other };
}

/** The chosen pane is visible and focused, gets one `j`, and the other pane none. */
async function expectChosenPaneOnlyJ(
  made: { app: Workbench; backend: Listed },
  chosen: PaneId,
  other: PaneId,
) {
  await waitFor(() => expect(paneView(chosen)?.checkVisibility()).toBe(true));
  await waitFor(() => expect(paneView(chosen)?.contains(document.activeElement)).toBe(true));
  await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
  await settle();
  window.tauminusSentToHost = [];
  await userEvent.keyboard("j");
  await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
  await waitFor(() => expect(screen(made.app, chosen)).toContain("j"));
  expect(screen(made.app, other)).not.toContain("j");
}

/** After an automatic save choice: both edits save, the file is clean, and no question opens. */
async function expectAutoNotesSaved(made: Awaited<ReturnType<typeof desktopKeptPlansBehindSave>>) {
  made.saving.release();
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
  made.timers!.run();
  await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
  const saved = await openedText(made.files!, "notes.txt");
  expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}uv`);
}

/** After a manual save choice: only the held write lands, v stays in the buffer, and no question opens. */
async function expectManualNotesKept(made: Awaited<ReturnType<typeof desktopKeptPlansBehindSave>>) {
  made.saving.release();
  await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
  await settle();
  expect(made.editor!.getSnapshot().asking).toBeUndefined();
  expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
    path: "notes.txt",
    dirty: true,
  });
  expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
  expect(made.saving.save).toHaveBeenCalledTimes(1);
  const saved = await openedText(made.files!, "notes.txt");
  expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}u`);
}

/** Lets plans.txt's lookup finish; the open waits behind the held write. */
async function releaseLookupBeforePaneChoice(
  made: Awaited<ReturnType<typeof desktopKeptPlansBehindSave>>,
) {
  made.releaseLookup();
  await waitFor(() =>
    expect(made.opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
}

/** Lets plans.txt's lookup finish after the pane choice and checks the open was dropped. */
async function releaseLookupAfterPaneChoice(
  made: Awaited<ReturnType<typeof desktopKeptPlansBehindSave>>,
) {
  made.releaseLookup();
  await settle();
  expect(made.opened).not.toHaveBeenCalled();
}

describe("desktop pane commands with plans.txt waiting behind notes.txt", () => {
  it.each([
    ["Split pane down", 1, true, "before"],
    ["Split pane down", 1, false, "before"],
    ["Split pane down", 1, true, "after"],
    ["Split pane down", 1, false, "after"],
    ["Split pane right", 1, true, "before"],
    ["Split pane right", 1, false, "before"],
    ["Split pane right", 1, true, "after"],
    ["Split pane right", 1, false, "after"],
    ["Focus pane on the left", 2, true, "before"],
    ["Focus pane on the left", 2, false, "before"],
    ["Focus pane on the left", 2, true, "after"],
    ["Focus pane on the left", 2, false, "after"],
  ] as const)(
    "%s with pane count %s and auto save %s chosen %s the write returns keeps the file behind and gives only the chosen pane one key",
    async (command, panes, autoSave, when) => {
      expect.hasAssertions();
      const made = await desktopKeptPlansBehindSave(autoSave, panes);
      if (when === "before") await releaseLookupBeforePaneChoice(made);
      else {
        made.saving.release();
        await expectSaveSettled(made);
        await settle();
      }
      const { chosen, other } = await chooseDesktopPane(made.app, made, command);
      if (when === "after") await releaseLookupAfterPaneChoice(made);
      await expectChosenPaneOnlyJ(made, chosen, other);
      if (autoSave) await expectAutoNotesSaved(made);
      else await expectManualNotesKept(made);
    },
  );
});

describe("desktop pane commands with clean notes.txt in front", () => {
  it.each([
    ["Split pane down", 1],
    ["Split pane right", 1],
    ["Focus pane on the left", 2],
  ] as const)(
    "%s sends the clean file behind and gives only the chosen pane one key",
    async (command, panes) => {
      expect.hasAssertions();
      const made = await desktopNotesBehindTerminal(false, panes);
      const content = notesText().element();
      const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
      if (!view) throw new Error("no editor view");
      const text = view.state.doc.toString();
      const save = vi.spyOn(made.files!, "save");
      onTestFinished(() => save.mockRestore());
      const { chosen, other } = await chooseDesktopPane(made.app, made, command);
      await expectChosenPaneOnlyJ(made, chosen, other);
      expect(view.state.doc.toString()).toBe(text);
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: false,
      });
      expect(save).not.toHaveBeenCalled();
    },
  );
});

describe("desktop pane commands that are refused or do not choose a pane", () => {
  it("keeps notes.txt and its pending plans.txt open for a refused split", async () => {
    const made = await desktopKeptPlansBehindSave(false);
    made.releaseLookup();
    await waitFor(() =>
      expect(made.opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
    );
    made.app.tabs.setWorkArea({ width: 0, height: 0 });
    expect(made.app.commands.run("pane.splitDown")).toEqual({ status: "ran" });
    await settle();
    expect(made.app.getState().filesBehind.has("home")).toBe(false);
    await expect.element(notesText()).toBeVisible();
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    expectPlansQuestion(made);
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .toBeVisible();
  });

  it("keeps notes.txt and its pending plans.txt open when there is no pane in that direction", async () => {
    const made = await desktopKeptPlansBehindSave(false);
    made.releaseLookup();
    await waitFor(() =>
      expect(made.opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
    );
    expect(made.app.commands.run("pane.focusLeft")).toEqual({
      status: "unavailable",
      reason: "No pane in this direction",
    });
    await settle();
    expect(made.app.getState().filesBehind.has("home")).toBe(false);
    await expect.element(notesText()).toBeVisible();
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    expectPlansQuestion(made);
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .toBeVisible();
  });

  it("keeps notes.txt and its pending plans.txt open for a pane choice not made by the person", async () => {
    const made = await desktopKeptPlansBehindSave(false, 2);
    made.releaseLookup();
    await waitFor(() =>
      expect(made.opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
    );
    const left = made.oldPanes.find((pane) => pane !== made.focusedBefore)!;
    made.app.workspace.focusPane(left, { chosen: false, focusTerminal: false });
    await settle();
    expect(made.app.getState().filesBehind.has("home")).toBe(false);
    await expect.element(notesText()).toBeVisible();
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    expectPlansQuestion(made);
    await expect
      .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
      .toBeVisible();
  });
});

describe("the Save changes question can be found by its exact dialog name", () => {
  it("on the desktop", async () => {
    const made = await desktopKeptPlansBehindSave(false);
    made.releaseLookup();
    await waitFor(() =>
      expect(made.opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
    );
    made.saving.release();
    await expectSaveSettled(made);
    await settle();
    expectPlansQuestion(made);
    const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
    await expect.element(dialog).toBeVisible();
    await expect.element(dialog.getByRole("heading", { name: "Save changes?" })).toBeVisible();
    expect(page.getByRole("dialog", { name: /Save changes/u }).query()).toBeNull();
  });

  it("on the phone", async () => {
    const made = await chosenBehindAutoSave(() => holdAutoSave());
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    await settle();
    expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
    await phoneView("More").click();
    await page.getByRole("button", { name: "Files", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Unsaved changes in notes.txt" });
    await expect.element(dialog).toBeVisible();
    await expect.element(dialog.getByRole("heading", { name: "Save changes?" })).toBeVisible();
    expect(page.getByRole("dialog", { name: /Save changes/u }).query()).toBeNull();
  });
});

describe("opens that must not cancel an incoming file choice", () => {
  it("keeps the file choice for a background terminal", async () => {
    await expectQuestionAfter((made) => {
      expect(made.app.workspace.newTab(HOME_TERMINAL, undefined, { behind: true }).ok).toBe(true);
    });
  });

  it("keeps the file choice for a restored terminal", async () => {
    await expectQuestionAfter((made) => {
      const spec = made.app.workspace.focusedSpec()!;
      expect(
        made.app.workspace.openTemplate({ kind: "pane", spec }, HOME_TERMINAL, { restored: true })
          .ok,
      ).toBe(true);
    });
  });

  it("keeps the file choice for an automatic tab activation", async () => {
    await expectQuestionAfter((made) => {
      made.app.workspace.activateTab(made.work.tabId, { chosen: false });
      expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId);
    });
  });

  it("keeps the file choice for a failed create", async () => {
    await expectQuestionAfter((made) => {
      expect(
        made.app.workspace.openTemplate(
          { kind: "split", direction: "row", sizes: [], children: [] },
          HOME_TERMINAL,
        ).ok,
      ).toBe(false);
    });
  });

  it("keeps the file choice for an unsupported split on a preview tab", async () => {
    await expectQuestionAfter((made) => {
      made.app.workspace.openPreview(HOME_TERMINAL, undefined, { name: "Preview" });
      expect(made.app.workspace.activeTab?.kind).toBe("preview");
      expect(made.app.workspace.split("column").ok).toBe(false);
    });
  });
});

/** Opens the real actions menu of a terminal tab, by default the active one. */
async function openTerminalMenu(app: Workbench, tabId = app.workspace.activeTab!.id) {
  const name = app.tabNames.nameOf(tabId) || "Terminal";
  await page.getByRole("tab", { name, exact: true }).click({ button: "right" });
  const menu = page.getByRole("menu", { name: `Actions for ${name}` });
  await expect.element(menu).toBeVisible();
  return menu;
}

describe("real terminal tab menu splits refused for room keep the save question", () => {
  it.each(
    [
      ["Split Right", { width: 0, height: 1000 }, "No room for another pane side by side"] as const,
      [
        "Split Down",
        { width: 1000, height: 0 },
        "No room for another pane top and bottom",
      ] as const,
    ].flatMap(([item, area, reason]) =>
      (["active", "inactive"] as const).flatMap((target) =>
        (["before", "after"] as const).map((lookup) => ({ item, area, reason, target, lookup })),
      ),
    ),
  )(
    "$item on the $target tab, with the lookup done $lookup the refusal, keeps both panes and saves only u",
    async ({ item, area, reason, target, lookup }) => {
      expect.hasAssertions();
      const made = await desktopKeptPlansBehindSave(true, 2, target === "inactive");
      if (lookup === "before") await releaseLookupBeforePaneChoice(made);
      made.app.tabs.setWorkArea({ width: area.width, height: area.height });
      const shown = made.app.workspace.activeTab!.id;
      expect(shown === made.tabId).toBe(target === "active");
      const menu = await openTerminalMenu(made.app, made.tabId);
      await menu.getByRole("menuitem", { name: item }).click();
      await expect.element(page.getByRole("alert").filter({ hasText: reason })).toBeVisible();
      const split = made.app.workspace.getSnapshot().tabs.find(({ id }) => id === made.tabId)!;
      expect(paneIds(split.root)).toEqual(made.oldPanes);
      expect(made.app.workspace.activeTab!.id).toBe(shown);
      await expect.element(notesText()).toBeVisible();
      expect(made.app.getState().filesBehind.has("home")).toBe(false);
      if (lookup === "after") await releaseLookupBeforePaneChoice(made);
      made.saving.release();
      await expectSaveSettled(made);
      await settle();
      made.timers!.run();
      await settle();
      expect(made.saving.save).toHaveBeenCalledTimes(1);
      const saved = await openedText(made.files!, "notes.txt");
      expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}u`);
      expectPlansQuestion(made);
      await expect
        .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
        .toBeVisible();
      expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
    },
  );
});

describe("real terminal tab menu splits of a full tab keep the save question", () => {
  it.each(
    (["Split Right", "Split Down"] as const).flatMap((item) =>
      (["active", "inactive"] as const).flatMap((target) =>
        (["before", "after"] as const).map((lookup) => ({ item, target, lookup })),
      ),
    ),
  )(
    "$item on the $target tab, with the lookup done $lookup the refusal, changes nothing",
    async ({ item, target, lookup }) => {
      expect.hasAssertions();
      const made = await desktopKeptPlansBehindSave(true, MAX_PANES_PER_TAB, target === "inactive");
      if (lookup === "before") await releaseLookupBeforePaneChoice(made);
      made.app.tabs.setWorkArea({ width: 6000, height: 4000 });
      const shown = made.app.workspace.activeTab!.id;
      expect(shown === made.tabId).toBe(target === "active");
      const menu = await openTerminalMenu(made.app, made.tabId);
      await menu.getByRole("menuitem", { name: item }).click();
      const warning = page.getByRole("alert").filter({ hasText: "A tab holds at most 16 panes" });
      await expect.element(warning).toBeVisible();
      expect(made.app.workspace.activeTab!.id).toBe(shown);
      const full = made.app.workspace.getSnapshot().tabs.find(({ id }) => id === made.tabId)!;
      expect(paneIds(full.root)).toEqual(made.oldPanes);
      await expect.element(notesText()).toBeVisible();
      expect(made.app.getState().filesBehind.has("home")).toBe(false);
      if (lookup === "after") await releaseLookupBeforePaneChoice(made);
      made.saving.release();
      await expectSaveSettled(made);
      await settle();
      expectPlansQuestion(made);
      expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
    },
  );
});

describe("real terminal tab menu splits with plans.txt waiting behind notes.txt", () => {
  it.each([
    ["Split Right", "active"],
    ["Split Down", "active"],
    ["Split Right", "inactive"],
    ["Split Down", "inactive"],
  ] as const)(
    "%s on the %s tab sends the file behind and gives only the chosen pane one key",
    async (item, target) => {
      expect.hasAssertions();
      const made = await desktopKeptPlansBehindSave(true, 1, target === "inactive");
      await releaseLookupBeforePaneChoice(made);
      const oldPanes = made.oldPanes;
      const menu = await openTerminalMenu(made.app, made.tabId);
      await menu.getByRole("menuitem", { name: item }).click();
      const tab = made.app.workspace.activeTab!;
      expect(tab.id).toBe(made.tabId);
      const chosen = paneIds(tab.root).find((pane) => !oldPanes.includes(pane))!;
      const other = oldPanes[0]!;
      expect(tab.focused).toBe(chosen);
      await expectChosenPaneOnlyJ(made, chosen, other);
      await expectAutoNotesSaved(made);
    },
  );
});

/** Picks the Release review tab row, or the Home project row, in the real Hosts tree. */
async function chooseHostsRow(what: "tab" | "project", activation: "click" | "Enter") {
  if (what === "tab") await page.getByRole("button", { name: "Show tabs in Home" }).click();
  const name = what === "tab" ? "Release review" : "Home";
  const row = page.getByRole("treeitem", { name, exact: true });
  await settle();
  row.element().focus();
  await expect.element(row).toHaveFocus();
  if (activation === "click") await row.click();
  else await userEvent.keyboard("{Enter}");
  return row;
}

/** The selected Release review pane is focused, gets one j, and the file is behind. */
async function expectReleaseReviewTakesOnlyJ(made: {
  app: Workbench;
  backend: Listed;
  work: { pane: PaneId };
}) {
  const pane = made.work.pane;
  await waitFor(() => expect(paneView(pane)?.checkVisibility()).toBe(true));
  await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
  await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
  await settle();
  window.tauminusSentToHost = [];
  await userEvent.keyboard("j");
  await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
}

/** Notes.txt with a held u auto save, v typed, and plans.txt queued behind the write. */
async function releaseReviewQueuedSave() {
  const made = await notesOverReleaseReview(true, false, true);
  made.app.tabs.fileTab("home", "plans.txt", "keep");
  made.view.dispatch({ selection: { anchor: made.view.state.doc.length } });
  made.view.focus();
  const saving = holdFileSave(made.files!);
  await userEvent.keyboard("u");
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  const timers = holdAutoSave();
  await userEvent.keyboard("v");
  const base = made.text;
  expect(made.view.state.doc.toString()).toBe(`${base}uv`);
  let releaseLookup!: () => void;
  const lookup = new Promise<string>((resolve) => {
    releaseLookup = () => resolve("test");
  });
  const context = vi.spyOn(made.inspector!.client, "context").mockReturnValue(lookup);
  onTestFinished(() => context.mockRestore());
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  await page.getByRole("tab", { name: "plans.txt, file", exact: true }).click();
  await waitFor(() => expect(context).toHaveBeenCalled());
  releaseLookup();
  await waitFor(() =>
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ path: "plans.txt" })),
  );
  return { ...made, base, saving, timers };
}

describe("Hosts selections of Release review with a clean notes.txt in front", () => {
  it.each(["click", "Enter"] as const)(
    "the tab row chosen by %s sends the file behind and gives the terminal one key",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      const text = made.view.state.doc.toString();
      await chooseHostsRow("tab", activation);
      await expectReleaseReviewTakesOnlyJ(made);
      expect(made.view.state.doc.toString()).toBe(text);
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: false,
      });
    },
  );
});

describe("Hosts selections of Release review with plans.txt queued behind notes.txt", () => {
  it.each(["click", "Enter"] as const)(
    "the tab row chosen by %s sends the file behind, saves uv and leaves no question",
    async (activation) => {
      expect.hasAssertions();
      const made = await releaseReviewQueuedSave();
      await chooseHostsRow("tab", activation);
      await expectReleaseReviewTakesOnlyJ(made);
      made.saving.release();
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
      made.timers.run();
      await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
      const saved = await openedText(made.files!, "notes.txt");
      expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}uv`);
    },
  );
});

describe("the Home project row in Hosts brings back what Home had in front", () => {
  it.each(["click", "Enter"] as const)(
    "chosen by %s, notes.txt stays in front and the keyboard stays on Hosts",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      await waitFor(() => expect(made.app.tabs.openFiles("home")).toEqual(["notes.txt"]));
      const row = await chooseHostsRow("project", activation);
      await settle();
      await settle();
      await expect.element(row).toHaveFocus();
      await expect.element(notesText()).toBeVisible();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await settle();
      expect(sentToTerminals(made.backend)).toEqual([]);
      expect(made.view.state.doc.toString()).toBe(made.text);
      expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId);
    },
  );

  it.each(["click", "Enter"] as const)(
    "chosen by %s after another project, notes.txt is in front again",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      await page.getByRole("treeitem", { name: /^shop/u }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      const row = await chooseHostsRow("project", activation);
      await expect.element(notesText()).toBeVisible();
      await settle();
      await settle();
      await expect.element(row).toHaveFocus();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await settle();
      expect(sentToTerminals(made.backend)).toEqual([]);
      expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false);
    },
  );

  it.each(["click", "Enter"] as const)(
    "chosen by %s, a file that waits for the save of notes.txt still asks",
    async (activation) => {
      expect.hasAssertions();
      const made = await releaseReviewQueuedSave();
      await chooseHostsRow("project", activation);
      await settle();
      made.saving.release();
      await expectSaveSettled(made);
      await settle();
      expectPlansQuestion(made);
      expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
    },
  );

  it.each(["click", "Enter"] as const)(
    "chosen by %s after tabless shop ended a waiting open, does not focus the text",
    async (activation) => {
      expect.hasAssertions();
      const made = await releaseReviewQueuedSave();
      await page.getByRole("treeitem", { name: /^shop/u }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      const row = await chooseHostsRow("project", activation);
      await expect.element(notesText()).toBeVisible();
      await settle();
      await settle();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await settle();
      expect(sentToTerminals(made.backend)).toEqual([]);
      await expect.element(row).toHaveFocus();
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      made.saving.release();
      await expectSaveSettled(made);
      made.timers.run();
      await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
      await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
      expect(made.editor!.getSnapshot().docs.get("home")?.path).toBe("notes.txt");
      const saved = await openedText(made.files!, "notes.txt");
      expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}uv`);
    },
  );

  it.each(["click", "Enter"] as const)(
    "chosen by %s, a terminal in front stays there and takes the keyboard",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      made.app.tabs.setFileBehind("home", true);
      await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
      await chooseHostsRow("project", activation);
      await expectReleaseReviewTakesOnlyJ(made);
      expect(made.view.state.doc.toString()).toBe(made.text);
    },
  );
});

describe("Home chosen after its selected file closed over a terminal", () => {
  it.each(["click", "Enter"] as const)(
    "by %s, with plans.txt still a tab, gives the visible terminal one key",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      made.app.tabs.fileTab("home", "plans.txt", "keep");
      await page.getByRole("button", { name: "Close notes.txt", exact: true }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      expect(made.app.tabs.openFiles("home")).toEqual(["plans.txt"]);
      await chooseHostsRow("project", activation);
      await settle();
      await settle();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
      expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId);
      await settle();
      expect(sentToTerminals(made.backend)).toEqual(["j"]);

      // Its remaining tab still opens over the terminal, and is in front then.
      await plansTab().click();
      await waitFor(() =>
        expect(made.editor!.getSnapshot().docs.get("home")?.body.kind).toBe("text"),
      );
      const row = await chooseHostsRow("project", activation);
      await settle();
      await expect.element(row).toHaveFocus();
    },
  );

  it.each(["click", "Enter"] as const)(
    "by %s, gives the terminal a key that comes before the next frame",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      await page.getByRole("button", { name: "Close notes.txt", exact: true }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      const row = page.getByRole("treeitem", { name: "Home", exact: true });
      row.element().focus();
      await settle();
      window.tauminusSentToHost = [];
      const release = holdFrames();
      if (activation === "click") await row.click();
      else await userEvent.keyboard("{Enter}");
      await userEvent.keyboard("j");
      release();
      await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
      await settle();
      expect(sentToTerminals(made.backend)).toEqual(["j"]);
      expect(made.app.workspace.activeTab?.id).toBe(made.work.tabId);
    },
  );

  it.each(["click", "Enter"] as const)(
    "by %s while plans.txt waits for its connection, still opens plans.txt behind the keyboard",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      made.app.tabs.fileTab("home", "plans.txt", "keep");
      await page.getByRole("button", { name: "Close notes.txt", exact: true }).click();
      await expect.element(notesText()).not.toBeInTheDocument();
      let release!: () => void;
      const lookup = new Promise<string>((resolve) => (release = () => resolve("test")));
      const context = vi.spyOn(made.inspector!.client, "context").mockReturnValue(lookup);
      onTestFinished(() => context.mockRestore());
      await plansTab().click();
      await waitFor(() => expect(context).toHaveBeenCalled());

      const row = await chooseHostsRow("project", activation);
      await settle();
      release();
      await waitFor(() =>
        expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
          path: "plans.txt",
          body: { kind: "text" },
        }),
      );
      await settle();
      await expect.element(row).toHaveFocus();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await settle();
      expect(sentToTerminals(made.backend)).toEqual([]);
      expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false);
    },
  );
});

describe("the Home project outside the docked Hosts tree with clean notes.txt in front", () => {
  it("chosen in the collapsed sidebar, leaves the keyboard on the rail", async () => {
    expect.hasAssertions();
    const made = await notesOverReleaseReview(true);
    made.app.windowLayout.setSidebar({ form: "rail", width: 300 });
    const rail = page.getByRole("button", { name: /^This computer, local/u });
    await rail.click();
    const fly = page.getByRole("dialog", { name: "This computer projects and tabs" });
    await fly.getByRole("button", { name: "Home", exact: true }).click();
    await expect.element(fly).not.toBeInTheDocument();
    await settle();
    await settle();
    await expect.element(rail).toHaveFocus();
    await expect.element(notesText()).toBeVisible();
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await settle();
    expect(sentToTerminals(made.backend)).toEqual([]);
    expect(made.view.state.doc.toString()).toBe(made.text);
  });

  it.each([
    ["its button", "click"],
    ["its button", "Enter"],
    ["the shortcut in the text", "click"],
    ["the shortcut in the text", "Enter"],
  ] as const)(
    "chosen in a narrow window's sheet, opened with %s, by %s, focuses the file's tab",
    async (opener, activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true, false, false, NARROW_WIDTH);
      if (opener === "its button") await page.getByRole("button", { name: "Show hosts" }).click();
      else {
        made.view.focus();
        await userEvent.keyboard("{Control>}{Shift>}h{/Shift}{/Control}");
      }
      await waitFor(() => expect(made.app.getState().navSheet).toBe(true));
      await chooseHostsRow("project", activation);
      await waitFor(() => expect(made.app.getState().navSheet).toBe(false));
      await settle();
      await settle();
      await expect.element(notesText()).toBeVisible();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await settle();
      expect(sentToTerminals(made.backend)).toEqual([]);
      expect(made.view.state.doc.toString()).toBe(made.text);
      await expect.element(page.getByRole("tab", { name: /^notes\.txt, file/u })).toHaveFocus();
    },
  );
});

/** Auto save would write a changed file 900 ms after the last key. */
const PAST_AUTO_SAVE_MS = 1150;

const fileBytes = async (files: FakeProjectFilesClient, path: string) =>
  new TextDecoder().decode((await openedText(files, path)).bytes);

type NotesInFront = Awaited<ReturnType<typeof notesOverReleaseReview>>;

const plansTab = () => page.getByRole("tab", { name: "plans.txt, file", exact: true });

/** Picks plans.txt while an edit of notes.txt is written; the returned release ends the write. */
async function plansBehindSave(made: NotesInFront) {
  const opened = vi.spyOn(made.editor!, "open");
  onTestFinished(() => opened.mockRestore());
  const saving = holdFileSave(made.files!);
  made.view.focus();
  await userEvent.keyboard("u");
  await expect.poll(() => saving.save.mock.calls.length, { timeout: 3000 }).toBe(1);
  await plansTab().click();
  await waitFor(() => expect(opened).toHaveBeenCalled());
  return saving.release;
}

/** Picks plans.txt, whose read or connection lookup ends with the returned release. */
async function plansBehindHost(made: NotesInFront, waits: "read" | "connection lookup") {
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  const read = made.files!.read.bind(made.files);
  const pending =
    waits === "read"
      ? vi.spyOn(made.files!, "read").mockImplementation(async (...args) => {
          await held;
          return read(...args);
        })
      : vi
          .spyOn(made.inspector!.client, "context")
          .mockImplementation(() => held.then(() => "test"));
  onTestFinished(() => pending.mockRestore());
  await plansTab().click();
  await waitFor(() => expect(pending).toHaveBeenCalled());
  return release;
}

describe("a key right after a project was chosen, with auto save on", () => {
  it.each(["as they come", "held"] as const)(
    "in the sheet opened from the text, frames %s, does not edit notes.txt",
    async (frames) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true, false, true, NARROW_WIDTH);
      made.view.focus();
      await userEvent.keyboard("{Control>}{Shift>}h{/Shift}{/Control}");
      await waitFor(() => expect(made.app.getState().navSheet).toBe(true));
      const row = page.getByRole("treeitem", { name: "Home", exact: true });
      await expect.element(row).toBeVisible();
      row.element().focus();
      await settle();
      window.tauminusSentToHost = [];
      const release = frames === "held" ? holdFrames() : undefined;
      await userEvent.keyboard("{Enter}j");
      release?.();
      await waitFor(() => expect(made.app.getState().navSheet).toBe(false));
      await new Promise((resolve) => setTimeout(resolve, PAST_AUTO_SAVE_MS));
      expect(await fileBytes(made.files!, "notes.txt")).toBe(made.text);
      expect(made.view.state.doc.toString()).toBe(made.text);
      expect(sentToTerminals(made.backend)).toEqual([]);
      await expect.element(page.getByRole("tab", { name: /^notes\.txt, file/u })).toHaveFocus();
    },
  );

  it("in the palette opened from the text, does not edit notes.txt", async () => {
    expect.hasAssertions();
    const made = await notesOverReleaseReview(true, false, true);
    made.view.focus();
    made.app.setPaletteOpen(true);
    await page.getByRole("combobox").fill("Home");
    await expect
      .element(page.getByRole("option", { name: /^Home\s*\/home\/me on This computer/u }))
      .toHaveAttribute("aria-selected", "true");
    window.tauminusSentToHost = [];
    const release = holdFrames();
    await userEvent.keyboard("{Enter}j");
    release();
    await waitFor(() => expect(made.app.getState().paletteOpen).toBe(false));
    await new Promise((resolve) => setTimeout(resolve, PAST_AUTO_SAVE_MS));
    expect(await fileBytes(made.files!, "notes.txt")).toBe(made.text);
    expect(made.view.state.doc.toString()).toBe(made.text);
    expect(sentToTerminals(made.backend)).toEqual([]);
    await expect.element(page.getByRole("tab", { name: /^notes\.txt, file/u })).toHaveFocus();
  });

  it.each([
    ["read", "click"],
    ["read", "Enter"],
    ["connection lookup", "click"],
    ["connection lookup", "Enter"],
    ["save of notes.txt", "click"],
    ["save of notes.txt", "Enter"],
  ] as const)(
    "with plans.txt still waiting for its %s, chosen in Hosts by %s, does not edit plans.txt",
    async (waits, activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true, false, true);
      made.app.tabs.fileTab("home", "plans.txt", "keep");
      const release = await (waits === "save of notes.txt"
        ? plansBehindSave(made)
        : plansBehindHost(made, waits));
      const row = await chooseHostsRow("project", activation);
      await expect.element(row).toHaveFocus();
      release();
      await expect
        .element(page.getByRole("textbox", { name: "Edit plans.txt" }))
        .toHaveTextContent("later plan");
      await settle();
      window.tauminusSentToHost = [];
      await userEvent.keyboard("j");
      await new Promise((resolve) => setTimeout(resolve, PAST_AUTO_SAVE_MS));
      expect(await fileBytes(made.files!, "plans.txt")).toBe("later plan\n");
      expect(sentToTerminals(made.backend)).toEqual([]);
      await expect.element(row).toHaveFocus();
    },
  );
});

/** A shop terminal with shop's notes.txt in front of it; `away` then shows a Home terminal. */
async function shopNotesInFront(away: boolean) {
  const made = await notesOverReleaseReview(true);
  const shop = made.app.projects.getSnapshot().projects.find((p) => p.name === "shop")!;
  await made.files!.write(shop.id, "notes.txt", "shop list\n");
  expect(made.app.tabs.newTerminalIn(shop).ok).toBe(true);
  const files = made.files!;
  made.editor!.open({
    projectId: shop.id,
    projectName: "shop",
    host: "This computer",
    hostId: null,
    scope: { host: null, root: "/home/me/shop", context: "test" },
    files: {
      read: (project, path) => files.read(project, path),
      readRange: (project, path, offset, length) => files.readRange(project, path, offset, length),
      write: (project, _scope, path, text, options) =>
        files.save(project, path, text, options.expected),
    },
    path: "notes.txt",
  });
  made.app.tabs.setFileBehind(shop.id, false);
  await expect.element(notesText()).toHaveTextContent("shop list");
  await settle();
  if (away) made.app.tabs.showTab(made.work.tabId);
  await settle();
  return { ...made, shop };
}

/** shop's notes.txt is in front, its tab has the keyboard, and j changes nothing. */
async function expectShopNotesTabKeepsKeyboard(made: Awaited<ReturnType<typeof shopNotesInFront>>) {
  await expect.element(notesText()).toHaveTextContent("shop list");
  await settle();
  await settle();
  window.tauminusSentToHost = [];
  await userEvent.keyboard("j");
  await settle();
  expect(sentToTerminals(made.backend)).toEqual([]);
  expect(made.editor!.getSnapshot().docs.get(made.shop.id)?.dirty).toBe(false);
  await expect.element(page.getByRole("tab", { name: /^notes\.txt, file/u })).toHaveFocus();
}

describe("a project with a file in front, chosen where no Hosts row keeps the keyboard", () => {
  it.each([
    ["click", true],
    ["click", false],
    ["Enter", true],
    ["Enter", false],
  ] as const)(
    "on Start by %s, with another project shown before: %s, focuses the file's tab",
    async (activation, away) => {
      expect.hasAssertions();
      const made = await shopNotesInFront(away);
      made.app.savedWorkspaces.openStart();
      await settle();
      made.app.start.setRecents({ kind: "ready", ids: [made.shop.id] });
      const recent = page
        .getByRole("list", { name: "Recent projects" })
        .getByRole("button", { name: /^shop/u });
      await expect.element(recent).toBeVisible();
      recent.element().focus();
      if (activation === "click") await recent.click();
      else await userEvent.keyboard("{Enter}");
      await expectShopNotesTabKeepsKeyboard(made);
    },
  );

  it.each([true, false])(
    "in the palette, with another project shown before: %s, focuses the file's tab",
    async (away) => {
      expect.hasAssertions();
      const made = await shopNotesInFront(away);
      made.app.setPaletteOpen(true);
      await page.getByRole("combobox").fill("shop");
      await page
        .getByRole("option", { name: /^shop\s*\/home\/me\/shop on This computer/u })
        .click();
      await expectShopNotesTabKeepsKeyboard(made);
    },
  );
});

describe("a new local terminal from This computer after picking remote shop", () => {
  it("sends Home's file behind and gives the new terminal one key", async () => {
    expect.hasAssertions();
    const made = await paneless({
      notes: true,
      inspectNotes: true,
      autoSave: true,
      remoteShop: true,
    });
    const work = await openedWork(made.app);
    made.app.workspace.renameTab(work.tabId, "Release review");
    made.app.tabs.showTab(work.tabId);
    await waitFor(() => expect(made.app.workspace.activeTab?.id).toBe(work.tabId));
    made.app.tabs.setFileBehind("home", false);
    await expect.element(notesText()).toBeVisible();
    const shop = made.app.projects.getSnapshot().projects.find((p) => p.name === "shop")!;
    expect(shop.host).not.toBeNull();
    await page.getByRole("treeitem", { name: "shop", exact: true }).click();
    await waitFor(() => expect(made.app.getState().pickedProject).toBe(shop.id));
    await page.getByRole("button", { name: "More actions for This computer" }).click();
    await page.getByRole("menuitem", { name: "New terminal" }).click();
    const tab = made.app.workspace.activeTab!;
    expect(tab).toMatchObject({ host: null, project: "home", kind: "terminal" });
    const pane = tab.focused;
    await waitFor(() =>
      expect(made.app.workspace.terminal(pane)?.getStatus().kind).toBe("running"),
    );
    await waitFor(() => expect(paneView(pane)?.checkVisibility()).toBe(true));
    await waitFor(() => expect(paneView(pane)?.contains(document.activeElement)).toBe(true));
    await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
    await settle();
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: false,
    });
    const saved = await openedText(made.files!, "notes.txt");
    expect(new TextDecoder().decode(saved.bytes)).toBe("list (\nlist two\n");
  });
});

async function chooseStripReleaseReview(activation: "click" | "Enter") {
  const tab = page.getByRole("tab", { name: "Release review", exact: true });
  await settle();
  tab.element().focus();
  await expect.element(tab).toHaveFocus();
  if (activation === "click") await tab.click();
  else await userEvent.keyboard("{Enter}");
}

describe("the selected Release review tab in the strip with clean notes.txt in front", () => {
  it.each(["click", "Enter"] as const)(
    "%s sends the file behind and gives the terminal one key",
    async (activation) => {
      expect.hasAssertions();
      const made = await notesOverReleaseReview(true);
      const text = made.view.state.doc.toString();
      await chooseStripReleaseReview(activation);
      await expectReleaseReviewTakesOnlyJ(made);
      expect(made.view.state.doc.toString()).toBe(text);
      expect(made.editor!.getSnapshot().asking).toBeUndefined();
      expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
        path: "notes.txt",
        dirty: false,
      });
    },
  );
});

describe("the collapsed sidebar flyout with clean notes.txt in front", () => {
  it("selecting Release review sends the file behind and gives the terminal one key", async () => {
    expect.hasAssertions();
    const made = await notesOverReleaseReview(true);
    const text = made.view.state.doc.toString();
    made.app.windowLayout.setSidebar({ form: "rail", width: 300 });
    await expect.element(page.getByRole("navigation", { name: "Hosts (collapsed)" })).toBeVisible();
    await page.getByRole("button", { name: /^This computer, local/u }).click();
    const fly = page.getByRole("dialog", { name: "This computer projects and tabs" });
    await expect.element(fly).toBeVisible();
    await fly.getByRole("button", { name: "Release review", exact: true }).click();
    await expectReleaseReviewTakesOnlyJ(made);
    expect(made.view.state.doc.toString()).toBe(text);
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    expect(made.editor!.getSnapshot().docs.get("home")).toMatchObject({
      path: "notes.txt",
      dirty: false,
    });
  });
});

describe("the host tree after a startup notice's first agent list answers", () => {
  it("does not report a missing row once the agent's row commits", async () => {
    expect.hasAssertions();
    const release = holdFirstList();
    const made = await paneless({ startupNotice: true });
    const missed: string[] = [];
    const notify = made.app.hosts.notify.bind(made.app.hosts);
    const spy = vi.spyOn(made.app.hosts, "notify").mockImplementation((text) => {
      missed.push(text);
      notify(text);
    });
    onTestFinished(() => spy.mockRestore());
    release();
    await waitFor(() => expect(made.backend.attached).toEqual(["session-1"]));
    await waitFor(() => expect(made.app.workspace.activeTab?.kind).toBe("agent"));
    await waitFor(() => expect(currentHostsRow()).toBeDefined());
    await new Promise(requestAnimationFrame);
    await settle();
    expect(missed).not.toContain("The active tab has no row in the host tree");
    expect(currentHostsRow()).toBeDefined();
  });
});

async function twoPaneQueuedFileBehind() {
  const made = await desktopKeptPlansBehindSave(true, 2);
  await releaseLookupBeforePaneChoice(made);
  made.app.tabs.setFileBehind("home", true);
  await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
  const left = made.oldPanes.find((id) => id !== made.focusedBefore)!;
  const right = made.focusedBefore;
  await waitFor(() => expect(paneView(left)?.checkVisibility()).toBe(true));
  return { ...made, left, right };
}

async function focusPaneLayoutControl() {
  const control = page.getByRole("button", { name: "Pane layout", exact: true });
  control.element().focus();
  await expect.element(control).toHaveFocus();
}

async function expectQueuedQuestionKept(made: Awaited<ReturnType<typeof twoPaneQueuedFileBehind>>) {
  made.saving.release();
  await expectSaveSettled(made);
  await settle();
  expect(made.editor!.getSnapshot().asking?.next).toBe("plans.txt");
  expect(made.app.getState().filesBehind.has("home")).toBe(true);
  expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
  made.timers!.run();
  await settle();
  expect(made.saving.save).toHaveBeenCalledTimes(1);
  const saved = await openedText(made.files!, "notes.txt");
  expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}u`);
  made.app.tabs.setFileBehind("home", false);
  await expect
    .element(page.getByRole("dialog", { name: "Unsaved changes in notes.txt" }))
    .toBeVisible();
}

describe("controls inside a pane while a dirty file wait is queued", () => {
  it("cancelling pane corner Close keeps the pending question, file and edit", async () => {
    expect.hasAssertions();
    const made = await twoPaneQueuedFileBehind();
    const leftPane = page.elementLocator(paneView(made.left)!);
    await leftPane.hover();
    await focusPaneLayoutControl();
    window.tauminusSentToHost = [];
    await leftPane.getByRole("button", { name: "Close pane" }).click();
    const dialog = page.getByRole("dialog");
    await expect.element(dialog).toBeVisible();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(window.tauminusSentToHost).toEqual([]);
    expect(paneIds(made.app.workspace.activeTab!.root)).toHaveLength(2);
    await expectQueuedQuestionKept(made);
  });

  it("pane corner Maximize keeps the pending question, file and edit", async () => {
    expect.hasAssertions();
    const made = await twoPaneQueuedFileBehind();
    const leftPane = page.elementLocator(paneView(made.left)!);
    await leftPane.hover();
    await focusPaneLayoutControl();
    window.tauminusSentToHost = [];
    await leftPane.getByRole("button", { name: "Maximize pane" }).click();
    await waitFor(() =>
      expect(made.app.getState().maximized).toBe(made.app.workspace.activeTab!.id),
    );
    expect(window.tauminusSentToHost).toEqual([]);
    await expectQueuedQuestionKept(made);
  });

  it("closing the ShareBar Manage dialog keeps the pending question, file and edit", async () => {
    expect.hasAssertions();
    const made = await twoPaneQueuedFileBehind();
    sharesOf(made.app).start(made.right, { scope: "now", linkExpiry: "1h" });
    const bar = page.getByRole("region", { name: "Session sharing preview" });
    await expect.element(bar).toBeVisible();
    await focusPaneLayoutControl();
    window.tauminusSentToHost = [];
    await bar.getByRole("button", { name: "Manage…" }).click();
    const dialog = page.getByRole("dialog", { name: "Session sharing preview" });
    await expect.element(dialog).toBeVisible();
    await dialog.getByRole("button", { name: "Done" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(window.tauminusSentToHost).toEqual([]);
    expect(sharesOf(made.app).get(made.right)?.active).toBe(true);
    await expectQueuedQuestionKept(made);
  });
});

describe("keyboard focus entering an already selected terminal with queued navigation", () => {
  it("takes one exact j, cancels the pending open and keeps the file uv", async () => {
    expect.hasAssertions();
    const made = await releaseReviewQueuedSave();
    made.app.tabs.setFileBehind("home", true);
    await waitFor(() => expect(notesText().query()?.checkVisibility() ?? false).toBe(false));
    const control = page.getByRole("button", { name: "Pane layout", exact: true });
    control.element().focus();
    await expect.element(control).toHaveFocus();
    const pane = paneView(made.work.pane)!;
    for (let step = 0; step < 8 && !pane.contains(document.activeElement); step += 1) {
      // oxlint-disable-next-line no-await-in-loop -- keyboard focus moves one step at a time
      await userEvent.tab();
    }
    expect(pane.contains(document.activeElement)).toBe(true);
    expect(made.app.workspace.activeTab?.focused).toBe(made.work.pane);
    window.tauminusSentToHost = [];
    await userEvent.keyboard("j");
    await waitFor(() => expect(sentToTerminals(made.backend)).toEqual(["j"]));
    expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
    made.saving.release();
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.saving).toBe(false));
    made.timers.run();
    await expect.poll(() => made.saving.save.mock.calls.length, { timeout: 3000 }).toBe(2);
    await waitFor(() => expect(made.editor!.getSnapshot().docs.get("home")?.dirty).toBe(false));
    expect(made.editor!.getSnapshot().asking).toBeUndefined();
    expect(made.view.state.doc.toString()).toBe(`${made.base}uv`);
    const saved = await openedText(made.files!, "notes.txt");
    expect(new TextDecoder().decode(saved.bytes)).toBe(`${made.base}uv`);
  });
});
