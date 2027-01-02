// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { Workbench } from "@/app/workbench.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeAgents, fakeStartOrder } from "@/ipc/fake-agents.ts";
import {
  type AgentListEventView,
  type AgentRowView,
  agentKeyId,
  type AgentsClient,
} from "@/ipc/agents.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { FakeObservedAgents } from "@/ipc/fake-observed-agents.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { ObservedAgentSource, ObservedAgentView } from "@/ipc/observed-agents.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { ObservedAgentRow } from "./ObservedAgentRow.tsx";
import { RUN_GONE } from "./run-activation.ts";

let source: FakeObservedAgents;
const shells: Workbench[] = [];

beforeEach(() => {
  fakeAgents.reset();
  source = new FakeObservedAgents();
});
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

function observed(patch: Partial<ObservedAgentView> & { sessionId: string }): ObservedAgentView {
  return {
    observationId: `o${patch.sessionId}`,
    generation: 1,
    cliId: "claude-code",
    activity: "unknown",
    inputKind: null,
    result: null,
    resultSerial: "0",
    unseen: false,
    source: null,
    rule: null,
    stale: false,
    revision: 1,
    startOrder: fakeStartOrder(0, fakeAgents.now + 1_000),
    ...patch,
  };
}

/** A client whose row snapshots arrive in reverse, as a map can hand them out. */
function reversedSnapshots(client: AgentsClient): AgentsClient {
  return new Proxy(client, {
    get(target, key) {
      if (key === "list") {
        return (onEvent: (event: AgentListEventView) => void) => {
          const rows = new Map<string, AgentRowView>();
          const snapshot = (): AgentListEventView => ({
            kind: "rows",
            rows: [...rows.values()].toReversed(),
          });
          return target.list((event) => {
            if (event.kind === "rows") {
              rows.clear();
              for (const row of event.rows) rows.set(agentKeyId(row.key), row);
            } else if (event.kind === "row") {
              rows.set(agentKeyId(event.row.key), event.row);
            } else {
              rows.delete(agentKeyId(event.key));
            }
            onEvent(snapshot());
          });
        };
      }
      const value: unknown = Reflect.get(target, key, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

function reversedSource(): ObservedAgentSource {
  return {
    getRows: () => source.getRows().toReversed(),
    subscribe: source.subscribe,
    seen: (id, serial) => source.seen(id, serial),
  };
}

async function boot(
  agentSessions: AgentsClient = fakeAgents,
  lifecycle?: FakeLifecycle,
  width = 1400,
  observedSource: ObservedAgentSource = source,
  strict = false,
) {
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    agentSessions,
    observedAgents: observedSource,
    ...(lifecycle ? { lifecycle } : {}),
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  shell.windowLayout.setSidebar({ form: "tree", width: 300 });
  const root = (
    <div style={{ width, height: 700 }}>
      <Root shell={shell} />
    </div>
  );
  await render(strict ? <StrictMode>{root}</StrictMode> : root);
  return shell;
}

/**
 * The running session of every pane, in tab order then pane order. A tab's
 * panes start when it is first shown, so each tab is shown once and the
 * tab that was active is shown again.
 */
async function sessions(shell: Workbench, count: number): Promise<string[]> {
  const read = () =>
    shell.workspace
      .getSnapshot()
      .tabs.flatMap((tab) => paneIds(tab.root))
      .map((pane) => shell.workspace.terminal(pane))
      .filter((terminal) => terminal?.getStatus().kind === "running")
      .map((terminal) => terminal!.sessionId!);
  const active = shell.workspace.activeTab;
  for (const tab of shell.workspace.getSnapshot().tabs) {
    shell.workspace.activateTab(tab.id);
    // oxlint-disable-next-line no-await-in-loop -- each tab starts when shown
    await vi.waitFor(
      () =>
        expect(
          paneIds(tab.root).every(
            (pane) => shell.workspace.terminal(pane)?.getStatus().kind === "running",
          ),
        ).toBe(true),
      { timeout: 10_000 },
    );
  }
  if (active) shell.workspace.activateTab(active.id);
  await vi.waitFor(() => expect(read()).toHaveLength(count), { timeout: 10_000 });
  return read();
}

const agents = () => page.getByRole("region", { name: "Agents" });
const observedRows = () => agents().getByRole("button", { name: /found in terminal/ });
const mixedRunOrder = () =>
  Array.from(agents().element().querySelectorAll("button[data-flyout-row]")).map((row) =>
    row.hasAttribute("data-observed-row")
      ? `observed:${row.getAttribute("data-observed-row")}`
      : `managed:${(row.getAttribute("aria-label") ?? "").split(".")[0]}`,
  );

it("nests a worker under the observed shell session until the run disappears", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const tab = shell.workspace.activeTab!;
  await sessions(shell, shell.workspace.getSnapshot().tabs.length);
  const terminal = shell.workspace.terminal(tab.focused)!;
  const sessionId = terminal.sessionId!;
  const key = fakeAgents.openPlain({
    cli: "codex",
    hostId: null,
    projectId: null,
    folder: null,
    executable: null,
    args: [],
  });
  fakeAgents.report(key, {
    activity: "needsInput",
    call: {
      openedBy: sessionId,
      session: "worker",
      headless: false,
      state: "asking",
      firstLine: null,
      startedMs: null,
      stoppedMs: null,
      branch: null,
      hasHeld: false,
      error: null,
    },
  });
  source.put(observed({ sessionId, observationId: "shell", activity: "idle" }));
  await expect.element(observedRows()).toHaveLength(1);
  expect(mixedRunOrder()).toEqual(["observed:shell", "managed:Codex"]);
  const worker = agents().getByRole("button", { name: /^Codex.*Opened by/u });
  await expect.element(worker).toBeVisible();
  expect(worker.element().getAttribute("aria-label")).toContain(
    `Opened by ${shell.tabNames.nameOf(tab.id)}`,
  );
  terminal.terminal.write("\u001b]0;Review notes\u0007");
  await expect.element(observedRows()).toHaveAccessibleName(/^Review notes\./u);
  await expect.element(worker).toHaveAccessibleName(/Opened by Review notes/u);
  expect(agents().getByRole("heading", { name: "Needs input (1)" }).query()).toBeNull();
  source.remove("shell");
  await expect.element(agents().getByRole("heading", { name: "Needs input (1)" })).toBeVisible();
  expect(mixedRunOrder()).toEqual(["managed:Codex"]);
});

it.each(["observed", "managed"] as const)(
  "keeps mixed working runs in start order when %s starts first, including after output",
  async (first) => {
    const shell = await boot();
    const at =
      first === "observed" ? { observed: 1000, managed: 2000 } : { observed: 2000, managed: 1000 };
    let found: ObservedAgentView | undefined;
    const startObserved = async () => {
      shell.workspace.newTab(HOME_TERMINAL);
      const tab = shell.workspace.activeTab!;
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      found = observed({
        sessionId: shell.workspace.terminal(tab.focused)!.sessionId!,
        observationId: "obs",
        cliId: "codex",
        activity: "working",
        startOrder: fakeStartOrder(1, at.observed),
      });
      source.put(found);
      await expect.element(observedRows()).toHaveLength(1);
    };
    const startManaged = async () => {
      fakeAgents.now = at.managed;
      const opened = shell.tabs.openPlainAgent(
        {
          cli: "claude-code",
          hostId: null,
          projectId: null,
          folder: null,
          executable: null,
          args: [],
        },
        "Managed",
        "This computer",
      );
      if (!opened.ok) throw new Error("managed run did not open");
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      const row = fakeAgents.rows().at(-1)!;
      fakeAgents.report(row.key, { activity: "working" });
    };
    const starts =
      first === "observed"
        ? ([startObserved, startManaged] as const)
        : ([startManaged, startObserved] as const);
    await starts[0]();
    await starts[1]();
    const expected =
      first === "observed"
        ? ["observed:obs", "managed:Managed"]
        : ["managed:Managed", "observed:obs"];
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(expected));
    const managed = fakeAgents.rows().at(-1)!;
    fakeAgents.report(managed.key, { activity: "working", confirmedMs: fakeAgents.now + 1000 });
    source.put({ ...found!, revision: found!.revision + 1 });
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(expected));
  },
);

it.each([false, true])(
  "orders mixed working runs by known start time across reversed snapshots and stable ties (%s)",
  async (reversed) => {
    fakeAgents.now = 1000;
    const shell = await boot(
      reversed ? reversedSnapshots(fakeAgents) : fakeAgents,
      undefined,
      1400,
      reversed ? reversedSource() : source,
    );
    const startObserved = async (id: string, label: string, at: number, sequence: number) => {
      shell.workspace.newTab(HOME_TERMINAL);
      const tab = shell.workspace.activeTab!;
      shell.workspace.renameTab(tab.id, label);
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      source.put(
        observed({
          sessionId: shell.workspace.terminal(tab.focused)!.sessionId!,
          observationId: id,
          cliId: "codex",
          activity: "working",
          startOrder: fakeStartOrder(sequence, at),
        }),
      );
      await vi.waitFor(() => expect(mixedRunOrder()).toContain(`observed:${id}`));
    };
    const startManaged = async (label: string, at: number) => {
      fakeAgents.now = at;
      const opened = shell.tabs.openPlainAgent(
        {
          cli: "claude-code",
          hostId: null,
          projectId: null,
          folder: null,
          executable: null,
          args: [],
        },
        label,
        "This computer",
      );
      if (!opened.ok) throw new Error("managed run did not open");
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      const row = fakeAgents.rows().at(-1)!;
      fakeAgents.report(row.key, { activity: "working" });
      return row;
    };
    await startObserved("obs-a", "Obs A", 1000, 1);
    const managedA = await startManaged("Managed A", 1000);
    await startObserved("obs-b", "Obs B", 2000, 2);
    const managedB = await startManaged("Managed B", 2000);
    const expected = ["managed:Managed A", "observed:obs-a", "managed:Managed B", "observed:obs-b"];
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(expected));

    // Output and confirmations leave the order alone.
    fakeAgents.report(managedA.key, { activity: "working", confirmedMs: fakeAgents.now + 1000 });
    fakeAgents.report(managedB.key, { activity: "working", confirmedMs: fakeAgents.now + 2000 });
    for (const id of ["obs-a", "obs-b"]) {
      const row = source.getRows().find((run) => run.observationId === id)!;
      source.put({ ...row, revision: row.revision + 1 });
    }
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(expected));
  },
);

