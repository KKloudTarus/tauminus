// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { InventoryStore } from "@/features/hosts/inventory-store.ts";
import { FAKE_SESSIONS } from "@/ipc/fake-inventory.ts";
import type { SessionInventoryView } from "@/ipc/index.ts";
import { FakeInventory } from "@/ipc/fake-preflight.ts";
import type { MenuItem } from "@/design/Menu.tsx";
import { render } from "vitest-browser-react";
import { tauriAgents } from "@/ipc/agents.ts";
import type { AppShell, TabLauncher } from "@/app/shell.ts";
import { agentRows, Launcher } from "./Launcher.tsx";

it("lists the installed executable and discloses missing agents with their setup action", async () => {
  const inventory = await new FakeInventory().run(null);
  const toggle = vi.fn();
  const setup = vi.fn();
  const collapsed = agentRows(inventory, false, toggle, setup) as MenuItem[];
  expect(collapsed.find((row) => row.label === "Codex")?.hint).toBe("/usr/bin/codex");
  expect(collapsed.find((row) => row.label === "Claude Code")).toBeUndefined();
  const disclosure = collapsed.find((row) => row.expanded === false)!;
  disclosure.run!();
  expect(toggle).toHaveBeenCalledOnce();
  const expanded = agentRows(inventory, true, toggle, setup) as MenuItem[];
  expect(expanded.find((row) => row.label === "Claude Code")).toMatchObject({
    reason: "Not installed",
  });
  expanded.find((row) => row.label === "Setup Claude Code")!.run!();
  expect(setup).toHaveBeenCalledExactlyOnceWith("https://code.claude.com/docs/en/setup");
});
it("retries attachment after a stale shared scan and a full workspace without starting twice", async () => {
  const inventory = await new FakeInventory().run(null);
  const read = { subscribe: () => () => {}, getSnapshot: () => null };
  type Key = { hostId: string; instance: string; runtimeId: string };
  let finish!: (key: Key) => void;
  const opened = new Promise<Key>((resolve) => {
    finish = resolve;
  });
  const start = vi.spyOn(tauriAgents, "start").mockReturnValueOnce(opened);
  let releaseScan!: (view: SessionInventoryView) => void;
  const older = new Promise<SessionInventoryView>((resolve) => {
    releaseScan = resolve;
  });
  const empty: SessionInventoryView = {
    scanning: false,
    scannedMs: 41,
    runtimes: [],
    sessions: [],
    skipped: 0,
    unassigned: 0,
    new: 0,
    failure: null,
    spaces: [],
  };
  const scan = vi
    .fn<(host: string) => Promise<SessionInventoryView>>()
    .mockReturnValueOnce(older)
    .mockResolvedValue({
      ...empty,
      scannedMs: 42,
      sessions: [
        { ...FAKE_SESSIONS[0]!, instance: "other", id: "1", witness: 2 },
        { ...FAKE_SESSIONS[0]!, instance: "tmux", id: "1", witness: 17 },
      ],
    });
  const store = new InventoryStore({ scan, get: async () => empty });
  const earlierScan = store.scan("build-id");
  const observeScans = vi.spyOn(store, "scan");
  const attachRuntimeSession = vi
    .fn()
    .mockReturnValueOnce({ ok: false, reason: "Pane limit" })
    .mockReturnValue({ ok: true });
  const shell = {
    hosts: { ...read, notify: vi.fn() },
    projects: read,
    workspace: { ...read, forEachTerminal: () => {} },
    launchPlace: () => ({ host: "build", hostId: "build-id", path: "/work" }),
    disconnectedReason: () => undefined,
    settings: { available: true },
    preflight: { get: async () => inventory },
    closeTabLauncher: () => {},
    inventory: store,
    attachRuntimeSession,
  };
  try {
    const view = await render(
      <Launcher
        shell={shell as unknown as AppShell}
        launcher={
          {
            at: { x: 0, y: 0, opener: document.body },
            target: { kind: "project", project: { id: "proj" } },
            fromStrip: true,
          } as TabLauncher
        }
      />,
    );
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    expect(start).toHaveBeenCalledExactlyOnceWith({
      hostId: "build-id",
      cli: "codex",
      args: [],
      projectId: "proj",
      folder: "/work",
      executable: null,
    });
    expect(observeScans).not.toHaveBeenCalled();
    finish({ hostId: "build-id", instance: "tmux", runtimeId: "1" });
    await vi.waitFor(() => expect(observeScans).toHaveBeenCalledOnce());
    expect(scan).toHaveBeenCalledOnce();
    releaseScan(empty);
    await earlierScan;
    await vi.waitFor(() =>
      expect(shell.hosts.notify).toHaveBeenCalledWith(expect.stringContaining("retry attaching")),
    );
    expect(attachRuntimeSession).not.toHaveBeenCalled();
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() =>
      expect(attachRuntimeSession).toHaveBeenCalledExactlyOnceWith(
        "build-id",
        { instance: "tmux", runtimeId: "1" },
        17,
        { host: "build-id", project: "proj", kind: "agent" },
      ),
    );
    expect(scan.mock.calls).toEqual([["build-id"], ["build-id"]]);
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(attachRuntimeSession).toHaveBeenCalledTimes(2));
    expect(start).toHaveBeenCalledOnce();
  } finally {
    start.mockRestore();
    store.dispose();
  }
});
