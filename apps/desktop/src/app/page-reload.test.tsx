// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { TerminalView } from "@/features/terminal/TerminalView.tsx";
import { resumeLostPane } from "@/app/agent-conversation.ts";
import { Root } from "@/app/Root.tsx";

import "@/app/styles.css";
import { Workbench } from "@/app/workbench.ts";
import { closeImpact } from "@/features/workspace/close-tab.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { HOME_PROJECT, HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { fakeAgents } from "@/ipc/fake-agents.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { fakeRecordings } from "@/ipc/fake-recordings.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import {
  type LiveSessionView,
  type SessionClient,
  SessionCommandError,
  type SessionEvents,
  type SessionSpec,
  type TerminalSession,
} from "@/ipc/index.ts";

const SIZE = { cols: 80, rows: 24 };
const encoder = new TextEncoder();

interface Running {
  view: LiveSessionView;
  spec: SessionSpec | undefined;
  /** The title its output set. */
  title: string | null;
  /** Everything it printed, or its last whole screen. */
  screen: string;
  at: number;
  viewer: SessionEvents | undefined;
  attaches: number;
  /** What tells of its program that goes on, until a page confirmed it was read. */
  warning?: string;
  /** How often a page said that the warning was in sight. */
  shown: number;
}

/** The backend, which outlives its pages. */
class Backend {
  readonly sessions = new Map<string, Running>();
  started = 0;
  /** What reading the list fails with. */
  listError: unknown;
  closeFailures = 0;
  /** What showing a session fails with. */
  attachError: unknown;
  /** Their holders cannot be reached now. */
  away = false;
  openGate: Promise<void> | undefined;

  /** A session as an earlier page left it. */
  run(part: Partial<LiveSessionView> = {}, spec?: SessionSpec): Running {
    this.started += 1;
    const id = this.started.toString(16).padStart(32, "0");
    const one: Running = {
      view: {
        id,
        kind: "local",
        hostId: null,
        outlives: false,
        runsAgent: false,
        agent: null,
        end: null,
        seen: false,
        ...part,
      },
      spec,
      title: null,
      screen: "",
      at: 0,
      viewer: undefined,
      attaches: 0,
      shown: 0,
    };
    this.sessions.set(id, one);
    return one;
  }

  /** Prints `text`; a full-screen program draws its whole screen each time. */
  print(one: Running, text: string, whole = false): void {
    const data = encoder.encode(text);
    one.screen = whole ? text : one.screen + text;
    one.viewer?.onOutput(data, undefined, one.at);
    one.at += data.byteLength;
  }

  /** The commands as one page has them; `gone` is that page reloaded. */
  page(): { client: SessionClient; gone: () => void } {
    let here = true;
    const shown = (one: Running, events: SessionEvents): TerminalSession => {
      one.viewer = events;
      return {
        id: one.view.id,
        write: async () => {},
        writeBytes: async () => {},
        resize: async () => {},
        acknowledge: async () => {},
        close: async () => {
          if (this.closeFailures > 0) {
            this.closeFailures -= 1;
            throw new SessionCommandError({
              code: "unavailable",
              message: "record cleanup failed",
            });
          }
          if (here) this.sessions.delete(one.view.id);
        },
        ...(one.warning === undefined
          ? {}
          : {
              shown: async () => {
                one.shown += 1;
              },
            }),
      };
    };
    const client: SessionClient = {
      open: async (spec, _size, events) => {
        const session = shown(this.run({}, spec), events);
        if (this.openGate) await this.openGate;
        return session;
      },
      attach: async (id, events) => {
        if (this.attachError) throw this.attachError;
        const one = this.sessions.get(id);
        if (!one) throw new SessionCommandError({ code: "not_found", message: "no session" });
        one.attaches += 1;
        const session = shown(one, events);
        if (one.view.outlives) events.onAnswered?.();
        events.onGrid?.(SIZE);
        events.onAttached?.({
          size: SIZE,
          at: one.at,
          inputEpoch: 0,
          shell: {
            title: one.title,
            folder: null,
            program: null,
            firstFolder: null,
            prompted: false,
            numbered: 0,
            marks: [],
          },
          ...(one.warning !== undefined && one.view.end
            ? { recovery: true, end: one.view.end }
            : {}),
        });
        events.onScreenSnapshot?.(SIZE, one.screen, [], one.at);
        const { end } = one.view;
        if (end) events.onExit(end.exitCode, end.lost, 0);
        if (this.away) events.onAway?.(true);
        return session;
      },
      list: async () => {
        if (this.listError) throw this.listError;
        return [...this.sessions.values()].map((one) => one.view);
      },
      end: async (id) => {
        if (here) this.sessions.delete(id);
      },
    };
    return {
      client,
      gone: () => {
        here = false;
        for (const one of this.sessions.values()) one.viewer = undefined;
      },
    };
  }
}

const open: { app: Workbench; gone: () => void }[] = [];
afterEach(() => {
  for (const { app, gone } of open.splice(0)) {
    gone();
    app.dispose();
  }
});

/** Loads the app's page, as after a reload if one was there. */
async function load(
  backend: Backend,
  store: ReturnType<typeof fakeWorkspace>,
  restore = true,
  more: Partial<ConstructorParameters<typeof Workbench>[0]> = {},
): Promise<Workbench> {
  for (const { app, gone } of open.splice(0)) {
    // The view goes with no word to the backend but the saves it had sent.
    gone();
    app.dispose();
  }
  const { client, gone } = backend.page();
  const app = new Workbench({
    sessions: client,
    hosts: fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    ...more,
  });
  open.push({ app, gone });
  await app.savedWorkspaces.restoreWorkspace(store, restore);
  return app;
}

function terminals(app: Workbench) {
  return app.workspace
    .getSnapshot()
    .tabs.flatMap((tab) => (tab.root ? paneIds(tab.root) : []))
    .map((id) => app.workspace.terminal(id)!);
}

function lines(terminal: ReturnType<typeof terminals>[number]): string[] {
  const { active } = terminal.terminal.buffer;
  const all: string[] = [];
  for (let y = 0; y < active.length; y += 1)
    all.push(active.getLine(y)?.translateToString(true) ?? "");
  while (all.at(-1) === "") all.pop();
  return all;
}

