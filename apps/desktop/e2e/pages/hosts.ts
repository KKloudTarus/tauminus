// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect } from "@playwright/test";

import type { FramePage } from "./frame.ts";

/** What the host editor takes. Only `name` and `address` are required. */
export interface HostFields {
  name: string;
  address: string;
  user?: string;
  group?: string;
  tags?: string;
}

/** `text` as a pattern that matches it literally. */
function literal(text: string): string {
  return text.replaceAll(/[.*+?^${}()|[\]\\]/gu, String.raw`\$&`);
}

/** The saved hosts in the sidebar and the editor that adds one. */
export class HostsPage {
  readonly page: Page;
  readonly #frame: FramePage;

  constructor(page: Page, frame: FramePage) {
    this.page = page;
    this.#frame = frame;
  }

  get #sidebar(): Locator {
    return this.#frame.sidebar;
  }

  /** The sidebar's button for the host whose row starts with `label`. */
  host(label: string | RegExp): Locator {
    const name = typeof label === "string" ? new RegExp(`^${literal(label)}`, "u") : label;
    return this.#sidebar.getByRole("button", { name });
  }

  /** A group's header button, which folds and unfolds its hosts. */
  group(name: string): Locator {
    return this.#sidebar.getByRole("button", { name, exact: true });
  }

  /** Folds the groups called `names`, leaving the ones already folded. */
  async collapse(names: readonly string[]): Promise<void> {
    for (const name of names) {
      const header = this.group(name);
      // oxlint-disable-next-line no-await-in-loop -- each fold re-renders the list
      if ((await header.getAttribute("aria-expanded")) === "true") await header.click();
      // oxlint-disable-next-line no-await-in-loop -- each fold re-renders the list
      await expect(header).toHaveAttribute("aria-expanded", "false");
    }
  }

  /** The sidebar's button that opens the host editor. */
  get newHostButton(): Locator {
    return this.#sidebar.getByRole("button", { name: "New host" });
  }

  /** The host editor, while it is open. */
  get editor(): Locator {
    return this.page.getByRole("dialog", { name: "New host" });
  }

  /** The sidebar's status line, such as the result of an import. */
  get status(): Locator {
    return this.#sidebar.getByRole("status");
  }

  /** Imports the three hosts of the fake `~/.ssh/config`. */
  async importConfig(): Promise<void> {
    await this.#sidebar.getByRole("button", { name: "Import 3 hosts from ~/.ssh/config" }).click();
    await expect(this.status).toHaveText(/Imported 3 hosts/);
  }

  /** Saves a host through the editor. */
  async create(fields: HostFields): Promise<void> {
    await this.newHostButton.click();
    const editor = this.editor;
    await editor.getByLabel("Name").fill(fields.name);
    await editor.getByLabel("Address").fill(fields.address);
    if (fields.user) await editor.getByLabel("User (blank inherits)").fill(fields.user);
    if (fields.group) {
      await editor.getByRole("combobox", { name: "Group" }).selectOption({ label: fields.group });
    }
    if (fields.tags) await editor.getByLabel("Tags (comma-separated)").fill(fields.tags);
    await editor.getByRole("button", { name: "Save" }).click();
    await expect(editor).toHaveCount(0);
  }
}
