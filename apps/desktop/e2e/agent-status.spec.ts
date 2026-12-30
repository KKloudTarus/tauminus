// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// One status table and one count for every agent (spec 9.2), on the e2e
// build's fake agents: started from the app and found in a terminal.
// TAUMINUS_SCREENS=<dir> also writes PNGs of every status in light and dark.

import { type Locator, type Page, expect, test } from "@playwright/test";

import type { AgentRowView } from "../src/ipc/agents.ts";
import type { FakeAgents } from "../src/ipc/fake-agents.ts";
import type { ObservedAgentView } from "../src/ipc/observed-agents.ts";
import { LOCAL_ONLY } from "./fixtures/index.ts";
import { frame } from "./pages/index.ts";

const OUT = process.env["TAUMINUS_SCREENS"];
const FAKE = "/src/ipc/fake-agents.ts";

/** Adds a managed agent with no pane, then what it reports. */
async function restore(page: Page, id: string, patch: Partial<AgentRowView>): Promise<void> {
  await page.evaluate(
    async ({ path, runtimeId, update }) => {
      const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
      const key = { hostId: null, instance: "e2e", runtimeId };
      fakeAgents.restore(key, "claude-code");
      fakeAgents.report(key, update);
    },
    { path: FAKE, runtimeId: id, update: patch },
  );
}

async function report(page: Page, id: string, patch: Partial<AgentRowView>): Promise<void> {
  await page.evaluate(
    async ({ path, runtimeId, update }) => {
      const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
      const row = fakeAgents.rows().find((each) => each.key.runtimeId === runtimeId);
      if (!row) throw new Error(`no agent ${runtimeId}`);
      fakeAgents.report(row.key, update);
    },
    { path: FAKE, runtimeId: id, update: patch },
  );
}

/** Puts a run found in the terminal of `tab`'s first pane. */
async function found(page: Page, tab: number, patch: Partial<ObservedAgentView>): Promise<void> {
  await expect
    .poll(() => page.evaluate((at) => window.tauminusObserved?.paneSessions()[at]?.[0], tab))
    .toBeTruthy();
  await page.evaluate(
    ({ at, row }) => {
      const sessionId = window.tauminusObserved!.paneSessions().at(at)?.at(0);
      if (!sessionId) throw new Error("the pane has no session");
      window.tauminusObserved!.source.put({
        observationId: `o${at + 1}`,
        sessionId,
        generation: 1,
        startOrder: "0000000000000000000l0000000000000001",
        cliId: "codex",
        activity: "unknown",
        inputKind: null,
        result: null,
        resultSerial: "0",
        unseen: false,
        source: null,
        rule: null,
        stale: false,
        revision: 1,
        ...row,
      });
    },
    { at: tab, row: patch },
  );
}

async function boot(page: Page, colorScheme: "light" | "dark" = "light") {
  await page.emulateMedia({ colorScheme });
  await page.addInitScript(
    ({ theme, seed }) => {
      localStorage.setItem("tauminus.theme", theme);
      window.tauminusSeed = seed;
    },
    { theme: colorScheme, seed: LOCAL_ONLY },
  );
  await page.goto("/");
  const ui = frame(page);
  await ui.ready();
  return ui;
}

const agents = (page: Page) => page.getByRole("region", { name: "Agents", exact: true });
const codexRow = (list: Locator) => list.getByRole("button", { name: /Codex.*Working/u });

async function startCodex(page: Page) {
  await page.addInitScript(() => {
    globalThis.tauminusSeed = {
      groups: [],
      hosts: [{ id: "demo", label: "demo", address: "reconnect.test" }],
      projects: [{ host: "demo", name: "sample", path: "/srv/sample" }],
    };
  });
  await page.goto("/");
  const ui = frame(page);
  await ui.connectHost("demo");
  await expect(ui.focusedScreen).toContainText("Welcome to reconnect.test");
  await page.evaluate(async (path) => {
    const { fakeInventory }: { fakeInventory: { run(host: string): Promise<unknown> } } =
      await import(path);
    await fakeInventory.run("demo");
  }, "/src/ipc/fake-preflight.ts");
  await ui.project("sample").click();
  await page.getByLabel("New tab", { exact: true }).click();
  await page.getByRole("menuitem", { name: "Codex", exact: true }).click();
  await expect
    .poll(() =>
      page.evaluate(async (path) => {
        const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
        return fakeAgents.rows().length;
      }, FAKE),
    )
    .toBe(1);
  const launched = await page.evaluate(async (path) => {
    const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
    const [first] = fakeAgents.rows();
    if (!first) throw new Error("the launcher made no agent");
    return first.key;
  }, FAKE);
  return { ui, launched };
}

