// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { displayName } from "@/features/hosts/project-dialog.ts";
import type { GitStatusEntryView, GitStatusView } from "@/ipc/git.ts";
import { type FileChange, fileCheck, indexUsed, mergeEntries } from "./changes-model.ts";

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

/** Both draft controls require a fresh, complete index for the selected checkout. */
export function draftStagedMessage(status: GitStatusView): string {
  const staged = status.entries.filter((row) => row.staged);
  if (
    status.truncated ||
    status.stale ||
    !staged.length ||
    staged.some((row) => !row.exactPath) ||
    status.entries.some((row) => row.state === "conflicted")
  )
    throw new Error(
      "A complete staged change without conflicts is required to draft a commit message.",
    );
  return stagedMessage(staged);
}

/**
 * The draft for what the Changes panel's commit takes: the files whose box is
 * on, read from a fresh status. A file the commit stages whole reports its
 * line counts only when Git measured that one part; a partly staged file the
 * person left alone goes in with its staged part. O(n).
 */
export function draftIncludedMessage(
  status: GitStatusView,
  picked: ReadonlyMap<string, boolean>,
): string {
  const changes = mergeEntries(status.entries);
  const index = indexUsed(changes);
  const included = changes.flatMap((change) => {
    const check = fileCheck(change, picked, index);
    const entry = check === "off" ? null : committedEntry(change, check === "mixed");
    return entry ? [entry] : [];
  });
  if (
    status.truncated ||
    status.stale ||
    !included.length ||
    included.some((row) => !row.exactPath) ||
    changes.some((change) => change.state === "conflicted")
  )
    throw new Error(
      "A complete set of included files without conflicts is required to draft a commit message.",
    );
  return stagedMessage(included, "files");
}

/**
 * What the commit records for one file: its staged part alone, or the whole
 * file from HEAD to the working tree, named from both parts. `null` for a
 * file added in the index and deleted since, which the commit leaves out.
 */
function committedEntry(change: FileChange, stagedPart: boolean): GitStatusEntryView | null {
  const staged = change.entries.find((entry) => entry.staged);
  const work = change.entries.find((entry) => !entry.staged);
  const only = change.entries.length === 1 ? change.entries[0] : undefined;
  const source = stagedPart ? staged : only;
  const base = { staged: true, exactPath: change.exactPath, stats: source?.stats ?? null };
  if (source) return { ...base, path: change.path, origPath: source.origPath, state: source.state };
  if (!staged || !work)
    return { ...base, path: change.path, origPath: change.origPath, state: change.state };
  // Both parts go in: name the change from HEAD to the working tree.
  if (staged.state === "added")
    return work.state === "deleted"
      ? null
      : { ...base, path: change.path, origPath: null, state: "added" };
  if (work.state === "deleted")
    // A renamed file deleted since leaves HEAD's file deleted.
    return { ...base, path: staged.origPath ?? change.path, origPath: null, state: "deleted" };
  if (staged.state === "renamed")
    return { ...base, path: change.path, origPath: staged.origPath, state: "renamed" };
  return { ...base, path: change.path, origPath: null, state: "modified" };
}

export function stagedMessage(
  entries: readonly GitStatusEntryView[],
  files = "staged files",
): string {
  const first = entries[0];
  if (!first) return "";
  const title = entries.length === 1 ? describe(first) : `Update ${entries.length} ${files}`;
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
