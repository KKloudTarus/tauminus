// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { cdp, page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Workbench } from "@/app/workbench.ts";
import { Root } from "@/app/Root.tsx";
import { FakeAgents } from "@/ipc/fake-agents.ts";
import type { AgentRowView } from "@/ipc/agents.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";

import {
  AGENTS_MAX,
  AGENTS_MIN,
  AgentsList,
  AgentsRegion,
  clampShare,
  keyShare,
} from "./AgentsRegion.tsx";
import { AgentsStore } from "./agents-store.ts";

const shells: Workbench[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

async function setup(): Promise<{ app: Workbench; agents: FakeAgents }> {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const agents = new FakeAgents();
  const app = new Workbench({
    sessions: fakeSessionsOver(projects),
    projects,
    hosts,
    agentSessions: agents,
    layout: fakeLayout(),
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  await app.savedWorkspaces.restoreWorkspace(fakeWorkspace());
  await Promise.all([app.projects.load(), app.tree.load()]);
  return { app, agents };
}

async function show(app: Workbench) {
  return render(
    <div style={{ width: 280, height: 640, display: "flex", flexDirection: "column" }}>
      <AgentsRegion store={app.agentSessions!} shell={app} />
    </div>,
  );
}

const region = () => page.getByRole("region", { name: "Agents" });
const svgOf = (name: string) => region().getByRole("img", { name }).element().querySelector("svg");
/** The sidebar's bottom bar: the Add host button's bordered bar. */
const bottomBar = () =>
  page.getByRole("button", { name: "Add host" }).element().closest(".border-t")!;
/** Whether `b` follows `a` in document order. */
const follows = (a: Element, b: Element) =>
  (a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING) !== 0;

function visibleGroups(list: Element) {
  const groups: { heading: string | null; rows: string[] }[] = [];
  for (const item of list.querySelectorAll("h3, li button[data-flyout-row]")) {
    if (item.matches("h3")) groups.push({ heading: item.textContent, rows: [] });
    else groups.at(-1)!.rows.push(item.getAttribute("aria-label")!.split(". ")[0]!);
  }
  return groups;
}

/** A client whose `list` rejects, so the region shows its load error. */
class RejectingAgents extends FakeAgents {
  override list(): Promise<() => void> {
    return Promise.reject(new Error("boom"));
  }
}

/** A client whose `list` never settles, so the region stays unopened. */
class PendingAgents extends FakeAgents {
  override list(): Promise<() => void> {
    return new Promise<() => void>(() => {});
  }
}

describe("AgentsRegion", () => {
  it("shows the headless task, turn time and output actions without a tab", async () => {
    const { app, agents } = await setup();
    const request = {
      hostId: null,
      cli: "codex",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    };
    const root = agents.openPlain({ ...request, cli: "claude-code" });
    const key = agents.openPlain(request);
    const call = {
      session: "s",
      openedBy: root,
      headless: true,
      state: "idle" as const,
      firstLine: "Check results",
      startedMs: 1000,
      stoppedMs: 13000,
      branch: "task/check",
      hasHeld: true,
      error: null,
    };
    agents.report(key, { activity: "idle", result: "completed", call });
    const open = vi.fn<(row: AgentRowView) => void>();
    const view = await render(<AgentsList store={app.agentSessions!} shell={app} open={open} />);
    const card = view.getByRole("button", {
      name: /^Check results.*Codex.*Headless.*Done.*Opened by Claude Code/u,
    });
    await expect.element(card).toBeVisible();
    expect(card.element().textContent).toContain("Headless");
    expect(card.element().textContent).toContain("12 s");
    await view.getByRole("button", { name: "Actions for Check results" }).click();
    const menu = page.getByRole("menu");
    await expect.element(menu).toBeVisible();
    expect(menu.getByText("Cancel task").query()).toBeNull();
    expect(menu.getByText("Session info").query()).toBeNull();
    await menu.getByText("Open output").click();
    expect(open).toHaveBeenCalledWith(expect.objectContaining({ key }));
    agents.report(key, {
      activity: "working",
      result: null,
      call: {
        ...call,
        session: "next",
        startedMs: null,
        stoppedMs: null,
        firstLine: null,
        state: "opening",
      },
    });
    const next = view.getByRole("button", { name: /^Codex.*Headless.*Working/u });
    await expect.element(next).toBeVisible();
    expect(next.element().textContent).not.toContain("12 s");
    expect(next.element().textContent).not.toContain("now");
    expect(next.element().querySelector('[data-tip="Starting"]')).not.toBeNull();
  });

  it.each([false, true])(
    "keeps two asking workers under one idle root, phone %s",
    async (phone) => {
      const { app, agents } = await setup();
      const start = (cli: string) =>
        agents.openPlain({
          hostId: null,
          cli,
          args: [],
          projectId: null,
          folder: null,
          executable: null,
        });
      const root = start("claude-code");
      const first = start("codex");
      const second = start("opencode");
      const call = {
        session: "first",
        openedBy: root,
        headless: false,
        state: "asking" as const,
        firstLine: null,
        startedMs: null,
        stoppedMs: null,
        branch: null,
        hasHeld: false,
        error: null,
      };
      agents.report(root, { activity: "idle" });
      agents.report(second, { activity: "needsInput", call: { ...call, session: "second" } });
      agents.report(first, { activity: "needsInput", call });
      const store = app.agentSessions!;
      if (phone) store.setDevice("phone");
      const open = vi.fn<(row: AgentRowView) => void>();
      const list = (byHost: boolean) => (
        <div className={phone ? "dark" : "light"} style={{ width: phone ? 320 : 260 }}>
          <AgentsList store={store} shell={app} open={open} phone={phone} byHost={byHost} />
        </div>
      );
      const view = await render(list(false));
      const expected = ["Claude Code", "Codex", "OpenCode"];
      expect(visibleGroups(document.body)).toEqual([{ heading: "Idle (1)", rows: expected }]);
      const worker = view.getByRole("button", {
        name: /^Codex.*Needs input.*Opened by Claude Code/u,
      });
      await expect.element(worker).toBeVisible();
      const siblings = document.querySelectorAll<HTMLElement>("[data-flyout-row]");
      const bounds = Array.from(siblings, (button) => button.getBoundingClientRect());
      expect(bounds[1]!.height).toBeLessThan(bounds[0]!.height);
      expect(bounds[1]!.height).toBeGreaterThanOrEqual(phone ? 44 : 32);
      expect(bounds[1]!.bottom).toBeCloseTo(bounds[2]!.top, 0);
      const browser = cdp();
      try {
        await browser.send("Emulation.setTouchEmulationEnabled", {
          enabled: true,
          maxTouchPoints: 1,
        });
        const button = worker.element().getBoundingClientRect();
        const actions = view
          .getByRole("button", { name: "Actions for Codex" })
          .element()
          .getBoundingClientRect();
        expect(button.height).toBeGreaterThanOrEqual(phone ? 44 : 40);
        expect(actions.bottom).toBeLessThanOrEqual(siblings[2]!.getBoundingClientRect().top);
        expect(button.right).toBeLessThanOrEqual(actions.left);
      } finally {
        await browser.send("Emulation.setTouchEmulationEnabled", { enabled: false });
      }
      worker.element().focus();
      await userEvent.keyboard("{Enter}");
      expect(open).toHaveBeenCalledWith(expect.objectContaining({ key: first }));
      await userEvent.keyboard("{Tab}");
      await expect.element(view.getByRole("button", { name: "Actions for Codex" })).toHaveFocus();
      await view.rerender(list(true));
      expect(visibleGroups(document.body)).toEqual([
        { heading: "This computer (1)", rows: expected },
      ]);
      agents.remove(root);
      await expect.element(view.getByRole("heading", { name: "This computer (2)" })).toBeVisible();
      expect(view.getByRole("button", { name: /Opened by/u }).elements()).toHaveLength(0);
    },
  );

  it("keeps the monospace header above an independently scrolling list", async () => {
    const { app, agents } = await setup();
    agents.openPlain({
      hostId: null,
      cli: "claude",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    await render(
      <div style={{ width: 184, height: 68, display: "flex", flexDirection: "column" }}>
        <AgentsRegion store={app.agentSessions!} shell={app} />
      </div>,
    );
    const heading = region().getByRole("heading", { level: 2 }).element();
    const top = heading.getBoundingClientRect().top;
    expect(
      getComputedStyle(region().getByText("Agents", { exact: true }).element()).fontFamily,
    ).toContain("Mono");
    const row = region().getByRole("listitem");
    await expect.element(row).toBeInTheDocument();
    row.element().scrollIntoView({ block: "end" });
    expect(row.element().getBoundingClientRect().bottom).toBeLessThanOrEqual(
      region().element().getBoundingClientRect().bottom,
    );
    expect(heading.getBoundingClientRect().top).toBe(top);
  });

  it("renders the non-empty groups in order and hides the empty ones", async () => {
    const { app, agents } = await setup();
    agents.openPlain({
      hostId: null,
      cli: "claude",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    const a = agents.openPlain({
      hostId: null,
      cli: "codex",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    agents.report(a, { activity: "needsInput", inputKind: "permission" });
    await show(app);
    const heading = region().getByRole("heading", { level: 2 });
    const disclosure = heading.getByRole("button", { name: "Agents" });
    const badge = heading.getByRole("img", { name: "1 needs attention" });
    await expect.element(disclosure).toBeVisible();
    await expect.element(disclosure).toHaveAccessibleDescription(/1 needs attention/u);
    await userEvent.hover(region().getByRole("heading", { name: "Needs input (1)" }));
    expect(getComputedStyle(badge.element()).opacity).toBe("0");
    disclosure.element().focus();
    expect(getComputedStyle(badge.element()).opacity).toBe("1");
    disclosure.element().blur();
    await userEvent.hover(disclosure);
    await expect.element(badge).toBeVisible();
    expect(getComputedStyle(badge.element()).opacity).toBe("1");
    await disclosure.click();
    await expect.element(disclosure).toHaveAttribute("aria-expanded", "false");
    await userEvent.unhover(disclosure);
    disclosure.element().blur();
    expect(getComputedStyle(badge.element()).opacity).toBe("1");
    await disclosure.click();
    const groups = region()
      .getByRole("heading", { level: 3 })
      .elements()
      .map((el) => el.textContent);
    expect(groups).toEqual(["Needs input (1)", "Working (1)"]);
    const toggle = region().getByRole("button", { name: "Group agents by host" });
    const sessions = Array.from(region().element().querySelectorAll("[data-flyout-row]"));
    await toggle.click();
    await expect
      .element(region().getByRole("heading", { name: "This computer (2)" }))
      .toBeVisible();
    const group = region().getByRole("region", { name: "This computer (2)" }).element();
    const members = group.querySelector("ul")!.getAttribute("aria-owns")!.split(" ");
    expect(members).toHaveLength(2);
    for (const session of sessions) {
      expect(session.isConnected).toBe(true);
      expect(members).toContain(session.closest("li")!.id);
    }
    await userEvent.keyboard("{Enter}");
    await expect.element(toggle).toBeVisible();
    await expect.element(region().getByRole("heading", { name: "Needs input (1)" })).toBeVisible();
  });

  it("keeps the desktop group and row order on the phone and shows the status word for both pointers", async () => {
    const { app, agents } = await setup();
    const request = {
      hostId: null,
      cli: "codex",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    };
    const working = agents.openPlain(request);
    // With no pane a row is named for its CLI, so each takes its own.
    const completed = agents.openPlain({ ...request, cli: "opencode" });
    const waiting = agents.openPlain({ ...request, cli: "claude-code" });
    agents.openPlain({ ...request, cli: "gemini-cli" });
    agents.report(working, { activity: "working" });
    agents.report(completed, { activity: "idle", result: "completed", unseen: true });
    agents.report(waiting, { activity: "needsInput", inputKind: "permission" });

    const original = { width: window.innerWidth, height: window.innerHeight };
    const browser = cdp();
    try {
      await page.viewport(1200, 760);
      await render(<Root shell={app} />);
      await expect.element(region().getByRole("heading", { name: "Done (1)" })).toBeVisible();
      const desktop = visibleGroups(region().element());
      expect(desktop.map((group) => group.heading)).toEqual([
        "Needs input (1)",
        "Done (1)",
        "Working (2)",
      ]);
      expect(desktop[0]?.rows).toEqual(["Claude Code"]);
      expect(desktop[1]?.rows).toEqual(["OpenCode"]);
      expect(desktop[2]?.rows).toEqual(expect.arrayContaining(["Codex", "Gemini CLI"]));

      await page.viewport(390, 844);
      await page
        .getByRole("navigation", { name: "Workspace views" })
        .getByRole("button", { name: /^Agents/u })
        .click();
      const phone = page.getByRole("main", { name: "Agents" });
      await expect.element(phone.getByRole("heading", { name: "Done (1)" })).toBeVisible();
      expect(visibleGroups(phone.element())).toEqual(desktop);
      // Starting and working read the same word.
      const word = phone
        .getByRole("button", { name: /Working/u })
        .first()
        .getByText("Working", { exact: true });
      expect(window.matchMedia("(pointer: fine)").matches).toBe(true);
      await expect.element(word).toBeVisible();
      await browser.send("Emulation.setTouchEmulationEnabled", {
        enabled: true,
        maxTouchPoints: 1,
      });
      expect(window.matchMedia("(pointer: coarse)").matches).toBe(true);
      await expect.element(word).toBeVisible();
    } finally {
      await browser.send("Emulation.setTouchEmulationEnabled", { enabled: false });
      await page.viewport(original.width, original.height);
    }
  });

  it("shows no search field and no filter", async () => {
    const { app } = await setup();
    await show(app);
    expect(region().getByRole("searchbox").elements()).toHaveLength(0);
    expect(region().getByRole("textbox").elements()).toHaveLength(0);
  });

  it("keeps the phone header chips in step with the visible agent groups", async () => {
    const { app, agents } = await setup();
    const session = {
      hostId: null,
      cli: "codex",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    };
    const waiting = agents.openPlain(session);
    agents.openPlain(session);
    agents.report(waiting, { activity: "needsInput", inputKind: "permission" });
    try {
      await page.viewport(390, 844);
      await render(<Root shell={app} />);
      await page
        .getByRole("navigation", { name: "Workspace views" })
        .getByRole("button", { name: /^Agents/u })
        .click();
      const header = page.getByRole("banner");
      const list = page.getByRole("main", { name: "Agents" });
      await expect.element(list.getByRole("heading", { name: "Needs input (1)" })).toBeVisible();
      await expect.element(header.getByText("1 needs attention")).toBeVisible();
      await expect.element(list.getByRole("heading", { name: "Working (1)" })).toBeVisible();
      await expect.element(header.getByText("1 running")).toBeVisible();
      const attention = getComputedStyle(
        header.getByText("1 needs attention").element(),
      ).backgroundColor;
      const running = getComputedStyle(header.getByText("1 running").element()).backgroundColor;
      const neutral = getComputedStyle(header.getByText("all hosts").element()).backgroundColor;
      expect(attention).not.toBe(running);
      expect(attention).not.toBe(neutral);
      expect(running).not.toBe(neutral);
      agents.report(waiting, { activity: "working", inputKind: null });
      await expect.element(list.getByRole("heading", { name: "Working (2)" })).toBeVisible();
      await expect.element(header.getByText("2 running")).toBeVisible();
      expect(header.getByText("1 needs attention").elements()).toHaveLength(0);
    } finally {
      await page.viewport(1280, 900);
    }
  });

  it("shows the exact status beside its icon on touch, without focusing or hovering the row", async () => {
    const { app, agents } = await setup();
    const a = agents.openPlain({
      hostId: null,
      cli: "claude",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    agents.report(a, { activity: "working" });
    await show(app);
    const row = region().getByRole("listitem").element();
    // The heading's word, "In progress", is not repeated as the row's text.
    expect(row.textContent).not.toContain("In progress");
    const icon = region().getByRole("img", { name: "Working" });
    expect(icon.element().getAttribute("data-tip")).toBe("Working");
    const word = icon.getByText("Working", { exact: true });
    await expect.element(word).not.toBeVisible();

    const browser = cdp();
    try {
      await browser.send("Emulation.setTouchEmulationEnabled", {
        enabled: true,
        maxTouchPoints: 1,
      });
      await expect.element(word).toBeVisible();
    } finally {
      await browser.send("Emulation.setTouchEmulationEnabled", { enabled: false });
    }
  });

  it("says a stale row is the last known", async () => {
    const { app, agents } = await setup();
    const a = agents.openPlain({
      hostId: null,
      cli: "claude",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    agents.report(a, { activity: "working" });
    agents.loseLink(null);
    await show(app);
    await expect.element(region().getByText("last known")).toBeVisible();
    // The word stays; a still mark takes the spinner's place.
    const mark = region().getByRole("img", { name: "Working (last known)" }).element();
    expect(mark.querySelector("svg")).not.toBeNull();
    expect(mark.querySelector(".tm-spinner")).toBeNull();
  });

  it("moves the divider by keyboard and stays between 20 and 75", async () => {
    const { app } = await setup();
    app.windowLayout.setSidebar({ form: "tree", width: 300 });
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    const divider = page.getByRole("separator", { name: "Resize Agents" });
    divider.element().focus();
    // Start at the default 35; Up grows it by 5 to 40.
    await userEvent.keyboard("{ArrowUp}");
    expect(divider.element().getAttribute("aria-valuenow")).toBe("40");
    // Down shrinks it back.
    await userEvent.keyboard("{ArrowDown}");
    expect(divider.element().getAttribute("aria-valuenow")).toBe("35");
    // Pressing up past the widest stops at 75.
    for (let i = 0; i < 12; i++) {
      // oxlint-disable-next-line no-await-in-loop -- each key press is a separate event
      await userEvent.keyboard("{ArrowUp}");
    }
    expect(divider.element().getAttribute("aria-valuenow")).toBe("75");
    // Pressing down past the narrowest stops at 20.
    for (let i = 0; i < 20; i++) {
      // oxlint-disable-next-line no-await-in-loop -- each key press is a separate event
      await userEvent.keyboard("{ArrowDown}");
    }
    expect(divider.element().getAttribute("aria-valuenow")).toBe("20");
  });

  it("clamps the share math to the 20..75 bounds", () => {
    expect(clampShare(0)).toBe(AGENTS_MIN);
    expect(clampShare(100)).toBe(AGENTS_MAX);
    expect(keyShare(AGENTS_MAX, "ArrowUp")).toBe(AGENTS_MAX);
    expect(keyShare(AGENTS_MIN, "ArrowDown")).toBe(AGENTS_MIN);
    expect(keyShare(35, "ArrowLeft")).toBeUndefined();
  });

  it("shows a renamed host without a new agent event", async () => {
    const { app, agents } = await setup();
    const host = app.hosts.getSnapshot().view.hosts[0];
    if (!host) throw new Error("the fake saved a host");
    agents.openPlain({
      hostId: host.id,
      cli: "claude-code",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    await show(app);
    await expect.poll(() => region().getByRole("listitem").element().textContent).toContain("web");
    await app.hosts.saveHost({ id: host.id, label: "renamed", address: "web.test", tags: [] });
    await expect
      .poll(() => region().getByRole("listitem").element().textContent)
      .toContain("renamed");
  });

  it("advances the relative time on a live clock", async () => {
    const { app, agents } = await setup();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
    try {
      vi.setSystemTime(agents.now);
      const a = agents.openPlain({
        hostId: null,
        cli: "claude",
        args: [],
        projectId: null,
        folder: null,
        executable: null,
      });
      agents.report(a, { activity: "working" });
      await show(app);
      await expect
        .poll(() => region().getByRole("listitem").element().textContent)
        .toContain("now");
      await vi.advanceTimersByTimeAsync(60_000);
      await expect.poll(() => region().getByRole("listitem").element().textContent).toContain("1m");
      agents.report(a, { activity: "working", confirmedMs: Date.now() });
      await expect
        .poll(() => region().getByRole("listitem").element().textContent)
        .toContain("now");
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows a row's place and its time apart, as the reference does", async () => {
    const { app, agents } = await setup();
    const host = app.hosts.getSnapshot().view.hosts[0];
    if (!host) throw new Error("the fake saved a host");
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
    try {
      vi.setSystemTime(agents.now);
      const a = agents.openPlain({
        hostId: host.id,
        cli: "claude",
        args: [],
        projectId: null,
        folder: null,
        executable: null,
      });
      agents.report(a, { activity: "working" });
      await show(app);
      const text = () => region().getByRole("listitem").element().textContent ?? "";
      await expect.poll(text).toContain("web");
      expect(text()).toContain("now");
      expect(text()).not.toContain(", now");
      expect(text()).not.toContain("\u00b7");
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows the load error instead of No agent sessions", async () => {
    const { app } = await setup();
    const store = new AgentsStore(new RejectingAgents());
    store.start();
    await render(
      <div style={{ width: 280, height: 640 }}>
        <AgentsRegion store={store} shell={app} />
      </div>,
    );
    // One line: the dim cause, a text Retry, and the whole message in the tooltip.
    const alert = region().getByRole("alert");
    await expect.element(alert).toHaveTextContent("boomRetry");
    expect(alert.element().getAttribute("data-tip")).toBe("Could not load agent sessions: boom");
    expect(getComputedStyle(alert.element()).fontSize).toBe("12px");
    expect(region().getByText("No agent sessions").elements()).toHaveLength(0);
    await alert.getByRole("button", { name: "Retry" }).click();
    // The client still refuses, so the error comes back.
    await expect.element(region().getByRole("alert")).toHaveTextContent("boomRetry");
  });

  it("says nothing about sessions before the first event arrives", async () => {
    const { app } = await setup();
    const store = new AgentsStore(new PendingAgents());
    store.start();
    await render(
      <div style={{ width: 280, height: 640 }}>
        <AgentsRegion store={store} shell={app} />
      </div>,
    );
    expect(region().getByText("No agent sessions").elements()).toHaveLength(0);
  });

  it("gives each status its own icon shape and colour", async () => {
    const { app, agents } = await setup();
    const a = agents.openPlain({
      hostId: null,
      cli: "claude-code",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    const b = agents.openPlain({
      hostId: null,
      cli: "claude-code",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    const c = agents.openPlain({
      hostId: null,
      cli: "claude-code",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    agents.report(a, { activity: "working" });
    agents.report(b, { activity: "needsInput", inputKind: "permission" });
    agents.report(c, { activity: "idle", result: "failed" });
    await show(app);
    const row = region().getByRole("listitem").first().element();
    expect(row.getBoundingClientRect().height).toBe(42);
    const shapes = ["Working", "Needs input: permission", "Failed"].map(
      (name) => svgOf(name)?.outerHTML,
    );
    expect(new Set(shapes).size).toBe(3);
    for (const [name, heading] of [
      ["Needs input: permission", "Needs input"],
      ["Failed", "Needs input"],
      ["Working", "Working"],
    ] as const) {
      const header = region()
        .getByRole("heading", { name: new RegExp(heading, "u") })
        .element();
      expect(header.getBoundingClientRect().height).toBe(24);
      expect(getComputedStyle(svgOf(name)!).color).toBe(getComputedStyle(header).color);
    }
    expect(svgOf("Working")?.classList.contains("tm-spinner-arc")).toBe(true);
    expect(svgOf("Needs input: permission")?.getAttribute("fill")).toBe("currentColor");
  });

  it("shows the session name as the main line and names the input kind in the status mark", async () => {
    const { app, agents } = await setup();
    const a = agents.openPlain({
      hostId: null,
      cli: "claude-code",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    });
    agents.report(a, { activity: "needsInput", inputKind: "permission" });
    await show(app);
    const row = region().getByRole("listitem").element();
    // The session name (its CLI's, with no pane here) is the main line.
    expect(row.querySelector(".font-medium")?.textContent).toBe("Claude Code");
    // As in the reference, the desktop row has no status words; the mark names the kind (9.2).
    expect(row.textContent).not.toContain("permission");
    expect(region().getByRole("img", { name: "Needs input: permission" }).elements()).toHaveLength(
      1,
    );
    // The CLI's readable name is the mark's accessible name.
    expect(region().getByRole("img", { name: "Claude Code" }).elements()).toHaveLength(1);
  });

  it("labels each group by its heading and shows the row count", async () => {
    const { app, agents } = await setup();
    const request = {
      hostId: null,
      cli: "claude",
      args: [],
      projectId: null,
      folder: null,
      executable: null,
    };
    const keys = [agents.openPlain(request), agents.openPlain(request)];
    for (const key of keys) agents.report(key, { activity: "working" });
    await show(app);
    expect(region().getByRole("region", { name: "Working (2)" }).elements()).toHaveLength(1);
  });

  it("collapses to just the heading and hides the divider", async () => {
    const { app } = await setup();
    app.windowLayout.setSidebar({ form: "tree", width: 300 });
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    const toggle = page.getByRole("button", { name: "Agents" });
    expect(toggle.element().getAttribute("aria-expanded")).toBe("true");
    expect(page.getByRole("separator", { name: "Resize Agents" }).elements()).toHaveLength(1);
    await userEvent.click(toggle);
    expect(toggle.element().getAttribute("aria-expanded")).toBe("false");
    expect(page.getByRole("separator", { name: "Resize Agents" }).elements()).toHaveLength(0);
    // The heading is still shown, collapsed.
    await expect.element(region().getByRole("heading")).toBeVisible();
  });

  it("puts the bottom bar after the Agents region, in the document and on screen", async () => {
    const { app } = await setup();
    app.windowLayout.setSidebar({ form: "tree", width: 300 });
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    // Expanded: the bar follows the region in the document and sits below it.
    expect(follows(region().element(), bottomBar())).toBe(true);
    expect(bottomBar().getBoundingClientRect().top).toBeGreaterThan(
      region().element().getBoundingClientRect().top,
    );
    // Collapsed: still after the heading-only region.
    await userEvent.click(page.getByRole("button", { name: "Agents" }));
    expect(follows(region().element(), bottomBar())).toBe(true);
    expect(bottomBar().getBoundingClientRect().top).toBeGreaterThan(
      region().element().getBoundingClientRect().top,
    );
  });

  it("keeps the bottom bar inside the Hosts landmark", async () => {
    const { app } = await setup();
    app.windowLayout.setSidebar({ form: "tree", width: 300 });
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    const hosts = page.getByRole("complementary", { name: "Hosts" });
    expect(hosts.getByRole("button", { name: "Add host" }).elements()).toHaveLength(1);
    expect(hosts.getByRole("button", { name: "More sidebar actions" }).elements()).toHaveLength(0);
  });

  it("dragging the divider sets the share from the area above the bar and stays within 20 and 75", async () => {
    const { app } = await setup();
    app.windowLayout.setSidebar({ form: "tree", width: 300 });
    await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    const divider = page.getByRole("separator", { name: "Resize Agents" }).element();
    // A synthetic pointer is not an active one, so capture never registers; the
    // shim lets the divider's real drag math run for the test.
    divider.setPointerCapture = () => {};
    divider.hasPointerCapture = () => true;
    divider.releasePointerCapture = () => {};
    // The area above the bar is the divider's flex container.
    const box = divider.parentElement!.getBoundingClientRect();
    const pointer = (type: string, fraction: number) =>
      divider.dispatchEvent(
        new PointerEvent(type, {
          bubbles: true,
          cancelable: true,
          pointerId: 1,
          pointerType: "mouse",
          button: 0,
          buttons: type === "pointerup" ? 0 : 1,
          clientX: box.left + 10,
          clientY: box.top + box.height * fraction,
        }),
      );
    // Drag to 30% from the top of the area: the share below the divider is 70.
    pointer("pointerdown", 0.5);
    pointer("pointermove", 0.3);
    await vi.waitFor(() => expect(divider.getAttribute("aria-valuenow")).toBe("70"));
    // Drag near the bottom: the share clamps to the narrowest, 20.
    pointer("pointermove", 0.9);
    await vi.waitFor(() => expect(divider.getAttribute("aria-valuenow")).toBe("20"));
    pointer("pointerup", 0.9);
  });

  it("renders hostile session names and evidence labels as plain text", async () => {
    const { app, agents } = await setup();
    const hostileSession = '$(touch /tmp/pwn)<img src=x onerror="window.agXssProbe=1"> ; rm -rf /';
    const key = { hostId: null, instance: "plain:1", runtimeId: "pty" };
    // With no pane, a CLI id nobody knows is what the session is called.
    agents.restore(key, hostileSession);
    agents.report(key, {
      activity: "needsInput",
      inputKind: "question",
      question: "<script>window.agXssProbe=2</script> $(id)",
    });
    await show(app);
    const reg = region().element();
    expect(reg.querySelectorAll("script, img, iframe")).toHaveLength(0);
    expect(reg.textContent).toContain(hostileSession);
    expect(Reflect.get(window, "agXssProbe")).toBeUndefined();
  });
});
