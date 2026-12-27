// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { userEvent } from "vitest/browser";
import { Workbench } from "@/app/workbench.ts";
import { across, token } from "@/design/test-support.tsx";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeInventory } from "@/ipc/fake-preflight.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { agentRows, commandName, Launcher } from "./Launcher.tsx";

it("lists found CLIs without missing agents or setup actions", async () => {
  const inventory = await new FakeInventory().run(null);
  const launch = vi.fn<(group: string) => void>();
  const rows = agentRows(inventory, undefined, launch);
  expect(rows.map((row) => row.label)).toEqual(["Codex", "OpenCode"]);
  expect(rows[0]!.hint).toBe("codex");
  rows[0]!.run!();
  expect(launch).toHaveBeenCalledExactlyOnceWith("codex");
  expect(commandName("C:\\Tools\\codex.exe")).toBe("codex");
});

it.each(["failed", "unsupported"])(
  "keeps the reason for a %s probe even with a previous path",
  async (status) => {
    const inventory = await new FakeInventory().run(null);
    const codex = inventory.probes.find((probe) => probe.group === "codex")!;
    codex.status = status;
    codex.reason = "Cannot check Codex";
    const launch = vi.fn<(group: string) => void>();
    const row = agentRows(inventory, undefined, launch).find((item) => item.label === "Codex")!;
    expect(row.reason).toBe(codex.reason);
    expect(row.run).toBeUndefined();
  },
);

it.each(["This computer", "web"])(
  "opens agent settings on %s when no CLI was found",
  async (host) => {
    const hosts = fakeHosts();
    const hostId =
      host === "web"
        ? (await hosts.saveHost({ label: host, address: "web.test", tags: [] })).hosts[0]!.id
        : null;
    const preflight = new FakeInventory();
    const inventory = await preflight.run(hostId);
    for (const probe of inventory.probes) {
      if (probe.group === "codex" || probe.group === "opencode") {
        probe.status = "notFound";
        probe.data = [];
      }
    }
    vi.spyOn(preflight, "get").mockResolvedValue(inventory);
    vi.spyOn(preflight, "run").mockResolvedValue(inventory);
    const shell = new Workbench({
      sessions: fakeSessions,
      hosts,
      vault: fakeVault(),
      settings: fakeSettings(),
      preflight,
      userAgent: "test",
      storage: undefined,
      root: document.documentElement,
      clipboard: undefined,
    });
    try {
      await shell.hosts.load();
      const view = await render(
        <Launcher
          shell={shell}
          launcher={{
            at: { x: 0, y: 0, opener: document.body },
            target: hostId ? { kind: "host", hostId, hostLabel: host } : { kind: "local" },
            menuId: undefined,
            fromStrip: true,
          }}
        />,
      );
      const agents = view.getByRole("group", { name: "Coding agents" });
      const items = agents.getByRole("menuitem");
      await expect.element(items).toHaveLength(2);
      const settings = items.nth(0);
      await expect.element(settings).toHaveAccessibleName("Agent CLI settings…");
      await expect.element(items.nth(1)).toHaveAccessibleName("Create task worktree…");
      if (hostId) await settings.hover();
      else await userEvent.keyboard("{End}{ArrowUp}{ArrowUp}{ArrowUp}");
      expect(across(() => getComputedStyle(settings.element()).color)).toEqual(
        across(() => token("--tm-muted")),
      );
      if (hostId) await settings.click();
      else await userEvent.keyboard("{Enter}");
      expect(shell.settings.controller.request).toStrictEqual(
        hostId ? { group: "agents", host: hostId } : { group: "agents" },
      );
    } finally {
      shell.dispose();
    }
  },
);

/** A promise and what ends it. */
function pending<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

/** This computer with and without agent CLIs, and New tab over it. */
async function newTab() {
  const preflight = new FakeInventory();
  const found = await preflight.run(null);
  const none = structuredClone(found);
  for (const probe of none.probes) {
    if (["codex", "opencode"].includes(probe.group)) {
      probe.status = "notFound";
      probe.data = [];
    }
  }
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    settings: fakeSettings(),
    preflight,
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  const open = () =>
    render(
      <Launcher
        shell={shell}
        launcher={{
          at: { x: 0, y: 0, opener: document.body },
          target: { kind: "local" },
          menuId: undefined,
          fromStrip: true,
        }}
      />,
    );
  type Menu = Awaited<ReturnType<typeof open>>;
  const lists = (menu: Menu) =>
    expect.element(menu.getByRole("menuitem", { name: /^Codex/u })).toBeVisible();
  const listsNone = async (menu: Menu) => {
    const settings = menu.getByRole("menuitem", { name: /^Agent CLI settings/u });
    await expect.element(settings).toBeVisible();
    const agents = menu.getByRole("menuitem", { name: /^(Codex|OpenCode)/u });
    await expect.element(agents).not.toBeInTheDocument();
  };
  return { preflight, found, none, shell, open, lists, listsNone };
}

it("looks once more on This computer when the saved scan found no CLI", async () => {
  const { preflight, found, none, shell, open, lists, listsNone } = await newTab();
  const get = vi.spyOn(preflight, "get").mockResolvedValue(none);
  const scan = pending<typeof found>();
  const run = vi
    .spyOn(preflight, "run")
    .mockRejectedValueOnce(new Error("busy"))
    .mockReturnValueOnce(scan.promise);
  try {
    const failed = await open();
    await expect.element(failed.getByText("Check failed", { exact: true })).toBeVisible();
    await failed.unmount();
    // Closed before the scan ends, and opened again: both wait for one scan.
    const closed = await open();
    await expect.poll(() => run.mock.calls.length).toBe(2);
    await closed.unmount();
    const waiting = await open();
    get.mockResolvedValue(found);
    scan.resolve(found);
    await lists(waiting);
    await waiting.unmount();
    const later = await open();
    await lists(later);
    await later.unmount();
    // Removed since, and Settings scanned again: that is what counts now.
    get.mockResolvedValue(none);
    await listsNone(await open());
    expect(run).toHaveBeenCalledTimes(2);
  } finally {
    shell.dispose();
  }
});

it("does not look again for a CLI that a newer scan in Settings no longer found", async () => {
  const { preflight, found, none, shell, open, lists, listsNone } = await newTab();
  const get = vi.spyOn(preflight, "get").mockResolvedValue(found);
  const run = vi.spyOn(preflight, "run");
  try {
    const first = await open();
    await lists(first);
    await first.unmount();
    get.mockResolvedValue(none);
    await listsNone(await open());
    expect(run).not.toHaveBeenCalled();
  } finally {
    shell.dispose();
  }
});

it("reads the saved scan again when one ended while it was read", async () => {
  const { preflight, found, none, shell, open, lists } = await newTab();
  const get = vi.spyOn(preflight, "get").mockResolvedValue(none);
  const scan = pending<typeof found>();
  const run = vi.spyOn(preflight, "run").mockReturnValue(scan.promise);
  try {
    const closed = await open();
    await expect.poll(() => run.mock.calls.length).toBe(1);
    await closed.unmount();
    const old = pending<typeof none>();
    get.mockReturnValueOnce(old.promise).mockResolvedValue(found);
    const menu = await open();
    await expect.poll(() => get.mock.calls.length).toBe(2);
    scan.resolve(found);
    await scan.promise;
    old.resolve(none);
    await lists(menu);
    expect(run).toHaveBeenCalledTimes(1);
  } finally {
    shell.dispose();
  }
});
