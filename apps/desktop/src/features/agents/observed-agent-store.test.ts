// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, expectTypeOf, it, vi } from "vitest";

import type { AgentKeyView } from "@/ipc/index.ts";
import { FakeObservedAgentClient } from "@/ipc/fake-observed-agents.ts";
import { OBSERVED_AGENT_FIXTURES } from "@/ipc/observed-agent-fixtures.ts";
import type { ObservedAgentSnapshotView } from "@/ipc/sessions.ts";

import { FOREGROUND_SCENARIOS } from "@/features/terminal/foreground-traces.ts";

import { ObservedAgentStore } from "./observed-agent-store.ts";

const first = OBSERVED_AGENT_FIXTURES[0]?.changes[0];
if (first?.kind !== "upsert") throw new Error("Expected initial observation");

describe("ObservedAgentStore", () => {
  it.each(OBSERVED_AGENT_FIXTURES)("replays $name without duplicate pane rows", async (fixture) => {
    const fake = new FakeObservedAgentClient();
    const store = new ObservedAgentStore(fake);
    await store.connect();
    for (const change of fixture.changes) {
      fake.emit({ kind: "change", change });
      expect(new Set(store.rows.map((row) => row.sessionId)).size).toBe(store.rows.length);
    }
    expect(store.rows).toEqual(fixture.end.rows);
    expect(fake.calls).toEqual(["subscribe", "snapshot"]);
  });

  it("subscribes before reading, drops covered changes and reconciles an in-flight removal", async () => {
    const fake = new FakeObservedAgentClient();
    const store = new ObservedAgentStore(fake);
    let resolveSnapshot!: (value: ObservedAgentSnapshotView) => void;
    const snapshot = new Promise<ObservedAgentSnapshotView>((resolve) => {
      resolveSnapshot = resolve;
    });
    fake.readSnapshot = () => snapshot;
    const connect = store.connect();
    await vi.waitFor(() => expect(fake.calls).toEqual(["subscribe", "snapshot"]));
    fake.emit({ kind: "change", change: first });
    fake.emit({
      kind: "change",
      change: { kind: "removed", seq: 2, observationId: first.row.observationId },
    });
    resolveSnapshot({ watermark: 1, rows: [first.row] });
    await connect;
    expect(store.rows).toEqual([]);
    fake.emit({ kind: "change", change: { ...first, seq: 3 } });
    expect(store.rows).toEqual([]);
  });

  it("consumes sequence numbers for ignored revisions, generations and duplicates", async () => {
    const fake = new FakeObservedAgentClient();
    const store = new ObservedAgentStore(fake);
    await store.connect();
    const current = { ...first.row, generation: 4, revision: 2 };
    fake.emit({ kind: "change", change: { ...first, row: current } });
    fake.emit({ kind: "change", change: first });
    fake.emit({ kind: "change", change: { ...first, seq: 2, row: { ...current, revision: 1 } } });
    fake.emit({
      kind: "change",
      change: { ...first, seq: 3, row: { ...current, generation: 3, revision: 3 } },
    });
    expect(store.forSession(current.sessionId)).toEqual(current);
    fake.emit({ kind: "change", change: { ...first, seq: 4, row: { ...current, revision: 3 } } });
    expect(store.forSession(current.sessionId)?.revision).toBe(3);
    expect(fake.calls).toEqual(["subscribe", "snapshot"]);
  });

  it("reloads after sequence holes, overflow and reconnect and drops old subscriptions", async () => {
    const fake = new FakeObservedAgentClient();
    const store = new ObservedAgentStore(fake);
    await store.connect();
    const old = [...fake.listeners][0];
    fake.current = { watermark: 3, rows: [first.row] };
    fake.emit({ kind: "change", change: { ...first, seq: 3 } });
    await vi.waitFor(() => expect(store.rows).toEqual([first.row]));
    fake.current = { watermark: 4, rows: [] };
    fake.emit({ kind: "gap" });
    await vi.waitFor(() =>
      expect(fake.calls.filter((call) => call === "snapshot")).toHaveLength(3),
    );
    await store.connect();
    old?.({ kind: "change", change: { ...first, seq: 5 } });
    expect(store.rows).toEqual([]);
    expect(fake.listeners.size).toBe(1);
    store.disconnect();
    store.disconnect();
    expect(fake.listeners.size).toBe(0);
    expect(store.rows).toEqual([]);
  });

  it("drops the live feed and rows once on rollback to legacy", async () => {
    const fake = new FakeObservedAgentClient();
    const subscribe = fake.subscribe.bind(fake);
    const stop = vi.fn<() => void>();
    fake.subscribe = async (receive) => {
      const detach = await subscribe(receive);
      return async () => {
        stop();
        await detach();
      };
    };
    const store = new ObservedAgentStore(fake);
    await store.connect();
    fake.emit({ kind: "change", change: first });
    expect(store.rows).toEqual([first.row]);
    fake.support = { status: "unsupported", reason: "disabled" };
    await store.connect();
    await store.connect();
    expect(store.rows).toEqual([]);
    expect(fake.listeners.size).toBe(0);
    expect(stop).toHaveBeenCalledOnce();
  });

  it("keeps observed ids out of managed controls", () => {
    expectTypeOf(first.row.observationId).not.toMatchTypeOf<AgentKeyView>();
  });

  it("keeps unsupported reasons separate from stream errors and rows", async () => {
    const fake = new FakeObservedAgentClient();
    const store = new ObservedAgentStore(fake);
    for (const reason of ["disabled", "platform", "remote"] as const) {
      fake.support = { status: "unsupported", reason };
      // oxlint-disable-next-line no-await-in-loop -- Check each capability on the same store.
      await store.connect();
      expect(store.capability).toEqual(fake.support);
      expect(store.failed).toBe(false);
      expect(store.rows).toEqual([]);
    }
    expect(fake.calls).toEqual([]);
    fake.support = { status: "supported" };
    fake.readSnapshot = () => Promise.reject(new Error("temporary failure"));
    await store.connect();
    expect(store.capability).toEqual(fake.support);
    expect(store.failed).toBe(true);
    expect(store.rows).toEqual([]);
    expect(fake.listeners.size).toBe(0);
  });
});

