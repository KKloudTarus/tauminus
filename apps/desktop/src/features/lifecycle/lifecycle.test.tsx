// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { tooltipText } from "@/design/Tooltip.tsx";
import { resetTheme } from "@/design/test-support.tsx";
import { SettingsDialog } from "@/features/settings-dialog/SettingsDialog.tsx";
import { NO_TRAY_CLOSE_REASON } from "@/features/settings-dialog/catalog.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type {
  HostView,
  LinkView,
  SessionClient,
  SettingsClient,
  TerminalSession,
  TransferView,
} from "@/ipc/index.ts";

import { QuitDialog } from "./QuitDialog.tsx";
import { computeQuitImpact } from "./quit-impact.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  resetTheme();
});

function makeHost(id: string, label: string): HostView {
  return {
    id,
    label,
    address: `${label}.example`,
    group: null,
    tags: [],
    settings: {},
    target: null,
    problem: null,
    guarded: false,
    forwardsAgent: false,
    forwards: [],
    startup: [],
    protocol: "ssh",
    joinsTmux: false,
    tmuxTabs: false,
  };
}

function makeFakeSessions() {
  let nextId = 1;
  const closed: number[] = [];
  const client: SessionClient = {
    async localShells() {
      return [];
    },
    async open(): Promise<TerminalSession> {
      const id = nextId++;
      return {
        id,
        async write() {},
        async writeBytes() {},
        async resize() {},
        async acknowledge() {},
        async close() {
          closed.push(id);
        },
      };
    },
  };
  return { client, closed };
}

function makeShell(
  options: {
    trayAvailable?: boolean;
    linuxTrayFallback?: boolean;
    settings?: SettingsClient;
  } = {},
) {
  const settings = options.settings ?? fakeSettings();
  const { client: sessions, closed } = makeFakeSessions();
  let closeChoice: "tray" | "quit" = "tray";
  let minChoice: "taskbar" | "tray" = "taskbar";

  const lifecycle = new FakeLifecycle({
    trayAvailable: options.trayAvailable ?? true,
    linuxTrayFallback: options.linuxTrayFallback ?? false,
    closeSetting: () => closeChoice,
    minimizeSetting: () => minChoice,
  });

  const shell = new AppShell({
    sessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    userAgent: "Mozilla/5.0 (X11; Linux x86_64)",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
    settings,
    lifecycle,
  });

  shell.subscribe(() => {
    closeChoice = shell.settings.closeBehavior;
    minChoice = shell.settings.minimizeBehavior;
  });
  shells.push(shell);
  return { shell, lifecycle, settings, closed };
}

function asHtml(el: Element): HTMLElement {
  if (!(el instanceof HTMLElement)) throw new Error("expected an HTMLElement");
  return el;
}

