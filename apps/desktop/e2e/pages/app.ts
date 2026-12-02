// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Page } from "@playwright/test";

import { DialogsPage } from "./dialogs.ts";
import { FramePage } from "./frame.ts";
import { HostsPage } from "./hosts.ts";
import { PalettePage } from "./palette.ts";
import { TerminalPage } from "./terminal.ts";

/**
 * The window as a user sees it, in one object. A spec reaches the app through
 * these pages, so a change to the markup of a screen changes one file here.
 */
export class App {
  readonly page: Page;
  readonly frame: FramePage;
  readonly terminal: TerminalPage;
  readonly palette: PalettePage;
  readonly dialogs: DialogsPage;
  readonly hosts: HostsPage;
  readonly #prepare: ((app: App) => Promise<void>) | undefined;

  /** `prepare` is the scenario's steps through the UI, run each time the app opens. */
  constructor(page: Page, prepare?: (app: App) => Promise<void>) {
    this.page = page;
    this.frame = new FramePage(page);
    this.terminal = new TerminalPage(page);
    this.palette = new PalettePage(page);
    this.dialogs = new DialogsPage(page);
    this.hosts = new HostsPage(page, this.frame);
    this.#prepare = prepare;
  }

  /** Loads the app, waits for the first terminal's prompt, then runs the scenario's steps. */
  async open(): Promise<void> {
    await this.page.goto("/");
    await this.terminal.expectPrompt();
    await this.#prepare?.(this);
  }
}