it.each(["managed", "observed"] as const)(
  "puts the newer %s result first while unread and restores order when read",
  async (newer) => {
    const shell = await boot();
    let found: ObservedAgentView | undefined;
    let managedTab: string | undefined;
    const startObserved = async (id: string, label: string, at: number) => {
      shell.workspace.newTab(HOME_TERMINAL);
      const tab = shell.workspace.activeTab!;
      shell.workspace.renameTab(tab.id, label);
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      found = observed({
        sessionId: shell.workspace.terminal(tab.focused)!.sessionId!,
        observationId: id,
        cliId: "codex",
        activity: "needsInput",
        inputKind: "permission",
        result: "failed",
        resultSerial: "1",
        unseen: false,
        startOrder: fakeStartOrder(1, at),
      });
      source.put(found);
      await vi.waitFor(() => expect(mixedRunOrder()).toContain(`observed:${id}`));
    };
    const startManaged = async (label: string, at: number) => {
      fakeAgents.now = at;
      const opened = shell.tabs.openPlainAgent(
        {
          cli: "claude-code",
          hostId: null,
          projectId: null,
          folder: null,
          executable: null,
          args: [],
        },
        label,
        "This computer",
      );
      if (!opened.ok) throw new Error("managed run did not open");
      managedTab = shell.workspace.activeTab!.id;
      await sessions(shell, shell.workspace.getSnapshot().tabs.length);
      const row = fakeAgents.rows().at(-1)!;
      fakeAgents.report(row.key, { activity: "working" });
      fakeAgents.report(row.key, {
        activity: "needsInput",
        inputKind: "permission",
        result: "failed",
        unseen: false,
      });
    };
    let original: string[];
    let unread: string[];
    if (newer === "managed") {
      await startObserved("obs-old", "Obs Old", 1000);
      await startManaged("Managed New", 2000);
      original = ["observed:obs-old", "managed:Managed New"];
      unread = ["managed:Managed New", "observed:obs-old"];
    } else {
      await startManaged("Managed Old", 1000);
      await startObserved("obs-new", "Obs New", 2000);
      original = ["managed:Managed Old", "observed:obs-new"];
      unread = ["observed:obs-new", "managed:Managed Old"];
    }
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(original));
    // An unseen result in a background pane stays unseen, as #1206 decides it.
    shell.workspace.activateTab(managedTab!);
    if (newer === "managed") {
      await agents().getByRole("button", { name: "Actions for Managed New", exact: true }).click();
      await page.getByRole("menuitem", { name: "Mark as unread" }).click();
    } else {
      source.put({ ...found!, unseen: true, revision: found!.revision + 1 });
    }
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(unread));

    if (newer === "managed") {
      await agents().getByRole("button", { name: "Actions for Managed New", exact: true }).click();
      await page.getByRole("menuitem", { name: "Mark as read" }).click();
    } else {
      await agents()
        .getByRole("button", { name: /^Obs New\. / })
        .click();
    }
    await vi.waitFor(() => expect(mixedRunOrder()).toEqual(original));
  },
);

