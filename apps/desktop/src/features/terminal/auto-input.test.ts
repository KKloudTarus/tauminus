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
    expect(write).toHaveBeenCalledExactlyOnceWith(
      "text",
      token,
      expect.stringMatching(/^automatic-\d+$/),
    );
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

  it("prioritizes an interrupt and invalidates earlier pending keys", async () => {
    const pending = deferred<InputDecision<AgentInputConfirmationView>>();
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

  it("withdraws a held native write once its target is no longer valid", async () => {
    const native = deferred<InputDecision<AgentInputConfirmationView>>();
    const leases: (string | undefined)[] = [];
    const withdrawn: string[] = [];
    const pane = target(async (_data, _confirmed, lease) => {
      leases.push(lease);
      return native.promise;
    });
    const withdraw = (lease: string) => {
      withdrawn.push(lease);
      return Promise.resolve();
    };
    const store = new AutomaticInput(async () => allowed);
    const deliver = vi.fn<() => void>();
    const result = store.send(
      {
        ...pane,
        withAutomaticInput: (admission: AutomaticAdmission, run: () => void) =>
          pane.withAutomaticInput(
            {
              write: (stream, data) =>
                admission.write({ ...stream, withdrawAutomatic: withdraw }, data),
              finish: (sent) => admission.finish(sent),
            },
            run,
          ),
        get atSecretPrompt() {
          return pane.atSecretPrompt;
        },
      },
      "Broadcast keys",
      deliver,
    );
    await vi.waitFor(() => expect(leases).toHaveLength(1));
    store.recheck();
    expect(withdrawn).toEqual([]);
    pane.atSecretPrompt = true;
    store.recheck();
    store.recheck();
    expect(withdrawn).toEqual([leases[0]]);
    native.resolve({ kind: "skipped", reason: "the target changed", confirmation: null });
    expect(await result).toBe(false);
    expect(deliver).not.toHaveBeenCalled();
    expect(store.getSnapshot()).toMatchObject([{ reason: "Authentication prompt" }]);
  });
});
