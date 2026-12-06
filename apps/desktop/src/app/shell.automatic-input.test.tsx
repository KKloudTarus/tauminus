// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { paneIds } from "@/features/workspace/layout.ts";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { AgentsClient } from "@/ipc/agents.ts";
import { fakeTriggers } from "@/ipc/fake-triggers.ts";
import type { HostLinkClient, SessionClient } from "@/ipc/index.ts";
import { AppShell, specFor } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const shell of shells.splice(0)) shell.dispose();
});
function make(
  gateInput: AgentsClient["gateInput"],
  hosts = fakeHosts(),
  snippets = fakeSnippets(() => []),
  sessions: SessionClient = fakeSessions,
  hostLinks?: HostLinkClient,
) {
  const shell = new AppShell({
    sessions,
    ...(hostLinks ? { hostLinks } : {}),
    hosts,
    snippets,
    triggers: fakeTriggers(() => []),
    vault: fakeVault(),
    gateInput,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  return shell;
}
async function mount(shell: AppShell) {
  const tab = shell.workspace.activeTab!;
  await render(
    <div style={{ width: 1200, height: 800 }}>
      <PaneTree workspace={shell.workspace} tab={tab} broadcast={shell.broadcast} />
    </div>,
  );
  const controllers = paneIds(tab.root).map((id) => shell.workspace.terminal(id)!);
  await vi.waitFor(() =>
    expect(controllers.every((c) => c.getStatus().kind === "running")).toBe(true),
  );
  return controllers;
}
const allowed = { kind: "allowed" } as const;
it("checks current peer status for each broadcast after the group was selected", async () => {
  let denied: number | undefined;
  const shell = make((id) =>
    id === denied ? { kind: "skipped", reason: "Status stale", confirmation: null } : allowed,
  );
  shell.workspace.newTab(HOME_TERMINAL);
  for (let i = 0; i < 3; i++) shell.commands.run("pane.splitRight");
  const [source, ...peers] = await mount(shell);
  const writes = peers.map((peer) => vi.spyOn(peer, "typeShared").mockImplementation(() => {}));
  shell.commands.run("broadcast.tab");
  source!.terminal.input("x");
  await vi.waitFor(() => expect(writes.map((s) => s.mock.calls.length)).toEqual([1, 1, 1]));
  denied = peers[1]!.sessionId;
  source!.terminal.input("y");
  await vi.waitFor(() => expect(writes.map((s) => s.mock.calls.length)).toEqual([2, 1, 2]));
  expect(shell.automaticInput.getSnapshot()).toMatchObject([
    { session: denied, action: "Broadcast", reason: "Status stale", count: 1, confirmable: false },
  ]);
});
it("reports each of four snippet targets and rechecks a single confirmation once", async () => {
  const hosts = fakeHosts();
  for (const label of ["alpha", "beta", "gamma", "delta"]) {
    // oxlint-disable-next-line no-await-in-loop -- saves update the same list
    await hosts.saveHost({ label, address: "reconnect.test" });
  }
  let denied: number | undefined;
  const token = { key: { hostId: null, instance: "agent", runtimeId: "1" }, stamp: "question-1" };
  const calls: number[] = [];
  const shell = make((session, confirmed) => {
    denied ??= session;
    if (session !== denied) return allowed;
    if (confirmed?.stamp === token.stamp) {
      calls.push(session);
      return allowed;
    }
    return { kind: "skipped", reason: "Waiting for an answer", confirmation: token };
  }, hosts);
  await shell.hosts.load();
  await shell.snippets!.save({ id: null, name: "up", folder: null, body: "uptime" });
  const ids = shell.hosts.getSnapshot().view.hosts.map((h) => h.id);
  await shell.runSnippet("snippet-1", {}, ids);
  await mount(shell);
  await vi.waitFor(() => expect(shell.automaticInput.getSnapshot()).toHaveLength(4));
  const reports = shell.automaticInput.getSnapshot();
  expect(reports.filter((r) => r.outcome === "sent")).toHaveLength(3);
  const report = reports.find((r) => r.outcome === "skipped")!;
  expect(report).toMatchObject({ session: denied, action: "Snippet", count: 1, confirmable: true });
  expect(await shell.automaticInput.confirm(report.id)).toBe(true);
  expect(await shell.automaticInput.confirm(report.id)).toBe(false);
  expect(calls).toEqual([denied]);
});
it("counts repeated trigger refusals from separate terminal output lines", async () => {
  const shell = make(() => ({ kind: "skipped", reason: "Unknown status", confirmation: null }));
  await shell.triggers!.save({
    name: "questions",
    rules: [
      {
        name: "Continue",
        pattern: "Continue now",
        enabled: true,
        action: { kind: "send", text: "yes", enter: false },
      },
    ],
  });
  await shell.triggers!.setDefault(shell.triggers!.getSnapshot().sets[0]!.id, true);
  shell.workspace.newTab(HOME_TERMINAL);
  const [pane] = await mount(shell);
  const delivery = vi.spyOn(pane!, "sendFromTrigger");
  for (const count of [1, 2]) {
    pane!.terminal.write("\r\nContinue now?");
    // oxlint-disable-next-line no-await-in-loop -- each prompt must settle before another line arrives
    await vi.waitFor(
      () =>
        expect(shell.automaticInput.getSnapshot()).toMatchObject([
          { action: "Trigger", reason: "Unknown status", count, confirmable: false },
        ]),
      { timeout: 3500 },
    );
  }
  expect(delivery).not.toHaveBeenCalled();
});

it.each([false, true])(
  "runs startup once and discards a pending send on reconnect (pending=%s)",
  async (pending) => {
    const hosts = fakeHosts();
    const snippets = fakeSnippets(() => ["snippet-1"]);
    await snippets.save({ name: "Startup", body: "startup-probe" });
    const {
      hosts: [host],
    } = await hosts.saveHost({ label: "Build", address: "reconnect.test", startup: ["snippet-1"] });
    const spec = specFor(host!);
    if (typeof spec === "string") throw new Error(spec);
    const startup = vi.spyOn(snippets, "startup");
    let release!: (verdict: typeof allowed) => void;
    const held = new Promise<typeof allowed>((resolve) => {
      release = resolve;
    });
    const gate = vi.fn<AgentsClient["gateInput"]>(() => (pending ? held : allowed));
    let drop!: () => void;
    const writes: { session: number; text: string }[] = [];
    const sessions: SessionClient = {
      async open(target, size, events) {
        drop = () => events.onExit(null, true);
        const opened = await fakeSessions.open(target, size, events);
        const write = opened.write.bind(opened);
        opened.write = (text) => {
          writes.push({ session: opened.id, text });
          return write(text);
        };
        return opened;
      },
    };
    const reconnect = vi.fn<() => Promise<void>>(async () => {});
    const shell = make(gate, hosts, snippets, sessions, {
      subscribe: () => () => {},
      reconnect,
      cancel: async () => {},
      disable: async () => {},
    });
    await shell.hosts.load();
    shell.connect(spec);
    const [pane] = await mount(shell);
    const first = pane!.sessionId;
    await vi.waitFor(() => expect(gate).toHaveBeenCalledOnce());
    await vi.waitFor(() =>
      expect(
        writes.filter((w) => w.session === first && w.text.includes("startup-probe")),
      ).toHaveLength(pending ? 0 : 1),
    );
    drop();
    expect(pane!.getStatus().kind).toBe("cached");
    pane!.reconnectNow();
    expect(reconnect).toHaveBeenCalledOnce();
    release(allowed);
    await vi.waitFor(() =>
      expect(shell.automaticInput.getSnapshot()).toMatchObject(
        pending ? [{ session: first, action: "Startup snippet", outcome: "skipped" }] : [],
      ),
    );
    expect(writes.filter((w) => w.text.includes("startup-probe"))).toHaveLength(pending ? 0 : 1);
    expect(startup).toHaveBeenCalledOnce();
    expect(gate).toHaveBeenCalledOnce();
  },
);