// These are verified producer events at the desktop boundary. The native
// observer owns the time between probe evidence and each verified event.
const claude = { ...first.row, observationId: "o1", sessionId: 1, cliId: "claude-code" };
const codex = { ...first.row, observationId: "o2", sessionId: 1, cliId: "codex" };
type TraceChange = ObservedAgentSnapshotView["rows"][number] | string;
const traceChanges: Record<string, readonly (readonly [number, TraceChange])[]> = {
  "slow start": [[2110, claude]],
  "read failure": [
    [660, claude],
    [3560, { ...claude, stale: true, revision: 2 }],
    [4820, { ...claude, revision: 3 }],
  ],
  "late read after reset": [
    [1410, codex],
    [1500, "o2"],
    [1900, codex],
  ],
  attach: [[560, claude]],
  "run replacement": [
    [660, claude],
    [5000, "o1"],
    [11010, { ...codex, generation: 2 }],
  ],
  reconnect: [
    [660, claude],
    [2000, { ...claude, stale: true, revision: 2 }],
    [4000, { ...claude, sessionId: 2, generation: 2, stale: true, revision: 3 }],
    [4560, { ...claude, sessionId: 2, generation: 2, revision: 4 }],
  ],
};

it.each(FOREGROUND_SCENARIOS)("projects the fake producer trace for $name", async (scenario) => {
  const fake = new FakeObservedAgentClient();
  const store = new ObservedAgentStore(fake);
  await store.connect();
  const replacement = scenario.world.find(
    ({ session, read }) => session === 2 && read !== "fail" && read.agent === "codex",
  );
  const timeline: readonly (readonly [number, TraceChange])[] | undefined =
    scenario.name === "out-of-order read" && replacement
      ? [
          [660, claude],
          [1000, "o1"],
          [2250, claude],
          [replacement.from + 1210, { ...codex, sessionId: 2, generation: 2 }],
        ]
      : traceChanges[scenario.name];
  if (!timeline) throw new Error("Missing producer trace");
  let seq = 0;
  for (const checkpoint of scenario.expected) {
    for (const [at, row] of timeline.slice(seq)) {
      if (at >= checkpoint.at) break;
      seq += 1;
      fake.emit({
        kind: "change",
        change:
          typeof row === "string"
            ? { kind: "removed", seq, observationId: row }
            : { kind: "upsert", seq, row },
      });
    }
    const row = store.rows[0];
    expect(store.rows.length).toBe(checkpoint.agent === null ? 0 : 1);
    expect(row?.cliId ?? null).toBe(checkpoint.agent);
    const stale = checkpoint.stale === undefined ? undefined : row?.stale;
    expect(stale).toBe(checkpoint.stale);
  }
});