/** `pass` lets through whoever waits for `passed`. */
function gate(): { pass: () => void; passed: Promise<void> } {
  let pass!: () => void;
  const passed = new Promise<void>((resolve) => (pass = resolve));
  return { pass, passed };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

/** Waits for `count` paint opportunities. */
async function frames(count: number): Promise<void> {
  for (let at = 0; at < count; at += 1) {
    // oxlint-disable-next-line no-await-in-loop -- one paint opportunity at a time
    await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
  }
}

describe("a page that loads while sessions run", () => {
  it("restores known unclaimed sessions while partial discovery keeps missing saved IDs uncertain", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const saved = backend.run();
    await load(backend, store);
    await settle();
    const known = backend.run({ kind: "ssh", hostId: "web", outlives: true });
    const page = backend.page.bind(backend);
    vi.spyOn(backend, "page").mockImplementation(() => {
      const made = page();
      made.client.discovery = async () => ({ sessions: [known.view], complete: false });
      made.client.list = async () => {
        throw new SessionCommandError({ code: "unavailable", message: "partial discovery" });
      };
      return made;
    });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const app = await load(backend, store);
    await vi.waitFor(() =>
      expect(new Set(terminals(app).map((one) => one.keptSession))).toEqual(
        new Set([saved.view.id, known.view.id]),
      ),
    );
    expect(terminals(app)).toHaveLength(2);
    await vi.waitFor(() => expect(known.attaches).toBe(1));
    expect(backend.started).toBe(2);
  });

  it.each([false, true])(
    "opens newly known sessions when rediscovery is complete: %s",
    async (complete) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const saved = backend.run({ outlives: true });
      await load(backend, store);
      await settle();
      const known = backend.run({ kind: "ssh", hostId: "web", outlives: true });
      const page = backend.page.bind(backend);
      const discover = vi
        .fn<NonNullable<SessionClient["discovery"]>>()
        .mockResolvedValueOnce({ sessions: [], complete: false })
        .mockResolvedValue({ sessions: [known.view], complete });
      vi.spyOn(backend, "page").mockImplementation(() => {
        const made = page();
        made.client.discovery = discover;
        return made;
      });
      const app = await load(backend, store);
      await vi.waitFor(() =>
        expect(new Set(terminals(app).map((one) => one.keptSession))).toEqual(
          new Set([saved.view.id, known.view.id]),
        ),
      );
      expect(discover.mock.calls.length).toBeGreaterThanOrEqual(2);
      await vi.waitFor(() => expect(known.attaches).toBe(1));
      expect(backend.started).toBe(2);
    },
  );

  it.each([false, true])(
    "keeps a newly discovered tab closed when a later lookup completes: %s",
    async (complete) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const saved = [backend.run({ outlives: true }), backend.run({ outlives: true })];
      await load(backend, store);
      await settle();
      const known = backend.run({ outlives: true });
      const page = backend.page.bind(backend);
      const answers = new Map<string, () => void>();
      let release: (() => void) | undefined;
      const delayed = new Promise<void>((resolve) => (release = resolve));
      const discover = vi
        .fn<NonNullable<SessionClient["discovery"]>>()
        .mockResolvedValueOnce({ sessions: [], complete: false })
        .mockResolvedValueOnce({ sessions: [known.view], complete: false })
        .mockImplementation(async () => {
          await delayed;
          return { sessions: [known.view], complete };
        });
      vi.spyOn(backend, "page").mockImplementation(() => {
        const made = page();
        const attach = made.client.attach!.bind(made.client);
        made.client.attach = async (...args) => {
          if (args[0] !== known.view.id)
            await new Promise<void>((resolve) => answers.set(args[0], resolve));
          return attach(...args);
        };
        made.client.discovery = discover;
        return made;
      });
      const app = await load(backend, store);
      await vi.waitFor(() => expect(answers.size).toBe(2));
      answers.get(saved[0]!.view.id)!();
      await vi.waitFor(() => expect(known.attaches).toBe(1));
      answers.get(saved[1]!.view.id)!();
      await vi.waitFor(() => expect(discover).toHaveBeenCalledTimes(3));
      const tab = app.workspace
        .getSnapshot()
        .tabs.find(
          (one) =>
            one.root &&
            paneIds(one.root).some(
              (id) => app.workspace.terminal(id)?.keptSession === known.view.id,
            ),
        );
      expect(tab).toBeDefined();
      const openTemplate = vi.spyOn(app.workspace, "openTemplate");
      const closing = terminals(app).find((one) => one.keptSession === known.view.id)!;
      app.workspace.closeTab(tab!.id);
      await closing.closed;
      release!();
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(openTemplate).not.toHaveBeenCalled();
      expect(terminals(app).some((one) => one.keptSession === known.view.id)).toBe(false);
      expect(known.attaches).toBe(1);
    },
  );

  it.each([false, true].flatMap((complete) => [false, true].map((fresh) => ({ complete, fresh }))))(
    "keeps a tab closed across pending discovery (complete=$complete, fresh=$fresh)",
    async ({ complete, fresh }) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const saved = backend.run({ outlives: true });
      await load(backend, store);
      await settle();
      const manual = fresh ? undefined : backend.run({ outlives: true });
      const unrelated = backend.run({ outlives: true });
      const page = backend.page.bind(backend);
      let answer: (() => void) | undefined;
      let release: (() => void) | undefined;
      const delayed = new Promise<void>((resolve) => (release = resolve));
      const discover = vi
        .fn<NonNullable<SessionClient["discovery"]>>()
        .mockResolvedValueOnce({ sessions: [], complete: false })
        .mockImplementation(async () => {
          const sessions = [...backend.sessions.values()].map((one) => one.view);
          await delayed;
          return { sessions, complete };
        });
      vi.spyOn(backend, "page").mockImplementation(() => {
        const made = page();
        const attach = made.client.attach!.bind(made.client);
        made.client.attach = async (...args) => {
          if (args[0] === saved.view.id) await new Promise<void>((resolve) => (answer = resolve));
          return attach(...args);
        };
        made.client.discovery = discover;
        return made;
      });
      const app = await load(backend, store);
      await vi.waitFor(() => expect(answer).toBeDefined());
      app.workspace.openTemplate(
        {
          kind: "pane",
          spec: { kind: "local", project: HOME_PROJECT },
          ...(manual ? { session: manual.view.id } : {}),
        },
        HOME_TERMINAL,
      );
      const tab = app.workspace.activeTab!;
      const closing = terminals(app).at(-1)!;
      const host = document.body.appendChild(document.createElement("div"));
      closing.attach(host);
      await vi.waitFor(() => expect(closing.sessionId).toBeDefined());
      const closedId = closing.sessionId!;
      answer!();
      await vi.waitFor(() => expect(discover).toHaveBeenCalledTimes(2));
      app.workspace.closeTab(tab.id);
      await closing.closed;
      const openTemplate = vi.spyOn(app.workspace, "openTemplate");
      release!();
      await vi.waitFor(() => expect(unrelated.attaches).toBe(1));
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(openTemplate).toHaveBeenCalledTimes(1);
      expect(terminals(app).some((one) => one.keptSession === closedId)).toBe(false);
      expect(backend.started).toBe(3);
      host.remove();
    },
  );

  it.each(
    (
      [
        "opening during the lookup",
        "opening before it",
        "closing slowly",
        "refused before reply",
        "refused after reply",
      ] as const
    ).flatMap((closes) => [false, true].map((complete) => ({ closes, complete }))),
  )("keeps a tab closed while $closes, with complete=$complete", async ({ closes, complete }) => {
    const backend = new Backend();
    const refused = closes.startsWith("refused");
    const notices: (() => void)[] = [];
    const store = fakeWorkspace();
    const saved = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const unrelated = backend.run({ outlives: true });
    const page = backend.page.bind(backend);
    const asked = gate();
    const answer = gate();
    const opened = gate();
    const closed = gate();
    const capture = gate();
    const reply = gate();
    let lateId: string | undefined;
    const discover = vi
      .fn<NonNullable<SessionClient["discovery"]>>()
      .mockResolvedValueOnce({ sessions: [], complete: false })
      .mockImplementation(async () => {
        await capture.passed;
        const sessions = [...backend.sessions.values()].map((one) => one.view);
        await reply.passed;
        return { sessions, complete };
      });
    vi.spyOn(backend, "page").mockImplementation(() => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (...args) => {
        if (args[0] === saved.view.id) {
          asked.pass();
          await answer.passed;
        }
        return attach(...args);
      };
      made.client.discovery = discover;
      const start = made.client.open.bind(made.client);
      made.client.open = async (...args) => {
        const session = await start(...args);
        lateId = session.id;
        if (refused) {
          const one = backend.sessions.get(session.id)!;
          one.view = {
            ...one.view,
            kind: "ssh",
            hostId: "web",
            end: { exitCode: null, lost: true },
          };
          one.warning = "This session was lost. Its program still runs (process 4711).";
          session.shown = async () => {
            one.shown += 1;
          };
          args[2].onScreenSnapshot?.(SIZE, one.warning, [], 0);
          args[2].onExit(null, true, 0, one.warning);
        }
        if (closes !== "closing slowly") await opened.passed;
        const close = session.close.bind(session);
        session.close = async () => {
          await closed.passed;
          await close();
        };
        return session;
      };
      return made;
    });
    const app = await load(backend, store);
    await asked.passed;
    const stopToast = app.onToast((_message, options) => {
      if (options?.action?.label === "Try again") notices.push(options.action.run);
    });
    const during = closes === "opening during the lookup";
    const host = document.body.appendChild(document.createElement("div"));
    try {
      if (during) {
        answer.pass();
        await vi.waitUntil(() => discover.mock.calls.length === 2);
      }
      app.workspace.openTemplate(
        {
          kind: "pane",
          spec: refused
            ? { kind: "host", hostId: "web", label: "web", target: null }
            : { kind: "local", project: HOME_PROJECT },
        },
        HOME_TERMINAL,
      );
      const closing = terminals(app).at(-1)!;
      closing.attach(host);
      await vi.waitFor(() => expect(lateId).toBeDefined());
      if (closes === "closing slowly") await vi.waitUntil(() => closing.keptSession === lateId);
      if (during) {
        capture.pass();
        await settle();
      }
      const openTemplate = vi.spyOn(app.workspace, "openTemplate");
      app.workspace.closeTab(app.workspace.activeTab!.id);
      answer.pass();
      await settle();
      await settle();
      // The list has the session of the closed tab, unless nobody read it yet.
      capture.pass();
      await settle();
      opened.pass();
      const late = backend.sessions.get(lateId!)!;
      const untouched = { attaches: 0, shown: 0, reopened: false };
      const state = () => ({
        attaches: late.attaches,
        shown: late.shown,
        reopened: terminals(app).some((terminal) => terminal.keptSession === lateId),
      });
      let beforeRetry = untouched;
      if (refused) backend.closeFailures = 1;
      closed.pass();
      if (refused) {
        await vi.waitUntil(() => notices.length === 1);
        if (closes === "refused before reply") {
          reply.pass();
          // The refusal holds back the tab of no other session.
          await vi.waitUntil(() => unrelated.attaches === 1);
          await settle();
        }
        beforeRetry = state();
        notices[0]!();
        await closing.released;
        reply.pass();
        await settle();
      } else {
        await closing.closed;
        reply.pass();
      }
      await vi.waitFor(() => expect(unrelated.attaches).toBe(1));
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(openTemplate).toHaveBeenCalledTimes(1);
      expect(beforeRetry).toEqual(untouched);
      expect(state()).toEqual(untouched);
      expect(terminals(app).some((one) => one.keptSession === unrelated.view.id)).toBe(true);
      expect(backend.started).toBe(3);
    } finally {
      stopToast();
      host.remove();
    }
  });

  it.each(
    [false, true].flatMap((covered) =>
      [false, true].flatMap((complete) =>
        (["before", "after"] as const).map((reply) => ({ covered, complete, reply })),
      ),
    ),
  )(
    "keeps every session of a closed tab closed, covered=$covered complete=$complete and a list $reply the retry",
    async ({ covered, complete, reply }) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const saved = backend.run({ outlives: true });
      await load(backend, store);
      await settle();
      const unrelated = backend.run({ outlives: true });
      const page = backend.page.bind(backend);
      const answer = gate();
      const answered = gate();
      const opened: { id: string; events: SessionEvents }[] = [];
      let refusals = covered ? 1 : 0;
      const discover = vi
        .fn<NonNullable<SessionClient["discovery"]>>()
        .mockResolvedValueOnce({ sessions: [], complete: false })
        .mockImplementation(async () => {
          const sessions = [...backend.sessions.values()].map((one) => one.view);
          await answered.passed;
          return { sessions, complete };
        });
      vi.spyOn(backend, "page").mockImplementation(() => {
        const made = page();
        const attach = made.client.attach!.bind(made.client);
        made.client.attach = async (...args) => {
          if (args[0] === saved.view.id) await answer.passed;
          return attach(...args);
        };
        made.client.discovery = discover;
        const start = made.client.open.bind(made.client);
        made.client.open = async (...args) => {
          const session = await start(...args);
          opened.push({ id: session.id, events: args[2] });
          const one = backend.sessions.get(session.id)!;
          session.shown = async () => {
            one.shown += 1;
          };
          const close = session.close.bind(session);
          session.close = async () => {
            if (session.id === opened[0]!.id && refusals > 0) {
              refusals -= 1;
              backend.closeFailures = 1;
            }
            await close();
          };
          return session;
        };
        return made;
      });
      const app = await load(backend, store);
      const notices: (() => void)[] = [];
      const stopToast = app.onToast((_message, options) => {
        if (options?.action?.label === "Try again") notices.push(options.action.run);
      });
      app.workspace.openTemplate(
        { kind: "pane", spec: { kind: "local", project: HOME_PROJECT } },
        HOME_TERMINAL,
      );
      const tab = app.workspace.activeTab!.id;
      const closing = terminals(app).at(-1)!;
      const host = document.body.appendChild(document.createElement("div"));
      closing.attach(host);
      if (covered) closing.setUnseen(true);
      await vi.waitFor(() => expect(closing.status.kind).toBe("running"));
      // Its holder is lost while nobody looks, and a new shell takes its place.
      const old = backend.sessions.get(opened[0]!.id)!;
      old.warning = "This session was lost. Its program still runs (process 4711).";
      old.view = { ...old.view, outlives: true, end: { exitCode: null, lost: true } };
      opened[0]!.events.onScreenSnapshot?.(SIZE, old.warning, [], 0);
      opened[0]!.events.onExit(null, true, 0, old.warning);
      await vi.waitFor(() => expect(closing.offersNewShell).toBe(true));
      expect(!covered || closing.unreadRecovery).toBe(true);
      await frames(10);
      expect(old.shown).toBe(covered ? 0 : 1);
      expect(closing.unreadRecovery).toBe(covered);
      closing.startNewShell();
      await vi.waitFor(() => expect(opened).toHaveLength(2));
      await vi.waitFor(() => expect(closing.keptSession).toBe(opened[1]!.id));
      answer.pass();
      await vi.waitUntil(() => discover.mock.calls.length === 2);
      const reopened = () =>
        terminals(app).some((one) => opened.some(({ id }) => id === one.keptSession));
      const coveredFinish = async () => {
        app.workspace.closeTab(tab);
        await vi.waitUntil(() => notices.length === 1);
        if (reply === "before") {
          answered.pass();
          await vi.waitUntil(() => unrelated.attaches === 1);
          await settle();
        }
        expect(reopened()).toBe(false);
        notices[0]!();
        await closing.released;
        answered.pass();
        await vi.waitFor(() => expect(unrelated.attaches).toBe(1));
        await new Promise((resolve) => setTimeout(resolve, 100));
        expect(reopened()).toBe(false);
        expect(old.attaches).toBe(0);
        expect(opened).toHaveLength(2);
        expect(terminals(app)).toHaveLength(2);
        expect(old.shown).toBe(0);
        expect(backend.sessions.has(old.view.id)).toBe(false);
      };
      const visibleFinish = async () => {
        // The confirmed warning is closed with its old shell when the new one starts.
        await vi.waitFor(() => expect(backend.sessions.has(old.view.id)).toBe(false));
        if (reply === "before") {
          answered.pass();
          await vi.waitUntil(() => unrelated.attaches === 1);
          await settle();
        }
        app.workspace.closeTab(tab);
        await closing.closed;
        await closing.released;
        if (reply === "after") {
          answered.pass();
          await vi.waitUntil(() => unrelated.attaches === 1);
          await settle();
        }
        await new Promise((resolve) => setTimeout(resolve, 100));
        expect(reopened()).toBe(false);
        expect(old.attaches).toBe(0);
        expect(opened).toHaveLength(2);
        expect(notices).toHaveLength(0);
        expect(old.shown).toBe(1);
        expect(backend.sessions.has(old.view.id)).toBe(false);
        expect(backend.sessions.has(opened[1]!.id)).toBe(false);
      };
      await (covered ? coveredFinish() : visibleFinish());
      stopToast();
      host.remove();
    },
  );

  it.each([
    { path: "resumed", conversation: "00112233-4455-4677-8899-aabbccddeeff" },
    { path: "replaced by a shell", conversation: "-invalid" },
  ])("keeps an unread warning when its pane is $path", async ({ path, conversation }) => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const agent = backend.run({
      outlives: true,
      runsAgent: true,
      agent: {
        key: { hostId: null, runtimeId: "pty", instance: "i" },
        cli: "codex",
        project: null,
        conversation,
      },
    });
    const app = await load(backend, store);
    const [lost] = terminals(app);
    await vi.waitFor(() => expect(agent.attaches).toBe(1));
    agent.warning = "This session was lost. Its program still runs (process 4711).";
    agent.screen = agent.warning;
    agent.view = { ...agent.view, end: { exitCode: null, lost: true } };
    agent.viewer!.onScreenSnapshot?.(SIZE, agent.warning, [], 0);
    agent.viewer!.onExit(null, true, 0, agent.warning);
    await vi.waitFor(() => expect(lost!.lostConversation?.id).toBe(conversation));
    expect(lost!.unreadRecovery).toBe(true);
    const [tab] = app.workspace.getSnapshot().tabs;
    resumeLostPane(app, paneIds(tab!.root)[0]!);
    await lost!.closed;
    expect(terminals(app)[0]).not.toBe(lost);
    expect(terminals(app)[0]!.spec.kind).toBe(path === "resumed" ? "plain-agent" : "local");
    expect(agent.shown).toBe(0);
    expect(backend.sessions.has(agent.view.id)).toBe(true);
    // The next start still shows it, until its tab is closed.
    const next = await load(backend, store);
    const find = () => terminals(next).find((one) => one.keptSession === agent.view.id);
    await vi.waitFor(() => expect(find()?.unreadRecovery).toBe(true));
    const again = next.workspace
      .getSnapshot()
      .tabs.find((one) => next.workspace.terminal(one.focused) === find())!;
    next.workspace.closeTab(again.id);
    await vi.waitFor(() => expect(backend.sessions.has(agent.view.id)).toBe(false));
  });

  it("offers Try again through the workspace toast when closing a recovery record fails", async () => {
    const backend = new Backend();
    const held = backend.run({ end: { exitCode: null, lost: true } });
    held.screen = "This session was lost. Its program still runs (process 4711).";
    const app = await load(backend, fakeWorkspace());
    const [controller] = terminals(app);
    await vi.waitFor(() => expect(controller!.status.kind).toBe("exited"));
    await settle();
    const notices: {
      message: string;
      label: string | undefined;
      retry: (() => void) | undefined;
    }[] = [];
    const stop = app.onToast((message, options) =>
      notices.push({ message, label: options?.action?.label, retry: options?.action?.run }),
    );
    backend.closeFailures = 1;
    app.workspace.closeTab(app.workspace.getSnapshot().tabs[0]!.id);
    await vi.waitFor(() => expect(notices).toHaveLength(1));
    expect(backend.sessions.has(held.view.id)).toBe(true);
    expect(notices.at(-1)?.message).toContain("could not be closed");
    expect(notices.at(-1)?.label).toBe("Try again");
    notices.at(-1)!.retry!();
    await vi.waitFor(() => expect(backend.sessions.has(held.view.id)).toBe(false));
    await controller!.closed;
    stop();
  });

  it("keeps each split's session through a hundred reloads under output", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const counting = backend.run();
    const drawing = backend.run();
    let app = await load(backend, store);
    expect(terminals(app).map((one) => one.keptSession)).toEqual([
      counting.view.id,
      drawing.view.id,
    ]);
    const first = app.workspace.getSnapshot().tabs[0]!.id;
    app.workspace.activateTab(first);
    app.workspace.renameTab(first, "count");
    await settle();
    let count = 0;
    let frame = 0;
    const step = () => {
      count += 1;
      backend.print(counting, `${count === 1 ? "" : "\r\n"}line ${count}`);
      frame += 1;
      backend.print(drawing, `\x1b[?1049h\x1b[2J\x1b[HFRAME ${frame}\x1b[24;70Hend`, true);
    };
    for (let reload = 0; reload < 100; reload += 1) {
      step();
      // oxlint-disable-next-line no-await-in-loop -- one page after another
      app = await load(backend, store);
      step();
    }
    expect(backend.started).toBe(2);
    expect([...backend.sessions.keys()]).toEqual([counting.view.id, drawing.view.id]);
    const [one, two] = terminals(app);
    expect(terminals(app)).toHaveLength(2);
    expect(app.workspace.getSnapshot().tabs[0]!.name).toBe("count");
    const counted = Array.from({ length: count }, (_, i) => `line ${i + 1}`);
    await vi.waitFor(() => expect(lines(one!)).toEqual(counted));
    await vi.waitFor(() => expect(lines(two!)[0]).toBe(`FRAME ${frame}`));
    expect(two!.terminal.buffer.active.type).toBe("alternate");
    expect(lines(two!)[23]).toBe(`${" ".repeat(69)}end`);
  }, 60_000);

  it("opens a kept tab again when its session is gone, as after a restart", async () => {
    const store = fakeWorkspace();
    const before = new Backend();
    before.run();
    await load(before, store);
    await settle();
    // The app quit: its next run knows none of the sessions.
    const after = new Backend();
    after.started = 100;
    const app = await load(after, store);
    const [only, ...rest] = terminals(app);
    expect(rest).toEqual([]);
    expect(only!.keptSession).toBeUndefined();
    expect(only!.spec).toMatchObject({ kind: "local" });
    expect(after.sessions.size).toBe(0);
  });

  it("shows a session no tab names in a tab of its own, and closes what ended", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const agent = backend.run({
      kind: "ssh",
      hostId: "gone",
      runsAgent: true,
      agent: {
        key: { hostId: "gone", instance: "i", runtimeId: "7" },
        cli: "codex",
        project: "api",
        conversation: "thread-1",
      },
    });
    const failed = backend.run({ end: { exitCode: 2, lost: false } });
    backend.run({ end: { exitCode: 0, lost: false } });
    backend.run({ end: { exitCode: 2, lost: false }, seen: true });
    const app = await load(backend, store);
    const shown = terminals(app);
    expect(shown.map((one) => one.keptSession)).toEqual([agent.view.id, failed.view.id]);
    expect(shown[0]!.spec).toMatchObject({
      kind: "plain-agent",
      hostLabel: "Deleted host",
      project: "api",
      conversation: { id: "thread-1", cli: "codex" },
    });
    await vi.waitFor(() => expect(shown[1]!.status).toMatchObject({ kind: "exited", code: 2 }));
    expect([...backend.sessions.keys()]).toEqual([agent.view.id, failed.view.id]);
    expect(backend.started).toBe(4);
  });

  it.each(
    (["dom", "webgl"] as const).flatMap((renderer) =>
      (["reload", "Restore session"] as const).map((path) => ({ renderer, path })),
    ),
  )("exposes a restored local warning after $path in $renderer", async ({ renderer, path }) => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store, true, { renderer });
    await settle();
    const words =
      path === "reload"
        ? "This session was lost. Its program still runs (process 4711)."
        : "This session was lost. Its program may still run; its state could not be checked.";
    kept.screen = words;
    kept.warning = words;
    kept.view.end = { exitCode: null, lost: true };
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = (id, events, ...rest) =>
        attach(
          id,
          { ...events, onExit: (code, lost, at) => events.onExit(code, lost, at, words) },
          ...rest,
        );
      return made;
    };
    if (path === "Restore session") store.relaunch();
    const app = await load(backend, store, path === "reload", { renderer });
    if (path === "Restore session") await app.savedWorkspaces.restoreSession();
    const controller = terminals(app).find((one) => one.keptSession === kept.view.id)!;
    expect(controller).toBeDefined();
    controller.setUnseen(false);
    const view = await render(
      <TerminalView controller={controller} className="h-[300px] w-[600px]" />,
    );
    await expect.poll(() => controller.rendererKind).toBe(renderer);
    await vi.waitFor(() => expect(kept.shown).toBe(1));
    const status = view.getByRole("status").filter({ hasText: words });
    await expect.element(status).toBeInTheDocument();
    expect(status.element().textContent.includes("(process ")).toBe(path === "reload");
    await settle();
    await expect.element(status).toBeInTheDocument();
    expect(kept.shown).toBe(1);
  });

  it("keeps the unused launch tab's unread holder-loss warning through Restore session", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    store.relaunch();
    const app = await load(backend, store, false);
    const launch = terminals(app).find((one) => one.keptSession === undefined)!;
    const host = document.body.appendChild(document.createElement("div"));
    try {
      launch.attach(host);
      await vi.waitFor(() => expect(launch.sessionId).toBeDefined());
      const id = launch.sessionId!;
      const program = backend.sessions.get(id)!;
      app.savedWorkspaces.openStart();
      launch.setUnseen(true);
      const warning = "This session was lost. Its program still runs (process 4711).";
      program.view.end = { exitCode: null, lost: true };
      program.screen = warning;
      program.viewer!.onExit(null, true, 0, warning);
      await vi.waitFor(() => expect(launch.status.kind).toBe("exited"));
      expect(launch.used).toBe(false);
      await app.savedWorkspaces.restoreSession();
      expect(backend.sessions.has(id)).toBe(true);
      expect(terminals(app).some((one) => one.keptSession === id)).toBe(true);
    } finally {
      host.remove();
    }
  });

  it.each([
    { first: "exit", late: false },
    { first: "snapshot", late: false },
    { first: "exit", late: true },
    { first: "snapshot", late: true },
  ] as const)(
    "keeps a listed unread loss through Restore before its snapshot settles: $first first, late open $late",
    async ({ first, late }) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      backend.run({ outlives: true });
      await load(backend, store);
      await settle();
      store.relaunch();
      const app = await load(backend, store, false);
      const launch = terminals(app).find((one) => one.keptSession === undefined)!;
      let release!: () => void;
      const promise = new Promise<void>((resolve) => {
        release = resolve;
      });
      if (late) backend.openGate = promise;
      const host = document.body.appendChild(document.createElement("div"));
      try {
        launch.attach(host);
        await vi.waitFor(() => expect(backend.sessions.size).toBe(2));
        await vi.waitFor(() => expect(launch.sessionId === undefined).toBe(late));
        const program = [...backend.sessions.values()].at(-1)!;
        const viewer = program.viewer!;
        const id = program.view.id;
        app.savedWorkspaces.openStart();
        launch.setUnseen(true);
        const warning = "This session was lost. Its program still runs (process 4711).";
        program.view.end = { exitCode: null, lost: true };
        program.warning = warning;
        program.screen = warning;
        // Parsing the previous checkpoint is still on its way when loss is reported.
        viewer.onScreenSnapshot?.(SIZE, "previous screen", [], 0);
        if (first === "exit") viewer.onExit(null, true, 0);
        viewer.onScreenSnapshot?.(SIZE, warning, [], 0);
        if (first === "snapshot") viewer.onExit(null, true, 0);
        await app.savedWorkspaces.restoreSession();
        release();
        await launch.waitForOpenOrPrompt();
        await settle();
        expect(backend.sessions.has(id), "automatic Restore is not a dismissal").toBe(true);
        expect(program.shown).toBe(0);
        expect(terminals(app).some((one) => one.keptSession === id)).toBe(true);
      } finally {
        release();
        host.remove();
      }
    },
  );

  it("shows the running tabs even when a launch opens a new terminal", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run();
    await load(backend, store);
    await settle();
    const app = await load(backend, store, false);
    expect(terminals(app).map((one) => one.keptSession)).toEqual([kept.view.id]);
    // Without a running session it stays a new launch.
    backend.sessions.clear();
    store.relaunch();
    const fresh = await load(backend, store, false);
    expect(fresh.start.getSnapshot().restore).toEqual({ kind: "held" });
  });

  it.each([false, true])(
    "does not count a lost terminal as running (another running: %s)",
    async (hasRunning) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const lost = backend.run({ outlives: true });
      if (hasRunning) backend.run({ outlives: true });
      await load(backend, store);
      await settle();
      const warning = "This session was lost. Its program still runs (process 4711).";
      backend.sessions.set(lost.view.id, {
        ...lost,
        warning,
        screen: warning,
        view: { ...lost.view, end: { exitCode: null, lost: true } },
      });
      store.relaunch();
      const app = await load(backend, store, false);
      const notice = app.hosts.getSnapshot().notice ?? "";
      expect(notice.match(/(\d+) terminals? of the last workspace still runs?/)?.[1]).toBe(
        hasRunning ? "1" : undefined,
      );
      expect(app.start.getSnapshot().restore).toEqual({ kind: "held" });
      await app.savedWorkspaces.restoreSession();
      const restored = terminals(app).find((one) => one.keptSession === lost.view.id);
      expect(restored).toBeDefined();
      await vi.waitFor(() => expect(lines(restored!).join("\n")).toContain(warning));
      expect(restored!.unreadRecovery).toBe(true);
    },
  );

  it("opens a new terminal at launch although one of the last workspace still runs", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    // Its tab was never saved.
    const other = backend.run({ outlives: true });
    store.relaunch();
    const app = await load(backend, store, false);
    expect(app.start.getSnapshot().restore).toEqual({ kind: "held" });
    expect(terminals(app).map((one) => one.keptSession)).toEqual([other.view.id, undefined]);
    expect(app.workspace.activeTab?.id).toBe(app.workspace.getSnapshot().tabs[1]!.id);
    expect(kept.attaches).toBe(1);
    expect(app.hosts.getSnapshot().notice).toContain("1 terminal of the last workspace still runs");

    // The same page once more has no other terminal of its own.
    const started = backend.started;
    const again = await load(backend, store, false);
    expect(terminals(again).map((one) => one.keptSession)).toEqual([other.view.id]);
    expect(backend.started).toBe(started);

    await again.savedWorkspaces.restoreSession();
    await vi.waitFor(() => expect(kept.attaches).toBe(2));
    expect(terminals(again).map((one) => one.keptSession)).toContain(kept.view.id);
    expect(backend.started).toBe(started);
  });

  it("shows a session without a tab once the list can be read", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const hidden = backend.run({ outlives: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const unavailable = new SessionCommandError({ code: "unavailable", message: "It may run." });
    backend.listError = unavailable;
    backend.attachError = unavailable;
    const app = await load(backend, store);
    const [pane] = terminals(app);
    await vi.waitFor(() => expect(pane!.mayStillRun).toBe(true));
    expect(terminals(app)).toHaveLength(1);
    const shown = app.workspace.activeTab?.id;
    backend.listError = undefined;
    backend.attachError = undefined;
    pane!.retry();
    await vi.waitFor(() =>
      expect(terminals(app).map((one) => one.keptSession)).toEqual([kept.view.id, hidden.view.id]),
    );
    expect(app.workspace.activeTab?.id).toBe(shown);
    expect(backend.started).toBe(2);
  });

  it("shows a session without a tab too when the one that answers is out of reach", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const hidden = backend.run({ outlives: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const unavailable = new SessionCommandError({ code: "unavailable", message: "It may run." });
    backend.listError = unavailable;
    backend.attachError = unavailable;
    backend.away = true;
    const app = await load(backend, store);
    const [pane] = terminals(app);
    await vi.waitFor(() => expect(pane!.mayStillRun).toBe(true));
    app.savedWorkspaces.openStart();
    backend.listError = undefined;
    backend.attachError = undefined;
    pane!.retry();
    await vi.waitFor(() => expect(terminals(app)).toHaveLength(2));
    expect(pane!.status.kind).toBe("away");
    expect(terminals(app)[1]!.keptSession).toBe(hidden.view.id);
    // It came by itself, so it does not take the screen from Start.
    expect(app.start.getSnapshot().open).toBe(true);
  });

  it("shows a session without a tab after Restore session when launch could not list them", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const hidden = backend.run({ outlives: true });
    store.relaunch();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    backend.listError = new Error("busy");
    const app = await load(backend, store, false);
    expect(terminals(app).map((one) => one.keptSession)).toEqual([undefined]);
    backend.listError = undefined;
    await app.savedWorkspaces.restoreSession();
    await vi.waitFor(() =>
      expect(terminals(app).map((one) => one.keptSession)).toEqual([kept.view.id, hidden.view.id]),
    );
    expect(app.workspace.activeTab?.id).toBe(app.workspace.getSnapshot().tabs[0]!.id);
    await vi.waitFor(() => expect([kept.attaches, hidden.attaches]).toEqual([2, 1]));
    expect(backend.started).toBe(2);
  });

  it("shows a session without a tab once the pane it waited for is closed", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const hidden = backend.run({ outlives: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (...args) => {
        await answered;
        return attach(...args);
      };
      return made;
    };
    backend.listError = new Error("busy");
    const app = await load(backend, store);
    backend.listError = undefined;
    app.workspace.closeTab(app.workspace.getSnapshot().tabs[0]!.id);
    await settle();
    // The closed one still runs, and gets no tab again.
    expect(backend.sessions.has(kept.view.id)).toBe(true);
    expect(terminals(app)).toEqual([]);
    answer?.();
    await vi.waitFor(() =>
      expect(terminals(app).map((one) => one.keptSession)).toEqual([hidden.view.id]),
    );
    expect(backend.sessions.has(kept.view.id)).toBe(false);
  });

  it("does not bring back a closed tab whose session is still on its way", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = [backend.run({ outlives: true }), backend.run({ outlives: true })];
    await load(backend, store);
    await settle();
    const hidden = backend.run({ outlives: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const answers = new Map<string, () => void>();
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (...args) => {
        const id = args[0];
        if (id !== hidden.view.id) await new Promise<void>((done) => answers.set(id, done));
        return attach(...args);
      };
      return made;
    };
    backend.listError = new Error("busy");
    const app = await load(backend, store);
    backend.listError = undefined;
    await vi.waitFor(() => expect(answers.size).toBe(2));
    for (const tab of app.workspace.getSnapshot().tabs) app.workspace.closeTab(tab.id);
    // Only the first gets to its session, and ends it. The other still runs.
    answers.get(kept[0]!.view.id)!();
    await vi.waitFor(() =>
      expect(terminals(app).map((one) => one.keptSession)).toEqual([hidden.view.id]),
    );
    expect(backend.sessions.has(kept[1]!.view.id)).toBe(true);
    answers.get(kept[1]!.view.id)!();
    await vi.waitFor(() => expect(backend.sessions.has(kept[1]!.view.id)).toBe(false));
  });

  it("says so when the list still fails once the pane it waited for is closed", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const unavailable = new SessionCommandError({ code: "unavailable", message: "It may run." });
    backend.listError = unavailable;
    backend.attachError = unavailable;
    const app = await load(backend, store);
    await vi.waitFor(() => expect(terminals(app)[0]!.mayStillRun).toBe(true));
    expect(app.hosts.getSnapshot().notice ?? "").not.toContain("could not be listed");
    app.workspace.closeTab(app.workspace.getSnapshot().tabs[0]!.id);
    await vi.waitFor(() => expect(app.hosts.getSnapshot().notice).toContain("could not be listed"));
  });

  it("asks before a tab closes whose session is still on its way", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      made.client.attach = () => new Promise(() => {});
      return made;
    };
    const app = await load(backend, store);
    const [tab] = app.workspace.getSnapshot().tabs;
    const pane = app.tabs.closingPane(tab!.focused);
    expect(closeImpact([pane])).toMatchObject({ ask: true, ends: true });
    // Nor does the question about quitting claim that it stops.
    expect(app.windowLifecycle.quitImpact()).toMatchObject({ localTabs: 0, kept: [] });
  });

  it("ends with the app only what the question named", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const held = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const other = backend.run({ outlives: true });
    store.relaunch();
    const lifecycle = new FakeLifecycle();
    const app = await load(backend, store, false, { lifecycle });
    const shown = terminals(app).find((one) => one.keptSession === other.view.id)!;
    await vi.waitFor(() => expect(shown.outlivesApp).toBe(true));
    app.windowLifecycle.confirmQuit(app.windowLifecycle.quitImpact().kept);
    expect(lifecycle.ended).toEqual([other.view.id]);
    expect(lifecycle.ended).not.toContain(held.view.id);
  });

  it("shows what a held workspace had running once another one takes its place", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    store.relaunch();
    const app = await load(backend, store, false);
    await app.savedWorkspaces.saveNamedWorkspace("other");
    const [named] = await store.listNamed();
    app.savedWorkspaces.setWorkspaceAction("open");
    await app.savedWorkspaces.openNamedWorkspace(named!.id);
    await vi.waitFor(() =>
      expect(terminals(app).filter((one) => one.keptSession === kept.view.id)).toHaveLength(1),
    );
  });

  it("opens a named workspace without waiting for its shells", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    store.relaunch();
    // The shell of the named workspace runs before its pane hears of it.
    let reply: (() => void) | undefined;
    const replied = new Promise<void>((resolve) => (reply = resolve));
    let slow = false;
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const start = made.client.open.bind(made.client);
      made.client.open = async (...args) => {
        const late = slow;
        const session = await start(...args);
        if (late) await replied;
        return session;
      };
      const list = made.client.list!.bind(made.client);
      made.client.list = async () => {
        await settle();
        return list();
      };
      return made;
    };
    const app = await load(backend, store, false);
    await app.savedWorkspaces.saveNamedWorkspace("other");
    const [named] = await store.listNamed();
    app.savedWorkspaces.setWorkspaceAction("open");
    slow = true;
    expect(await app.savedWorkspaces.openNamedWorkspace(named!.id)).toBe(true);
    const host = document.body.appendChild(document.createElement("div"));
    terminals(app)[0]!.attach(host);
    await vi.waitFor(() => expect(backend.sessions.size).toBe(2));
    await settle();
    await settle();
    expect(terminals(app)).toHaveLength(1);
    reply?.();
    await vi.waitFor(() => expect(terminals(app)).toHaveLength(2));
    await settle();
    expect(terminals(app)).toHaveLength(2);
    expect(terminals(app)[1]!.keptSession).toBe(kept.view.id);
    host.remove();
  });

  it.each(
    (
      [
        ["this computer", { kind: "local" }],
        ["a host", { kind: "ssh", hostId: "web" }],
        ["a deleted host", { kind: "ssh", hostId: "gone" }],
      ] as const
    ).flatMap(([where, part]) =>
      (["at the start", "while the app runs"] as const).map((lost) => ({ where, part, lost })),
    ),
  )(
    "keeps the unread warning of a background tab on $where, lost $lost, through another workspace and a restart",
    async ({ part, lost }) => {
      const warning = "This session was lost. Its program still runs (process 4711).";
      const backend = new Backend();
      const store = fakeWorkspace();
      const hosts = fakeHosts();
      await hosts.saveHost({ id: "web", label: "web", address: "web.example" });
      const unread = backend.run({ ...part, outlives: true });
      const front = backend.run({ outlives: true });
      const lose = () => {
        unread.view.end = { exitCode: null, lost: true };
        unread.screen = warning;
        unread.warning = warning;
      };
      await load(backend, store, true, { hosts });
      await settle();
      await store.saveNamed("Other", { tabs: [] });
      if (lost === "at the start") lose();
      const app = await load(backend, store, true, { hosts });
      const background = terminals(app).find((one) => one.keptSession === unread.view.id)!;
      if (lost === "while the app runs") {
        await vi.waitUntil(() => background.sessionId === unread.view.id);
        lose();
        unread.viewer!.onExit(null, true, 0, warning);
      }
      await vi.waitFor(() => expect(background.unreadRecovery).toBe(true));

      const [other] = await store.listNamed();
      app.savedWorkspaces.setWorkspaceAction("open");
      await app.savedWorkspaces.openNamedWorkspace(other!.id);
      await settle();
      expect(terminals(app)).not.toContain(background);
      expect(app.workspace.getRetainedTerminals().map((one) => one.terminal)).toContain(background);
      expect(backend.sessions.has(unread.view.id)).toBe(true);
      expect(unread.shown).toBe(0);
      await settle();

      store.relaunch();
      const next = await load(backend, store, true, { hosts });
      await vi.waitFor(() =>
        expect(terminals(next).filter((one) => one.keptSession === unread.view.id)).toHaveLength(1),
      );
      const again = terminals(next).find((one) => one.keptSession === unread.view.id)!;
      await vi.waitFor(() => expect(lines(again).join("\n")).toContain("process 4711"));
      expect(again.unreadRecovery).toBe(true);
      expect(unread.shown).toBe(0);
      expect(backend.sessions.has(front.view.id)).toBe(true);
    },
  );

  it("keeps a terminal that may still run when another workspace opens", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const held = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      made.client.attach = async () => {
        await answered;
        throw new SessionCommandError({ code: "unavailable", message: "It may run." });
      };
      return made;
    };
    const app = await load(backend, store);
    await app.savedWorkspaces.saveNamedWorkspace("other");
    const [named] = await store.listNamed();
    app.savedWorkspaces.setWorkspaceAction("open");
    await app.savedWorkspaces.openNamedWorkspace(named!.id);
    answer?.();
    await settle();
    const [retained] = app.workspace.getRetainedTerminals();
    expect(retained!.terminal.mayStillRun).toBe(true);
    // It can be brought back, and goes along to the next one as well.
    app.workspace.returnRetained(retained!.paneId);
    app.savedWorkspaces.setWorkspaceAction("open");
    await app.savedWorkspaces.openNamedWorkspace(named!.id);
    expect(
      app.workspace.getRetainedTerminals().some((one) => one.terminal.keptSession === held.view.id),
    ).toBe(true);
    expect(backend.sessions.has(held.view.id)).toBe(true);
  });

  it("looks for sessions without a tab when the panes have all answered", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    store.relaunch();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const app = await load(backend, store, false);
    await app.savedWorkspaces.saveNamedWorkspace("other");
    const [named] = await store.listNamed();
    app.savedWorkspaces.setWorkspaceAction("open");
    backend.listError = new Error("busy");
    await app.savedWorkspaces.openNamedWorkspace(named!.id);
    await vi.waitFor(() => expect(app.hosts.getSnapshot().notice).toContain("could not be listed"));
    expect(terminals(app).some((one) => one.keptSession === kept.view.id)).toBe(false);
  });

  it("says so when the list cannot be read and no tab asks for a session", async () => {
    const backend = new Backend();
    backend.listError = new Error("busy");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const app = await load(backend, fakeWorkspace());
    expect(app.hosts.getSnapshot().notice).toContain("could not be listed");
  });

  it("asks for each session by id when the list cannot be read", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run();
    await load(backend, store);
    await settle();
    backend.listError = new Error("busy");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const app = await load(backend, store);
    await vi.waitFor(() => expect(terminals(app)[0]!.status.kind).toBe("running"));
    expect(terminals(app).map((one) => one.keptSession)).toEqual([kept.view.id]);
    expect(backend.started).toBe(1);
  });

  it("opens a picked agent though tabs opened behind meanwhile", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run();
    await load(backend, store);
    await settle();
    backend.listError = new Error("busy");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    let answer!: () => void;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    let listed: Promise<void> | undefined;
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (...args) => {
        await answered;
        return attach(...args);
      };
      const list = made.client.list!.bind(made.client);
      made.client.list = async () => {
        const held = listed;
        listed = undefined;
        await held;
        return list();
      };
      return made;
    };
    const app = await load(backend, store);
    backend.listError = undefined;
    const key = { hostId: null, instance: "plain:1", runtimeId: "pty" };
    backend.run({
      runsAgent: true,
      agent: { key, cli: "codex", project: null, conversation: null },
    });
    let release!: () => void;
    listed = new Promise<void>((resolve) => (release = resolve));
    const opening = app.savedWorkspaces.reopenAgent(key);
    answer();
    await vi.waitFor(() => expect(terminals(app)).toHaveLength(2));
    release();
    expect(await opening).toBe(true);
  });

  it("gives no second tab to a shell that a pane is just opening", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run();
    backend.run();
    await load(backend, store);
    await settle();
    backend.sessions.clear();
    backend.listError = new Error("busy");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    // The second shell runs before its pane hears of it.
    let reply: (() => void) | undefined;
    const replied = new Promise<void>((resolve) => (reply = resolve));
    let opened = 0;
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const start = made.client.open.bind(made.client);
      made.client.open = async (...args) => {
        const second = (opened += 1) === 2;
        const session = await start(...args);
        if (second) await replied;
        return session;
      };
      return made;
    };
    const app = await load(backend, store);
    backend.listError = undefined;
    await vi.waitFor(() => expect(backend.sessions.size).toBe(2));
    await vi.waitFor(() => expect(terminals(app)[0]!.status.kind).toBe("running"));
    await settle();
    expect(terminals(app)).toHaveLength(2);
    // One that nobody shows still gets its tab once that is settled.
    const alone = backend.run();
    reply?.();
    await vi.waitFor(() => expect(terminals(app)).toHaveLength(3));
    const shown = terminals(app).map((one) => one.keptSession);
    expect(new Set(shown)).toEqual(new Set(backend.sessions.keys()));
    expect(shown).toContain(alone.view.id);
  });

  it("says that a closed tab's process may still run when nobody could end it", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const held = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      made.client.attach = async () => {
        await answered;
        throw new SessionCommandError({ code: "unavailable", message: "It may run." });
      };
      made.client.end = async () => {
        throw new SessionCommandError({ code: "not_found", message: "no session" });
      };
      return made;
    };
    const app = await load(backend, store);
    const [pane] = terminals(app);
    expect(pane!.seeking).toBe(true);
    pane!.dispose();
    expect(app.hosts.getSnapshot().notice).toBeUndefined();
    answer?.();
    await vi.waitFor(() =>
      expect(app.hosts.getSnapshot().notice).toContain("its process may still run"),
    );
    expect(backend.sessions.has(held.view.id)).toBe(true);
  });

  it.each([
    { when: "typed before the broadcast was on", before: false },
    { when: "typed while it was on", before: true },
  ])("sends a key that waited only where it could go: $when", async ({ before }) => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const held = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    const written: [string, string][] = [];
    const page = backend.page.bind(backend);
    const noting = (session: TerminalSession): TerminalSession => {
      const write = async (data: string) => void written.push([session.id, data]);
      const writeAutomatic = async (data: string) => {
        await write(data);
        return { kind: "allowed" } as const;
      };
      return { ...session, write, writeAutomatic };
    };
    backend.page = () => {
      const made = page();
      const start = made.client.open.bind(made.client);
      const attach = made.client.attach!.bind(made.client);
      made.client.open = async (...args) => noting(await start(...args));
      made.client.attach = async (...args) => {
        await answered;
        return noting(await attach(...args));
      };
      return made;
    };
    const app = await load(backend, store, true, { gateInput: () => ({ kind: "allowed" }) });
    app.commands.run("pane.splitRight");
    const [waiting, peer] = terminals(app);
    const host = document.body.appendChild(document.createElement("div"));
    peer!.attach(host);
    await vi.waitFor(() => expect(peer!.status.kind).toBe("running"));
    const both = paneIds(app.workspace.activeTab!.root);
    if (before) {
      app.terminalInput.broadcast.set(both);
      await vi.waitUntil(() => app.terminalInput.broadcast.targets(both[0]!).length === 1);
    }
    // A mouse report waits as well, and is for its own pane only.
    waiting!.terminal.input("\x1b[<35;1;1M", true);
    waiting!.terminal.input("x", true);
    if (!before) app.terminalInput.broadcast.set(both);
    answer?.();
    const own = () => written.filter(([id]) => id === held.view.id).map(([, data]) => data);
    await vi.waitFor(() => expect(own().join("")).toBe("\x1b[<35;1;1Mx"));
    await settle();
    await settle();
    const shared = () => written.filter(([id]) => id === peer!.sessionId);
    await vi.waitFor(() => expect(shared()).toEqual(before ? [[peer!.sessionId, "x"]] : []));
    host.remove();
  });

  it("says nothing of a closed tab whose session was over", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    backend.sessions.clear();
    backend.listError = new Error("busy");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    const over = new SessionCommandError({ code: "not_found", message: "no session" });
    const page = backend.page.bind(backend);
    const ends = vi.fn<() => Promise<void>>(async () => Promise.reject(over));
    backend.page = () => {
      const made = page();
      made.client.attach = async () => {
        await answered;
        throw over;
      };
      made.client.end = ends;
      return made;
    };
    const app = await load(backend, store);
    terminals(app)[0]!.dispose();
    answer?.();
    await vi.waitFor(() => expect(ends).toHaveBeenCalled());
    await settle();
    expect(app.hosts.getSnapshot().notice ?? "").not.toContain("may still run");
    expect(backend.started).toBe(1);
  });

  it("does not call an agent ended while nobody knows whether it runs", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const conversation = { id: "c1", cli: "codex", hostId: null } as const;
    const agent = backend.run({
      outlives: true,
      runsAgent: true,
      agent: {
        key: { hostId: null, runtimeId: "pty", instance: "i" },
        cli: "codex",
        project: null,
        conversation: "c1",
      },
    });
    await load(backend, store);
    await settle();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const unavailable = new SessionCommandError({ code: "unavailable", message: "It may run." });
    backend.listError = unavailable;
    backend.attachError = unavailable;
    const app = await load(backend, store);
    const [pane] = terminals(app);
    await vi.waitFor(() => expect(pane!.status.kind).toBe("failed"));
    expect(pane!.mayStillRun).toBe(true);
    expect(pane!.keptSession).toBe(agent.view.id);
    expect(pane!.lostConversation).toBeUndefined();
    await settle();
    expect(JSON.stringify(store.saved)).toContain(agent.view.id);
    // It is known again, and gone: only now its conversation can go on.
    backend.attachError = undefined;
    backend.sessions.clear();
    pane!.retry();
    await vi.waitFor(() => expect(pane!.status.kind).toBe("exited"));
    expect(pane!.lostConversation).toEqual(conversation);
    expect(backend.started).toBe(1);
  });

  it("keeps the session of an agent with no conversation while nobody knows", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const agent = backend.run({
      outlives: true,
      runsAgent: true,
      agent: {
        key: { hostId: null, runtimeId: "pty", instance: "i" },
        cli: "codex",
        project: null,
        conversation: null,
      },
    });
    await load(backend, store);
    await settle();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const unavailable = new SessionCommandError({ code: "unavailable", message: "It may run." });
    backend.listError = unavailable;
    backend.attachError = unavailable;
    const app = await load(backend, store);
    const [pane] = terminals(app);
    await vi.waitFor(() => expect(pane!.mayStillRun).toBe(true));
    await settle();
    expect(JSON.stringify(store.saved)).toContain(agent.view.id);
    backend.attachError = undefined;
    pane!.retry();
    await vi.waitFor(() => expect(pane!.status.kind).toBe("running"));
    expect(backend.started).toBe(1);
  });

  it("gives a session to one pane only, and a named workspace none", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const kept = backend.run();
    const app = await load(backend, store);
    await settle();
    const [tab] = store.saved!.tabs;
    expect(tab!.tree).toMatchObject({ kind: "pane", session: kept.view.id });
    const saveNamed = vi.spyOn(store, "saveNamed");
    await app.savedWorkspaces.saveNamedWorkspace("Copy");
    expect(saveNamed).toHaveBeenCalledOnce();
    expect(JSON.stringify(saveNamed.mock.calls)).not.toContain(kept.view.id);
    // A store with the same session twice, as a hand-made copy would have.
    await store.save({ ...store.saved!, tabs: [tab!, { ...tab!, id: "again" }] });
    const next = await load(backend, store);
    expect(terminals(next).map((one) => one.keptSession)).toEqual([kept.view.id, undefined]);
    expect(kept.attaches).toBe(2);
  });

  it("says that a session is recorded still, also while the saved tabs are held", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    await load(backend, store);
    await settle();
    backend.sessions.clear();
    // Not saved: the workspace kept before is held for Restore session.
    const recorded = backend.run();
    const recordings = fakeRecordings(() => false);
    const { id } = await recordings.start(
      recorded.view.id,
      { cols: 80, rows: 24 },
      "zsh",
      null,
      null,
    );
    store.relaunch();
    const app = await load(backend, store, false, { recordings });
    expect(app.start.getSnapshot().restore).toEqual({ kind: "held" });
    const [shown] = terminals(app);
    expect(shown!.keptSession).toBe(recorded.view.id);
    await vi.waitFor(() => expect(shown!.getRecording()?.id).toBe(id));
    // It can be stopped too while its holder does not answer.
    recorded.viewer!.onAway?.(true);
    await vi.waitFor(() => expect(shown!.status.kind).toBe("away"));
    app.workspace.activateTab(app.workspace.getSnapshot().tabs[0]!.id);
    await app.terminalTools.toggleRecording();
    expect(shown!.getRecording()).toBeUndefined();
  });
});

