// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { AboutDiagnostics } from "./AboutDiagnostics.tsx";

const report = () =>
  page.getByLabelText("Diagnostics", { exact: true }).element().textContent ?? "";

it("shows and copies only confirmed host and identity counts through failed reads and locks", async () => {
  const hosts = fakeHosts();
  const vault = fakeVault();
  const writeText = vi.fn<(text: string) => Promise<void>>().mockResolvedValue(undefined);
  const shell = new AppShell({
    sessions: fakeSessions,
    hosts,
    vault,
    root: document.documentElement,
    userAgent: "test",
    storage: localStorage,
    clipboard: { readText: async () => "", writeText },
  });
  const check = async (hostLine: string, identityLine: string) => {
    await expect.poll(() => report().split("\n")).toContain(hostLine);
    await expect.poll(() => report().split("\n")).toContain(identityLine);
    await page.getByRole("button", { name: "Copy diagnostics" }).click();
    expect(writeText).toHaveBeenLastCalledWith(report());
  };
  try {
    await shell.vault.create("test vault password");
    // The native vault has locked since this window last checked it.
    await vault.lock();
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const status = vault.status.bind(vault);
    vi.spyOn(vault, "status").mockImplementationOnce(async () => {
      await pending;
      return status();
    });
    vi.spyOn(hosts, "list").mockRejectedValueOnce(new Error("Host list unavailable"));
    await shell.hosts.load();
    await render(<AboutDiagnostics shell={shell} />);
    await page.getByRole("button", { name: "View diagnostics" }).click();
    try {
      await check("Hosts: Unknown", "Identities: Unknown");
    } finally {
      release();
    }
    await expect.poll(() => shell.vault.getSnapshot().status?.unlocked).toBe(false);
    await shell.vault.unlock("test vault password");
    await check("Hosts: Unknown", "Identities: 0");
    await shell.hosts.load();
    await check("Hosts: 0 (0 SSH)", "Identities: 0");
    await shell.hosts.saveHost({ label: "Private host", address: "private.test", protocol: "ssh" });
    await shell.vault.saveIdentity({ name: "Private identity" });
    await check("Hosts: 1 (1 SSH)", "Identities: 1");
    vi.spyOn(hosts, "list").mockRejectedValueOnce(new Error("Reload failed"));
    await shell.hosts.load();
    await shell.vault.lock();
    await check("Hosts: Unknown", "Identities: Unknown");
    await shell.vault.unlock("test vault password");
    await check("Hosts: Unknown", "Identities: 1");
    const list = vault.identities.bind(vault);
    vi.spyOn(vault, "identities").mockImplementationOnce(async () => {
      await vault.lock();
      return list();
    });
    await shell.vault.refresh();
    await check("Hosts: Unknown", "Identities: Unknown");
    expect(shell.vault.getSnapshot().status?.unlocked).toBe(false);
  } finally {
    shell.dispose();
  }
});
