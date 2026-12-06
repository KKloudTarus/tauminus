// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/* oxlint-disable no-await-in-loop -- each terminal is checked in turn */

import "@/app/styles.css";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeInventory, fakePreflight } from "@/ipc/fake-preflight.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { SettingsClient } from "@/ipc/index.ts";

const apps: AppShell[] = [];
beforeEach(() => fakeInventory.reset());
afterEach(() => {
  for (const app of apps.splice(0)) app.dispose();
});

interface Started {
  app: AppShell;
  web: string;
  db: string;
  settings: SettingsClient;
}

/** Two saved hosts, web and db, and the settings the test seeded. */
async function start(
  seed: (settings: SettingsClient, hosts: Record<string, string>) => Promise<void>,
) {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
  await hosts.saveHost({ label: "db", address: "db.test", tags: [] });
  const ids = Object.fromEntries((await hosts.list()).hosts.map((h) => [h.label, h.id]));
  const settings = fakeSettings();
  await seed(settings, ids);
  const projects = fakeProjects({
    home: "/home/me",
    folders: [{ host: null, path: "/home/me" }],
    hosts: () => [],
    windowsHosts: [],
  });
  const app = new AppShell({
    sessions: fakeSessionsOver(projects),
    projects,
    hosts,
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    settings,
    preflight: fakePreflight(),
  });
  apps.push(app);
  await app.settings.load();
  await app.hosts.load();
  await app.projects.load();
  await render(
    <div style={{ height: 600 }}>
      <Root shell={app} />
    </div>,
  );
  const started: Started = { app, web: ids["web"] ?? "", db: ids["db"] ?? "", settings };
  return started;
}

/** Every terminal of the workspace, with the host it runs on (`null` for This computer). */
function terminals(app: AppShell): { host: string | null; controller: TerminalController }[] {
  const out: { host: string | null; controller: TerminalController }[] = [];
  app.workspace.forEachTerminal((controller) => {
    const spec = controller.spec;
    out.push({ host: spec.kind === "host" ? spec.hostId : null, controller });
  });
  return out;
}

const hostOf = (app: AppShell, label: string) => {
  const host = app.hosts.getSnapshot().view.hosts.find((h) => h.label === label);
  if (!host) throw new Error(label);
  return host;
};

const ring = (controller: TerminalController) =>
  new Promise<void>((resolve) => controller.terminal.write("\u0007", resolve));

describe("Terminal settings per host", () => {
  it("a host override of bell or scrollback affects only that host's terminals", async () => {
    const { app, web } = await start(async (settings, ids) => {
      await settings.override(ids["web"] ?? "", "terminal.scrollback", 2_000);
      await settings.override(ids["web"] ?? "", "terminal.bell", "off");
    });
    app.connectHost(hostOf(app, "web"));
    app.connectHost(hostOf(app, "db"));
    expect((await app.newLocalTerminal()).ok).toBe(true);
    const all = terminals(app);
    expect(all).toHaveLength(3);
    for (const { host, controller } of all) {
      const mine = host === web;
      expect(controller.terminal.options.scrollback).toBe(mine ? 2_000 : 10_000);
      controller.setWatched(false);
      await ring(controller);
      // The web terminal ignores the bell; the others show it.
      expect(controller.getActivity()).toBe(mine ? "idle" : "waiting");
    }
  });

  it("applies a host's new override to its open terminals when it is instant, and not the scrollback", async () => {
    const { app, web, settings } = await start(async () => {});
    app.connectHost(hostOf(app, "web"));
    // Its session has begun before the settings change: that is an existing tab.
    await vi.waitFor(() =>
      expect(terminals(app)[0]?.controller.getStatus().kind).not.toBe("starting"),
    );
    app.connectHost(hostOf(app, "db"));
    const [first] = terminals(app);
    if (!first) throw new Error("no terminal");
    first.controller.setWatched(false);
    app.settings.take(await settings.override(web, "terminal.bell", "off"), web);
    app.settings.take(await settings.override(web, "terminal.scrollback", 4_000), web);
    await ring(first.controller);
    const web1 = terminals(app).find((t) => t.host === web);
    const db1 = terminals(app).find((t) => t.host !== web);
    if (!web1 || !db1) throw new Error("terminals");
    web1.controller.setWatched(false);
    db1.controller.setWatched(false);
    await ring(web1.controller);
    await ring(db1.controller);
    expect(web1.controller.getActivity()).toBe("idle");
    expect(db1.controller.getActivity()).toBe("waiting");
    // The scrollback of a terminal that began is not touched.
    expect(web1.controller.terminal.options.scrollback).toBe(10_000);
    // A terminal opened now takes it.
    app.connectHost(hostOf(app, "web"));
    const later = terminals(app).findLast((t) => t.host === web);
    expect(later?.controller.terminal.options.scrollback).toBe(4_000);
  });
});

