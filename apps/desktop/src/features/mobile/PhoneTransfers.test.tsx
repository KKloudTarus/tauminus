// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it } from "vitest";
import { render } from "vitest-browser-react";
import { Workbench } from "@/app/workbench.ts";
import { copyRegistry } from "@/features/files/sftp-copy.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { PhoneTransfers } from "./PhoneTransfers.tsx";

it("keeps the chosen destination in the copy group after resolving a phone queue conflict", async () => {
  const files = fakeFiles({ tickMs: 10, steps: 1 });
  const hosts = fakeHosts();
  const saved = await hosts.saveHost({ label: "Build", address: "one.example" });
  const host = saved.hosts[0]!.id;
  await hosts.saveHost({ label: "Build", address: "two.example" });
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts,
    vault: fakeVault(),
    files,
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  try {
    await shell.hosts.load();
    const { id: session } = await files.open(host, async () => ({ kind: "cancel" }));
    const path = "/home/ops";
    await files.change(session, {
      kind: "rename",
      from: path + "/app.log",
      to: path + "/notes.txt",
    });
    const transfer = await files.copyFile({
      from: null,
      to: session,
      path: "/home/me/notes.txt",
      into: path,
      name: "notes.txt",
      replace: null,
    });
    const root = {
      host: "",
      parent: "/home/me",
      kind: "file" as const,
      name: "notes.txt",
      transfer,
    };
    copyRegistry(files).finish(
      { ids: [transfer], name: "Destination", host, path, roots: [root] },
      undefined,
    );
    const view = await render(<PhoneTransfers shell={shell} host={host} />);
    const keep = view.getByRole("button", { name: "Keep both notes.txt" });
    await expect
      .element(keep)
      .toHaveAccessibleDescription(
        "/home/me/notes.txt → Build [" + host + "]: /home/ops/notes.txt",
      );
    await keep.click();
    await expect
      .poll(async () => (await files.list(session, path)).entries.map((entry) => entry.name))
      .toEqual(expect.arrayContaining(["notes.txt", "notes (1).txt"]));
    await view.getByRole("button", { name: "New transfer" }).click();
    await expect.element(view.getByRole("region", { name: "Source", exact: true })).toBeVisible();
    expect(copyRegistry(files).getSnapshot().groups[0]?.roots).toEqual([
      { ...root, targetName: "notes (1).txt" },
    ]);
  } finally {
    shell.dispose();
  }
});
