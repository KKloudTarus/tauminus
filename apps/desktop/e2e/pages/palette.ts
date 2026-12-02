// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect } from "@playwright/test";

/** The command palette. */
export class PalettePage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  /** The field where a command is typed. */
  get input(): Locator {
    return this.page.getByPlaceholder("Type a command");
  }

  /**
   * Opens the palette with its shortcut. Retried, because a shortcut sent as
   * a dialog closes can be lost under load.
   */
  async open(): Promise<void> {
    await expect(async () => {
      if (!(await this.input.isVisible())) await this.page.keyboard.press("Control+Shift+P");
      await expect(this.input).toBeVisible({ timeout: 1000 });
    }).toPass();
  }

  /** Runs the first command that matches `text`. */
  async run(text: string): Promise<void> {
    await this.open();
    await this.input.fill(text);
    await this.input.press("Enter");
  }
}
