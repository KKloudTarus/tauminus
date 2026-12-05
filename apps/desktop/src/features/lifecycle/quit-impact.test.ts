// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { HostInventory } from "@/features/hosts/inventory-store.ts";
import type { HostView, LinkView, SessionInventoryView } from "@/ipc/index.ts";

import { computeQuitImpact } from "./quit-impact.ts";

const host: HostView = {
  id: "gpu",
  label: "gpu",
  address: "gpu.example",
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
};

const terminal = (id: string): SessionInventoryView["sessions"][number] => ({
  runtime: "herdr",
  instance: "herdr:core",
  id,
  witness: 1,
  name: id,
  attached: 0,
  space: "s1",
  metadataUnavailable: false,
  windows: [],
  placement: { kind: "unassigned", reason: "Window 0 is outside every project" },
});

function impact(herdr: SessionInventoryView["runtimes"][number]) {
  const view: SessionInventoryView = {
    scanning: false,
    scannedMs: 1_700_000_000_000,
    // The tmux scan beside it succeeded: the inventory has no failure.
    runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }, herdr],
    sessions: [terminal("t1"), terminal("t2")],
    skipped: 0,
    unassigned: 2,
    new: 0,
    spaces: [],
    failure: null,
  };
  const inventory: HostInventory = { scanning: false, view, error: undefined, seen: new Set() };
  // The core crashed: the connection's own snapshot no longer lists Herdr.
  const link: LinkView = { kind: "connected", observedMs: 1 };
  return computeQuitImpact({
    tabs: [],
    specOf: () => undefined,
    hosts: [host],
    links: new Map([[host.id, link]]),
    inventory: new Map([[host.id, inventory]]),
    activeForwards: 0,
    transfers: [],
    formatTime: () => "16:45",
  });
}

describe("a Herdr core whose last read failed", () => {
  it("is never said to keep its sessions running; their state is unknown", () => {
    const failed = impact({
      kind: "herdr",
      state: "unconfirmed",
      version: "0.1.22",
      reason: "The last read of this runtime failed",
    });
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual([
      expect.objectContaining({
        hostId: "gpu",
        runtime: "herdr",
        text: expect.stringMatching(/state unknown/u),
      }),
    ]);
  });

  it("keeps its sessions running once a read confirms the core again", () => {
    const read = impact({ kind: "herdr", state: "running", version: "0.1.22", reason: null });
    expect(read.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });
});
