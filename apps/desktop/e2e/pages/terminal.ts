// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect } from "@playwright/test";

/**
 * The work area: tabs, panes and what a pane shows. Tests read a screen
 * through `screenOf` or `focusedScreen`, never through the xterm classes.
 */
export class TerminalPage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  /** The tabs of the work area. The old tab bar for now; M2-09 replaces it. */
  get tabs(): Locator {
    return this.page.getByRole("tab");
  }

  /** The tab that is in front. */
  get selectedTab(): Locator {
    return this.page.locator('[role="tab"][aria-selected="true"]');
  }

  /** Every pane of the tab in front. */
  get panes(): Locator {
    return this.page.locator("section[data-pane-id]");
  }

  get focusedPane(): Locator {
    return this.page.locator('section[data-pane-id][data-focused="true"]');
  }

  /** What the pane at `index` shows, as text. */
  screenOf(index: number): Locator {
    return this.panes.nth(index).locator(".xterm-rows");
  }

  /** What the focused pane shows, as text. */
  get focusedScreen(): Locator {
    return this.focusedPane.locator(".xterm-rows");
  }

  /** The text field that takes the keys of the focused pane. */
  get input(): Locator {
    return this.page.getByRole("textbox", { name: "Terminal input" });
  }

  /** The background colour of the focused pane, as the terminal's theme paints it. */
  async background(): Promise<string> {
    return this.page.evaluate(() => {
      // xterm.js 6 paints its theme background on this element.
      const viewport = document.querySelector(
        'section[data-focused="true"] .xterm-scrollable-element',
      );
      return viewport ? getComputedStyle(viewport).backgroundColor : "";
    });
  }

  /** Waits until the focused pane shows its first prompt. */
  async expectPrompt(): Promise<void> {
    await expect(this.focusedScreen).toContainText("$");
  }

  /** Types `text` into the focused pane, without Enter. */
  async type(text: string): Promise<void> {
    await this.page.keyboard.type(text);
  }

  /** Types `line` into the focused pane and presses Enter. */
  async run(line: string): Promise<void> {
    await this.page.keyboard.type(line);
    await this.page.keyboard.press("Enter");
  }

  /** Opens a new tab with its shortcut. */
  async newTab(): Promise<void> {
    await this.page.keyboard.press("Control+Shift+T");
  }

  /** Splits the focused pane to the right with its shortcut. */
  async split(): Promise<void> {
    await this.page.keyboard.press("Control+Shift+D");
  }
}
