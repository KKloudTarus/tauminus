// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it } from "vitest";
import type { GitStatusEntryView, GitStatusView } from "@/ipc/git.ts";
import { draftIncludedMessage, stagedMessage } from "./staged-message.ts";

const entry = (path: string): GitStatusEntryView => ({
  path,
  origPath: null,
  staged: true,
  exactPath: true,
  state: "modified",
});

it("distinguishes binary changes and unavailable counts from zero line changes", () => {
  const draft = stagedMessage([
    { ...entry("icon.png"), state: "added", stats: { binary: true, additions: 0, deletions: 0 } },
    { ...entry("old.txt"), state: "deleted" },
    { ...entry("mode.txt"), stats: { binary: false, additions: 0, deletions: 0 } },
  ]);
  expect(draft).toBe(
    "Update 3 staged files\n\n- Add icon.png (binary)\n- Delete old.txt\n- Update mode.txt (+0, -0)",
  );
});

it("keeps unusual names on their own line and bounds the draft for a large stage", () => {
  const entries = Array.from({ length: 15 }, (_, i) => entry(i + "-readme"));
  entries[0] = entry("hello\nworld");
  expect(stagedMessage(entries)).toContain("- Update hello\\u{000A}world\n");
  expect(stagedMessage(entries)).toMatch(/- Update 11-readme\n… and 3 more$/u);
  expect(stagedMessage([entry("a".repeat(2000))]).length).toBeLessThan(400);
  expect(stagedMessage([])).toBe("");
});

it("drafts what the commit takes: the staged part of a mixed file, a whole file without counts", () => {
  const count = { binary: false, additions: 2, deletions: 1 };
  const status: GitStatusView = {
    reviewId: "fixture",
    repoRoot: "/demo",
    branch: { name: "main", oid: "1111111", upstream: null, detached: false, ahead: 0, behind: 0 },
    entries: [
      { ...entry("mixed.txt"), stats: count },
      { ...entry("mixed.txt"), staged: false, stats: { ...count, additions: 9 } },
      { ...entry("both.txt"), stats: count },
      { ...entry("both.txt"), staged: false, stats: count },
      { ...entry("left out.txt"), staged: false, stats: count },
    ],
    truncated: false,
    stale: false,
  };
  // Left alone, the mixed file goes in with its staged part only.
  expect(draftIncludedMessage(status, new Map([["both.txt", true]]))).toBe(
    "Update 2 files\n\n- Update mixed.txt (+2, -1)\n- Update both.txt",
  );
  expect(() => draftIncludedMessage(status, new Map([["mixed.txt", false]]))).not.toThrow();
  expect(() =>
    draftIncludedMessage(
      status,
      new Map([
        ["mixed.txt", false],
        ["both.txt", false],
      ]),
    ),
  ).toThrow("A complete set of included files without conflicts is required");
  expect(() => draftIncludedMessage({ ...status, stale: true }, new Map())).toThrow();
});

it("names a whole file from HEAD to the working tree when both of its parts go in", () => {
  const part = (
    state: GitStatusEntryView["state"],
    staged: boolean,
    origPath: string | null = null,
  ) => ({
    ...entry("f.txt"),
    state,
    staged,
    origPath,
  });
  const draft = (entries: GitStatusEntryView[]) =>
    draftIncludedMessage(
      {
        reviewId: "fixture",
        repoRoot: "/demo",
        branch: { name: "main", oid: "1", upstream: null, detached: false, ahead: 0, behind: 0 },
        entries: [...entries, { ...entry("other.txt") }],
        truncated: false,
        stale: false,
      },
      new Map([["f.txt", true]]),
    );
  expect(draft([part("added", true), part("modified", false)])).toContain("- Add f.txt");
  expect(draft([part("renamed", true, "e.txt"), part("modified", false)])).toContain(
    "- Rename e.txt to f.txt",
  );
  expect(draft([part("renamed", true, "e.txt"), part("deleted", false)])).toContain(
    "- Delete e.txt",
  );
  expect(draft([part("modified", true), part("deleted", false)])).toContain("- Delete f.txt");
  expect(draft([part("modified", true), part("modified", false)])).toContain("- Update f.txt");
  // Added, then deleted: the commit leaves it out.
  expect(draft([part("added", true), part("deleted", false)])).toBe(
    "Update other.txt\n\n- Update other.txt",
  );
});
