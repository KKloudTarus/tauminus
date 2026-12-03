// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import type { CommandError, GitStatusView } from "./bindings.ts";

const calls = vi.hoisted(() => [] as [string, unknown[]][]);
const outcome = vi.hoisted(() => ({
  value: { status: "ok", data: null } as
    | { status: "ok"; data: unknown }
    | { status: "error"; error: unknown },
}));

const record = vi.hoisted(() => (name: string) => (...args: unknown[]) => {
  calls.push([name, args]);
  return Promise.resolve(outcome.value);
});

vi.mock("@tauri-apps/api/core", () => ({ Channel: vi.fn<() => void>() }));

vi.mock("./bindings.ts", () => {
  return {
    commands: {
      gitStatus: record("gitStatus"),
      gitDiff: record("gitDiff"),
      gitStage: record("gitStage"),
      gitUnstage: record("gitUnstage"),
      gitCommit: record("gitCommit"),
    },
  };
});

const { tauriGit } = await import("./git.ts");
const { SessionCommandError } = await import("./sessions.ts");

describe("tauriGit", () => {
  it("passes each call to its command with the arguments in order", async () => {
    calls.length = 0;
    outcome.value = { status: "ok", data: null };
    await tauriGit.status("p1");
    await tauriGit.diff("p1", "with space.txt", true);
    await tauriGit.stage("p1", ["a.txt", "-rf"]);
    await tauriGit.unstage("p1", ["a.txt"]);
    await tauriGit.commit("p1", "fix: a thing");
    expect(calls).toEqual([
      ["gitStatus", ["p1"]],
      ["gitDiff", ["p1", "with space.txt", true]],
      ["gitStage", ["p1", ["a.txt", "-rf"]]],
      ["gitUnstage", ["p1", ["a.txt"]]],
      ["gitCommit", ["p1", "fix: a thing"]],
    ]);
  });

  it("returns the status as the backend sends it", async () => {
    const status: GitStatusView = {
      branch: { head: "main", oid: null, upstream: null, ahead: 0, behind: 0 },
      entries: [{ path: "a.txt", state: "untracked", staged: false, source: null }],
      truncated: false,
      skipped: 0,
    };
    outcome.value = { status: "ok", data: status };
    await expect(tauriGit.status("p1")).resolves.toEqual(status);
  });

  it("throws the backend's code and git's own reason", async () => {
    const error: CommandError = { code: "not_allowed", message: "nothing is staged to commit" };
    outcome.value = { status: "error", error };
    const thrown = await tauriGit.commit("p1", "x").catch((caught: unknown) => caught);
    expect(thrown).toBeInstanceOf(SessionCommandError);
    expect(thrown).toMatchObject(error);
  });
});
