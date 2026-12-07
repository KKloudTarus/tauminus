// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import type { AppShell } from "@/app/shell.ts";
import { ForwardsStore } from "@/features/forwards/forwards-store.ts";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { WorkStatus } from "./WorkStatus.tsx";

it("opens failed work and all running tunnels from their status bar buttons", async () => {
  const files = fakeFiles({
    failAlways: ["notes.txt"],
    tickMs: 15,
    failureReason: "Permission denied",
  });
  const session = await files.open("east", async () => ({ kind: "trustHostKey", remember: false }));
  await files.upload(session.id, "/home/me/notes.txt", "/home/ops", false);
  const forwards = new ForwardsStore(
    fakeForwards(() => "api"),
    () => {},
  );
  await forwards.start("east", "api");
  await forwards.start("west", "api");
  const openHostTools = vi.fn<AppShell["openHostTools"]>(),
    openTransferQueue = vi.fn<AppShell["openTransferQueue"]>();
  const page = await render(
    <WorkStatus
      shell={{ files, forwards, openHostTools, openTransferQueue, unlockVaultThen: () => {} }}
    />,
  );
  await page.getByRole("button", { name: "1 failed transfer" }).click();
  expect(openTransferQueue).toHaveBeenCalledOnce();
  await page.getByRole("button", { name: "2 tunnels" }).click();
  expect(openHostTools).toHaveBeenCalledWith(null, false, "Tunnels");
  await page.unmount();
  await files.close(session.id);
});