describe("agent sleep during a survivor check", () => {
  const CONVERSATION = "00112233-4455-4677-8899-aabbccddeeff";
  const WARNING = "This session was lost. Its program still runs (process 4711).";

  async function sleepingAgent(
    where: "local" | "host",
    survivor: boolean,
    late = false,
    hold = false,
    refuseExplicit = false,
    unreadClose = false,
  ) {
    fakeAgents.reset();
    const hostId = where === "host" ? "web" : null;
    const key = fakeAgents.openPlain({
      hostId,
      cli: "codex",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    const backend = new Backend();
    const agent = backend.run({
      ...(where === "host" ? { kind: "ssh" as const, hostId } : {}),
      outlives: true,
      runsAgent: true,
      agent: { key, cli: "codex", project: null, conversation: CONVERSATION },
    });
    const store = fakeWorkspace();
    const settings = fakeSettings();
    const hosts = fakeHosts();
    if (where === "host") await hosts.saveHost({ id: "web", label: "web", address: "web.example" });
    await settings.set("agents.sleepAfter", "15");
    const closes: ({ preserveRecovery?: boolean } | undefined)[] = [];
    let lateLoss: (() => void) | undefined;
    let finishCheck: (() => void) | undefined;
    let check: Promise<void> | undefined;
    const explicitCloses: ({ preserveRecovery?: boolean } | undefined)[] = [];
    let stops = 0;
    let cleanups = 0;
    const hiddenWarnings = new Set<string>();
    const page = backend.page.bind(backend);
    backend.page = () => {
      const made = page();
      const list = made.client.list!.bind(made.client);
      made.client.list = async () => (await list()).filter((one) => !hiddenWarnings.has(one.id));
      let here = true;
      const gone = made.gone;
      made.gone = () => {
        here = false;
        gone();
      };
      const track = (session: TerminalSession): TerminalSession => {
        const one = backend.sessions.get(session.id);
        const close = session.close.bind(session);
        return {
          ...session,
          shown: async () => {
            if (one) {
              one.shown += 1;
              hiddenWarnings.delete(session.id);
            }
          },
          close: async (options) => {
            if (!here) return;
            closes.push(options);
            if (options?.preserveRecovery) {
              if (survivor) {
                if (!one) throw new Error("missing session");
                const lose = () => {
                  one.warning = WARNING;
                  one.screen = WARNING;
                  one.view = { ...one.view, end: { exitCode: null, lost: true } };
                  const events = one.viewer!;
                  events.onScreenSnapshot?.(SIZE, WARNING, [], one.at);
                  events.onExit(null, true, one.at, WARNING);
                };
                if (hold) {
                  check ??= new Promise<void>((resolve) => {
                    finishCheck = () => {
                      lose();
                      resolve();
                    };
                  });
                  await check;
                } else if (late) lateLoss = lose;
                else lose();
              } else {
                const finish = () => {
                  backend.sessions.delete(session.id);
                  one?.viewer?.onExit(null, false, one.at);
                };
                if (late) lateLoss = finish;
                else finish();
              }
              return;
            }
            explicitCloses.push(options);
            if (hold) await check;
            if (unreadClose && one?.shown === 0) {
              hiddenWarnings.add(session.id);
              throw new SessionCommandError({
                code: "unavailable",
                message:
                  "Its unread recovery warning is kept and shows again after Tauminus restarts",
              });
            }
            if (explicitCloses.length === 1 && refuseExplicit) {
              throw new SessionCommandError({
                code: "unavailable",
                message:
                  "The session is still closing; its recovery warning is kept. Try closing it again",
              });
            }
            if (hold) {
              backend.sessions.delete(session.id);
              return;
            }
            stops += 1;
            cleanups += 1;
            await close();
          },
        };
      };
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (id, events, ...rest) => {
        const one = backend.sessions.get(id);
        const withWarning: SessionEvents = {
          ...events,
          onExit: (code, lost, bytes, recovery) =>
            events.onExit(
              code,
              lost,
              bytes,
              recovery ?? (lost && one?.warning !== undefined ? one.warning : undefined),
            ),
        };
        return track(await attach(id, withWarning, ...rest));
      };
      const openSession = made.client.open.bind(made.client);
      made.client.open = async (spec, size, events) => track(await openSession(spec, size, events));
      return made;
    };
    const app = await load(backend, store, true, {
      settings,
      agentSessions: fakeAgents,
      hosts,
    });
    await app.settings.load();
    const terminal = terminals(app)[0]!;
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("running"));
    const tab = app.workspace.activeTab?.id ?? app.workspace.getSnapshot().tabs[0]!.id;
    return {
      app,
      agent,
      backend,
      store,
      settings,
      hosts,
      terminal,
      tab,
      key,
      closes,
      explicitCloses,
      emitLateLoss: () => lateLoss?.(),
      finishCheck: () => finishCheck?.(),
      stops: () => stops,
      cleanups: () => cleanups,
      restartBackend: () => hiddenWarnings.clear(),
    };
  }

  it.each(["local", "host"] as const)(
    "keeps a survivor warning when a %s agent sleeps past its idle limit",
    async (where) => {
      const run = await sleepingAgent(where, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      expect(run.closes).toEqual([{ preserveRecovery: true }]);
      expect(run.stops()).toBe(0);
      expect(run.cleanups()).toBe(0);
      expect(run.agent.attaches).toBe(1);
      expect(run.terminal.unreadRecovery).toBe(true);
      expect(run.terminal.getStatus()).toMatchObject({ kind: "exited", lost: true });
      expect(run.agent.shown).toBe(0);

      run.store.relaunch();
      const next = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
      });
      const again = terminals(next).find((one) => one.keptSession === run.agent.view.id);
      expect(again).toBeDefined();
      await vi.waitFor(() => expect(again!.unreadRecovery).toBe(true));
      expect(again!.getRecoveryWarning()).toBe(WARNING);
      expect(run.agent.shown).toBe(0);
    },
  );

  it.each(["local", "host"] as const)(
    "opening a slept %s agent that ended in a loss shows the warning without resuming",
    async (where) => {
      const run = await sleepingAgent(where, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(true));
      expect(run.terminal.sleeping).toBe(false);
      const starts = fakeAgents.starts.length;
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.activateTab(run.tab);
      await vi.waitFor(() => expect(run.agent.shown).toBe(1), { timeout: 3000 });
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(false));
      await new Promise((resolve) => setTimeout(resolve, 300));
      expect(terminals(run.app)).toEqual([run.terminal]);
      expect(run.terminal.getStatus()).toMatchObject({ kind: "exited", lost: true });
      expect(fakeAgents.starts.length).toBe(starts);
      const tab = run.app.workspace.getSnapshot().tabs.find((one) => one.id === run.tab)!;
      resumeLostPane(run.app, paneIds(tab.root)[0]!);
      await vi.waitFor(() => expect(terminals(run.app)[0]).not.toBe(run.terminal));
      await view.unmount();
    },
  );

  it.each(["local", "host"] as const)(
    "does not resume a slept %s agent opened before its delayed loss event",
    async (where) => {
      const run = await sleepingAgent(where, true, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      const starts = fakeAgents.starts.length;
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.activateTab(run.tab);
      await settle();
      await frames(10);
      expect(terminals(run.app)).toEqual([run.terminal]);
      expect(fakeAgents.starts.length).toBe(starts);
      expect(run.terminal.getStatus().kind).toBe("running");

      run.emitLateLoss();
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(true));
      expect(run.terminal.sleeping).toBe(false);
      await vi.waitFor(() => expect(run.agent.shown).toBe(1), { timeout: 3000 });
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(false));
      await settle();
      expect(run.agent.shown).toBe(1);
      expect(run.terminal.getStatus()).toMatchObject({ kind: "exited", lost: true });
      expect(terminals(run.app)).toEqual([run.terminal]);
      expect(fakeAgents.starts.length).toBe(starts);
      await view.unmount();
    },
  );

  it.each(["local", "host"] as const)(
    "resumes a healthy slept %s agent only after its late ordinary end",
    async (where) => {
      const run = await sleepingAgent(where, false, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.activateTab(run.tab);
      await settle();
      await frames(10);
      expect(terminals(run.app)).toEqual([run.terminal]);
      expect(run.terminal.sleepEnded).toBe(false);
      expect(run.terminal.getStatus().kind).toBe("running");

      run.emitLateLoss();
      await vi.waitFor(() => expect(terminals(run.app)[0]).not.toBe(run.terminal));
      expect(terminals(run.app)[0]!.spec).toMatchObject({
        kind: "plain-agent",
        conversation: { id: CONVERSATION },
      });
      expect(run.terminal.unreadRecovery).toBe(false);
      await view.unmount();
    },
  );

  it.each(["local", "host"] as const)(
    "resumes a healthy slept %s agent when its tab is opened",
    async (where) => {
      const run = await sleepingAgent(where, false);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      await vi.waitFor(() => expect(run.terminal.getStatus().kind).toBe("exited"));
      expect(run.terminal.sleeping).toBe(true);
      expect(run.terminal.sleepEnded).toBe(true);
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.activateTab(run.tab);
      await vi.waitFor(() => expect(terminals(run.app)[0]).not.toBe(run.terminal));
      expect(terminals(run.app)[0]!.spec).toMatchObject({
        kind: "plain-agent",
        conversation: { id: CONVERSATION },
      });
      expect(run.terminal.unreadRecovery).toBe(false);
      await view.unmount();
    },
  );

  it.each(
    (["local", "host"] as const).flatMap((where) =>
      ([false, true] as const).map((late) => ({ where, late })),
    ),
  )(
    "keeps the slept $where session for a loss late=$late and closes its record explicitly",
    async ({ where, late }) => {
      const run = await sleepingAgent(where, true, late);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      await settle();
      if (late) run.emitLateLoss();
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(true));
      expect(run.terminal.keptSession).toBe(run.agent.view.id);
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.activateTab(run.tab);
      await vi.waitFor(() => expect(run.agent.shown).toBe(1), { timeout: 3000 });
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(false));
      await view.unmount();
      run.app.workspace.closeTab(run.tab);
      await run.terminal.closed;
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(false);
    },
  );

  it.each(["local", "host"] as const)(
    "still sleeps a healthy %s agent without a survivor",
    async (where) => {
      const run = await sleepingAgent(where, false);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      expect(run.closes).toEqual([{ preserveRecovery: true }]);
      expect(run.stops()).toBe(0);
      expect(run.cleanups()).toBe(0);
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(false);
      await vi.waitFor(() => expect(run.terminal.getStatus().kind).toBe("exited"));
      expect(run.terminal.sleeping).toBe(true);
      expect(run.terminal.unreadRecovery).toBe(false);
    },
  );

  it.each(["local", "host"] as const)(
    "keeps an unread closed %s warning out of automatic resume",
    async (where) => {
      const run = await sleepingAgent(where, true, false, true, false, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      const starts = fakeAgents.starts.length;
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.closeTab(run.tab);
      await vi.waitFor(() => expect(run.explicitCloses.length).toBe(1));
      run.finishCheck();
      await expect.element(view.getByRole("button", { name: "Try again" })).toBeVisible();
      expect(run.app.workspace.getSnapshot().tabs.some((tab) => tab.id === run.tab)).toBe(false);
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(true);
      expect(run.agent.shown).toBe(0);
      await expect.element(view.getByText(/shows again after Tauminus restarts/)).toBeVisible();
      await view.getByRole("button", { name: "Try again" }).click();
      await vi.waitFor(() => expect(run.explicitCloses.length).toBe(2));
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(true);
      expect(run.agent.shown).toBe(0);
      await view.unmount();
      run.store.relaunch();
      const next = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
        hosts: run.hosts,
      });
      expect(terminals(next).some((one) => one.keptSession === run.agent.view.id)).toBe(false);
      expect(fakeAgents.starts.length).toBe(starts);
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(true);
      run.restartBackend();
      run.store.relaunch();
      const restarted = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
        hosts: run.hosts,
      });
      const warning = terminals(restarted).find((one) => one.keptSession === run.agent.view.id)!;
      expect(warning.getRecoveryWarning()).toContain("4711");
      expect(run.agent.shown).toBe(0);
      const restoredTab = restarted.workspace
        .getSnapshot()
        .tabs.find((tab) =>
          paneIds(tab.root).some((id) => restarted.workspace.terminal(id) === warning),
        )!;
      const restoredView = await render(<Root shell={restarted} />);
      restarted.tabs.showTab(restoredTab.id);
      await vi.waitFor(() => expect(run.agent.shown).toBe(1));
      restarted.workspace.closeTab(restoredTab.id);
      await warning.released;
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(false);
      await restoredView.unmount();
      run.store.relaunch();
      const final = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
        hosts: run.hosts,
      });
      expect(terminals(final).some((one) => one.keptSession === run.agent.view.id)).toBe(false);
      expect(fakeAgents.starts.length).toBe(starts);
    },
  );

  it.each(["local", "host"] as const)(
    "offers Try again for an explicit %s close refusal and keeps the success closed after restart",
    async (where) => {
      const run = await sleepingAgent(where, true, false, true, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      expect(run.closes).toEqual([{ preserveRecovery: true }]);
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.closeTab(run.tab);
      await vi.waitFor(() => expect(run.explicitCloses.length).toBe(1));
      run.finishCheck();
      await expect.element(view.getByRole("button", { name: "Try again" })).toBeVisible();
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(true);
      await view.getByRole("button", { name: "Try again" }).click();
      await run.terminal.released;
      expect(run.explicitCloses.length).toBe(2);
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(false);
      await expect.element(view.getByRole("button", { name: "Try again" })).not.toBeInTheDocument();
      await view.unmount();

      run.store.relaunch();
      const next = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
      });
      expect(terminals(next).some((one) => one.keptSession === run.agent.view.id)).toBe(false);
      expect(terminals(next).some((one) => one.getRecoveryWarning()?.includes("4711"))).toBe(false);
    },
  );

  it.each(["local", "host"] as const)(
    "offers Try again for an explicit %s close after the warning handoff and stays closed",
    async (where) => {
      const run = await sleepingAgent(where, true, false, false, true);
      fakeAgents.report(run.key, { source: "hook", activity: "idle", result: "completed" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        run.app.workspace.deactivate();
        await vi.advanceTimersByTimeAsync(16 * 60_000);
      } finally {
        vi.useRealTimers();
      }
      await vi.waitFor(() => expect(run.closes.length).toBe(1));
      await vi.waitFor(() => expect(run.terminal.unreadRecovery).toBe(true));
      const view = await render(<Root shell={run.app} />);
      run.app.workspace.closeTab(run.tab);
      await expect.element(view.getByRole("button", { name: "Try again" })).toBeVisible();
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(true);
      expect(run.explicitCloses.length).toBe(1);
      await view.getByRole("button", { name: "Try again" }).click();
      await run.terminal.released;
      expect(run.explicitCloses.length).toBe(2);
      expect(run.backend.sessions.has(run.agent.view.id)).toBe(false);
      await view.unmount();

      run.store.relaunch();
      const next = await load(run.backend, run.store, true, {
        settings: run.settings,
        agentSessions: fakeAgents,
      });
      expect(terminals(next).some((one) => one.keptSession === run.agent.view.id)).toBe(false);
      expect(terminals(next).some((one) => one.getRecoveryWarning()?.includes("4711"))).toBe(false);
    },
  );
});