it("lists a run in a background tab once, under the name the user gave the tab, and focuses it on click", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const background = shell.workspace.activeTab!;
  shell.workspace.renameTab(background.id, "build shell");
  shell.workspace.newTab(HOME_TERMINAL);
  const [first] = await sessions(shell, 2);
  const front = shell.workspace.activeTab!;
  expect(front.id).not.toBe(background.id);

  source.put(observed({ sessionId: first! }));
  const row = agents().getByRole("button", {
    name: "build shell. Claude Code, found in terminal. Unknown",
    exact: true,
  });
  await expect.element(row).toBeVisible();
  await expect.element(observedRows()).toHaveLength(1);
  // The explanation is its description and its tooltip.
  expect(row.element().getAttribute("data-tip")).toContain(
    "No status report: activity is unknown.",
  );
  await expect
    .element(row)
    .toHaveAccessibleDescription(/Tauminus did not start it, so it can only show and focus it\./);
  // The background tab names its run by its own status icon; the name stays the user's.
  const tab = page.getByRole("tab", { name: "build shell", exact: true });
  await expect.element(tab).toHaveAccessibleDescription(/Unknown/);
  // Unknown activity is static: the dashed ring, never the spinner.
  expect(tab.element().querySelector(".tm-spinner")).toBeNull();

  // Appearing took no focus from the front tab.
  expect(shell.workspace.activeTab?.id).toBe(front.id);
  await row.click();
  expect(shell.workspace.activeTab?.id).toBe(background.id);
  expect(shell.workspace.activeTab?.focused).toBe(background.focused);
  await expect.element(tab).toBeVisible();
  expect(shell.workspace.getSnapshot().tabs.find((t) => t.id === background.id)?.name).toBe(
    "build shell",
  );
});

it("shows managed and observed runs side by side, controls on the managed row only", async () => {
  const shell = await boot();
  expect(
    shell.tabs.openPlainAgent(
      { cli: "codex", hostId: null, projectId: null, folder: null, executable: null, args: [] },
      "Codex",
      "This computer",
    ).ok,
  ).toBe(true);
  shell.workspace.newTab(HOME_TERMINAL);
  const [managedSession, plainSession] = await sessions(shell, 2);
  // A row for the managed pane's own session is the managed row's: it never shows twice.
  source.put(observed({ sessionId: managedSession!, observationId: "dup" }));
  source.put(observed({ sessionId: plainSession!, cliId: "codex" }));

  await expect.element(observedRows()).toHaveLength(1);
  const items = agents().getByRole("listitem");
  await vi.waitFor(() => expect(items.elements()).toHaveLength(2));
  // The managed row keeps its menu; the observed row has none.
  await expect.element(agents().getByRole("button", { name: /^Actions for/ })).toHaveLength(1);
  const observedItem = observedRows().element().closest("li")!;
  expect(observedItem.querySelector("[aria-haspopup]")).toBeNull();
  expect(observedItem.querySelectorAll("button")).toHaveLength(1);
  expect(observedItem.textContent).not.toMatch(/Cancel|Send|Restart|Resume|Mute/);
});

it("keeps two panes with the same CLI apart and offers their attention from the other pane", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  shell.workspace.split("row");
  const [a, b, c] = await sessions(shell, 3);
  const tab = shell.workspace.activeTab!;
  const [paneA, paneB, paneC] = paneIds(tab.root);
  shell.workspace.focusPane(paneA!);
  source.put(observed({ sessionId: a! }));
  source.put(observed({ sessionId: b! }));
  await expect.element(observedRows()).toHaveLength(2);
  await expect
    .element(agents().getByRole("button", { name: /, pane 1\. Claude Code/ }))
    .toBeVisible();
  await expect
    .element(agents().getByRole("button", { name: /, pane 2\. Claude Code/ }))
    .toBeVisible();

  // One pane waiting: the tab keeps the focused pane's icon and offers the other.
  source.put(
    observed({ sessionId: b!, activity: "needsInput", inputKind: "question", revision: 2 }),
  );
  const go = page.getByRole("button", {
    name: "Go to Claude Code in pane 2: Needs input: question",
    exact: true,
  });
  await expect.element(go).toBeVisible();
  const strip = page.getByRole("tab").first();
  await expect.element(strip).toHaveAccessibleDescription(/^Unknown/);
  await go.click();
  expect(shell.workspace.activeTab?.focused).toBe(paneB);

  // Two other panes waiting: a chooser. One exits while it is open.
  shell.workspace.focusPane(paneA!);
  source.put(observed({ sessionId: c!, activity: "needsInput", inputKind: "permission" }));
  const choose = page.getByRole("button", { name: "2 agents in other panes need input" });
  await choose.click();
  const menu = page.getByRole("menu", { name: /Agents that need input in/ });
  await expect.element(menu.getByRole("menuitem")).toHaveLength(2);
  source.remove(`o${c}`);
  await expect.element(menu.getByRole("menuitem")).toHaveLength(1);
  await menu.getByRole("menuitem", { name: /pane 2/ }).click();
  expect(shell.workspace.activeTab?.focused).toBe(paneB);
  expect(paneC).toBeDefined();
});

