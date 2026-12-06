// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import { AutomaticInput, type InputDecision } from "./auto-input.ts";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

const target = () => ({
  title: "build",
  sessionId: 42,
  atSecretPrompt: false,
  getStatus: () => ({ kind: "running" }),
});
const allowed = { kind: "allowed" } as const;
const needsInput = {
  kind: "skipped",
  reason: "Waiting for an answer",
  confirmation: "question1",
} as const;
describe("Automatic input", () => {
  it("rechecks one confirmation for exactly one target and input", async () => {
    const check = vi.fn<(session: number, key: string | null) => Promise<InputDecision<string>>>(
      async (_session, key) => (key ? allowed : needsInput),
    );
    const store = new AutomaticInput(check);
    const deliver = vi.fn<() => void>();
    await store.send(target(), "Run snippet", deliver, undefined, true);
    const [report] = store.getSnapshot();
    expect(report).toMatchObject({
      target: "build",
      action: "Run snippet",
      reason: needsInput.reason,
      count: 1,
      confirmable: true,
    });
    expect(await Promise.all([store.confirm(report!.id), store.confirm(report!.id)])).toEqual([
      true,
      false,
    ]);
    expect(check.mock.calls).toEqual([
      [42, null],
      [42, "question1"],
    ]);
    expect(deliver).toHaveBeenCalledOnce();
  });

  it("summarizes skipped keys without offering to send them later", async () => {
    const store = new AutomaticInput(async () => needsInput);
    const send = vi.fn<() => void>();
    await Promise.all(
      Array.from({ length: 3 }, () => store.send(target(), "Broadcast keys", send)),
    );
    expect(store.getSnapshot()).toMatchObject([{ count: 3, confirmable: false }]);
    expect(send).not.toHaveBeenCalled();
  });

  it.each(["secret", "replace", "dispose"])("drops in-flight input on %s", async (transition) => {
    const pending = deferred<InputDecision<string>>();
    const store = new AutomaticInput(async () => pending.promise);
    const pane = target();
    const send = vi.fn<() => void>();
    const result = store.send(pane, "Run snippet", send, undefined, true);
    if (transition === "secret") pane.atSecretPrompt = true;
    if (transition === "replace") pane.sessionId++;
    if (transition === "dispose") store.dispose();
    pending.resolve(allowed);
    expect(await result).toBe(false);
    expect(send).not.toHaveBeenCalled();
    expect(store.getSnapshot().every((row) => !row.confirmable)).toBe(true);
  });

  it("prioritizes an interrupt and invalidates earlier pending keys", async () => {
    const pending = deferred<InputDecision<string>>();
    let checks = 0;
    const store = new AutomaticInput(() => (++checks === 1 ? pending.promise : allowed));
    const delivered: string[] = [];
    const pane = target();
    const first = store.send(pane, "Broadcast keys", () => delivered.push("a"));
    const second = store.send(pane, "Broadcast keys", () => delivered.push("b"));
    expect(await store.interrupt(pane, "Interrupt", () => delivered.push("interrupt"))).toBe(true);
    pending.resolve(allowed);
    await Promise.all([first, second]);
    expect(delivered).toEqual(["interrupt"]);
  });
});
