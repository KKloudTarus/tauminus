// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test } from "@playwright/test";
import type { FakeGuard } from "../src/ipc/fake-guard.ts";

test("M6 requires the saved production name and withdraws a changed policy's approval", async ({
  page,
}) => {
  test.slow();
  const host = { id: "host-1", label: "dev-box", address: "guard.test", tags: ["prod"] };
  await page.addInitScript((saved) => {
    globalThis.tauminusSeed = { groups: [], hosts: [saved], projects: [] };
  }, host);
  await page.goto("/", { waitUntil: "domcontentloaded" });
  await page.waitForFunction(() => Boolean(globalThis.tauminusFakeGuard));
  await page.evaluate((saved) => {
    const guard = globalThis.tauminusFakeGuard!;
    guard.setHost(saved.id, { installed: true, confirmName: saved.label });
    guard.startBroker(saved.id);
  }, host);

  const held = page.getByRole("button", { name: "1 held tool call", exact: true });
  const dialog = page.getByRole("dialog", { name: "Review held tool call" });
  const field = dialog.getByRole("textbox", { name: "Type the host name to confirm" });
  const allow = dialog.getByRole("button", { name: "Allow on dev-box" });
  const answers = (): Promise<FakeGuard["answers"]> =>
    page.evaluate(() => globalThis.tauminusFakeGuard!.answers);
  async function request(command: string) {
    const call = await page.evaluate(
      ({ hostId, line }) =>
        globalThis.tauminusFakeGuard!.hold(hostId, {
          agent: "demo-agent",
          cwd: "/demo",
          command: line,
        }),
      { hostId: host.id, line: command },
    );
    await held.click();
    await page
      .getByRole("dialog", { name: "Needs input" })
      .getByRole("button", { name: /demo-agent.*Permission/ })
      .click();
    await expect(dialog.getByText(command, { exact: true })).toBeVisible();
    return call;
  }

  const first = await request("printf approved");
  await field.fill("dev");
  await expect(allow).toBeDisabled();
  expect(await answers()).toEqual([]);
  await field.fill(host.label);
  await allow.click();
  await expect(dialog).toBeHidden();
  const accepted = [
    {
      hostId: host.id,
      run: first.run,
      id: first.id,
      revision: first.revision,
      decision: "allow",
      confirmName: host.label,
    },
  ];
  expect(await answers()).toEqual(accepted);

  await request("printf stale");
  await expect(field).toHaveValue("");
  await field.fill(host.label);
  await expect(allow).toBeEnabled();
  await page.evaluate((id) => globalThis.tauminusFakeGuard!.changePolicy(id), host.id);
  await expect(dialog).toBeHidden();
  await expect(page.getByText("policy changed, ask again", { exact: true })).toBeVisible();
  await expect(held).toBeHidden();
  expect(await answers()).toEqual(accepted);
});