it("drops a replaced run from an open chooser and never routes to the replacement", async () => {
  const shell = await boot();
  const toasts: string[] = [];
  shell.onToast((message) => toasts.push(message));
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  shell.workspace.split("row");
  const [, b, c] = await sessions(shell, 3);
  const tab = shell.workspace.activeTab!;
  const [paneA, , paneC] = paneIds(tab.root);
  shell.workspace.focusPane(paneA!);
  source.put(observed({ sessionId: b!, activity: "needsInput" }));
  source.put(observed({ sessionId: c!, activity: "needsInput" }));
  await page.getByRole("button", { name: "2 agents in other panes need input" }).click();
  const menu = page.getByRole("menu", { name: /Agents that need input in/ });
  await expect.element(menu.getByRole("menuitem")).toHaveLength(2);
  // The run in pane 2 exits and another starts there under a new id.
  const old = { observationId: `o${b}`, generation: 1 };
  source.remove(old.observationId);
  source.put(observed({ sessionId: b!, observationId: "new", generation: 2 }));
  await expect.element(menu.getByRole("menuitem")).toHaveLength(1);
  // A pick made for the old run, as a click that raced the update would carry.
  const { activateRun } = await import("./run-activation.ts");
  expect(activateRun(shell, { kind: "observed", ref: old })).toBe(false);
  expect(toasts).toEqual([RUN_GONE]);
  expect(shell.workspace.activeTab?.focused).toBe(paneA);
  await menu.getByRole("menuitem", { name: /pane 3/ }).click();
  expect(shell.workspace.activeTab?.focused).toBe(paneC);
});

it("follows panes that move while the chooser is open, within a tab", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  shell.workspace.split("row");
  const tab = shell.workspace.activeTab!;
  shell.workspace.newTab(HOME_TERMINAL);
  const other = shell.workspace.activeTab!;
  const [, b, c, d] = await sessions(shell, 4);
  const [paneA, paneB] = paneIds(tab.root);
  const [paneD] = paneIds(other.root);
  shell.workspace.activateTab(tab.id);
  shell.workspace.focusPane(paneA!);
  source.put(observed({ sessionId: b!, activity: "needsInput" }));
  source.put(observed({ sessionId: c!, activity: "needsInput" }));
  source.put(observed({ sessionId: d!, activity: "needsInput" }));
  await page.getByRole("button", { name: "2 agents in other panes need input" }).click();
  const menu = page.getByRole("menu", { name: /Agents that need input in/ });
  await expect.element(menu.getByRole("menuitem")).toHaveLength(2);
  // Pane 1 and pane 2 swap places; the run in pane B is now pane 1.
  shell.workspace.movePane("right");
  await expect.element(menu.getByRole("menuitem", { name: /pane 1/ })).toBeVisible();
  await menu.getByRole("menuitem", { name: /pane 1/ }).click();
  expect(shell.workspace.activeTab?.focused).toBe(paneB);

  // Moving within this tab leaves the other session in its original tab.
  const ref = { observationId: `o${d}`, generation: 1 };
  expect(shell.observedRuns.resolve(ref)).toMatchObject({ tabId: other.id, pane: paneD });
});

it("refuses a gone run without moving focus", async () => {
  const shell = await boot();
  const toasts: string[] = [];
  shell.onToast((message) => toasts.push(message));
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [first] = await sessions(shell, 2);
  const front = shell.workspace.activeTab!;
  source.put(observed({ sessionId: first! }));
  const row = observedRows();
  await expect.element(row).toBeVisible();
  const { activateRun } = await import("./run-activation.ts");
  source.remove(`o${first}`);
  expect(
    activateRun(shell, { kind: "observed", ref: { observationId: `o${first}`, generation: 1 } }),
  ).toBe(false);
  expect(toasts).toContain(RUN_GONE);
  expect(shell.workspace.activeTab?.id).toBe(front.id);
  await expect.element(row).not.toBeInTheDocument();
});

it("silences stale attention and clears indicators on removal and replacement", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  const [a, b] = await sessions(shell, 2);
  const tab = shell.workspace.activeTab!;
  shell.workspace.focusPane(paneIds(tab.root)[0]!);
  source.put(observed({ sessionId: b!, activity: "needsInput", stale: true }));
  const row = agents().getByRole("button", { name: /found in terminal/ });
  await expect.element(row).toHaveAccessibleName(/Unknown\. Last known$/);
  // Stale: grouped as Unknown, and no way to it from the tab as attention.
  await expect.element(agents().getByRole("heading", { name: "Unknown (1)" })).toBeVisible();
  expect(page.getByRole("button", { name: /^Go to / }).elements()).toHaveLength(0);

  // A replacement in pane 1: the old run's icon goes, the new one shows.
  source.replay("replacement", { 1: a! }, 1);
  const strip = page.getByRole("tab").first();
  await expect.element(strip).toHaveAccessibleDescription(/^Unknown/);
  source.replay("replacement", { 1: a! });
  await vi.waitFor(() =>
    expect(shell.observedRuns.getSnapshot().runs.map((run) => run.row.cliId)).toEqual([
      "codex",
      "claude-code",
    ]),
  );
  await expect
    .element(agents().getByRole("button", { name: /Codex, found in terminal/ }))
    .toBeVisible();
  source.reset();
  await expect.element(observedRows()).toHaveLength(0);
  await expect.element(page.getByRole("tab").first()).not.toHaveAccessibleDescription(/Unknown/);
});

it("focuses an observed row by keyboard and opens no action menu for it", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const [first] = await sessions(shell, 1);
  source.put(observed({ sessionId: first!, activity: "working", source: "osc7501" }));
  const row = observedRows();
  await expect.element(row).toBeVisible();
  row.element().focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  expect(page.getByRole("menu").elements()).toHaveLength(0);
  await userEvent.keyboard("{Enter}");
  expect(document.activeElement?.closest("[data-observed-row]")).toBeNull();
});

it("keeps requested terminal focus after Enter on a build shell row in StrictMode and sends x only there", async () => {
  const shell = await boot(fakeAgents, undefined, 1400, source, true);
  shell.workspace.newTab(HOME_TERMINAL);
  const background = shell.workspace.activeTab!;
  shell.workspace.renameTab(background.id, "build shell");
  shell.workspace.newTab(HOME_TERMINAL);
  const [backgroundSession] = await sessions(shell, 2);
  const front = shell.workspace.activeTab!;
  expect(front.id).not.toBe(background.id);
  source.put(observed({ sessionId: backgroundSession! }));
  const row = agents().getByRole("button", {
    name: "build shell. Claude Code, found in terminal. Unknown",
    exact: true,
  });
  await expect.element(row).toBeVisible();
  row.element().focus();
  await userEvent.keyboard("{Enter}");
  expect(shell.workspace.activeTab?.id).toBe(background.id);
  const selected = shell.workspace.terminal(background.focused)!;
  const other = shell.workspace.terminal(front.focused)!;
  await vi.waitFor(() => expect(document.activeElement).toBe(selected.terminal.textarea));
  window.tauminusSentToHost = [];
  await userEvent.keyboard("x");
  await vi.waitFor(() => expect(window.tauminusSentToHost).toEqual(["x"]));
  const shown = (terminal: typeof selected) => {
    const { active } = terminal.terminal.buffer;
    return Array.from(
      { length: active.length },
      (_, at) => active.getLine(at)?.translateToString(true) ?? "",
    ).join("\n");
  };
  await vi.waitFor(() => expect(shown(selected)).toContain("x"));
  expect(shown(other)).not.toContain("x");
});

