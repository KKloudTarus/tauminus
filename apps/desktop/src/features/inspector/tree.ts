// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { FsEntryView } from "@/ipc/project-files.ts";
import type { Change } from "@/ipc/inspector.ts";

export interface Folder {
  readonly entries: readonly FsEntryView[];
  readonly state: "loading" | "ready" | "failed";
  readonly error?: string;
  readonly offline?: boolean;
  readonly more?: number;
}
export interface Row {
  readonly path: string;
  readonly entry: FsEntryView;
  readonly depth: number;
  readonly open: boolean;
  readonly count: number;
  readonly mark?: string;
}
export const join = (parent: string, name: string): string => (parent ? `${parent}/${name}` : name);
export const parentOf = (path: string): string => path.slice(0, Math.max(0, path.lastIndexOf("/")));

/** Files use raw names as keys; sanitized display names are never used as paths. */
export function sorted(entries: readonly FsEntryView[]): FsEntryView[] {
  return entries.toSorted(
    (a, b) =>
      Number(b.kind === "dir") - Number(a.kind === "dir") ||
      a.name.toLowerCase().localeCompare(b.name.toLowerCase()) ||
      a.rawName.localeCompare(b.rawName),
  );
}

/** Loaded children only. Filtering cannot initiate a filesystem call. */
export function flatten(
  folders: ReadonlyMap<string, Folder>,
  open: ReadonlySet<string>,
  hidden: boolean,
  query: string,
  changes: readonly Change[],
): Row[] {
  const marks = new Map(changes.map((c) => [c.path, c.status.trim()]));
  const counts = new Map<string, number>();
  for (const change of changes) {
    let parent = parentOf(change.path);
    while (parent) {
      counts.set(parent, (counts.get(parent) ?? 0) + 1);
      parent = parentOf(parent);
    }
  }
  const q = query.toLowerCase();
  const matches = new Set<string>();
  if (q)
    for (const [parent, folder] of folders)
      for (const entry of folder.entries) {
        if ((hidden || !entry.rawName.startsWith(".")) && entry.name.toLowerCase().includes(q)) {
          let path = join(parent, entry.rawName);
          matches.add(path);
          while (path) {
            path = parentOf(path);
            matches.add(path);
          }
        }
      }
  const rows: Row[] = [];
  const visit = (parent: string, depth: number) => {
    for (const entry of folders.get(parent)?.entries ?? []) {
      if (!hidden && entry.rawName.startsWith(".")) continue;
      const path = join(parent, entry.rawName);
      if (q && !matches.has(path)) continue;
      const expanded =
        entry.kind === "dir" && (q ? matches.has(path) && folders.has(path) : open.has(path));
      const mark = marks.get(path);
      rows.push({
        path,
        entry,
        depth,
        open: expanded,
        count: counts.get(path) ?? 0,
        ...(mark ? { mark } : {}),
      });
      if (expanded) visit(path, depth + 1);
    }
  };
  visit("", 0);
  return rows;
}
