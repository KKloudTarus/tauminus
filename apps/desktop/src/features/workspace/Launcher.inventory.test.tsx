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
import type { LocalShellView } from "@/ipc/sessions.ts";
import { agentRows, commandName, Launcher } from "./Launcher.tsx";

it("offers a WSL distribution and preserves its exact selector when chosen", async () => {
  const path = "wsl:Ubuntu Work 研究";
  const localShells = vi.fn<() => Promise<LocalShellView[]>>().mockResolvedValue([
    { path: "powershell.exe", name: "PowerShell", default: true },
    { path, name: "Ubuntu Work 研究 (WSL)", default: false },
  ]);
  const { shell, open } = await newTab({ ...fakeSessions, localShells });
  const launch = vi.spyOn(shell.workspace, "newTab").mockReturnValue({ ok: true });
  try {
    const menu = await open();
    const row = menu.getByRole("menuitem", { name: "Ubuntu Work 研究 (WSL)", exact: true });
    await expect.element(row).toBeVisible();
    await row.click();
    expect(launch).toHaveBeenCalledOnce();
    const [, spec] = launch.mock.calls[0]!;
    if (spec?.kind !== "local") throw new Error("Expected the local shell spec");
    expect(spec.shell).toBe(path);
  } finally {
    shell.dispose();
  }
});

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
async function newTab(sessions = fakeSessions) {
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
    sessions,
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

it("looks once more when the saved scan could not check a CLI and found none", async () => {
  const { preflight, found, none, shell, open, lists, listsNone } = await newTab();
  const failed = structuredClone(none);
  const gemini = failed.probes.find((probe) => probe.group === "gemini")!;
  gemini.status = "failed";
  gemini.data = [];
  const get = vi.spyOn(preflight, "get").mockResolvedValue(failed);
  const run = vi.spyOn(preflight, "run").mockResolvedValue(found);
  try {
    const first = await open();
    await lists(first);
    await first.unmount();
    // Settings scanned again: that is what counts now, also with nothing found.
    get.mockResolvedValue(failed);
    await listsNone(await open());
    expect(run).toHaveBeenCalledTimes(1);
  } finally {
    shell.dispose();
  }
});

it("lists the shells that the scan found beside its CLIs, in the menu that waited", async () => {
  const [zsh, nu] = ["zsh", "nu"].map((name) => ({ path: `/bin/${name}`, name, default: false }));
  const [before, after] = [pending<LocalShellView[]>(), pending<LocalShellView[]>()];
  const localShells = vi
    .fn<() => Promise<LocalShellView[]>>()
    .mockReturnValueOnce(before.promise)
    .mockReturnValueOnce(after.promise);
  const { preflight, found, none, shell, open, lists } = await newTab({
    ...fakeSessions,
    localShells,
  });
  vi.spyOn(preflight, "get").mockResolvedValue(none);
  const scan = pending<typeof found>();
  vi.spyOn(preflight, "run").mockReturnValue(scan.promise);
  try {
    const menu = await open();
    await expect.poll(() => localShells.mock.calls.length).toBe(1);
    scan.resolve(found);
    await expect.poll(() => localShells.mock.calls.length).toBe(2);
    // An agent shown now would move down when the shells come.
    await new Promise((drawn) => setTimeout(drawn, 100));
    expect(menu.getByRole("menuitem", { name: /^Codex/u }).query()).toBeNull();
    after.resolve([zsh!, nu!]);
    await lists(menu);
    const added = menu.getByRole("menuitem", { name: "nu", exact: true });
    await expect.element(added).toBeVisible();
    // The answer from before the scan comes late.
    before.resolve([zsh!]);
    await new Promise((drawn) => setTimeout(drawn, 100));
    expect(added.query()).not.toBeNull();
    expect(localShells).toHaveBeenCalledTimes(2);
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

it.each([
  { ends: "first", answer: "none" },
  { ends: "first", answer: "found" },
  // What the scan saved is there a moment before its own answer.
  { ends: "later", answer: "found" },
] as const)(
  "lists what a scan found while the saved one was read (ends $ends, answer $answer)",
  async ({ ends, answer }) => {
    const [zsh, nu] = ["zsh", "nu"].map((name) => ({ path: `/bin/${name}`, name, default: false }));
    const localShells = vi.fn<() => Promise<LocalShellView[]>>().mockResolvedValue([zsh!]);
    const { preflight, found, none, shell, open, lists } = await newTab({
      ...fakeSessions,
      localShells,
    });
    const get = vi.spyOn(preflight, "get").mockResolvedValue(none);
    const scan = pending<typeof found>();
    const run = vi.spyOn(preflight, "run").mockReturnValue(scan.promise);
    try {
      const closed = await open();
      await expect.poll(() => run.mock.calls.length).toBe(1);
      await closed.unmount();
      const read = pending<typeof none>();
      get.mockReturnValueOnce(read.promise).mockResolvedValue(found);
      const menu = await open();
      await expect.poll(() => get.mock.calls.length).toBe(2);
      expect(localShells).toHaveBeenCalledTimes(2);
      localShells.mockResolvedValue([zsh!, nu!]);
      if (ends === "first") {
        scan.resolve(found);
        // With what New tab does after it.
        await new Promise((done) => setTimeout(done, 0));
      }
      read.resolve(answer === "none" ? none : found);
      await lists(menu);
      const added = menu.getByRole("menuitem", { name: "nu", exact: true });
      await expect.element(added).toBeVisible();
      expect(run).toHaveBeenCalledTimes(1);
      // Once for each menu, and again after the scan.
      expect(localShells).toHaveBeenCalledTimes(3);
    } finally {
      shell.dispose();
    }
  },
);