it("tells a background tab's description of attention in its other panes", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  const background = shell.workspace.activeTab!;
  shell.workspace.renameTab(background.id, "review");
  shell.workspace.focusPane(paneIds(background.root)[0]!);
  shell.workspace.newTab(HOME_TERMINAL);
  const [, b] = await sessions(shell, 3);
  source.put(observed({ sessionId: b!, activity: "needsInput", inputKind: "permission" }));
  const tab = page.getByRole("tab", { name: "review", exact: true });
  await expect
    .element(tab)
    .toHaveAccessibleDescription(/Claude Code in pane 2: Needs input: permission/);
  // Stale evidence calls for no one.
  source.put(observed({ sessionId: b!, activity: "needsInput", stale: true, revision: 2 }));
  await expect.element(tab).not.toHaveAccessibleDescription(/in pane 2/);
});

it("keeps focus on the attention button when its chooser empties and closes", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.split("row");
  shell.workspace.split("row");
  const [, b, c] = await sessions(shell, 3);
  shell.workspace.focusPane(paneIds(shell.workspace.activeTab!.root)[0]!);
  source.put(observed({ sessionId: b!, activity: "needsInput" }));
  source.put(observed({ sessionId: c!, activity: "needsInput" }));
  const choose = page.getByRole("button", { name: "2 agents in other panes need input" });
  await choose.click();
  const menu = page.getByRole("menu", { name: /Agents that need input in/ });
  await expect.element(menu.getByRole("menuitem")).toHaveLength(2);
  source.remove(`o${b}`);
  source.remove(`o${c}`);
  await expect
    .element(menu.getByRole("menuitem", { name: /Go to agent/ }))
    .toHaveAttribute("aria-disabled", "true");
  await userEvent.keyboard("{Escape}");
  await expect.element(menu).not.toBeInTheDocument();
  const button = page.getByRole("button", { name: "No agent in another pane needs input now" });
  await expect.element(button).toHaveFocus();
  await expect.element(button).toHaveAttribute("aria-disabled", "true");
  // Once focus moves on, it goes away.
  shell.workspace.focusPane(paneIds(shell.workspace.activeTab!.root)[0]!);
  await expect.element(button).not.toBeInTheDocument();
});

it("still lists observed runs when the managed list could not load", async () => {
  // The fake's methods keep their own `this`; only the stream refuses.
  const failing = new Proxy(fakeAgents, {
    get(target, key) {
      if (key === "list") return () => Promise.reject(new Error("boom"));
      const value: unknown = Reflect.get(target, key);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  const shell = await boot(failing);
  shell.workspace.newTab(HOME_TERMINAL);
  const [first] = await sessions(shell, 1);
  source.put(observed({ sessionId: first! }));
  await expect.element(agents().getByRole("alert")).toHaveTextContent("boomRetry");
  await expect.element(observedRows()).toHaveLength(1);
});

/** The footer's Needs input button, by its whole name. */
const footer = (name: string) => page.getByRole("button", { name, exact: true });

it("counts a found run that waits once in Needs input, and only focuses it", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind] = await sessions(shell, 2);
  const front = shell.workspace.activeTab!.id;
  await expect.element(footer("Nothing needs attention")).toBeVisible();

  source.put(observed({ sessionId: behind!, activity: "needsInput", inputKind: "permission" }));
  await expect.element(footer("1 needs attention")).toBeVisible();
  await expect
    .element(agents().getByRole("img", { name: "1 needs attention", exact: true }))
    .toBeInTheDocument();
  await footer("1 needs attention").click();
  const popover = page.getByRole("dialog", { name: "Needs input" });
  await expect.element(popover.getByRole("heading", { name: "1 needs attention" })).toBeVisible();
  const entry = popover.getByRole("button", { name: /Claude Code/ });
  await expect.element(entry).toHaveLength(1);
  expect(entry.element().textContent).toContain("Needs input: permission · found in terminal");
  // Its one action: focus its pane, and no menu.
  entry.element().focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  expect(page.getByRole("menu").elements()).toHaveLength(0);
  await entry.click();
  await expect.element(popover).not.toBeInTheDocument();
  expect(shell.workspace.activeTab?.id).not.toBe(front);

  // Stale or gone, it counts no more.
  source.put(observed({ sessionId: behind!, activity: "needsInput", stale: true, revision: 2 }));
  await expect.element(footer("Nothing needs attention")).toBeVisible();
  source.put(observed({ sessionId: behind!, activity: "needsInput", revision: 3 }));
  await expect.element(footer("1 needs attention")).toBeVisible();
  source.remove(`o${behind}`);
  await expect.element(footer("Nothing needs attention")).toBeVisible();
  await footer("Nothing needs attention").click();
  await expect
    .element(
      page
        .getByRole("dialog", { name: "Needs input" })
        .getByRole("button", { name: /Claude Code/ }),
    )
    .toHaveLength(0);
});

it("names the screen rule and its version in Session info, and no text of the screen", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const [first] = await sessions(shell, 1);
  source.put(
    observed({
      sessionId: first!,
      activity: "working",
      source: "screen",
      rule: { id: "esc_cancel_working", version: "2026.06.10.1" },
    }),
  );
  shell.tabs.showSessionInfo(shell.workspace.activeTab!.id);
  const section = page.getByRole("region", { name: "Agent status" });
  const field = (name: string) =>
    [...section.element().querySelectorAll("dt")].find((dt) => dt.textContent === name)
      ?.nextElementSibling?.textContent;
  await vi.waitFor(() => expect(field("Source")).toBe("Screen rules"));
  expect(field("Matched rule")).toBe("esc_cancel_working");
  expect(field("Rule set version")).toBe("2026.06.10.1");
  expect(section.element().querySelector("pre")).toBeNull();
  // A report takes over: no rule is named.
  source.put(observed({ sessionId: first!, source: "osc7501", revision: 2 }));
  await vi.waitFor(() => expect(field("Source")).toBe("OSC 7501"));
  expect(field("Matched rule")).toBeUndefined();
});

