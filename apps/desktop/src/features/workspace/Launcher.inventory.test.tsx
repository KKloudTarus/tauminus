// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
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
it("starts once from the installed menu row and attaches only the returned host, instance and id", async () => {
  const inventory = await new FakeInventory().run(null);
  const read = { subscribe: () => () => {}, getSnapshot: () => null };
  type Key = { hostId: string; instance: string; runtimeId: string };
  let finish!: (key: Key) => void;
  const opened = new Promise<Key>((resolve) => {
    finish = resolve;
  });
  const start = vi.spyOn(tauriAgents, "start").mockReturnValueOnce(opened);
  const scan = vi.fn(async () => {});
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
    inventory: {
      scan,
      state: () => ({
        confirmedScanMs: 42,
        view: {
          scannedMs: 42,
          sessions: [
            { instance: "other", id: "1", witness: 2 },
            { instance: "tmux", id: "1", witness: 17 },
          ],
        },
      }),
    },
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
    expect(scan).not.toHaveBeenCalled();
    finish({ hostId: "build-id", instance: "tmux", runtimeId: "1" });
    await vi.waitFor(() =>
      expect(attachRuntimeSession).toHaveBeenCalledExactlyOnceWith(
        "build-id",
        { instance: "tmux", runtimeId: "1" },
        17,
        { host: "build-id", project: "proj", kind: "agent" },
      ),
    );
    expect(scan).toHaveBeenCalledExactlyOnceWith("build-id");
    await view.getByRole("menuitem", { name: "Codex", exact: true }).click();
    await vi.waitFor(() => expect(attachRuntimeSession).toHaveBeenCalledTimes(2));
    expect(start).toHaveBeenCalledOnce();
  } finally {
    start.mockRestore();
  }
});
