// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect } from "@playwright/test";

/** The viewport widths of the frame's three modes (`src/app/frame.ts`). */
export const VIEWPORTS = {
  /** Sidebar and Inspector docked beside the work area. */
  wide: { width: 1200, height: 760 },
  /** Sidebar docked, Inspector a sheet. */
  medium: { width: 820, height: 1180 },
  /** Sidebar and Inspector sheets. */
  narrow: { width: 390, height: 844 },
} as const;

/**
 * The window frame: the hosts sidebar and the buttons of the header. When the
 * frame changes its markup, this is the one file whose selectors change.
 */
export class FramePage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  /** The frame's root element. `data-frame-mode` names the layout: `wide`, `medium` or `narrow`. */
  get root(): Locator {
    return this.page.locator("[data-frame-mode]");
  }

  /** The hosts sidebar: docked in a wide or medium window, a sheet in a narrow one. */
  get sidebar(): Locator {
    return this.page.getByRole("complementary", { name: "Hosts" });
  }

  /** The header button that shows or hides the sidebar. */
  get sidebarToggle(): Locator {
    return this.page.getByRole("button", { name: /^(Show|Hide) sidebar$/u });
  }

  /** The sheet a narrow window shows the sidebar in. */
  get sidebarSheet(): Locator {
    return this.page.getByRole("dialog", { name: "Sidebar" });
  }

  /** The header button that opens the palette. */
  get searchButton(): Locator {
    return this.page.getByRole("button", { name: "Search commands" });
  }

  /** Puts the sidebar in view: opens the sheet of a narrow window, or the dock. */
  async showSidebar(): Promise<void> {
    if (await this.sidebar.isVisible()) return;
    await this.sidebarToggle.click();
    await expect(this.sidebar).toBeVisible();
  }

  /** Resizes the window to one of the frame's modes. */
  async resize(mode: keyof typeof VIEWPORTS): Promise<void> {
    await this.page.setViewportSize(VIEWPORTS[mode]);
  }

  /** Fails when the page scrolls sideways. */
  async expectNoSideScroll(): Promise<void> {
    const overflow = await this.page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);
  }
}
