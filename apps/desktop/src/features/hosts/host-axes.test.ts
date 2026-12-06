// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { SessionInventoryView } from "@/ipc/index.ts";

import { hostAxes, observedAt } from "./host-axes.ts";
import type { HostInventory } from "./inventory-store.ts";

const at = (hours: number, minutes: number) => new Date(2026, 11, 6, hours, minutes).getTime();
const nowMs = at(15, 0);

function scanned(ms: number, runtimes: SessionInventoryView["runtimes"]): HostInventory {
  return {
    scanning: false,
    error: undefined,
    seen: new Set(),
    view: {
      scanning: false,
      scannedMs: ms,
      runtimes,
      sessions: [],
      skipped: 0,
      unassigned: null,
      new: 0,
      failure: null,
      spaces: [],
    },
  };
}

describe("hostAxes", () => {
  it("reads This computer as local and live", () => {
    expect(hostAxes({ protocol: null, link: undefined, nowMs })).toEqual({
      connection: "Local",
      runtime: "Local shells",
      freshness: "Live",
    });
  });

  it("keeps the runtime and its read time after a disconnect, as Unverifiable and Cached", () => {
    const live = hostAxes({
      protocol: "ssh",
      link: { kind: "connected", runtimes: ["herdr", "tmux"], observedMs: at(14, 32) },
      lastLiveMs: at(14, 32),
      nowMs,
    });
    expect(live).toEqual({
      connection: "Connected",
      runtime: "Running Herdr and tmux",
      freshness: "Live, read at 14:32",
    });
    const lost = hostAxes({
      protocol: "ssh",
      link: { kind: "unreachable", sinceMs: at(14, 40), reason: "Connection refused" },
      lastLiveMs: at(14, 32),
      lastConfirmed: { runtime: "herdr", observedMs: at(14, 32) },
      nowMs,
    });
    expect(lost).toEqual({
      connection: "Unreachable since 14:40: Connection refused",
      runtime: "Unverifiable, last seen running Herdr",
      freshness: "Cached at 14:32",
    });
  });

  it("changes connection alone while reconnecting with the same cached facts", () => {
    const base = { protocol: "ssh", lastLiveMs: at(14, 32), nowMs } as const;
    const first = hostAxes({
      ...base,
      link: { kind: "reconnecting", attempt: 1, retryAtMs: null },
    });
    const second = hostAxes({
      ...base,
      link: { kind: "reconnecting", attempt: 2, retryAtMs: at(14, 45) },
    });
    expect(first.connection).toBe("Reconnecting, attempt 1");
    expect(second.connection).toBe("Reconnecting, attempt 2, next try 14:45");
    expect(second.runtime).toBe(first.runtime);
    expect(second.freshness).toBe(first.freshness);
  });

  it("keeps Connected when the host state cannot be read and reports it on the runtime axis", () => {
    expect(
      hostAxes({
        protocol: "ssh",
        link: { kind: "stateUnavailable", reason: "Current remote state is unavailable." },
        lastLiveMs: at(9, 5),
        nowMs,
      }),
    ).toEqual({
      connection: "Connected",
      runtime: "Check failed: Current remote state is unavailable.",
      freshness: "Cached at 09:05",
    });
  });

  it("reports a runtime that needs an update on a connected host", () => {
    const axes = hostAxes({
      protocol: "ssh",
      link: { kind: "connected", runtimes: [], herdrNeedsUpdate: "Herdr 0.1.20 needs an update." },
      nowMs,
    });
    expect(axes).toEqual({
      connection: "Connected",
      runtime: "Herdr 0.1.20 needs an update.",
      freshness: "Live",
    });
  });

  it("prefers a session scan newer than the last confirmed runtime", () => {
    const tmux = { kind: "tmux", state: "running", version: "3.4", reason: null };
    const axes = hostAxes({
      protocol: "ssh",
      link: { kind: "idle" },
      lastConfirmed: { runtime: "herdr", observedMs: at(10, 0) },
      inventory: scanned(at(11, 0), [tmux]),
      nowMs,
    });
    expect(axes.runtime).toBe("Unverifiable, last seen running tmux");
    expect(axes.freshness).toBe("Cached at 11:00");
  });

  it("says nothing was read for a host never connected", () => {
    expect(hostAxes({ protocol: "ssh", link: { kind: "idle" }, nowMs })).toEqual({
      connection: "Not connected",
      runtime: "Not checked yet",
      freshness: "Not read yet",
    });
  });

  it("states that Telnet and Mosh hosts have no host link", () => {
    expect(hostAxes({ protocol: "telnet", link: undefined, nowMs })).toEqual({
      connection: "Connects when a terminal opens",
      runtime: "Not read for Telnet hosts",
      freshness: "Not read yet",
    });
    expect(hostAxes({ protocol: "mosh", link: undefined, nowMs }).runtime).toBe(
      "Not read for Mosh hosts",
    );
  });

  it("dates a time from another day", () => {
    expect(observedAt(new Date(2026, 11, 5, 23, 59).getTime(), nowMs)).toBe("2026-12-05 23:59");
  });
});
