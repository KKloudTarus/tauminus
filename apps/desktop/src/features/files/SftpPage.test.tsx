// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { SftpPage } from "./SftpPage.tsx";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

it("shows the destination's original write error at that pane", async () => {
  const client = fakeFiles();
  vi.spyOn(client, "upload").mockRejectedValue(new Error("Permission denied by the destination"));
  const page = await render(
    <SftpPage
      shell={{ unlockVaultThen: () => {} }}
      client={client}
      target="db"
      hosts={[]}
      links={new Map()}
      compact={false}
    />,
  );
  const dest = page.getByRole("region", { name: "Destination", exact: true });
  await expect.element(dest.getByText("No listing is cached for this host.")).toBeVisible();
  await dest.getByRole("button", { name: "Connect to browse" }).click();
  await expect.element(dest.getByRole("grid")).toBeVisible();
  await page
    .getByRole("region", { name: "Source", exact: true })
    .getByRole("row")
    .filter({ hasText: "notes.txt" })
    .click();
  await page.getByRole("button", { name: "Copy selected to Destination" }).click();
  await expect
    .element(dest.getByRole("alert"))
    .toHaveTextContent("Permission denied by the destination");
});

it("keeps navigation and a newer editor when a folder change finishes", async () => {
  const client = fakeFiles();
  const pending = deferred<void>();
  vi.spyOn(client, "change").mockReturnValue(pending.promise);
  const page = await render(
    <SftpPage
      shell={{ unlockVaultThen: () => {} }}
      client={client}
      target="db"
      hosts={[]}
      links={new Map()}
      compact={false}
    />,
  );
  const pane = page.getByRole("region", { name: "Destination", exact: true });
  await pane.getByRole("button", { name: "Connect to browse" }).click();
  await pane.getByRole("button", { name: "New folder" }).click();
  await pane.getByLabelText("New folder name").fill("first");
  await pane.getByRole("button", { name: "Apply" }).click();
  await pane.getByRole("row").filter({ hasText: "deploy" }).dblClick();
  await expect.element(pane.getByRole("row").filter({ hasText: "run.sh" })).toBeVisible();
  await pane.getByRole("button", { name: "New folder" }).click();
  await pane.getByLabelText("New folder name").fill("second");
  pending.resolve();
  await expect.element(pane.getByLabelText("Destination path")).toHaveValue("/home/ops/deploy");
  await expect.element(pane.getByLabelText("New folder name")).toHaveValue("second");
});

it("keeps the destination on navigation during enqueue and ignores an empty picker", async () => {
  const client = fakeFiles();
  const pending = deferred<number>();
  const upload = vi.spyOn(client, "upload").mockReturnValue(pending.promise);
  const pick = vi.spyOn(client, "pick").mockResolvedValue([]);
  const page = await render(
    <SftpPage
      shell={{ unlockVaultThen: () => {} }}
      client={client}
      target="db"
      hosts={[]}
      links={new Map()}
      compact={false}
    />,
  );
  const dest = page.getByRole("region", { name: "Destination", exact: true });
  await dest.getByRole("button", { name: "Connect to browse" }).click();
  await dest.getByRole("button", { name: "Pick files" }).click();
  expect(pick).toHaveBeenCalledOnce();
  expect(upload).not.toHaveBeenCalled();
  await page
    .getByRole("region", { name: "Source", exact: true })
    .getByRole("row")
    .filter({ hasText: "notes.txt" })
    .click();
  await page.getByRole("button", { name: "Copy selected to Destination" }).click();
  expect(upload).toHaveBeenCalledOnce();
  await dest.getByRole("row").filter({ hasText: "deploy" }).dblClick();
  await expect.element(dest.getByRole("row").filter({ hasText: "run.sh" })).toBeVisible();
  pending.resolve(42);
  await expect.element(dest.getByLabelText("Destination path")).toHaveValue("/home/ops/deploy");
});
