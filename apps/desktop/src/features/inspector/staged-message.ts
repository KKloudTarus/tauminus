// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { displayName } from "@/features/hosts/project-dialog.ts";
import type { GitStatusEntryView } from "@/ipc/git.ts";

/** Keep the draft editable even for repositories with a large index or long paths. */
function pathLabel(path: string): string {
  const label = Array.from(displayName(path));
  return label.length <= 160 ? label.join("") : label.slice(0, 159).join("") + "…";
}

function describe(entry: GitStatusEntryView): string {
  const path = pathLabel(entry.path);
  switch (entry.state) {
    case "added":
    case "untracked":
      return "Add " + path;
    case "deleted":
      return "Delete " + path;
    case "renamed":
      return entry.origPath ? `Rename ${pathLabel(entry.origPath)} to ${path}` : "Rename " + path;
    default:
      return "Update " + path;
  }
}

/** The caller supplies the staged entries from a complete status with per-file diff counts. */
export function stagedMessage(entries: readonly GitStatusEntryView[]): string {
  const first = entries[0];
  if (!first) return "";
  const title = entries.length === 1 ? describe(first) : `Update ${entries.length} staged files`;
  const shown = entries.slice(0, 12);
  const lines = shown.map((entry) => {
    const { stats } = entry;
    const count = !stats
      ? ""
      : stats.binary
        ? " (binary)"
        : ` (+${stats.additions}, -${stats.deletions})`;
    return "- " + describe(entry) + count;
  });
  if (entries.length > shown.length) lines.push(`… and ${entries.length - shown.length} more`);
  return title + "\n\n" + lines.join("\n");
}