describe("window lifecycle, tray, Close and Quit (#145)", () => {
  it("Close with the default setting hides the window, keeps sessions and shows the tray icon", async () => {
    const { shell, lifecycle, closed } = makeShell();
    await shell.settings.load();
    await shell.newLocalTerminal();

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));

    await expect.poll(() => lifecycle.windowState).toBe("tray");
    expect(lifecycle.trayIconVisible).toBe(true);
    expect(closed).toHaveLength(0);
    expect(shell.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("restoring from the tray shows the same tabs and panes", async () => {
    const { shell, lifecycle } = makeShell();
    await shell.settings.load();
    await shell.newLocalTerminal();
    await shell.newLocalTerminal();
    const beforeTabs = shell.workspace.getSnapshot().tabs.map((t) => ({
      id: t.id,
      focused: t.focused,
    }));

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));
    await expect.poll(() => lifecycle.windowState).toBe("tray");

    lifecycle.triggerTrayShow();
    await expect.poll(() => lifecycle.windowState).toBe("open");

    const afterTabs = shell.workspace.getSnapshot().tabs.map((t) => ({
      id: t.id,
      focused: t.focused,
    }));
    expect(afterTabs).toEqual(beforeTabs);
  });

  it("Quit dialog lists counts for local tabs, forwards, transfers and plain SSH sessions per host", async () => {
    const staging = makeHost("h-staging", "staging");
    const edge = makeHost("h-edge", "edge");
    const transfer: TransferView = {
      id: 1,
      session: 1,
      direction: "upload",
      name: "bundle.tar.gz",
      source: "/tmp/bundle.tar.gz",
      destination: "/srv/bundle.tar.gz",
      done: 50,
      total: 100,
      resumedFrom: null,
      status: { kind: "transferring" },
      note: null,
      stopping: false,
      resume: null,
      speed: 10,
      secondsLeft: 5,
      leftover: null,
      cleaning: false,
      revision: 1,
    };

    const impact = computeQuitImpact({
      tabs: [
        {
          id: "t1",
          host: null,
          project: "home",
          kind: "terminal",
          root: { kind: "pane", id: "p1" },
          focused: "p1",
        },
        {
          id: "t2",
          host: null,
          project: "home",
          kind: "agent",
          root: { kind: "pane", id: "p2" },
          focused: "p2",
        },
        {
          id: "t3",
          host: "h-staging",
          project: "api",
          kind: "terminal",
          root: {
            kind: "split",
            id: "s1",
            direction: "row",
            sizes: [0.5, 0.5],
            children: [
              { kind: "pane", id: "p3" },
              { kind: "pane", id: "p4" },
            ],
          },
          focused: "p3",
        },
        {
          id: "t4",
          host: "h-edge",
          project: "web",
          kind: "terminal",
          root: { kind: "pane", id: "p5" },
          focused: "p5",
        },
      ],
      specOf: (paneId) => {
        if (paneId === "p1" || paneId === "p2") return { kind: "local", project: "home" };
        if (paneId === "p3" || paneId === "p4") {
          return {
            kind: "host",
            hostId: "h-staging",
            label: "staging",
            target: {
              destination: { host: "staging.example", port: 22, user: "dev" },
              route: { kind: "direct" },
            },
          };
        }
        return {
          kind: "host",
          hostId: "h-edge",
          label: "edge",
          target: {
            destination: { host: "edge.example", port: 22, user: "dev" },
            route: { kind: "direct" },
          },
        };
      },
      hosts: [staging, edge],
      links: new Map(),
      inventory: new Map(),
      activeForwards: 2,
      transfers: [transfer],
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    await expect.element(page.getByText("2 local terminal and agent tabs")).toBeVisible();
    await expect.element(page.getByText("2 active port forwards")).toBeVisible();
    await expect.element(page.getByText("1 running SFTP transfer")).toBeVisible();
    await expect.element(page.getByText("2 plain SSH sessions on staging")).toBeVisible();
    await expect.element(page.getByText("1 plain SSH session on edge")).toBeVisible();
  });

  it("an offline tmux host reads 'last seen <time>, state unknown until reconnect'", async () => {
    const devBox = makeHost("h-dev", "dev-box");
    const prodBox = makeHost("h-prod", "prod-box");
    const impact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [devBox, prodBox],
      links: new Map<string, LinkView>([
        ["h-dev", { kind: "connected" }],
        ["h-prod", { kind: "unreachable", sinceMs: 1_700_000_000_000, reason: "timeout" }],
      ]),
      inventory: new Map([
        [
          "h-dev",
          {
            scanning: false,
            error: undefined,
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4" }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              failure: null,
            },
          },
        ],
        [
          "h-prod",
          {
            scanning: false,
            error: undefined,
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4" }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              failure: null,
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
      formatTime: () => "14:32",
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    await expect.element(page.getByText("dev-box: tmux session keeps running")).toBeVisible();
    await expect
      .element(page.getByText("prod-box: last seen 14:32, state unknown until reconnect"))
      .toBeVisible();
  });

  it("Keep running has focus and Quit is the danger button", async () => {
    const impact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [],
      links: new Map(),
      inventory: new Map(),
      activeForwards: 0,
      transfers: [],
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);

    const keepRunning = page.getByRole("button", { name: "Keep running" });
    const quitBtn = page.getByRole("button", { name: "Quit tauminus" });

    await expect.element(keepRunning).toHaveFocus();
    expect(quitBtn.element().className).toContain("tm-btn-danger");
  });

  it("window control tooltips match the setting in effect", async () => {
    const { shell, settings } = makeShell();
    await shell.settings.load();

    await render(<Root shell={shell} />);
    const closeDefault = asHtml(page.getByRole("button", { name: "Close to tray" }).element());
    const minDefault = asHtml(page.getByRole("button", { name: "Minimize" }).element());
    expect(tooltipText(closeDefault)).toBe("Close to tray");
    expect(tooltipText(minDefault)).toBe("Minimize");

    await settings.set("workspace.closeButton", "quit");
    const updated = await settings.set("workspace.minimizeButton", "tray");
    shell.settings.take(updated);

    await expect.element(page.getByRole("button", { name: "Quit Tauminus" })).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Minimize to tray" })).toBeVisible();
    expect(tooltipText(asHtml(page.getByRole("button", { name: "Quit Tauminus" }).element()))).toBe(
      "Quit Tauminus",
    );
    expect(
      tooltipText(asHtml(page.getByRole("button", { name: "Minimize to tray" }).element())),
    ).toBe("Minimize to tray");
  });

  it("tray menu has Show and Quit which opens the same Quit dialog", async () => {
    const { shell, lifecycle } = makeShell();
    await shell.settings.load();

    expect(lifecycle.trayMenu).toEqual(["Show", "Quit"]);

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));
    await expect.poll(() => lifecycle.windowState).toBe("tray");

    lifecycle.triggerTrayQuit();

    await expect.poll(() => lifecycle.windowState).toBe("open");
    await expect.element(page.getByRole("dialog", { name: "Quit tauminus?" })).toBeVisible();
  });

  it("on Linux without a tray Close falls back to minimize and Settings says so", async () => {
    const { shell, lifecycle, settings } = makeShell({
      trayAvailable: false,
      linuxTrayFallback: true,
    });
    await shell.settings.load();

    const mounted = await render(<Root shell={shell} />);
    await expect.poll(() => shell.getState().lifecycleStatus.trayAvailable).toBe(false);

    const group = page.getByRole("group", { name: "Window" }).element();
    const closeBtn = group.querySelectorAll("button")[2]!;
    expect(tooltipText(closeBtn)).toBe("Minimize");

    closeBtn.click();
    await expect.poll(() => lifecycle.windowState).toBe("minimized");

    await mounted.unmount();
    await render(
      <SettingsDialog
        client={settings}
        hosts={[]}
        group="workspace"
        trayAvailable={false}
        onClose={() => {}}
      />,
    );
    await expect.element(page.getByText(new RegExp(NO_TRAY_CLOSE_REASON))).toBeVisible();
  });
});
