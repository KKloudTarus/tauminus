// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Named starting states of the app. A scenario seeds what the in-memory
// fakes in `src/ipc` start with, then may walk the UI to a state the seed
// cannot express. The README of this folder lists them.

import { type Page, expect } from "@playwright/test";

import type { App } from "./pages/app.ts";

/** Where a scenario leaves what the fakes start with. `E2E_SEED_KEY` in `src/ipc/fake-hosts.ts`. */
const SEED_KEY = "tauminus.e2e.seed";
/** Set once a browser context holds its seed, so a reload keeps what the app saved since. */
const SEEDED_KEY = "tauminus.e2e.seeded";

export interface SeedHost {
  label: string;
  address: string;
  user?: string;
  group?: string;
  tags?: string[];
}

export interface Scenario {
  description: string;
  /** The `tauminus.*` keys the app reads at start. */
  storage?: Readonly<Record<string, string>>;
  /** The saved hosts the fake backend starts with. */
  hosts?: { groups: { name: string; parent?: string }[]; hosts: SeedHost[] };
  /** Steps through the UI that follow the first prompt and that a seed cannot express. */
  prepare?: (app: App) => Promise<void>;
  /** What the app shows once it has opened and prepared. */
  verify: (app: App) => Promise<void>;
}

// The ten hosts of the UI reference's prototype (src/tau/data.ts), This
// computer first. The app lists This computer itself, so the seed holds the
// other nine. Production groups carry the `prod` tag, which turns the guard on.
const GROUPS = ["Development", "Production", "Edge", "Home lab"] as const;
const HOSTS: SeedHost[] = [
  { label: "dev-box", address: "10.24.0.8", user: "vinh", group: "Development" },
  { label: "gpu-lab", address: "gpu.internal", user: "vinh", group: "Development" },
  { label: "ci-runner-02", address: "10.24.3.12", user: "ci", group: "Development" },
  { label: "build-mac", address: "build-mac.local", user: "ci", group: "Development" },
  {
    label: "prod-web",
    address: "prod-web-1.internal",
    user: "deploy",
    group: "Production",
    tags: ["prod"],
  },
  {
    label: "db-replica",
    address: "db-replica-1.internal",
    user: "postgres",
    group: "Production",
    tags: ["prod"],
  },
  { label: "staging", address: "staging.internal", user: "deploy", group: "Production" },
  { label: "edge-ams-1", address: "edge-ams-1.cdn.example.net", user: "ops", group: "Edge" },
  { label: "pi-lab", address: "192.168.1.42", user: "pi", group: "Home lab" },
];
const TEN_HOSTS = { groups: GROUPS.map((name) => ({ name })), hosts: HOSTS };

async function expectEveryHost(app: App): Promise<void> {
  for (const host of HOSTS) {
    // oxlint-disable-next-line no-await-in-loop -- one assertion per host, in order
    await expect(app.hosts.host(host.label)).toBeVisible();
  }
}

export const SCENARIO_NAMES = [
  "first-launch",
  "this-computer-only",
  "ten-hosts",
  "tree-collapsed",
  "many-panes",
] as const;

export type ScenarioName = (typeof SCENARIO_NAMES)[number];

/** Every scenario, by name. */
export const SCENARIOS: Readonly<Record<ScenarioName, Scenario>> = {
  "first-launch": {
    description: "Nothing stored and no saved hosts: what a new user sees.",
    verify: async (app) => {
      await expect(app.frame.sidebar).toContainText("No saved hosts yet.");
      await expect(app.terminal.tabs).toHaveCount(1);
      await expect(app.terminal.panes).toHaveCount(1);
    },
  },
  "this-computer-only": {
    description: "A returning user with the dark theme and no saved hosts: only This computer.",
    storage: { "tauminus.theme": "dark" },
    verify: async (app) => {
      await expect(app.frame.sidebar).toContainText("No saved hosts yet.");
      await expect(app.page.locator("html")).toHaveClass(/\bdark\b/u);
    },
  },
  "ten-hosts": {
    description: "The prototype's hosts in four groups, two of them tagged prod.",
    hosts: TEN_HOSTS,
    verify: async (app) => {
      await expectEveryHost(app);
      for (const group of GROUPS) {
        // oxlint-disable-next-line no-await-in-loop -- one assertion per group, in order
        await expect(app.hosts.group(group)).toHaveAttribute("aria-expanded", "true");
      }
    },
  },
  "tree-collapsed": {
    description: "The ten hosts with every group folded.",
    hosts: TEN_HOSTS,
    prepare: async (app) => {
      // A narrow window keeps the sidebar in a sheet that is shut at start.
      await app.frame.showSidebar();
      await app.hosts.collapse(GROUPS);
    },
    verify: async (app) => {
      for (const host of HOSTS) {
        // oxlint-disable-next-line no-await-in-loop -- one assertion per host, in order
        await expect(app.hosts.host(host.label)).toHaveCount(0);
      }
      await expect(app.hosts.group("Production")).toBeVisible();
    },
  },
  "many-panes": {
    description: "One tab split into four panes.",
    prepare: async (app) => {
      for (let panes = 2; panes <= 4; panes += 1) {
        // oxlint-disable-next-line no-await-in-loop -- a split needs the one before it
        await app.terminal.split();
        // oxlint-disable-next-line no-await-in-loop -- a split needs the one before it
        await expect(app.terminal.panes).toHaveCount(panes);
      }
    },
    verify: async (app) => {
      await expect(app.terminal.tabs).toHaveCount(1);
      await expect(app.terminal.panes).toHaveCount(4);
    },
  },
};

/**
 * Leaves the scenario's seed in the page's storage before the app starts.
 * It runs once per browser context, so a reload keeps what the app saved
 * since. O(n) in the seed's size.
 */
export async function seed(page: Page, scenario: Scenario): Promise<void> {
  await page.addInitScript(
    ({ storage, hosts, seedKey, seededKey }) => {
      if (localStorage.getItem(seededKey) !== null) return;
      localStorage.setItem(seededKey, "1");
      for (const [key, value] of Object.entries(storage)) localStorage.setItem(key, value);
      if (hosts) localStorage.setItem(seedKey, JSON.stringify({ hosts }));
    },
    {
      storage: scenario.storage ?? {},
      hosts: scenario.hosts,
      seedKey: SEED_KEY,
      seededKey: SEEDED_KEY,
    },
  );
}
