// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test, type Page } from "@playwright/test";
import { frame } from "./pages/index.ts";

const phone = { width: 390, height: 844 };
const nav = (page: Page) => page.getByRole("navigation", { name: "Workspace views" });
async function more(page: Page) {
  await page.setViewportSize(phone);
  await nav(page).getByRole("button", { name: "More" }).click();
  return page.getByRole("main", { name: "More" });
}

test("orders the two More groups and opens each destination from the keyboard", async ({
  page,
}) => {
  await page.goto("/", { waitUntil: "domcontentloaded" });
  const list = await more(page);
  const project = list.getByRole("region", { name: "Home on This computer" });
  const app = list.getByRole("region", { name: "App", exact: true });
  const projectLabels = ["Files", "Changes", "Ports", "Transfers", "Preview"];
  await expect(project.getByRole("button")).toHaveText(projectLabels);
  await expect(app.getByRole("button")).toHaveText([
    "Host tools",
    "Settings",
    "Session sharing",
    "Start",
  ]);
  await expect(app.getByRole("button", { name: "Session sharing" })).toBeDisabled();
  await expect(app.getByRole("button", { name: "Session sharing" })).toHaveAccessibleDescription(
    "Sharing needs a relay, which this build does not have",
  );
  await expect(
    list.getByText(
      "The phone resumes sessions that run on your computer or your hosts. It has no shell of its own.",
    ),
  ).toBeVisible();
  await project.getByRole("button", { name: "Files", exact: true }).focus();
  const nextCell = async (name: string) => {
    await page.keyboard.press("Tab");
    await expect(list.getByRole("button", { name, exact: true })).toBeFocused();
  };
  for (const name of [...projectLabels.slice(1), "Host tools", "Settings", "Start"]) {
    // oxlint-disable-next-line no-await-in-loop -- observe each successive Tab stop, skipping disabled sharing.
    await nextCell(name);
  }
  const visit = async (name: string) => {
    const cell = list.getByRole("button", { name, exact: true });
    await expect(cell).toHaveCSS("height", "50px");
    await cell.focus();
    await page.keyboard.press("Enter");
    await expect(page.getByRole("heading", { name, exact: true }).first()).toBeVisible();
    if (name === "Ports")
      await expect(page.getByRole("button", { name: "Scan ports" })).toBeVisible();
    if (name === "Preview")
      await expect(page.getByRole("region", { name: "Web preview for Home" })).toBeVisible();
    await page.getByRole("button", { name: "Back to More", exact: true }).click();
    await expect(list).toBeVisible();
  };
  for (const name of [...projectLabels, "Host tools", "Settings", "Start"]) {
    // oxlint-disable-next-line no-await-in-loop -- every visit returns through the same navigation.
    await visit(name);
  }
});

test("opens an editor from Files and a Terminal diff from Changes", async ({ page }) => {
  await page.addInitScript(() => {
    window.tauminusSeed = {
      groups: [],
      hosts: [],
      projects: [{ host: null, path: "/demo", name: "Phone demo" }],
      files: [],
    };
  });
  await page.goto("/", { waitUntil: "domcontentloaded" });
  const ui = frame(page);
  await ui.ready();
  await ui.project("Phone demo").click();
  const list = await more(page);
  await expect(list.getByRole("heading", { name: "Phone demo on This computer" })).toBeVisible();
  await list.getByRole("button", { name: "Files", exact: true }).click();
  const inspector = page.getByRole("region", { name: "Project Inspector" });
  await inspector.getByRole("button", { name: "Project folder actions" }).click();
  await page.getByRole("menuitem", { name: "New file", exact: true }).click();
  const field = inspector.getByRole("textbox", { name: "New file", exact: true });
  await field.fill("phone-note.txt");
  await field.press("Enter");
  const file = inspector.locator('[data-file-path="phone-note.txt"]');
  await file.press("Enter");
  await expect(page.getByRole("heading", { name: "phone-note.txt", exact: true })).toBeVisible();
  await expect(page.getByRole("region", { name: "Editor: phone-note.txt" })).toBeVisible();
  const doc = page.getByRole("region", { name: "Editor: phone-note.txt" });
  await doc.locator(".cm-content").fill("unsaved phone edit");
  const backToFiles = page.getByRole("button", { name: "Back to Files", exact: true });
  await backToFiles.click();
  await page.getByRole("dialog").getByRole("button", { name: "Keep editing" }).click();
  await expect(doc.locator(".cm-content")).toContainText("unsaved phone edit");
  await backToFiles.click();
  await page.getByRole("dialog").getByRole("button", { name: "Discard", exact: true }).click();
  await expect(file).toBeVisible();
  await page.getByRole("button", { name: "Back to More", exact: true }).click();
  await list.getByRole("button", { name: "Changes", exact: true }).click();
  await page
    .getByRole("region", { name: "Git changes" })
    .getByTitle("README.md", { exact: true })
    .click();
  await expect(nav(page).getByRole("button", { name: "Terminal" })).toHaveAttribute(
    "aria-current",
    "page",
  );
  await expect(page.getByRole("region", { name: "Diff for README.md" })).toBeVisible();
});

test("shows a desktop transfer and opens its destination or a new transfer", async ({ page }) => {
  await page.goto("/", { waitUntil: "domcontentloaded" });
  const ui = frame(page);
  await ui.addHost({ name: "db", address: "db.internal" });
  await ui.hostAction("db", "Files");
  const tools = page.getByRole("dialog", { name: "Host tools" });
  const source = tools.getByRole("region", { name: "Source", exact: true });
  const destination = tools.getByRole("region", { name: "Destination", exact: true });
  await destination.getByRole("button", { name: "Connect to browse" }).click();
  await expect(destination.getByText("app.log", { exact: true })).toBeVisible();
  await source.getByRole("row").filter({ hasText: "notes.txt" }).click();
  await tools.getByRole("button", { name: "Copy selected to Destination" }).click();
  await tools.getByRole("button", { name: /^Transfers /u }).click();
  const row = tools
    .getByRole("list", { name: "Transfers" })
    .getByRole("listitem")
    .filter({ hasText: "notes.txt" });
  await expect(row.getByRole("button", { name: "Reveal notes.txt in destination" })).toBeVisible();
  const route = await row.locator(".transfer-route").innerText();
  await tools.getByRole("button", { name: "Close", exact: true }).click();
  const list = await more(page);
  await list.getByRole("button", { name: "Transfers", exact: true }).click();
  const phoneRow = page
    .getByRole("list", { name: "Transfers" })
    .getByRole("listitem")
    .filter({ hasText: "notes.txt" });
  await expect(phoneRow).toContainText(route);
  await phoneRow.getByRole("button", { name: "Reveal notes.txt in destination" }).click();
  const dest = page.getByRole("region", { name: "Destination", exact: true });
  const connect = dest.getByRole("button", { name: "Connect to browse" });
  if (await connect.isVisible()) await connect.click();
  await expect(dest.getByRole("row").filter({ hasText: "notes.txt" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await page.getByRole("button", { name: "Back to transfers", exact: true }).click();
  await page.getByRole("button", { name: "New transfer", exact: true }).click();
  await expect(page.getByRole("region", { name: "Source", exact: true })).toBeVisible();
});