async function workingMark(mark: Locator) {
  const arc = mark.locator(".tm-spinner-arc");
  const animation = (await arc.isVisible())
    ? await arc.evaluate((svg) => getComputedStyle(svg).animationName)
    : "none";
  expect(["tm-spin", "none"]).toContain(animation);
  return { turning: animation === "tm-spin", name: await mark.getAttribute("aria-label") };
}

test("a failed turn shows a filled x, a mark on its tab, one more to attend and Idle once opened", async ({
  page,
}) => {
  test.slow();
  const { ui, launched } = await startCodex(page);
  const agentTab = await ui.tabs.getAttribute("data-tab-id");
  await ui.project("Home").click();
  const delivered = () =>
    page.evaluate(async (path) => {
      const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
      return fakeAgents.deliveredNotices;
    }, FAKE);
  const count = ui.statusBar.getByRole("button", { name: /attention/u });
  await report(page, launched.runtimeId, { activity: "working", source: "hook" });
  await expect(count).toHaveText("Nothing needs attention");
  expect(await delivered()).toEqual([]);

  const failed = { activity: "idle", result: "failed", source: "hook" } as const;
  await report(page, launched.runtimeId, failed);
  expect(await delivered()).toEqual([{ kind: "failed", key: launched }]);
  await report(page, launched.runtimeId, failed);
  await expect(count).toHaveText("1 needs attention");
  const region = agents(page);
  await expect(region.getByRole("heading", { name: "Needs input (1)" })).toBeVisible();
  const row = region.getByRole("button", { name: /Codex.*Failed/u });
  const mark = row.getByRole("img", { name: "Failed", exact: true });
  await expect(mark).toHaveAttribute("data-tip", "Failed");
  // The filled circle with its x cut out of it.
  await expect(mark.locator("svg")).toHaveAttribute("fill", "currentColor");
  await expect(mark.locator("svg path")).toHaveCount(2);
  await count.click();
  const popover = page.getByRole("dialog", { name: "Needs input" });
  await expect(popover.getByRole("heading", { name: "1 needs attention" })).toBeVisible();
  await expect(popover.getByRole("button", { name: /· Error ·/u })).toBeVisible();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Collapse sidebar", exact: true }).click();
  await expect(page.getByRole("button", { name: "Agents, 1 needs attention" })).toBeVisible();
  await page.getByRole("banner").getByRole("button", { name: "Expand sidebar" }).click();

  await row.click();
  await expect(ui.tabs).toHaveAttribute("data-tab-id", agentTab!);
  await expect(count).toHaveText("Nothing needs attention");
  await expect(region.getByRole("img", { name: "Idle", exact: true })).toBeVisible();
  expect(await delivered()).toEqual([{ kind: "failed", key: launched }]);
});

