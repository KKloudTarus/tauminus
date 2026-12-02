// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page } from "@playwright/test";

/** The dialogs that open over the window, and the prompts of a first connection. */
export class DialogsPage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  /** The open dialog called `name`. */
  dialog(name: string | RegExp): Locator {
    return this.page.getByRole("dialog", { name });
  }

  /** The host key prompt's fingerprint. */
  get fingerprint(): Locator {
    return this.page.getByTestId("host-key-fingerprint");
  }

  /** The prompt's button that trusts the key for this connection only. */
  get trustOnce(): Locator {
    return this.page.getByRole("button", { name: "Trust once" });
  }

  /** The password prompt of `user` at `host`. */
  password(user: string, host: string): Locator {
    return this.dialog(`Password for ${user}@${host}`);
  }

  /**
   * Answers the prompts of a first connection to a fake host: trusts its key
   * once, then types its password and presses Enter.
   */
  async signIn(user: string, host: string, password = "secret"): Promise<void> {
    await this.trustOnce.first().click();
    const field = this.password(user, host).getByLabel("Password", { exact: true });
    await field.fill(password);
    await field.press("Enter");
  }
}
