// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import { Workbench } from "@/app/workbench.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHistory } from "@/ipc/fake-history.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeRecordings } from "@/ipc/fake-recordings.ts";
import { sharedFakeVault } from "@/ipc/fake-vault.ts";
import { HistoryStorage } from "./HistoryStorage.tsx";

const message = () => document.querySelector("output")?.textContent;

it("explains retained incomplete recordings and requires confirmation to include them", async () => {
  const recordings = fakeRecordings(() => false);
  const vault = sharedFakeVault();
  await vault.create("incomplete recording test");
  const remove = vi
    .spyOn(recordings, "removeScope")
    .mockResolvedValueOnce({ deleted: 1, active: 0, unclassified: 1 })
    .mockResolvedValueOnce({ deleted: 1, active: 1, unclassified: 0 });
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    history: fakeHistory(),
    recordings,
    vault,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  try {
    await render(<HistoryStorage shell={shell} />);
    const scope = page.getByRole("button", { name: "Delete scope" });
    const choose = async (label: string) => {
      await scope.click();
      await page.getByRole("option", { name: label }).click();
    };
    const prepare = page.getByRole("button", { name: "Delete history and recordings..." });
    await choose("Local shell");
    await prepare.click();
    await page.getByRole("button", { name: /Delete for Local shell/ }).click();
    await expect.poll(message).toContain("Kept 1 incomplete recording with missing metadata");
    expect(message()).toContain("Everything on this computer");
    expect(remove).toHaveBeenLastCalledWith({ kind: "host", host: null });
    await choose("Everything on this computer");
    await prepare.click();
    expect(remove).toHaveBeenCalledTimes(1);
    await page.getByRole("button", { name: "Delete for Everything on this computer" }).click();
    await expect.poll(message).toBe("Deleted 0 commands and 1 recording. Kept 1 active recording.");
    expect(remove).toHaveBeenLastCalledWith({ kind: "all" });
  } finally {
    shell.dispose();
  }
});

it("keeps deletion on Lab with no tab, local, or all-device choice", async () => {
  const hosts = fakeHosts();
  const lab = (await hosts.saveHost({ label: "Lab", address: "lab.test" })).hosts[0]!;
  await hosts.saveHost({ label: "Build", address: "build.test" });
  const history = fakeHistory();
  const clear = vi.spyOn(history, "clear").mockResolvedValue(2);
  const recordings = fakeRecordings(() => false);
  const remove = vi
    .spyOn(recordings, "removeScope")
    .mockResolvedValue({ deleted: 1, active: 1, unclassified: 0 });
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts,
    history,
    recordings,
    vault: sharedFakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  try {
    await shell.hosts.load();
    const focus = vi
      .spyOn(shell.hostActions, "focusedHost")
      .mockReturnValue(shell.hosts.getSnapshot().view.hosts.find((h) => h.label === "Build"));
    await render(<HistoryStorage shell={shell} hostId={lab.id} />);
    expect(page.getByRole("button", { name: "Delete scope" }).query()).toBeNull();
    const prepare = page.getByRole("button", { name: "Delete history and recordings..." });
    await prepare.click();
    await page.getByRole("button", { name: "Cancel" }).click();
    expect(clear).not.toHaveBeenCalled();
    await prepare.click();
    await page.getByRole("button", { name: "Delete for Lab" }).click();
    await expect.poll(message).toContain("Kept 1 active recording");
    expect(clear).toHaveBeenCalledWith(lab.id);
    expect(remove).toHaveBeenCalledWith({ kind: "host", host: lab.id });
    expect(focus).not.toHaveBeenCalled();
  } finally {
    shell.dispose();
  }
});