test("the Working mark stops on tabs and phones with reduced motion or a lost link", async ({
  page,
}) => {
  test.slow();
  await page.emulateMedia({ reducedMotion: "no-preference" });
  const { ui, launched } = await startCodex(page);
  await report(page, launched.runtimeId, { activity: "working", source: "hook" });

  const tab = ui.tab({ selected: true });
  const shows = async (name: string, turning: boolean, visibleIcon: string) => {
    const check = async (scope: Locator) => {
      const mark = scope.getByRole("img", { name, exact: true });
      await expect(mark.locator(visibleIcon)).toBeVisible();
      expect(await workingMark(mark)).toEqual({ turning, name });
    };
    await check(tab);
    await check(codexRow(agents(page)));

    await page.setViewportSize({ width: 390, height: 760 });
    const views = page.getByRole("navigation", { name: "Workspace views" });
    await views.getByRole("button", { name: /^Agents/u }).click();
    await check(codexRow(page.getByRole("main", { name: "Agents" })));
    await views.getByRole("button", { name: /^Terminal/u }).click();
    await page.setViewportSize({ width: 1200, height: 760 });
    await expect(views).toHaveCount(0);
  };

  await shows("Working", true, ".tm-spinner-arc");
  await page.emulateMedia({ reducedMotion: "reduce" });
  await shows("Working", false, ".tm-spinner-mark");
  await page.emulateMedia({ reducedMotion: "no-preference" });
  const live = tab.getByRole("img", { name: "Working", exact: true });
  await expect.poll(() => workingMark(live)).toEqual({ turning: true, name: "Working" });
  await page.evaluate(
    async ({ path, hostId }) => {
      const { fakeAgents }: { fakeAgents: FakeAgents } = await import(path);
      fakeAgents.loseLink(hostId);
    },
    { path: FAKE, hostId: launched.hostId },
  );
  await shows("Working (last known)", false, "svg:not(.tm-spinner-arc)");
});

test("one managed and one found agent wait: every place shows 2, and 1 after one answer", async ({
  page,
}) => {
  const ui = await boot(page);
  await restore(page, "release-notes", { activity: "needsInput", inputKind: "permission" });
  await found(page, 0, { activity: "needsInput", inputKind: "question" });
  const shows = async (count: number) => {
    const text = `${count} ${count === 1 ? "needs" : "need"} attention`;
    const heading = agents(page).getByRole("button", { name: "Agents", exact: true });
    await expect(heading.getByText(String(count), { exact: true })).toBeVisible({ timeout: 2000 });
    await expect(heading).toHaveAccessibleDescription(new RegExp(text, "u"));
    const bar = ui.statusBar.getByRole("button", { name: text, exact: true });
    await expect(bar).toBeVisible();
    // The popover.
    await bar.click();
    const popover = page.getByRole("dialog", { name: "Needs input" });
    await expect(popover.getByRole("heading", { name: text, exact: true })).toBeVisible();
    // The waiting rows: the running sessions below them are a list of their own.
    await expect(popover.locator(".tm-flyout-body > ul > li")).toHaveCount(count);
    await page.keyboard.press("Escape");
    await expect(popover).toHaveCount(0);
    // The rail.
    await page.getByRole("button", { name: "Collapse sidebar", exact: true }).click();
    await expect(page.getByRole("button", { name: `Agents, ${text}` })).toBeVisible();
    await page.getByRole("banner").getByRole("button", { name: "Expand sidebar" }).click();
    // The narrow layout: the phone's Agents button and its header.
    await page.setViewportSize({ width: 390, height: 760 });
    const views = page.getByRole("navigation", { name: "Workspace views" });
    await views.getByRole("button", { name: `Agents, ${text}` }).click();
    await expect(page.getByRole("banner").getByText(text, { exact: true })).toBeVisible();
    await views.getByRole("button", { name: /^Terminal/u }).click();
    await page.setViewportSize({ width: 1200, height: 760 });
    await expect(views).toHaveCount(0);
  };
  await shows(2);
  await report(page, "release-notes", { activity: "working", inputKind: null });
  await shows(1);
});