it("shows Idle while seen is pending and restores Done if the mark fails", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind, front] = await sessions(shell, 2);
  let fail!: (error: Error) => void;
  const pending = new Promise<void>((_, reject) => {
    fail = reject;
  });
  const seen = vi.spyOn(source, "seen").mockReturnValueOnce(pending);
  source.put(observed({ sessionId: front!, activity: "working" }));
  await expect.element(observedRows()).toHaveAccessibleName(/Working$/);
  const done = { activity: "idle", result: "completed", resultSerial: "1", unseen: true } as const;
  source.put(observed({ sessionId: front!, ...done, revision: 2 }));
  await expect.element(observedRows()).toHaveAccessibleName(/Idle$/);
  expect(agents().getByRole("heading", { name: "Done (1)" }).elements()).toHaveLength(0);
  source.put(observed({ sessionId: behind!, ...done }));
  await expect.element(agents().getByRole("heading", { name: "Done (1)" })).toBeVisible();
  fail(new Error("offline"));
  await expect.element(agents().getByRole("heading", { name: "Done (2)" })).toBeVisible();
  expect(seen).toHaveBeenCalledTimes(1);
});

it("keeps a watched run Idle when the previous result's seen call fails", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const [front] = await sessions(shell, 1);
  let fail!: (error: Error) => void;
  const pending = new Promise<void>((_, reject) => {
    fail = reject;
  });
  const seen = vi.spyOn(source, "seen").mockReturnValueOnce(pending);
  const done = { sessionId: front!, activity: "idle", result: "completed", unseen: true } as const;
  source.put(observed({ ...done, resultSerial: "1" }));
  await expect.element(observedRows()).toHaveAccessibleName(/Idle$/);
  source.put(observed({ ...done, resultSerial: "2", revision: 2 }));
  expect(shell.observedRuns.getSnapshot().runs[0]?.row.unseen).toBe(false);
  await expect.element(observedRows()).toHaveAccessibleName(/Idle$/);
  expect(agents().getByRole("heading", { name: "Done (1)" }).elements()).toHaveLength(0);
  expect(seen.mock.calls).toEqual([[`o${front}`, "1"]]);
  fail(new Error("offline"));
  await vi.waitFor(() => expect(seen).toHaveBeenCalledTimes(2));
  expect(seen.mock.calls[1]).toEqual([`o${front}`, "2"]);
  await expect.element(observedRows()).toHaveAccessibleName(/Idle$/);
});

it("marks a found run's result seen once its pane is on show, and not before", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind, front] = await sessions(shell, 2);
  const seen = vi.spyOn(source, "seen");
  const done = { activity: "idle", result: "completed", resultSerial: "1", unseen: true } as const;
  source.put(observed({ sessionId: behind!, ...done }));
  const row = agents().getByRole("button", { name: /found in terminal/ });
  await expect.element(row).toHaveAccessibleName(/\. Done\. Not opened yet$/);
  await expect.element(agents().getByRole("heading", { name: "Done (1)" })).toBeVisible();
  expect(seen).not.toHaveBeenCalled();

  await row.click();
  await expect.element(row).toHaveAccessibleName(/\. Idle$/);
  expect(seen.mock.calls).toEqual([[`o${behind}`, "1"]]);

  // A result that ends in the pane on show is seen at once.
  source.put(observed({ sessionId: behind!, ...done, resultSerial: "2", revision: 3 }));
  await expect.element(row).toHaveAccessibleName(/\. Idle$/);
  expect(seen.mock.calls.at(-1)).toEqual([`o${behind}`, "2"]);
  expect(front).not.toBe(behind);
});

it("only a live observed notice dismisses Sidebar and takes focus from Search hosts", async () => {
  const lifecycle = new FakeLifecycle();
  const shell = await boot(fakeAgents, lifecycle, 540);
  shell.workspace.newTab(HOME_TERMINAL);
  const pane = shell.workspace.activeTab!.focused;
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind] = await sessions(shell, 2);
  source.put(observed({ sessionId: behind!, observationId: "live", activity: "needsInput" }));
  await vi.waitFor(() => expect(shell.getState().frameMode).toBe("narrow"));
  shell.windowLayout.setNavSheet(true);
  const sidebar = page.getByRole("dialog", { name: "Sidebar" });
  await sidebar.getByRole("button", { name: "More host actions" }).click();
  await page.getByRole("menuitem", { name: "Search hosts" }).click();
  const search = sidebar.getByRole("searchbox", { name: "Search hosts" });
  await expect.element(search).toHaveFocus();
  lifecycle.openObservedNotice("gone", 1);
  await expect.element(search).toHaveFocus();
  lifecycle.openObservedNotice("live", 1);
  await expect.element(sidebar).not.toBeInTheDocument();
  const input = shell.workspace.terminal(pane)!.terminal.textarea!;
  await vi.waitFor(() => expect(document.activeElement).toBe(input));
});

it("focuses the pane of a found run's notice, and nothing once the run is replaced", async () => {
  const lifecycle = new FakeLifecycle();
  const shell = await boot(fakeAgents, lifecycle);
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind] = await sessions(shell, 2);
  const front = shell.workspace.activeTab!.id;
  const toasts: string[] = [];
  shell.onToast((message) => toasts.push(message));
  source.put(observed({ sessionId: behind!, observationId: "o9", generation: 2 }));
  await expect.element(observedRows()).toBeVisible();

  lifecycle.openObservedNotice("o8", 2);
  lifecycle.openObservedNotice("o9", 3);
  expect(shell.workspace.activeTab?.id).toBe(front);
  expect(toasts).toEqual([]);

  lifecycle.openObservedNotice("o9", 2);
  expect(shell.workspace.activeTab?.id).not.toBe(front);
});

it("opens only the latest observed notice once its row reaches the pane", async () => {
  const lifecycle = new FakeLifecycle();
  const shell = await boot(fakeAgents, lifecycle);
  shell.workspace.newTab(HOME_TERMINAL);
  const target = shell.workspace.activeTab!;
  shell.workspace.newTab(HOME_TERMINAL);
  const [behind, front] = await sessions(shell, 2);
  const show = vi.spyOn(shell.savedWorkspaces, "showAgentPane");
  const terminal = shell.workspace.terminal(target.focused)!;
  const attaching = vi.spyOn(terminal, "sessionId", "get").mockReturnValue(undefined);
  lifecycle.openObservedNotice("old", 1);
  lifecycle.openObservedNotice("live", 2);
  source.put(observed({ sessionId: front!, observationId: "old" }));
  const row = observed({ sessionId: behind!, observationId: "live", generation: 2 });
  source.put(row);
  await Promise.resolve();
  expect(show).not.toHaveBeenCalled();
  attaching.mockRestore();
  shell.workspace.renameTab(target.id, "attached");
  const input = terminal.terminal.textarea!;
  await vi.waitFor(() => expect(document.activeElement).toBe(input));
  source.put({ ...row, revision: 2 });
  expect(show).toHaveBeenCalledTimes(1);
});

