// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import { fakeStartOrder } from "@/ipc/fake-agents.ts";
import { FakeObservedAgents } from "@/ipc/fake-observed-agents.ts";
import type { ObservedAgentView } from "@/ipc/observed-agents.ts";
import type { LayoutNode } from "@/features/workspace/layout.ts";

import { displayStatus, statusLabel } from "./agents-list.ts";
import { ObservedRuns } from "./observed-runs.ts";

/** Just enough of a terminal: a session, a status and listeners called in order. */
class FakeTerminal {
  sessionId: string | undefined;
  status: string;
  readonly spec = { kind: "local" };
  readonly #listeners = new Set<() => void>();

  constructor(sessionId: string | undefined, status = "running") {
    this.sessionId = sessionId;
    this.status = status;
  }

  getStatus() {
    return { kind: this.status };
  }

  subscribe = (listener: () => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  subscribeSpec = () => () => {};

  set(sessionId: string | undefined, status: string): void {
    this.sessionId = sessionId;
    this.status = status;
    for (const listener of this.#listeners) listener();
  }
}

function workspaceOf(terminals: Record<string, FakeTerminal>) {
  const root: LayoutNode = {
    kind: "split",
    id: "s",
    direction: "row",
    sizes: Object.keys(terminals).map(() => 1),
    children: Object.keys(terminals).map((id) => ({ kind: "pane", id })),
  };
  return {
    getSnapshot: () => ({ tabs: [{ id: "t1", root }] }),
    terminal: (pane: string) => terminals[pane],
    subscribe: () => () => {},
  };
}

function row(patch: Partial<ObservedAgentView> & { sessionId: string }): ObservedAgentView {
  return {
    observationId: `o${patch.sessionId}`,
    generation: 1,
    cliId: "codex",
    activity: "unknown",
    inputKind: null,
    result: null,
    resultSerial: "0",
    unseen: false,
    source: null,
    rule: null,
    stale: false,
    revision: 1,
    startOrder: fakeStartOrder(0),
    ...patch,
  };
}

describe("ObservedRuns", () => {
  it.each(["accepted", "rejected"])(
    "keeps the next watched result Idle while the first mark is %s",
    async (reply) => {
      const source = new FakeObservedAgents();
      const runs = new ObservedRuns(source, workspaceOf({ a: new FakeTerminal("1") }));
      runs.subscribe(() => {});
      let finish!: () => void;
      const pending = new Promise<void>((resolve, reject) => {
        finish = reply === "accepted" ? resolve : () => reject(new Error("offline"));
      });
      const seen = vi
        .spyOn(source, "seen")
        .mockReturnValueOnce(pending)
        .mockResolvedValue(undefined);
      const complete = (resultSerial: string) => {
        source.put(
          row({
            sessionId: "1",
            activity: "idle",
            result: "completed",
            unseen: true,
            resultSerial,
          }),
        );
        return runs.markShown("o1", resultSerial);
      };
      const idle = () => {
        const snapshot = runs.getSnapshot();
        expect(statusLabel(snapshot.runs[0]!.row)).toBe("Idle");
        const done = snapshot.runs.filter((run) => displayStatus(run.row).group === "done");
        expect(done).toHaveLength(0);
      };
      const first = complete("1");
      idle();
      const second = complete("2");
      idle();
      expect(seen.mock.calls).toEqual([["o1", "1"]]);
      finish();
      const answer = await first.then(
        () => "resolved",
        (error: unknown) => String(error),
      );
      expect(answer).toBe(reply === "rejected" ? "Error: offline" : "resolved");
      idle();
      await second;
      expect(seen.mock.calls).toEqual([
        ["o1", "1"],
        ["o1", "2"],
      ]);
      idle();
      runs.dispose();
    },
  );

  it("only sends the newest waiting mark for each pane", async () => {
    const source = new FakeObservedAgents();
    const runs = new ObservedRuns(source, workspaceOf({}));
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    const seen = vi.spyOn(source, "seen").mockReturnValueOnce(pending).mockResolvedValue(undefined);
    const first = runs.markShown("o1", "1");
    const second = runs.markShown("o1", "2");
    const latest = runs.markShown("o1", "3");
    await second;
    await runs.markShown("o2", "1");
    finish();
    await Promise.all([first, latest]);
    expect(seen.mock.calls).toEqual([
      ["o1", "1"],
      ["o2", "1"],
      ["o1", "3"],
    ]);
    runs.dispose();
  });

  it("tells its listeners of a change that another reader saw first", () => {
    const a = new FakeTerminal("1");
    const source = new FakeObservedAgents();
    const runs = new ObservedRuns(source, workspaceOf({ a }));
    source.put(row({ sessionId: "1" }));
    // A view that follows the terminal itself reads the runs before the store hears of it.
    a.subscribe(() => runs.getSnapshot());
    const listener = vi.fn<() => void>();
    runs.subscribe(listener);
    expect(runs.getSnapshot().runs).toHaveLength(1);
    a.set("1", "exited");
    expect(runs.getSnapshot().runs).toHaveLength(0);
    expect(listener).toHaveBeenCalledTimes(1);
    // A removal after that changes nothing more and tells no one again.
    source.remove("o1");
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("keeps a stale run on its reconnecting pane, last known and not a target", () => {
    const a = new FakeTerminal("4");
    const source = new FakeObservedAgents();
    const runs = new ObservedRuns(source, workspaceOf({ a }));
    runs.subscribe(() => {});
    source.put(row({ sessionId: "4" }));
    expect(runs.getSnapshot().runs[0]?.live).toBe(true);
    // The link drops: the pane waits to reconnect with no session.
    a.set(undefined, "cached");
    source.put(row({ sessionId: "4", stale: true, revision: 2 }));
    expect(runs.getSnapshot().runs.map((run) => [run.pane, run.live])).toEqual([["a", false]]);
    expect(runs.resolve({ observationId: "o4", generation: 1 })?.live).toBe(false);
    // A row that is not stale never binds to a reconnecting pane.
    source.put(row({ sessionId: "4", stale: false, revision: 3 }));
    expect(runs.getSnapshot().runs).toEqual([]);
    // The rebind brings it back, live, on the new session.
    a.set("5", "running");
    source.put(row({ sessionId: "5", observationId: "o4", generation: 2, revision: 4 }));
    expect(runs.resolve({ observationId: "o4", generation: 1 })).toMatchObject({
      pane: "a",
      live: true,
    });
  });

  it("keeps the run of a pane whose session goes on out of reach", () => {
    const a = new FakeTerminal("4");
    const source = new FakeObservedAgents();
    const runs = new ObservedRuns(source, workspaceOf({ a }));
    runs.subscribe(() => {});
    source.put(row({ sessionId: "4" }));
    a.set("4", "away");
    expect(runs.getSnapshot().runs.map((run) => [run.pane, run.live])).toEqual([["a", false]]);
    source.put(row({ sessionId: "4", stale: true, revision: 2 }));
    expect(runs.getSnapshot().runs).toHaveLength(1);
    a.set("4", "running");
    expect(runs.getSnapshot().runs[0]?.live).toBe(true);
  });

  it("binds no stale run to a pane that ended", () => {
    const a = new FakeTerminal("4");
    const source = new FakeObservedAgents();
    const runs = new ObservedRuns(source, workspaceOf({ a }));
    source.put(row({ sessionId: "4" }));
    expect(runs.getSnapshot().runs).toHaveLength(1);
    a.set(undefined, "exited");
    source.put(row({ sessionId: "4", stale: true, revision: 2 }));
    expect(runs.getSnapshot().runs).toEqual([]);
  });
});
