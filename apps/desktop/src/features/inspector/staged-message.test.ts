// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it } from "vitest";
import type { GitStatusEntryView } from "@/ipc/git.ts";
import { stagedMessage } from "./staged-message.ts";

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
