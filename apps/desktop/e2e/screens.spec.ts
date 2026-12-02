// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Screenshots of the main screens, in four variants each: desktop and phone,
// dark and light. Opt-in: TAUMINUS_SCREENS=<dir> pnpm e2e screens.spec.ts
// writes `<screen>-<size>-<theme>.png` there. They are for review beside the
// UI reference's prototype, not pixel assertions.

import { mkdirSync, statSync } from "node:fs";
import { join } from "node:path";

import { expect, test } from "./fixtures.ts";
import type { App } from "./pages/app.ts";
import type { ScenarioName } from "./scenarios.ts";

const OUT = process.env["TAUMINUS_SCREENS"];
test.skip(!OUT, "set TAUMINUS_SCREENS=<dir> to capture screenshots");

const SIZES = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
] as const;
const THEMES = ["dark", "light"] as const;

interface Screen {
  /** The first part of the file name. */
  id: string;
  /** The state the app starts in. */
  scenario: ScenarioName;
  /** Walks from that state to the screen. */
  reach: (app: App) => Promise<void>;
}

/** Connects to the fake host `prompt.test` from the imported ~/.ssh/config. */
async function signedIn(app: App): Promise<void> {
  await app.frame.showSidebar();
  await app.hosts.importConfig();
  await app.hosts.host(/^prompt alice@prompt\.test/).click();
  await app.dialogs.signIn("alice", "prompt.test");
  await expect(app.terminal.focusedScreen).toContainText("Welcome to prompt.test");
}

const SCREENS: readonly Screen[] = [
  { id: "first-launch", scenario: "first-launch", reach: async () => {} },
  {
    id: "completion",
    scenario: "first-launch",
    reach: async (app) => {
      await app.terminal.run("integrate");
      await app.terminal.type("git checkou");
      await expect(app.terminal.focusedScreen).toContainText("$ git checkou");
      await app.page.keyboard.press("Control+Shift+Space");
      await expect(app.page.getByTestId("completion")).toBeVisible();
    },
  },
  { id: "hosts", scenario: "ten-hosts", reach: (app) => app.frame.showSidebar() },
  { id: "hosts-collapsed", scenario: "tree-collapsed", reach: (app) => app.frame.showSidebar() },
  { id: "many-panes", scenario: "many-panes", reach: async () => {} },
  {
    id: "host-editor",
    scenario: "ten-hosts",
    reach: async (app) => {
      await app.frame.showSidebar();
      await app.hosts.newHostButton.click();
      await expect(app.hosts.editor).toBeVisible();
    },
  },
  {
    id: "palette",
    scenario: "first-launch",
    reach: (app) => app.palette.open(),
  },
  {
    id: "host-key",
    scenario: "first-launch",
    reach: async (app) => {
      await app.frame.showSidebar();
      await app.hosts.importConfig();
      await app.hosts.host(/^prompt alice@prompt\.test/).click();
      await expect(app.dialogs.fingerprint).toBeVisible();
    },
  },
  { id: "connected", scenario: "first-launch", reach: signedIn },
  {
    id: "split",
    scenario: "first-launch",
    reach: async (app) => {
      await signedIn(app);
      await app.palette.run("split pane right");
      await expect(app.terminal.panes).toHaveCount(2);
    },
  },
  {
    id: "vault",
    scenario: "first-launch",
    reach: (app) => app.palette.run("open the vault"),
  },
  {
    id: "snippets",
    scenario: "first-launch",
    reach: (app) => app.palette.run("snippets"),
  },
  {
    id: "recordings",
    scenario: "first-launch",
    reach: (app) => app.palette.run("recordings: play back"),
  },
  {
    id: "highlights",
    scenario: "first-launch",
    reach: async (app) => {
      await app.palette.run("Highlight sets and triggers");
      await app.page.getByRole("button", { name: "New set" }).click();
    },
  },
  {
    id: "connect",
    scenario: "first-launch",
    reach: (app) => app.palette.run("connect to ssh host"),
  },
];

for (const screen of SCREENS) {
  test.describe(screen.id, () => {
    test.use({ scenario: screen.scenario });

    for (const size of SIZES) {
      for (const theme of THEMES) {
        test(`${size.name} ${theme}`, async ({ app, page }) => {
          test.setTimeout(60_000);
          await page.setViewportSize({ width: size.width, height: size.height });
          await page.addInitScript((t) => localStorage.setItem("tauminus.theme", t), theme);
          await app.open();
          await screen.reach(app);
          // Let transitions settle so the image shows the resting state.
          await page.waitForTimeout(250);
          mkdirSync(OUT ?? ".", { recursive: true });
          const path = join(OUT ?? ".", `${screen.id}-${size.name}-${theme}.png`);
          await page.screenshot({ path });
          expect(statSync(path).size).toBeGreaterThan(0);
        });
      }
    }
  });
}
