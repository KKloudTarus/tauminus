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

const SCANNED_MS = 1_700_000_000_000;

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

type HerdrFact = SessionInventoryView["runtimes"][number];

const unconfirmed: HerdrFact = {
  kind: "herdr",
  state: "unconfirmed",
  version: "0.1.22",
  reason: "The last read of this runtime failed",
};

// The core crashed: by default the connection's own snapshot no longer lists Herdr.
function impact(
  herdr: HerdrFact,
  {
    link = { kind: "connected", observedMs: 1 },
    sessions = [terminal("t1"), terminal("t2")],
  }: { link?: LinkView; sessions?: SessionInventoryView["sessions"] } = {},
) {
  const view: SessionInventoryView = {
    scanning: false,
    scannedMs: SCANNED_MS,
    // The tmux scan beside it succeeded: the inventory has no failure.
    runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }, herdr],
    sessions,
    skipped: 0,
    unassigned: sessions.length,
    new: 0,
    spaces: [],
    failure: null,
  };
  const inventory: HostInventory = { scanning: false, view, error: undefined, seen: new Set() };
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

const unknownHerdr = [
  expect.objectContaining({
    hostId: "gpu",
    runtime: "herdr",
    text: expect.stringMatching(/state unknown/u),
  }),
];

describe("a Herdr core whose last read failed", () => {
  it("is never said to keep its sessions running; their state is unknown", () => {
    const failed = impact(unconfirmed);
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual(unknownHerdr);
  });

  it("keeps its sessions running once a read confirms the core again", () => {
    const read = impact({ kind: "herdr", state: "running", version: "0.1.22", reason: null });
    expect(read.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });
});

describe("a Herdr read newer than the connection snapshot", () => {
  // Connected while Herdr ran: the snapshot still lists it, and it is older than the scan.
  const connectedWithHerdr: LinkView = {
    kind: "connected",
    runtimes: ["herdr"],
    observedMs: SCANNED_MS - 1,
  };

  it("that failed outranks the snapshot; the rows stay last-known", () => {
    const failed = impact(unconfirmed, { link: connectedWithHerdr });
    expect(failed.keeping).toEqual([]);
    expect(failed.unknown).toEqual(unknownHerdr);
  });

  it("that found no core outranks the snapshot; nothing is kept", () => {
    const absent = impact(
      { kind: "herdr", state: "absent", version: null, reason: null },
      { link: connectedWithHerdr, sessions: [] },
    );
    expect(absent.keeping).toEqual([]);
    expect(absent.unknown).toEqual([]);
  });

  it("is outranked by a snapshot taken after it", () => {
    const later: LinkView = { ...connectedWithHerdr, observedMs: SCANNED_MS + 1 };
    const failed = impact(unconfirmed, { link: later });
    expect(failed.keeping).toEqual([{ hostId: "gpu", hostName: "gpu", runtime: "herdr" }]);
  });
});