it.each(["focus", "replacement"] as const)(
  "drops a pending observed notice after a newer %s",
  async (change) => {
    const lifecycle = new FakeLifecycle();
    const shell = await boot(fakeAgents, lifecycle);
    shell.workspace.newTab(HOME_TERMINAL);
    shell.workspace.newTab(HOME_TERMINAL);
    const [behind] = await sessions(shell, 2);
    const front = shell.workspace.activeTab!.id;
    lifecycle.openObservedNotice("old", 1);
    if (change === "focus")
      agents().getByRole("button", { name: "Group agents by host" }).element().focus();
    source.put(observed({ sessionId: behind!, observationId: "old" }));
    if (change === "replacement") {
      source.remove("old");
      source.put(observed({ sessionId: behind!, observationId: "next", generation: 2 }));
    }
    await Promise.resolve();
    expect(shell.workspace.activeTab?.id).toBe(front);
  },
);

it("leads its group with an unseen found run and marks it not opened yet, until seen", async () => {
  const shell = await boot();
  expect(
    shell.tabs.openPlainAgent(
      { cli: "codex", hostId: null, projectId: null, folder: null, executable: null, args: [] },
      "Codex",
      "This computer",
    ).ok,
  ).toBe(true);
  shell.workspace.newTab(HOME_TERMINAL);
  shell.workspace.newTab(HOME_TERMINAL);
  const [, behind] = await sessions(shell, 3);
  fakeAgents.report(fakeAgents.rows()[0]!.key, {
    activity: "needsInput",
    inputKind: "permission",
  });
  const failed = { activity: "idle", result: "failed", resultSerial: "1", unseen: true } as const;
  source.put(observed({ sessionId: behind!, ...failed }));

  const found = () =>
    [...agents().element().querySelectorAll("button[data-flyout-row]")].map((row) =>
      row.hasAttribute("data-observed-row"),
    );
  const row = observedRows();
  const weight = () => getComputedStyle(row.element().querySelector(".truncate")!).fontWeight;
  await expect.element(agents().getByRole("heading", { name: "Needs input (2)" })).toBeVisible();
  await expect.element(row).toHaveAccessibleName(/\. Failed\. Not opened yet$/);
  expect(weight()).toBe("600");
  expect(found()).toEqual([true, false]);
  await agents().getByRole("button", { name: "Group agents by host" }).click();
  await vi.waitFor(() => expect(found()).toEqual([true, false]));
  await agents().getByRole("button", { name: "Group agents by status" }).click();

  // Seen rows keep the managed one first.
  source.put(
    observed({ sessionId: behind!, ...failed, activity: "needsInput", unseen: false, revision: 2 }),
  );
  await expect.element(row).not.toHaveAccessibleName(/Not opened yet/);
  expect(weight()).toBe("500");
  expect(found()).toEqual([false, true]);
});

const plain = (shell: Workbench) =>
  expect(
    shell.tabs.openPlainAgent(
      { cli: "codex", hostId: null, projectId: null, folder: null, executable: null, args: [] },
      "Codex",
      "This computer",
    ).ok,
  ).toBe(true);

it("keeps the count in the open palette in step with observed runs", async () => {
  const shell = await boot();
  plain(shell);
  shell.workspace.newTab(HOME_TERMINAL);
  const [, found] = await sessions(shell, 2);
  fakeAgents.report(fakeAgents.rows()[0]!.key, {
    activity: "needsInput",
    inputKind: "permission",
  });
  source.put(observed({ sessionId: found!, activity: "needsInput", inputKind: "permission" }));
  shell.setPaletteOpen(true);
  await page.getByRole("combobox", { name: "Search commands" }).fill("Needs input");
  const option = page.getByRole("option", { name: /^Needs input/ });
  await expect.poll(() => option.element().textContent).toBe("Needs input2 need attention");
  source.put(observed({ sessionId: found!, activity: "working", revision: 2 }));
  await expect.poll(() => option.element().textContent).toBe("Needs input1 needs attention");
  source.put(observed({ sessionId: found!, activity: "needsInput", revision: 3 }));
  await expect.poll(() => option.element().textContent).toBe("Needs input2 need attention");
});

it("says last known once on the mark of a stale idle run found in a terminal", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const [sessionId] = await sessions(shell, 1);
  source.put(observed({ sessionId: sessionId!, activity: "idle", stale: true }));

  const mark = observedRows().getByRole("img", { name: "Unknown. Last known", exact: true });
  await expect.element(mark).toHaveAttribute("data-tip", "Last known");
});

it("says last known once on the mark of a started agent with a stale unseen failure", async () => {
  const shell = await boot();
  plain(shell);
  shell.workspace.newTab(HOME_TERMINAL);
  await sessions(shell, 2);
  const { key } = fakeAgents.rows()[0]!;
  fakeAgents.report(key, { activity: "idle", result: "failed" });
  fakeAgents.loseLink(key.hostId);

  const row = agents().getByRole("button", { name: /Codex.*Not opened yet/ });
  const mark = row.getByRole("img", { name: "Unknown. Last known", exact: true });
  await expect.element(mark).toHaveAttribute("data-tip", "Last known");
});

it("says last known once on a row that loses its link while cancelling a request", async () => {
  const shell = await boot();
  plain(shell);
  await sessions(shell, 1);
  const { key } = fakeAgents.rows()[0]!;
  fakeAgents.report(key, { activity: "needsInput", inputKind: "permission" });
  const store = shell.agentSessions!;
  await store.cancel(key, vi.fn());
  fakeAgents.loseLink(key.hostId);

  const row = agents().getByRole("button", { name: /Codex.*Last known/ });
  await expect.element(row).toHaveAccessibleName(/\. Unknown\. Last known$/);
  expect(store.getSnapshot().rows[0]?.cancelling).toBe(true);
});