describe("a failed new shell after a refused close", () => {
  it("lets discovery attach an unrelated tab and retry release the old id without opening again", async () => {
    const backend = new Backend();
    const store = fakeWorkspace();
    const saved = backend.run({ outlives: true });
    await load(backend, store);
    await settle();
    const unrelated = backend.run({ outlives: true });
    const page = backend.page.bind(backend);
    const answer = gate();
    const answered = gate();
    const failedOpen = gate();
    const opened: { id: string; events: SessionEvents }[] = [];
    let openCalls = 0;
    let refusals = 1;
    const discover = vi
      .fn<NonNullable<SessionClient["discovery"]>>()
      .mockResolvedValueOnce({ sessions: [], complete: false })
      .mockImplementation(async () => {
        const sessions = [...backend.sessions.values()].map((one) => one.view);
        await answered.passed;
        return { sessions, complete: true };
      });
    vi.spyOn(backend, "page").mockImplementation(() => {
      const made = page();
      const attach = made.client.attach!.bind(made.client);
      made.client.attach = async (...args) => {
        if (args[0] === saved.view.id) await answer.passed;
        return attach(...args);
      };
      made.client.discovery = discover;
      const start = made.client.open.bind(made.client);
      made.client.open = async (...args) => {
        openCalls += 1;
        if (openCalls === 2) {
          await failedOpen.passed;
          throw new SessionCommandError({ code: "unavailable", message: "offline" });
        }
        const session = await start(...args);
        opened.push({ id: session.id, events: args[2] });
        const one = backend.sessions.get(session.id)!;
        session.shown = async () => {
          one.shown += 1;
        };
        const close = session.close.bind(session);
        session.close = async () => {
          if (session.id === opened[0]!.id && refusals > 0) {
            refusals -= 1;
            backend.closeFailures = 1;
          }
          await close();
        };
        return session;
      };
      return made;
    });
    const app = await load(backend, store);
    const notices: (() => void)[] = [];
    const stopToast = app.onToast((_message, options) => {
      if (options?.action?.label === "Try again") notices.push(options.action.run);
    });
    app.workspace.openTemplate(
      { kind: "pane", spec: { kind: "local", project: HOME_PROJECT } },
      HOME_TERMINAL,
    );
    const tab = app.workspace.activeTab!.id;
    const closing = terminals(app).at(-1)!;
    const host = document.body.appendChild(document.createElement("div"));
    try {
      closing.attach(host);
      await vi.waitFor(() => expect(closing.status.kind).toBe("running"));
      const old = backend.sessions.get(opened[0]!.id)!;
      old.warning = "This session was lost. Its program still runs (process 4711).";
      old.view = { ...old.view, outlives: true, end: { exitCode: null, lost: true } };
      opened[0]!.events.onScreenSnapshot?.(SIZE, old.warning, [], 0);
      opened[0]!.events.onExit(null, true, 0, old.warning);
      await vi.waitFor(() => expect(closing.offersNewShell).toBe(true));
      closing.startNewShell();
      await vi.waitFor(() => expect(openCalls).toBe(2));
      app.workspace.closeTab(tab);
      await vi.waitUntil(() => notices.length === 1);
      failedOpen.pass();
      await closing.waitForOpenOrPrompt();
      expect(closing.creating).toBe(false);
      answer.pass();
      answered.pass();
      await vi.waitFor(() => expect(unrelated.attaches).toBe(1));
      expect(notices).toHaveLength(1);
      expect(backend.sessions.has(old.view.id)).toBe(true);
      notices[0]!();
      await closing.released;
      expect(backend.sessions.has(old.view.id)).toBe(false);
      expect(openCalls).toBe(2);
      expect(old.attaches).toBe(0);
      expect(terminals(app).some((one) => one.keptSession === old.view.id)).toBe(false);
    } finally {
      stopToast();
      host.remove();
    }
  });
});

