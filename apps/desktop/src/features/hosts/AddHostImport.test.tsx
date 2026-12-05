// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { HostInput, HostView, HostsClient, SessionSpec } from "@/ipc/index.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";
import type { AddHostMode } from "./add-host.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

interface Setup {
  app: AppShell;
  /** Each host_test call's host: a try connects. */
  tried: HostInput[];
  /** Each session opened. */
  opened: SessionSpec[];
  toasts: string[];
  closed: string[];
}

/** An app over fake hosts, which records every try and every session it opens. */
async function setup(
  options: { saved?: readonly HostInput[]; wrap?: (client: HostsClient) => HostsClient } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  for (const host of options.saved ?? []) {
    // oxlint-disable-next-line no-await-in-loop -- saved in order
    await hosts.saveHost(host);
  }
  const tried: HostInput[] = [];
  const counted: HostsClient = {
    ...hosts,
    test: (host, limits, replace, ask) => {
      tried.push(host);
      return hosts.test(host, limits, replace, ask);
    },
  };
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const sessions = fakeSessionsOver(projects);
  const opened: SessionSpec[] = [];
  const openSession = sessions.open.bind(sessions);
  sessions.open = (spec, size, events) => {
    opened.push(spec);
    return openSession(spec, size, events);
  };
  const app = new AppShell({
    sessions,
    projects,
    hosts: options.wrap ? options.wrap(counted) : counted,
    layout: fakeLayout(),
    vault: fakeVault(),
    settings: fakeSettings(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  const toasts: string[] = [];
  app.onToast((message) => toasts.push(message));
  return { app, tried, opened, toasts, closed: [] };
}

function open(made: Setup, options: { mode?: AddHostMode; host?: HostView } = {}) {
  return render(
    <AddHostDialog
      shell={made.app}
      identities={[]}
      {...(options.mode && { mode: options.mode })}
      {...(options.host && { host: options.host })}
      onClose={() => made.closed.push("closed")}
    />,
  );
}

const tab = (name: string) => page.getByRole("tab", { name, exact: true });
const tabs = () => page.getByRole("tablist", { name: "Add host mode" });
const row = (target: string) =>
  page.getByRole("listitem").filter({ hasText: target }).getByRole("checkbox");
const importButton = () => page.getByRole("button", { name: /^Import selected/ });
const savedHosts = (made: Setup) => made.app.hosts.getSnapshot().view.hosts;

describe("Add host modes", () => {
  it("offers Create connection and the imports on Connection, and keeps each mode's entries", async () => {
    const made = await setup();
    await open(made);
    await expect.element(tab("Create connection")).toHaveAttribute("aria-selected", "true");
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@build.internal");
    await tab("Create connection").click();
    // The arrows move along the tabs, as in any tab list.
    await userEvent.keyboard("{ArrowRight}");
    await expect.element(tab("Import from SSH config")).toHaveAttribute("aria-selected", "true");
    await expect.element(tab("Import from SSH config")).toHaveFocus();
    await expect.element(row("prompt → alice@prompt.test:22")).toBeVisible();
    await userEvent.keyboard("{End}");
    await expect.element(tab("File or cloud")).toHaveAttribute("aria-selected", "true");
    await expect.element(page.getByRole("button", { name: "List" })).toBeVisible();
    await userEvent.keyboard("{Home}");
    await expect
      .element(page.getByRole("textbox", { name: "Quick connect" }))
      .toHaveValue("vinh@build.internal");
    await expect.element(page.getByRole("tabpanel")).toBeVisible();
  });

  it("hides the switch when a try failed", async () => {
    const made = await setup();
    await open(made);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@offline.test");
    await page.getByRole("button", { name: "Connect & check environment" }).click();
    await expect.element(page.getByText("Host unreachable")).toBeVisible();
    await expect.element(tabs()).not.toBeInTheDocument();
  });

  it("hides the switch once Connection is left for Verify identity", async () => {
    const next = await setup();
    await open(next);
    await page.getByRole("textbox", { name: "Quick connect" }).fill("vinh@prompt.test");
    await page.getByRole("button", { name: "Connect & check environment" }).click();
    await expect.element(page.getByText("Trust and continue")).toBeVisible();
    await expect.element(tabs()).not.toBeInTheDocument();
  });

  it("offers no import when it checks a saved host", async () => {
    const made = await setup({
      saved: [{ label: "db", address: "db.test", tags: [], settings: { user: "me" } }],
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host, mode: "sshConfig" });
    await expect
      .element(page.getByRole("textbox", { name: "Host name or IP" }))
      .toHaveValue("db.test");
    await expect.element(tabs()).not.toBeInTheDocument();
  });
});

describe("Import from SSH config", () => {
  it("reads the list when it opens in Strict Mode, which mounts it twice", async () => {
    const made = await setup();
    await render(
      <StrictMode>
        <AddHostDialog shell={made.app} identities={[]} mode="sshConfig" onClose={() => {}} />
      </StrictMode>,
    );
    await expect.element(row("prompt → alice@prompt.test:22")).toBeVisible();
  });

  it("lists each alias with user@host:port and IdentityFile, and an added one disabled", async () => {
    const made = await setup({
      saved: [
        // At kbd's address, port and user, under another name.
        { label: "keyboard", address: "KBD.test", tags: [], settings: { user: "bob" } },
        { label: "changed", address: "elsewhere.test", tags: [], settings: {} },
      ],
    });
    await open(made, { mode: "sshConfig" });
    await expect.element(page.getByText("4 hosts in ~/.ssh/config on This computer")).toBeVisible();
    await expect.element(row("prompt → alice@prompt.test:22")).not.toBeDisabled();
    await expect
      .element(page.getByText("IdentityFile ~/.ssh/id_ed25519", { exact: true }))
      .toBeVisible();
    await expect
      .element(page.getByText("IdentityFile ~/.ssh/kbd_ed25519 and 1 more"))
      .toBeVisible();
    const kbd = row("kbd → bob@kbd.test:22");
    await expect.element(kbd).toHaveAttribute("aria-disabled", "true");
    await expect.element(kbd).toHaveAccessibleDescription("Already added as keyboard");
    await expect.element(page.getByText("Already added as keyboard")).toBeVisible();
    const changed = row("changed → changed.test:22");
    await expect.element(changed).toHaveAttribute("aria-disabled", "true");
    await expect.element(changed).toHaveAccessibleDescription("Already added");
    const legacy = row("legacy → root@legacy.test:22");
    await expect.element(legacy).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(legacy)
      .toHaveAccessibleDescription("Bad configuration option: compresion");
    await expect
      .element(page.getByText("Bad configuration option: compresion", { exact: true }))
      .toBeVisible();
    // A disabled row cannot be chosen, so Import selected stays off.
    await kbd.click({ force: true });
    await expect.element(kbd).not.toBeChecked();
    await expect.element(importButton()).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(importButton())
      .toHaveAccessibleDescription("Select at least one host that is not added yet");
  });

  it("imports 3 hosts without connecting, and says to connect to run preflight", async () => {
    const made = await setup();
    await open(made, { mode: "sshConfig" });
    for (const target of [
      "prompt → alice@prompt.test:22",
      "kbd → bob@kbd.test:22",
      "changed → changed.test:22",
    ]) {
      // oxlint-disable-next-line no-await-in-loop -- one row after another
      await row(target).click();
    }
    await expect.element(importButton()).toHaveTextContent("Import selected (3)");
    await importButton().click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.toasts).toEqual(["Imported 3 hosts. Connect to run preflight."]);
    const hosts = savedHosts(made);
    expect(hosts.map((h) => h.label).toSorted()).toEqual(["changed", "kbd", "prompt"]);
    const group = made.app.hosts.getSnapshot().view.groups.find((g) => g.name === "SSH config");
    expect(hosts.every((h) => h.group === group?.id)).toBe(true);
    expect(hosts.find((h) => h.label === "kbd")?.settings.identityFiles).toEqual([
      "~/.ssh/kbd_ed25519",
      "~/.ssh/id_ed25519",
    ]);
    // Saved, not connected: no try and no session.
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("reports a partial import with each skip and why, and never as a full success", async () => {
    const made = await setup();
    await open(made, { mode: "sshConfig" });
    await row("prompt → alice@prompt.test:22").click();
    await row("kbd → bob@kbd.test:22").click();
    // Another window saves a host named prompt after the list was read.
    await made.app.hosts.saveHost({
      label: "prompt",
      address: "elsewhere.test",
      tags: [],
      settings: {},
    });
    await importButton().click();
    const report = page.getByRole("alert");
    await expect
      .element(
        report.getByText("Imported 1 of 2 hosts; 1 skipped. Connect to run preflight.", {
          exact: true,
        }),
      )
      .toBeVisible();
    await expect
      .element(report.getByRole("list", { name: "Skipped hosts" }))
      .toHaveTextContent("prompt: already saved");
    expect(made.toasts).toEqual([]);
    expect(made.closed).toEqual([]);
    // The list, read again, marks both as added; nothing is left chosen.
    await expect.element(row("kbd → bob@kbd.test:22")).toHaveAttribute("aria-disabled", "true");
    await expect.element(importButton()).toHaveAttribute("aria-disabled", "true");
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says why ~/.ssh/config could not be read, and reads it again on request", async () => {
    let fails = true;
    const made = await setup({
      wrap: (client) => ({
        ...client,
        sshConfigPreview: async () => {
          if (fails) throw new Error("ssh -G: /home/me/.ssh/config line 3: Bad Match");
          return client.sshConfigPreview();
        },
      }),
    });
    await open(made, { mode: "sshConfig" });
    await expect.element(page.getByText("Could not read ~/.ssh/config")).toBeVisible();
    await expect.element(page.getByText(/line 3: Bad Match/)).toBeVisible();
    fails = false;
    await page.getByRole("button", { name: "Read again" }).click();
    await expect.element(row("prompt → alice@prompt.test:22")).toBeVisible();
  });
});

describe("File or cloud", () => {
  it("imports another client's file and keeps its report, skips and all, without connecting", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "MobaXterm (.ini, .mxtsessions)…" }).click();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent(
        "Imported 1 host from MobaXterm; skipped 1: desk (a RDP session, not SSH)",
      );
    expect(savedHosts(made).map((h) => h.label)).toEqual(["moba-web"]);
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says nothing when no file was picked", async () => {
    const made = await setup({ wrap: (client) => ({ ...client, importFrom: async () => null }) });
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "A CSV file…" }).click();
    await expect.element(page.getByRole("button", { name: "A CSV file…" })).not.toBeDisabled();
    await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
    await expect.element(page.getByRole("status")).not.toBeInTheDocument();
  });

  it("shows every list a cloud preview has, saves nothing until accepted, and sets no prod tag", async () => {
    const made = await setup({
      saved: [{ label: "old-web", address: "198.51.100.1", tags: ["cloud-gone"], settings: {} }],
      wrap: (client) => ({
        ...client,
        cloudPreview: async (ask) => {
          const listed = await client.cloudPreview(ask);
          return {
            ...listed,
            moved: [{ label: "api", from: "198.51.100.2", to: "198.51.100.3" }],
            back: ["old-web"],
            gone: ["cache"],
            counts: { ...listed.counts, moved: 1, back: 1, gone: 1 },
          };
        },
      }),
    });
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "Provider" }).click();
    await page.getByRole("option", { name: "DigitalOcean (doctl)" }).click();
    await expect.element(page.getByText(/^Context \(blank/)).toBeVisible();
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText("Ran /usr/local/bin/doctl for b6fc48a1.")).toBeVisible();
    const lists = page.getByRole("region", { name: "What the import would do" });
    await expect.element(lists.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    await expect.element(lists.getByText("api: 198.51.100.2 → 198.51.100.3")).toBeVisible();
    await expect.element(lists.getByText("old-web", { exact: true })).toBeVisible();
    await expect.element(lists.getByText("cache", { exact: true })).toBeVisible();
    await expect
      .element(lists.getByText(/meta: 169\.254\.169\.254 is not an address/))
      .toBeVisible();
    expect(savedHosts(made).map((h) => h.label)).toEqual(["old-web"]);
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    const hosts = savedHosts(made);
    expect(hosts.map((h) => h.label).toSorted()).toEqual(["db-1", "old-web", "web-1"]);
    expect(hosts.some((h) => h.tags.includes("prod"))).toBe(false);
    expect(made.app.hosts.getSnapshot().notice).toContain("Imported 2 hosts from DigitalOcean");
    expect(made.tried).toEqual([]);
    expect(made.opened).toEqual([]);
  });

  it("says what the CLI said when it fails", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("textbox", { name: /^Profile/ }).fill("broken");
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText(/Unable to authenticate you/)).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "Import", exact: true }))
      .not.toBeInTheDocument();
  });

  it("drops a preview once what is asked changes", async () => {
    const made = await setup();
    await open(made, { mode: "fileOrCloud" });
    await page.getByRole("button", { name: "List" }).click();
    await expect.element(page.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    await page.getByRole("textbox", { name: /^Profile/ }).fill("staging");
    await expect
      .element(page.getByRole("button", { name: "Import", exact: true }))
      .not.toBeInTheDocument();
    await expect.element(page.getByText("web-1 203.0.113.7 (nyc3)")).not.toBeInTheDocument();
  });
});
