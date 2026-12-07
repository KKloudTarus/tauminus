// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";
import { expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeAgents } from "@/ipc/fake-agents.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";

it("explains the agent in the open tab as reports arrive and the connection goes stale", async () => {
  fakeAgents.reset();
  const shell = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    agentSessions: fakeAgents,
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  try {
    const req = {
      cli: "codex",
      hostId: null,
      projectId: null,
      folder: null,
      executable: null,
      args: [],
    };
    shell.openPlainAgent(req, "Codex", "This computer");
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={shell} />
      </div>,
    );
    const pane = shell.workspace.terminal(shell.workspace.activeTab!.focused)!;
    await vi.waitFor(() => expect(pane.getStatus().kind).toBe("running"));
    if (pane.spec.kind !== "plain-agent" || !pane.spec.key) throw new Error("missing agent");
    const key = pane.spec.key;
    await page.getByRole("tablist").getByRole("button", { name: /^More actions/ }).click();
    await page.getByRole("menuitem", { name: "Session info" }).click();
    const section = page.getByRole("region", { name: "Agent status" });
    await vi.waitFor(() => expect(section.element().textContent).toContain("Status shows Unknown until one reports."));
    const at = 1700000000000;
    const report = async (source: "process" | "osc7501" | "screen" | "hook", label: string) => {
      const screen = source === "screen";
      const confirmed = {
        source,
        text: screen ? "<b>\u0007ready</b>" + "x".repeat(600) : "Working",
        observedMs: at,
        rule: screen ? "ready" : null,
        version: screen ? 7 : null,
      };
      fakeAgents.report(key, {
        source,
        activity: "working",
        changedMs: at,
        confirmedMs: at,
        explanation: { confirmed, cause: null, disagreement: null },
      });
      await vi.waitFor(() => expect(section.element().textContent).toContain(label));
    };
    await report("process", "Process only");
    await report("osc7501", "OSC 7501");
    await report("screen", "Screen rules");
    expect(section.element().querySelector("pre")?.textContent).toBe(
      ("<b>ready</b>" + "x".repeat(600)).slice(0, 512),
    );
    expect(section.element().querySelector("pre b")).toBeNull();
    expect(section.element().textContent).toContain("Rule set version7");
    await report("hook", "Agent hook");
    const confirmed = {
      source: "hook" as const,
      observedMs: at + 2000,
      text: "Working",
      rule: null,
      version: null,
    };
    const disagreement = {
      source: "screen" as const,
      observedMs: at + 3000,
      text: "Waiting for input",
      rule: "input",
      version: 3,
    };
    fakeAgents.report(key, {
      source: "hook",
      activity: "working",
      result: "failed",
      changedMs: at,
      confirmedMs: at + 2000,
      explanation: { confirmed, disagreement, cause: "Process exited with status 1" },
    });
    await vi.waitFor(() => expect(section.element().textContent).toContain("Newer report from a lower source"));
    expect(section.element().textContent).toContain("ActivityWorking");
    expect(section.element().textContent).toContain("Last resultFailed");
    expect(section.element().textContent).toContain("Process exited with status 1");
    expect(section.element().querySelectorAll("time")[0]?.dateTime).toBe(
      new Date(at).toISOString(),
    );
    expect(section.element().querySelectorAll("time")[1]?.dateTime).toBe(
      new Date(at + 2000).toISOString(),
    );
    fakeAgents.loseLink(null);
    await vi.waitFor(() => expect(section.element().textContent).toContain("Cached"));
    expect(section.element().textContent).toContain(
      "Last confirmed" + new Date(at + 2000).toISOString(),
    );
  } finally {
    shell.dispose();
  }
});
