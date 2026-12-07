// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { FakeGuard } from "@/ipc/fake-guard.ts";
import type { ApprovalView } from "@/ipc/guard.ts";
import { HeldCalls } from "./held-calls.ts";

it("restores a pending call after the view falls behind without repeating its notification", async () => {
  vi.useFakeTimers();
  const guard = new FakeGuard();
  guard.setHost("demo", { installed: true });
  guard.startBroker("demo");
  const requested = vi.fn<(call: ApprovalView) => void>();
  const held = new HeldCalls(async () => guard, vi.fn<(reason: string) => void>(), requested);
  try {
    held.start();
    await vi.advanceTimersByTimeAsync(0);
    const first = guard.hold("demo", { agent: "registered", cwd: "/work", command: "pwd" });
    held.open(first);
    guard.dropListeners();
    expect(held.active()).toBeUndefined();
    expect(held.getSnapshot()).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(1000);
    expect(held.getSnapshot()).toEqual([first]);
    expect(requested).toHaveBeenCalledTimes(1);
    const second = guard.hold("demo", { agent: "registered", cwd: "/work", command: "date" });
    expect(held.getSnapshot()).toEqual([first, second]);
    expect(requested).toHaveBeenCalledTimes(2);
  } finally {
    held.dispose();
    vi.useRealTimers();
  }
});
