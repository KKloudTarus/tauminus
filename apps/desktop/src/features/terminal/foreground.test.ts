// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { FIRST_LOOK_MS, ForegroundWatch, RUNNING_LOOK_MS, agentOfPrograms } from "./foreground.ts";

describe("agentOfPrograms", () => {
  it("names the first agent CLI among the programs, by its whole file name", () => {
    expect(agentOfPrograms(["node", "codex"])).toBe("Codex");
    expect(agentOfPrograms(["claude"])).toBe("Claude Code");
    expect(agentOfPrograms(["Claude"])).toBe("Claude Code");
    expect(agentOfPrograms(["claude-notes", "vim", "toString"])).toBeUndefined();
    expect(agentOfPrograms([])).toBeUndefined();
  });
});

describe("ForegroundWatch", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("reads only after Enter, then while something runs, and drops the mark when it exits", async () => {
    let running: string[] = [];
    const read = vi.fn<() => Promise<string[]>>(() => Promise.resolve(running));
    const changed = vi.fn<() => void>();
    const watch = new ForegroundWatch(read, changed);
    // An idle shell is never read.
    await vi.advanceTimersByTimeAsync(RUNNING_LOOK_MS * 3);
    expect(read).not.toHaveBeenCalled();

    running = ["claude"];
    watch.poke();
    await vi.advanceTimersByTimeAsync(FIRST_LOOK_MS);
    expect(watch.agent).toBe("Claude Code");
    expect(changed).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(RUNNING_LOOK_MS);
    expect(read).toHaveBeenCalledTimes(2);
    expect(changed).toHaveBeenCalledTimes(1);

    running = [];
    await vi.advanceTimersByTimeAsync(RUNNING_LOOK_MS);
    expect(watch.agent).toBeUndefined();
    expect(changed).toHaveBeenCalledTimes(2);
    // Nothing runs: the watch stops reading.
    await vi.advanceTimersByTimeAsync(RUNNING_LOOK_MS * 3);
    expect(read).toHaveBeenCalledTimes(3);
  });

  it("treats a failed read as nothing running, and stops after reset or dispose", async () => {
    const read = vi.fn<() => Promise<string[]>>().mockRejectedValue(new Error("ended"));
    const watch = new ForegroundWatch(read, () => {});
    watch.poke();
    await vi.advanceTimersByTimeAsync(FIRST_LOOK_MS);
    expect(watch.agent).toBeUndefined();

    read.mockResolvedValue(["codex"]);
    watch.poke();
    await vi.advanceTimersByTimeAsync(FIRST_LOOK_MS);
    expect(watch.agent).toBe("Codex");
    watch.reset();
    expect(watch.agent).toBeUndefined();
    watch.poke();
    watch.dispose();
    await vi.advanceTimersByTimeAsync(RUNNING_LOOK_MS * 2);
    expect(read).toHaveBeenCalledTimes(2);
  });
});
