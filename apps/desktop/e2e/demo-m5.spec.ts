// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test } from "@playwright/test";
import { frame } from "./pages/index.ts";
import type { AgentKeyView, AgentRowView, AgentStartView } from "../src/ipc/agents.ts";

interface FixtureAgents {
  readonly starts: readonly AgentStartView[];
  rows(): AgentRowView[];
  trackHooks(host: string): void;
  report(key: AgentKeyView, update: Partial<AgentRowView>): void;
}

test("M5 launches a project agent and keeps its waiting row after detach", async ({ page }) => {
  test.slow();
  await page.addInitScript(() => {
    localStorage.setItem(
      "tauminus.e2e.settings",
      JSON.stringify({ hosts: { demo: { "agents.defaultRuntime": "tmux" } } }),
    );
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
  const fixturePath = "/src/ipc/fake-agents.ts";
  await page.evaluate(
    async (paths) => {
      const { fakeInventory }: { fakeInventory: { run(host: string): Promise<unknown> } } =
        await import(paths.inventory);
      await fakeInventory.run("demo");
      const { fakeAgents }: { fakeAgents: FixtureAgents } = await import(paths.agents);
      fakeAgents.trackHooks("demo");
    },
    { agents: fixturePath, inventory: "/src/ipc/fake-preflight.ts" },
  );
  await ui.project("sample").click();
  await page.getByLabel("New tab", { exact: true }).click();
  await page.getByRole("menuitem", { name: "Codex", exact: true }).click();
  await expect
    .poll(() =>
      page.evaluate(async (path) => {
        const { fakeAgents }: { fakeAgents: FixtureAgents } = await import(path);
        return fakeAgents.starts;
      }, fixturePath),
    )
    .toMatchObject([{ hostId: "demo", cli: "codex", folder: "/srv/sample" }]);
  await page.evaluate(async (path) => {
    const { fakeAgents }: { fakeAgents: FixtureAgents } = await import(path);
    const [row] = fakeAgents.rows();
    if (!row) throw new Error("launcher did not create an agent");
    fakeAgents.report(row.key, { activity: "needsInput", inputKind: "permission", source: "hook" });
  }, fixturePath);
  const region = page.getByRole("region", { name: "Agents", exact: true });
  const waiting = region.getByRole("button", { name: /Codex.*Needs input/u });
  await expect(waiting).toHaveCount(1);
  await expect(ui.tabs).toHaveCount(1);
  await expect(ui.tabs).toHaveAttribute("data-lifecycle", "persistent");
  await expect(ui.tabs).toContainText("Needs input");
  await expect(ui.tabs).toHaveAttribute("aria-selected", "true");
  await ui.tabList
    .locator('[data-tab-wrap][data-selected="true"]')
    .getByRole("button", { name: /^Close /u })
    .click();
  await ui.closeTabDialog.getByRole("button", { name: "Detach", exact: true }).click();
  await expect(ui.closeTabDialog).toHaveCount(0);
  await expect(ui.tabs).toHaveCount(0);
  await expect(waiting).toHaveCount(1);
});