/** The size and fill of each request's status mark in `within`. */
const marks = (within: Element) =>
  ["Needs input: permission", "Failed", "Needs input: question"].map((name) => {
    const svg = within.querySelector(`[role="img"][aria-label="${name}"] svg`);
    // Layout size: the popover may still be scaling in.
    const box = svg && getComputedStyle(svg);
    return box && [parseFloat(box.width), parseFloat(box.height), svg.getAttribute("fill")];
  });

it("marks the status of both sources in Needs input as the list does", async () => {
  const shell = await boot();
  plain(shell);
  plain(shell);
  shell.workspace.newTab(HOME_TERMINAL);
  const [, , found] = await sessions(shell, 3);
  const [asks, failed] = fakeAgents.rows().map((row) => row.key);
  fakeAgents.report(asks!, { activity: "needsInput", inputKind: "permission" });
  fakeAgents.report(failed!, { activity: "idle", result: "failed" });
  source.put(observed({ sessionId: found!, activity: "needsInput", inputKind: "question" }));

  const expected = [
    [8, 8, "currentColor"],
    [12, 12, "currentColor"],
    [8, 8, "currentColor"],
  ];
  await expect.element(agents().getByRole("heading", { name: "Needs input (3)" })).toBeVisible();
  expect(marks(agents().element())).toEqual(expected);
  await page.getByRole("button", { name: "3 need attention" }).click();
  const popover = page.getByRole("dialog", { name: "Needs input" });
  await expect.element(popover).toBeVisible();
  expect(marks(popover.element())).toEqual(expected);
});

/** Opens Needs input from the status bar and gives its Running sessions. */
async function runningSessions() {
  await page.getByRole("button", { name: "Nothing needs attention" }).click();
  return page
    .getByRole("dialog", { name: "Needs input" })
    .getByRole("region", { name: "Running sessions" });
}
it("lists the working agents of both sources in Running sessions with their marks", async () => {
  const shell = await boot();
  plain(shell);
  const agentTab = shell.workspace.getSnapshot().tabs[0]!;
  shell.workspace.newTab(HOME_TERMINAL);
  const typed = shell.workspace.activeTab!;
  shell.workspace.newTab(HOME_TERMINAL);
  const front = shell.workspace.activeTab!;
  const [, found] = await sessions(shell, 3);
  fakeAgents.report(fakeAgents.rows()[0]!.key, { activity: "working" });
  source.put(observed({ sessionId: found!, cliId: "codex", activity: "working" }));
  await expect.element(page.getByRole("button", { name: "Nothing needs attention" })).toBeVisible();

  let running = await runningSessions();
  const rows = running.getByRole("button");
  await vi.waitFor(() => expect(rows.elements()).toHaveLength(2));
  const working = () => running.element().querySelectorAll('[role="img"][aria-label="Working"]');
  expect(working()).toHaveLength(2);
  expect(running.element().querySelectorAll(".tm-spinner")).toHaveLength(2);
  // Neither counts as attention.
  await expect
    .element(page.getByRole("heading", { name: "Nothing needs attention" }))
    .toBeVisible();

  // Reduced motion keeps both marks, still.
  document.documentElement.setAttribute("data-motion", "reduced");
  for (const mark of running.element().querySelectorAll(".tm-spinner")) {
    expect(getComputedStyle(mark.querySelector(".tm-spinner-mark")!).display).toBe("block");
    expect(getComputedStyle(mark.querySelector(".tm-spinner-arc")!).display).toBe("none");
  }
  document.documentElement.removeAttribute("data-motion");

  // Each row opens its own pane.
  await running.getByRole("button", { name: /found in terminal/ }).click();
  expect(shell.workspace.activeTab?.id).toBe(typed.id);
  shell.workspace.activateTab(front.id);
  running = await runningSessions();
  const managed = running
    .getByRole("button")
    .elements()
    .find((row) => !/found in terminal/.test(row.textContent ?? ""));
  await userEvent.click(managed!);
  expect(shell.workspace.activeTab?.id).toBe(agentTab.id);
});

it("keeps both running actions while Codex cancellation waits for confirmation", async () => {
  const shell = await boot();
  plain(shell);
  const managed = shell.workspace.activeTab!;
  shell.workspace.newTab(HOME_TERMINAL);
  const typed = shell.workspace.activeTab!;
  shell.workspace.newTab(HOME_TERMINAL);
  const [, found] = await sessions(shell, 3);
  const { key } = fakeAgents.rows()[0]!;
  fakeAgents.report(key, { activity: "working" });
  source.put(observed({ sessionId: found!, cliId: "opencode", activity: "working" }));
  await expect.element(agents().getByRole("heading", { name: "Working (2)" })).toBeVisible();
  await agents()
    .getByRole("button", { name: /^Actions for/ })
    .click();
  await page.getByRole("menuitem", { name: "Cancel task" }).click();
  await expect.element(agents().getByRole("img", { name: "Working. Cancelling…" })).toBeVisible();
  await expect.element(agents().getByRole("heading", { name: "Working (2)" })).toBeVisible();

  const running = await runningSessions();
  await expect.element(running.getByRole("button")).toHaveLength(2);
  await expect
    .element(page.getByRole("heading", { name: "Nothing needs attention" }))
    .toBeVisible();
  await running.getByRole("button", { name: /OpenCode.*found in terminal/ }).click();
  expect(shell.workspace.activeTab?.id).toBe(typed.id);
  const reopened = await runningSessions();
  await reopened.getByRole("button", { name: /Codex.*Cancelling…/ }).click();
  expect(shell.workspace.activeTab?.id).toBe(managed.id);
  fakeAgents.report(key, { activity: "idle", result: "cancelled" });
  const remaining = await runningSessions();
  await expect.element(remaining.getByRole("button")).toHaveLength(1);
  await expect.element(remaining.getByRole("button", { name: /OpenCode/ })).toBeVisible();
});

it("shows the kind of a found run's request on a touch row", async () => {
  const shell = await boot();
  shell.workspace.newTab(HOME_TERMINAL);
  const [found] = await sessions(shell, 1);
  source.put(observed({ sessionId: found!, activity: "needsInput", inputKind: "permission" }));
  await expect.element(observedRows()).toBeVisible();
  await render(
    <ul>
      <ObservedAgentRow
        run={shell.observedRuns.getSnapshot().runs[0]!}
        rowId="touch"
        shell={shell}
        phone
      />
    </ul>,
  );
  const row = document.getElementById("touch")!;
  await expect.element(page.elementLocator(row).getByText("permission")).toBeVisible();
});