describe("Terminal settings in the dialog", () => {
  it("applies scrollback to new sessions after Apply and leaves existing tabs unchanged", async () => {
    const { app } = await start(async () => {});
    expect((await app.newLocalTerminal()).ok).toBe(true);
    const before = terminals(app);
    expect(before[0]?.controller.terminal.options.scrollback).toBe(10_000);
    app.settings.open({ group: "terminal" });
    const field = page.getByRole("textbox", { name: "Scrollback lines" });
    await field.fill("3000");
    // Typed but not applied: no terminal changes.
    expect(before[0]?.controller.terminal.options.scrollback).toBe(10_000);
    expect((await app.newLocalTerminal()).ok).toBe(true);
    expect(terminals(app).at(-1)?.controller.terminal.options.scrollback).toBe(10_000);
    await page.getByRole("button", { name: "Apply" }).click();
    await vi.waitFor(() =>
      expect(app.settings.terminalFeed(null).current().scrollback).toBe(3_000),
    );
    expect(before[0]?.controller.terminal.options.scrollback).toBe(10_000);
    expect(terminals(app).at(1)?.controller.terminal.options.scrollback).toBe(10_000);
    expect((await app.newLocalTerminal()).ok).toBe(true);
    expect(terminals(app).at(-1)?.controller.terminal.options.scrollback).toBe(3_000);
  });

  it("changes the size of open terminals when the font size changes", async () => {
    const { app } = await start(async () => {});
    expect((await app.newLocalTerminal()).ok).toBe(true);
    const terminal = terminals(app)[0]?.controller;
    app.settings.open({ group: "terminal" });
    await page.getByRole("textbox", { name: "Font size" }).fill("18");
    await vi.waitFor(() => expect(terminal?.terminal.options.fontSize).toBe(18));
  });

  it("toasts that existing tabs are unchanged when the default shell changes", async () => {
    const { app } = await start(async () => {});
    await fakePreflight().run(null);
    expect((await app.newLocalTerminal()).ok).toBe(true);
    app.settings.open({ group: "terminal" });
    await page.getByRole("button", { name: /Default shell|bash/ }).click();
    await page.getByRole("option", { name: /fish/ }).click();
    await expect
      .element(
        page.getByText("New terminals on This computer use fish. Existing tabs are unchanged."),
      )
      .toBeVisible();
  });

  it("opens the host's editor from Open in Host tools and closes Settings", async () => {
    const { app, web } = await start(async () => {});
    app.settings.open({ group: "connections", host: web });
    await page.getByRole("button", { name: "Open in Host tools" }).click();
    const tools = page.getByRole("dialog", { name: "Host tools" });
    await expect.element(tools).toBeVisible();
    await expect.element(tools.getByRole("heading", { name: "Edit web" })).toBeVisible();
    expect(page.getByRole("dialog").elements()).toHaveLength(1);
    expect(app.settings.controller.request).toBeUndefined();
    expect(page.getByRole("dialog", { name: "Settings" }).elements()).toHaveLength(0);
  });

  it("keeps the active pane when changing targets or editing inside Host tools", async () => {
    const { app, web } = await start(async () => {});
    const active = app.workspace.activeTab;
    app.openHostTools(null);
    const tools = page.getByRole("dialog", { name: "Host tools" });
    const target = tools.getByRole("combobox", { name: "Target host" });
    await expect.element(target).toHaveValue("");
    expect(tools.getByRole("button", { name: "Edit host" }).elements()).toHaveLength(0);
    await target.selectOptions(web);
    await expect.element(tools.getByText("web.test", { exact: true })).toBeVisible();
    await tools.getByRole("button", { name: "Edit host" }).click();
    await expect.element(tools.getByRole("heading", { name: "Edit web" })).toBeVisible();
    expect(page.getByRole("dialog").elements()).toHaveLength(1);
    await tools.getByRole("button", { name: "Cancel" }).click();
    await tools.getByRole("button", { name: "Add host" }).click();
    await expect.element(tools.getByRole("heading", { name: "New host" })).toBeVisible();
    expect(page.getByRole("dialog").elements()).toHaveLength(1);
    await tools.getByRole("button", { name: "Cancel" }).click();
    await tools.getByRole("button", { name: "Close", exact: true }).click();
    expect(app.workspace.activeTab).toBe(active);
  });

  it("shows the nearest inherited connection values and keeps overrides when moving a host", async () => {
    const { app, web } = await start(async () => {});
    await app.hosts.saveGroup({ name: "Parent", settings: { user: "operator", port: 2222 } });
    const parent = app.hosts.getSnapshot().view.groups[0]!;
    await app.hosts.saveGroup({ name: "Child", parent: parent.id, settings: { port: 2022 } });
    const child = app.hosts.getSnapshot().view.groups.find((g) => g.name === "Child")!;
    await app.hosts.saveHost({ id: web, label: "web", address: "web.test", group: child.id });
    app.openHostTools(web, true);
    const dialog = page.getByRole("dialog", { name: "Host tools" });
    await expect.element(dialog.getByText("Inherited from Parent: operator")).toBeVisible();
    await expect.element(dialog.getByText("Inherited from Child: 2022")).toBeVisible();
    const port = dialog.getByRole("textbox", { name: /^Port/u });
    await port.fill("65536");
    await dialog.getByRole("button", { name: "Save", exact: true }).click();
    await expect.element(port).toHaveAttribute("aria-invalid", "true");
    await expect.element(dialog.getByText("Port must be 1 to 65535")).toBeVisible();
    expect(
      app.hosts.getSnapshot().view.hosts.find((h) => h.id === web)?.settings.port ?? null,
    ).toBeNull();
    await port.fill("3022");
    await dialog.getByRole("combobox", { name: "Group", exact: true }).selectOptions(parent.id);
    await expect.element(port).toHaveValue("3022");
    await dialog.getByRole("button", { name: "Save", exact: true }).click();
    await expect.element(dialog.getByRole("button", { name: "Edit host" })).toBeVisible();
    expect(app.hosts.getSnapshot().view.hosts.find((h) => h.id === web)).toMatchObject({
      group: parent.id,
      settings: { port: 3022 },
    });
  });

  it("opens no editor for a host that is not saved", async () => {
    const { app } = await start(async () => {});
    const before = app.getState().sidebar;
    app.openHostTools("gone");
    expect(app.getState().hostTools).toBeUndefined();
    expect(app.getState().sidebar).toBe(before);
    expect(page.getByRole("dialog", { name: "Host tools" }).elements()).toHaveLength(0);
  });
});
