// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test, type Page } from "@playwright/test";
import { frame } from "./pages/index.ts";

const pane = (page: Page, name: string) => page.getByRole("region", { name, exact: true });
const row = (page: Page, name: string, file: string) =>
  pane(page, name).getByRole("row").filter({ hasText: file });
test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await frame(page).addHost({ name: "db", address: "db.internal" });
  await frame(page).hostAction("db", "Files");
  const dest = pane(page, "Destination");
  await expect(dest.getByText("No listing is cached for this host.")).toBeVisible();
  await dest.getByRole("button", { name: "Connect to browse" }).click();
  await expect(row(page, "Destination", "app.log")).toBeVisible();
});
test("sorts with folders first and supports extended keyboard selection", async ({ page }) => {
  const dest = pane(page, "Destination");
  const rows = dest.locator("tr[data-row]");
  await dest.getByRole("button", { name: "Size", exact: true }).click();
  await dest.getByRole("button", { name: "Size", exact: true }).click();
  await expect(rows.first()).toContainText("deploy");
  await rows.first().click();
  await rows.nth(1).click({ modifiers: ["Shift"] });
  await expect(dest.locator("tr[aria-selected=true]")).toHaveCount(2);
  await rows.nth(1).click({ modifiers: ["Control"] });
  await expect(dest.locator("tr[aria-selected=true]")).toHaveCount(1);
  await rows.nth(1).press("Space");
  await expect(dest.locator("tr[aria-selected=true]")).toHaveCount(2);
});
test("copies a folder and files in one group", async ({ page }) => {
  const from = pane(page, "Source");
  const to = pane(page, "Destination");
  await row(page, "Source", "notes.txt").click();
  await row(page, "Source", "photos").click({ modifiers: ["Control"] });
  await page.getByRole("button", { name: "Copy selected to Destination" }).click();
  await expect(page.getByRole("list", { name: "Transfers" })).toContainText("cat.jpg");
  await expect(page.getByRole("list", { name: "Transfers" })).toContainText("notes.txt");
  await expect(page.getByRole("button", { name: "Cancel group" })).toBeVisible();
  await expect(to.getByRole("row").filter({ hasText: "photos" })).toBeVisible();
  await expect(from.getByLabel("Source path")).toHaveValue("/home/me");
});
test("an OS drop goes to the folder under the pointer", async ({ page }) => {
  await row(page, "Destination", "deploy").dblclick();
  const bounds = await pane(page, "Destination").boundingBox();
  expect(bounds).not.toBeNull();
  await page.evaluate(({ x, y }) => window.tauminusTestDrop?.(["/home/me/notes.txt"], x, y), {
    x: bounds!.x + 15,
    y: bounds!.y + 15,
  });
  await expect(row(page, "Destination", "notes.txt")).toBeVisible();
  await expect(pane(page, "Destination").getByLabel("Destination path")).toHaveValue(
    "/home/ops/deploy",
  );
});
test("changes explicit permissions and confirms deletion scope", async ({ page }) => {
  const dest = pane(page, "Destination");
  await row(page, "Destination", "app.log").click();
  await dest.getByText("Row actions").click();
  await dest.getByRole("button", { name: "Permissions", exact: true }).last().click();
  await dest.getByLabel("Octal permissions").fill("600");
  await dest.getByRole("button", { name: "Apply" }).click();
  await expect(row(page, "Destination", "app.log")).toContainText("rw-------");
  await dest.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(dest.getByText(/Delete the file .*app.log/)).toBeVisible();
  await dest.getByRole("button", { name: "Confirm delete" }).click();
  await expect(row(page, "Destination", "app.log")).toHaveCount(0);
});