describe("a confirmed recovery warning", () => {
  it.each(["dom", "webgl"] as const)(
    "keeps its process in the accessible status after a %s reload without confirming again",
    async (renderer) => {
      const backend = new Backend();
      const store = fakeWorkspace();
      const kept = backend.run({ outlives: true });
      const words = "This session was lost. Its program still runs (process 4711).";
      kept.screen = words;
      kept.warning = words;
      kept.view = { ...kept.view, end: { exitCode: null, lost: true } };
      let confirmed = false;
      const page = backend.page.bind(backend);
      backend.page = () => {
        const made = page();
        const attach = made.client.attach!.bind(made.client);
        made.client.attach = async (id, events, ...rest) => {
          const one = backend.sessions.get(id);
          const session = await attach(
            id,
            {
              ...events,
              onAttached: (state) =>
                events.onAttached?.({
                  ...state,
                  ...(confirmed ? { recovery: false } : {}),
                }),
              onExit: (code, lost, bytes, recovery) =>
                events.onExit(
                  code,
                  lost,
                  bytes,
                  recovery ?? (lost && one?.warning ? one.warning : undefined),
                ),
            },
            ...rest,
          );
          const shown = session.shown?.bind(session);
          if (shown) {
            session.shown = async () => {
              confirmed = true;
              await shown();
            };
          }
          return session;
        };
        return made;
      };
      const app = await load(backend, store, true, { renderer });
      const first = terminals(app).find((one) => one.keptSession === kept.view.id)!;
      const firstView = await render(
        <TerminalView controller={first} className="h-[300px] w-[600px]" />,
      );
      await expect.poll(() => first.rendererKind).toBe(renderer);
      await vi.waitFor(() => expect(kept.shown).toBe(1));
      await expect
        .element(firstView.getByRole("status").filter({ hasText: words }))
        .toBeInTheDocument();
      await firstView.unmount();

      store.relaunch();
      const next = await load(backend, store, true, { renderer });
      const again = terminals(next).find((one) => one.keptSession === kept.view.id)!;
      const view = await render(
        <TerminalView controller={again} className="h-[300px] w-[600px]" />,
      );
      await expect.poll(() => again.rendererKind).toBe(renderer);
      await vi.waitFor(() => expect(again.unreadRecovery).toBe(false));
      const status = view.getByRole("status").filter({ hasText: words });
      await expect.element(status).toBeInTheDocument();
      await settle();
      expect(kept.shown).toBe(1);
    },
  );
});
