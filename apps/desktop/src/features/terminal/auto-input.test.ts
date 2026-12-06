// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import type { AgentInputConfirmationView, TerminalSession } from "@/ipc/index.ts";
import { AutomaticInput, type AutomaticAdmission, type InputDecision } from "./auto-input.ts";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

const allowed = { kind: "allowed" } as const;
const token: AgentInputConfirmationView = {
  key: { hostId: null, instance: "instance", runtimeId: "one" },
  stamp: "question1",
};
const needsInput = {
  kind: "skipped",
  reason: "Waiting for an answer",
  confirmation: token,
  busy: false,
} as const;
const busy = {
  kind: "skipped",
  reason: "the terminal input queue is busy",
  confirmation: null,
  busy: true,
} as const;
const target = (write: NonNullable<TerminalSession["writeAutomatic"]> = async () => allowed) => ({
  title: "build",
  sessionId: 42,
  atSecretPrompt: false,
  getStatus: () => ({ kind: "running" }),
  withAutomaticInput(admission: AutomaticAdmission, deliver: () => void) {
    const stream: TerminalSession = {
      id: this.sessionId,
      writeAutomatic: write,
      write: async () => {},
      writeBytes: async () => {},
      acknowledge: async () => {},
      resize: async () => {},
      close: async () => {},
    };
    void admission.write(stream, "text").then((sent) => {
      if (sent) deliver();
      admission.finish(sent);
    });
  },
});
describe("Automatic input", () => {
  it("rechecks one confirmation for exactly one target and input", async () => {
    const check = vi.fn<() => Promise<InputDecision<AgentInputConfirmationView>>>(
      async () => needsInput,
    );
    const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async (_, confirmation) =>
      confirmation?.stamp === token.stamp ? allowed : needsInput,
    );
    const store = new AutomaticInput(check);
    const deliver = vi.fn<() => void>();
    await store.send(target(write), "Run snippet", deliver, undefined, true);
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
    expect(check).toHaveBeenCalledExactlyOnceWith(42, null);
    expect(write).toHaveBeenCalledExactlyOnceWith("text", token, []);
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
    const pending = deferred<InputDecision<AgentInputConfirmationView>>();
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

  it("sends an interrupt at once while earlier keys wait for a status read, and drops them", async () => {
    const pending = deferred<InputDecision<AgentInputConfirmationView>>();
    let checks = 0;
    const store = new AutomaticInput(() => (++checks === 1 ? pending.promise : allowed));
    const delivered: string[] = [];
    const pane = target();
    const first = store.send(pane, "Broadcast keys", () => delivered.push("a"));
    const second = store.send(pane, "Broadcast keys", () => delivered.push("b"));
    // The status read reserved no writer: the idle writer takes the
    // interrupt before the read answers.
    expect(await store.interrupt(pane, "Interrupt", () => delivered.push("interrupt"))).toBe(true);
    expect(delivered).toEqual(["interrupt"]);
    pending.resolve(allowed);
    await Promise.all([first, second]);
    expect(delivered).toEqual(["interrupt"]);
    expect(checks).toBe(1);
  });

  it("skips an interrupt a busy writer cannot take and never sends it later", async () => {
    const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async () => busy);
    const store = new AutomaticInput(async () => allowed);
    const deliver = vi.fn<() => void>();
    expect(await store.interrupt(target(write), "Interrupt", deliver)).toBe(false);
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(write).toHaveBeenCalledOnce();
    expect(deliver).not.toHaveBeenCalled();
    expect(store.getSnapshot()).toMatchObject([{ action: "Interrupt", reason: busy.reason }]);
  });

  it("sends an interrupt to an idle pane through the native write alone", async () => {
    const check = vi.fn<() => Promise<InputDecision<AgentInputConfirmationView>>>(
      async () => allowed,
    );
    const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async () => allowed);
    const store = new AutomaticInput(check);
    const deliver = vi.fn<() => void>();
    expect(await store.interrupt(target(write), "Interrupt", deliver)).toBe(true);
    expect(check).not.toHaveBeenCalled();
    expect(write).toHaveBeenCalledOnce();
    expect(deliver).toHaveBeenCalledOnce();
  });

  it("retries a busy write and sends it once its transport takes it", async () => {
    let calls = 0;
    const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async () =>
      ++calls < 3 ? busy : allowed,
    );
    const store = new AutomaticInput(async () => allowed);
    const deliver = vi.fn<() => void>();
    const guards = [{ session: 7, epoch: 2, seen: 120 }];
    expect(
      await store.send(
        target(write),
        "Broadcast keys",
        deliver,
        undefined,
        false,
        false,
        false,
        undefined,
        guards,
      ),
    ).toBe(true);
    expect(write).toHaveBeenCalledTimes(3);
    // Each try carries what the write was decided on.
    for (const call of write.mock.calls) expect(call).toEqual(["text", null, guards]);
    expect(deliver).toHaveBeenCalledOnce();
    expect(store.getSnapshot()).toEqual([]);
  });

  it.each(["secret", "replace", "invalid"])(
    "checks the target before each retry and sends nothing after a %s during the wait",
    async (transition) => {
      let pane: ReturnType<typeof target>;
      let ok = true;
      const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async () => {
        if (transition === "secret") pane.atSecretPrompt = true;
        if (transition === "replace") pane.sessionId++;
        if (transition === "invalid") ok = false;
        return busy;
      });
      pane = target(write);
      const store = new AutomaticInput(async () => allowed);
      const deliver = vi.fn<() => void>();
      expect(await store.send(pane, "Broadcast keys", deliver, () => ok)).toBe(false);
      expect(write).toHaveBeenCalledOnce();
      expect(deliver).not.toHaveBeenCalled();
      expect(store.getSnapshot()).toMatchObject([
        {
          reason: transition === "secret" ? "Authentication prompt" : "Session unavailable",
        },
      ]);
    },
  );

  it("gives up on a write that stays busy and reports why", async () => {
    vi.useFakeTimers();
    try {
      const write = vi.fn<NonNullable<TerminalSession["writeAutomatic"]>>(async () => busy);
      const store = new AutomaticInput(async () => allowed);
      const deliver = vi.fn<() => void>();
      const result = store.send(target(write), "Broadcast keys", deliver);
      await vi.advanceTimersByTimeAsync(3000);
      expect(await result).toBe(false);
      // Tries at 0, 10, 30 and 70 ms, then every 100 ms from 150 to 1950 ms.
      expect(write).toHaveBeenCalledTimes(23);
      expect(deliver).not.toHaveBeenCalled();
      expect(store.getSnapshot()).toMatchObject([{ reason: busy.reason }]);
    } finally {
      vi.useRealTimers();
    }
  });
});
