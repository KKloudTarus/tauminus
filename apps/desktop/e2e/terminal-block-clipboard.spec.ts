// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Page, expect, test } from "@playwright/test";

import { commandBlocks } from "./pages/command-blocks.ts";
import { frame, palette } from "./pages/index.ts";

type Entry = "palette" | "toolbar";
type Part = "command" | "output";
type Write = (text: string) => Promise<void>;
declare global {
  interface Window {
    writeBlockFixture?: Write;
    blockFixtureWrites: Promise<void>[];
  }
}

/** Start the real workspace with a private clipboard, before it creates the terminal. */
async function openBlock(page: Page, write?: Write, command = "echo block-fixture") {
  if (write) await page.exposeFunction("writeBlockFixture", write);
  await page.addInitScript(() => {
    const { writeBlockFixture } = window;
    window.blockFixtureWrites = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: writeBlockFixture && {
        writeText(text: string) {
          const pendingWrite = writeBlockFixture(text);
          window.blockFixtureWrites.push(pendingWrite);
          return pendingWrite;
        },
      },
    });
  });
  await page.goto("/");
  await frame(page).ready();
  // Only the workspace's captured clipboard can complete a write.
  await page.evaluate(() => {
    Object.defineProperty(navigator, "clipboard", { value: undefined });
  });
  await frame(page).run("integrate");
  await frame(page).run(command);
  await commandBlocks(page).hoverText(command);
  await expect(commandBlocks(page).block).toBeVisible();
}

function button(page: Page, part: Part) {
  return commandBlocks(page).block.getByRole("button", { name: `Copy ${part}`, exact: true });
}

async function copy(page: Page, entry: Entry, part: Part) {
  if (entry === "toolbar") await button(page, part).click();
  else await palette(page).run(part === "command" ? "Copy command" : "Copy command output");
}

for (const entry of ["palette", "toolbar"] as const) {
  for (const part of ["command", "output"] as const) {
    test(`${entry} reports the clipboard write result for a block's ${part}`, async ({ page }) => {
      let contents = "earlier fixture text";
      const pending: ((ok: boolean) => void)[] = [];
      await openBlock(page, async (text) => {
        const ok = await new Promise<boolean>((resolve) => {
          pending.push(resolve);
        });
        if (!ok) throw new Error("Fixture write rejected");
        contents = text;
      });

      const success = page.getByText(`Copied ${part}`, { exact: true });
      const icon = await button(page, part).innerHTML();
      await copy(page, entry, part);
      await expect.poll(() => pending.length).toBe(1);
      expect(await success.count()).toBe(0);
      if (entry === "toolbar") expect(await button(page, part).innerHTML()).toBe(icon);
      expect(contents).toBe("earlier fixture text");

      pending.shift()!(false);
      await expect(
        page.getByText("Could not copy to the clipboard", { exact: true }),
      ).toBeAttached();
      await expect(success).toHaveCount(0);
      if (entry === "toolbar") expect(await button(page, part).innerHTML()).toBe(icon);
      expect(contents).toBe("earlier fixture text");

      await copy(page, entry, part);
      await expect.poll(() => pending.length).toBe(1);
      expect(await success.count()).toBe(0);
      pending.shift()!(true);
      await expect(success).toBeAttached();
      if (entry === "toolbar") expect(await button(page, part).innerHTML()).not.toBe(icon);
      expect(contents).toBe(part === "command" ? "echo block-fixture" : "block-fixture");

      // Starting another copy clears the previous success. Its late rejection must
      // not replace a newer copy's success, even when it was a different action.
      await copy(page, entry, part);
      await expect.poll(() => pending.length).toBe(1);
      expect(await success.count()).toBe(0);
      if (entry === "toolbar") expect(await button(page, part).innerHTML()).toBe(icon);
      const older = pending.shift()!;
      const newer = part === "command" ? "output" : "command";
      await copy(page, entry, newer);
      await expect.poll(() => pending.length).toBe(1);
      pending.shift()!(true);
      const latest = page.getByText(`Copied ${newer}`, { exact: true });
      await expect(latest).toBeAttached();
      older(false);
      await page.evaluate(async () => {
        await Promise.allSettled(window.blockFixtureWrites);
      });
      await expect(latest).toBeAttached();
      await expect(page.getByText("Could not copy to the clipboard", { exact: true })).toHaveCount(
        0,
      );
      expect(contents).toBe(newer === "command" ? "echo block-fixture" : "block-fixture");
    });
  }

  test(`${entry} reports an unavailable clipboard`, async ({ page }) => {
    await openBlock(page);
    await copy(page, entry, "command");
    await expect(page.getByText("Could not copy to the clipboard", { exact: true })).toBeAttached();
    await expect(page.getByText("Copied command", { exact: true })).toHaveCount(0);
  });

  test(`${entry} explains a blank output before asking for the clipboard`, async ({ page }) => {
    await openBlock(page, undefined, "echo");
    await copy(page, entry, "output");
    await expect(page.getByText("Nothing to copy: it is blank", { exact: true })).toBeAttached();
  });
}