test("a phone notice opens only the current run and marks its result seen", async ({ page }) => {
  const ui = await boot(page);
  const pane = await ui.focusedPaneId();
  await found(page, 0, { activity: "working" });
  await ui.newTab();
  await ui.ready();
  expect(await ui.focusedPaneId()).not.toBe(pane);
  await page.setViewportSize({ width: 390, height: 760 });
  const views = page.getByRole("navigation", { name: "Workspace views" });
  const agentsTab = views.getByRole("button", { name: /^Agents/u });
  await agentsTab.click();
  const list = page.getByRole("main", { name: "Agents" });
  await expect(list.getByRole("button", { name: /found in terminal.*Working/u })).toBeVisible();
  await page.evaluate(() => window.tauminusObserved!.source.remove("o1"));
  await found(page, 0, {
    observationId: "o2",
    generation: 2,
    activity: "idle",
    result: "completed",
    resultSerial: "1",
    unseen: true,
  });
  const row = list.getByRole("button", { name: /found in terminal/u });
  await expect(row).toHaveAccessibleName(/Done\. Not opened yet$/u);
  await page.evaluate(() => window.tauminusFakeLifecycle!.openObservedNotice("o1", 1));
  await expect(agentsTab).toHaveAttribute("aria-current", "page");
  await expect(row).toHaveAccessibleName(/Done\. Not opened yet$/u);
  await page.evaluate(() => window.tauminusFakeLifecycle!.openObservedNotice("o2", 2));
  await expect(views.getByRole("button", { name: /^Terminal/u })).toHaveAttribute(
    "aria-current",
    "page",
  );
  await expect(ui.focusedPane).toHaveAttribute("data-pane-id", pane!);
  await expect(ui.inputOf(ui.focusedPane)).toBeFocused();
  await agentsTab.click();
  await expect(row).toHaveAccessibleName(/Idle$/u);
});

test("a phone permission notice sends the first key to the observed terminal once", async ({
  page,
}) => {
  const ui = await boot(page);
  const pane = await ui.focusedPaneId();
  await found(page, 0, { activity: "needsInput", inputKind: "permission" });
  await ui.newTab();
  await ui.ready();
  expect(await ui.focusedPaneId()).not.toBe(pane);
  await page.setViewportSize({ width: 390, height: 760 });
  const views = page.getByRole("navigation", { name: "Workspace views" });
  await views.getByRole("button", { name: /^Agents/u }).click();
  await expect(page.getByRole("main", { name: "Agents" })).toBeVisible();
  await page.evaluate(() => {
    window.tauminusSentToHost = [];
    window.tauminusFakeLifecycle!.openObservedNotice("o1", 1);
  });
  await expect(ui.focusedPane).toHaveAttribute("data-pane-id", pane!);
  await expect(ui.inputOf(ui.focusedPane)).toBeFocused();
  await page.keyboard.press("x");
  await expect.poll(() => page.evaluate(() => window.tauminusSentToHost)).toEqual(["x"]);
});

for (const colorScheme of ["light", "dark"] as const) {
  test(`every status, managed and found, in ${colorScheme}`, async ({ page }) => {
    const ui = await boot(page, colorScheme);
    await restore(page, "asks", { activity: "needsInput", inputKind: "permission" });
    await restore(page, "broke", { activity: "idle", result: "failed" });
    await restore(page, "finished", { activity: "idle", result: "completed" });
    await restore(page, "busy", { activity: "working" });
    await restore(page, "ready", { activity: "idle" });
    await restore(page, "silent", { activity: "unknown" });
    await found(page, 0, { activity: "needsInput" });
    const region = agents(page);
    /* oxlint-disable no-await-in-loop -- one assertion at a time */
    for (const heading of ["Needs input (3)", "Done (1)", "Working (1)", "Idle (1)", "Unknown (1)"])
      await expect(region.getByRole("heading", { name: heading })).toBeVisible();
    for (const name of ["Failed", "Done. Completed", "Working", "Idle"])
      await expect(region.getByRole("img", { name, exact: true })).toBeVisible();
    /* oxlint-enable no-await-in-loop */
    if (!OUT) return;
    await page.setViewportSize({ width: 1200, height: 900 });
    await page.screenshot({ animations: "disabled", path: `${OUT}/statuses-${colorScheme}.png` });
    await region.screenshot({
      animations: "disabled",
      path: `${OUT}/agents-list-${colorScheme}.png`,
    });
    await ui.statusBar.getByRole("button", { name: /attention/u }).click();
    await page.screenshot({ animations: "disabled", path: `${OUT}/popover-${colorScheme}.png` });
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 390, height: 844 });
    await page
      .getByRole("navigation", { name: "Workspace views" })
      .getByRole("button", { name: /^Agents/u })
      .click();
    await page.screenshot({
      animations: "disabled",
      path: `${OUT}/phone-agents-${colorScheme}.png`,
    });
  });
}
