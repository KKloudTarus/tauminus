// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// `test` for the e2e specs: it adds `app`, the window as a set of page
// objects, started from a named scenario (see `scenarios.ts`). The README of
// this folder has an example.

import { test as base, expect } from "@playwright/test";

import { App } from "./pages/app.ts";
import { SCENARIOS, type ScenarioName, seed } from "./scenarios.ts";

interface Fixtures {
  /** The scenario the app starts in. Default: `first-launch`. */
  scenario: ScenarioName;
  app: App;
}

export const test = base.extend<Fixtures>({
  scenario: ["first-launch", { option: true }],
  app: async ({ page, scenario }, provide) => {
    const definition = SCENARIOS[scenario];
    await seed(page, definition);
    await provide(new App(page, definition.prepare));
  },
});

export { expect };
