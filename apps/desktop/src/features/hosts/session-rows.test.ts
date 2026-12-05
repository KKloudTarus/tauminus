// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView, SessionInventoryView } from "@/ipc/index.ts";

import type { HostInventory, InventorySnapshot } from "./inventory-store.ts";
import { sessionKey } from "./inventory-store.ts";
import { MAX_SESSION_ROWS, PROJECT_GONE, hostSessions, indexSessions } from "./session-rows.ts";

type Session = SessionInventoryView["sessions"][number];

function session(id: string, name: string, placement: Session["placement"], windows = 1): Session {
  return {
    runtime: "tmux",
    instance: "tmux:1:2",
    id,
    witness: 1_700_000_000,
    name,
    attached: 0,
    windows: Array.from({ length: windows }, (_, index) => ({
      index,
      name: "sh",
      panes: 1,
      startDir: "/srv/api",
      currentDir: "/srv/api",
    })),
    placement,
  };
}

const inProject = (projectId: string): Session["placement"] => ({
  kind: "project",
  projectId,
  confirmed: false,
});
const waiting = (reason: string): Session["placement"] => ({ kind: "unassigned", reason });

function view(sessions: Session[]): SessionInventoryView {
  return {
    scanning: false,
    scannedMs: 1,
    runtimes: [],
    sessions,
    skipped: 0,
    unassigned: null,
    new: 0,
    failure: null,
  };
}

const NONE: ReadonlySet<string> = new Set();
const PROJECTS = new Set(["api", "web"]);

describe("hostSessions", () => {
  it("proposes a session under the project that takes it and lists the others with their reason", () => {
    const rows = hostSessions(
      "dev",
      view([
        session("$0", "build", inProject("api"), 3),
        session("$1", "scratch", waiting("Window 0 is outside every project")),
        session("$2", "docs", waiting("Windows span 2 projects")),
      ]),
      PROJECTS,
      NONE,
    );
    expect(rows?.proposed.get("api")).toEqual([
      expect.objectContaining({ name: "build", windows: 3, host: "dev", id: "$0" }),
    ]);
    expect(rows?.unassigned.map((s) => [s.name, s.reason])).toEqual([
      ["scratch", "Window 0 is outside every project"],
      ["docs", "Windows span 2 projects"],
    ]);
    expect(rows?.more).toBe(0);
  });

  it("leaves a session that is open as a tab to the tab", () => {
    const open = new Set([sessionKey("dev", "tmux:1:2", "$0")]);
    const rows = hostSessions(
      "dev",
      view([session("$0", "build", inProject("api")), session("$1", "x", waiting("why"))]),
      PROJECTS,
      open,
    );
    expect(rows?.proposed.size).toBe(0);
    expect(rows?.unassigned.map((s) => s.id)).toEqual(["$1"]);
  });

  it("keeps a session whose project left the list waiting, with that reason", () => {
    const rows = hostSessions(
      "dev",
      view([session("$0", "build", inProject("gone"))]),
      PROJECTS,
      NONE,
    );
    expect(rows?.proposed.size).toBe(0);
    expect(rows?.unassigned[0]?.reason).toBe(PROJECT_GONE);
  });

  it("has nothing to show for a host with no session", () => {
    expect(hostSessions("dev", view([]), PROJECTS, NONE)).toBeUndefined();
  });

  it("cuts a long list at the cap and counts the rest", () => {
    const many = Array.from({ length: MAX_SESSION_ROWS + 40 }, (_, i) =>
      session(`$${i}`, `s${i}`, waiting("why")),
    );
    const rows = hostSessions("dev", view(many), PROJECTS, NONE);
    expect(rows?.unassigned).toHaveLength(MAX_SESSION_ROWS);
    expect(rows?.more).toBe(40);
    // A session that is open takes no room under the cap.
    const open = new Set([sessionKey("dev", "tmux:1:2", "$0")]);
    const some = hostSessions("dev", view(many), PROJECTS, open, 10);
    expect(some?.unassigned).toHaveLength(10);
    expect(some?.more).toBe(MAX_SESSION_ROWS + 40 - 1 - 10);
  });

  it("shows control and bidi characters of a name as text and cuts a long one", () => {
    const rows = hostSessions(
      "dev",
      view([session("$0", `a‮b\u001b[2Jc${"x".repeat(200)}`, waiting("y\nz"))]),
      PROJECTS,
      NONE,
    );
    const only = rows?.unassigned[0];
    expect(only?.name).toContain("<U+202E>");
    expect(only?.name).not.toContain("\u001b");
    expect(only?.name.length).toBeLessThanOrEqual(128);
    expect(only?.name).toContain("\u2026");
    expect(only?.reason).toBe("y z");
  });
});

const state = (v: SessionInventoryView | undefined): HostInventory => ({
  scanning: false,
  view: v,
  error: undefined,
  seen: new Set(),
});

const project = (id: string, host: string | null): ProjectView => ({
  id,
  host,
  hostKnown: true,
  path: `/srv/${id}`,
  name: id,
  origin: { kind: "manual" },
  order: 0,
  home: false,
});

describe("indexSessions", () => {
  const inventory: InventorySnapshot = new Map([
    ["dev", state(view([session("$0", "build", inProject("api"))]))],
    ["web", state(view([session("$0", "other", inProject("api"))]))],
    ["none", state(undefined)],
  ]);

  it("places a session only among the projects of its own host", () => {
    const index = indexSessions(inventory, [project("api", "dev")], NONE, true);
    expect(index.get("dev")?.proposed.get("api")).toHaveLength(1);
    // Host web has no project `api`: its session waits.
    expect(index.get("web")?.proposed.size).toBe(0);
    expect(index.get("web")?.unassigned[0]?.reason).toBe(PROJECT_GONE);
    expect(index.has("none")).toBe(false);
  });

  it("shows nothing until the projects were read", () => {
    expect(indexSessions(inventory, [], NONE, false).size).toBe(0);
  });
});
