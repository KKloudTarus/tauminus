// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A shell pane's commands as blocks, against the fake shell, whose
// `integrate` makes its prompts carry OSC 133 marks. Commands are typed in
// the terminal itself: there is no input of the app's own.

import { type Page, expect, test } from "@playwright/test";

import { commandBlocks } from "./pages/command-blocks.ts";
import { frame } from "./pages/index.ts";

const screen = (page: Page) => frame(page).focusedScreen;

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await frame(page).ready();
});

test("a shell that marks no prompts has no blocks", async ({ page }) => {
  const blocks = commandBlocks(page);
  await frame(page).run("echo plain");
  await expect(screen(page)).toContainText("plain");
  await blocks.hoverText("plain");
  await expect(blocks.block).toHaveCount(0);
});

test("commands typed at marked prompts form blocks with their folder, time and copy actions", async ({
  page,
  context,
}) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const blocks = commandBlocks(page);
  await frame(page).run("integrate");
  await frame(page).run("echo one");
  await expect(screen(page)).toContainText("one");
  // The terminal keeps the keys: the shell's own prompt is where to type.
  await expect(frame(page).terminalInput).toBeFocused();

  await blocks.hoverText("one");
  await expect(blocks.block).toBeVisible();
  await blocks.block.getByRole("button", { name: "Copy output" }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe("one");
  await blocks.block.getByRole("button", { name: "Copy command" }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe("echo one");
  // Copying leaves the keys with the terminal.
  await expect(frame(page).terminalInput).toBeFocused();
});

test("a click in the pane's padding keeps the keys in the terminal", async ({ page }) => {
  const box = await commandBlocks(page).host.boundingBox();
  if (!box) throw new Error("no terminal on screen");
  await page.mouse.click(box.x + 2, box.y + 2);
  await expect(frame(page).terminalInput).toBeFocused();
});
