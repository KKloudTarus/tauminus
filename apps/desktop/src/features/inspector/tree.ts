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

interface Candidate {
  readonly path: string;
  readonly name: string;
  readonly hidden: boolean;
  readonly entry: FsEntryView;
  readonly ordinal: number;
}
export interface TreeIndex {
  readonly marks: ReadonlyMap<string, string>;
  readonly counts: ReadonlyMap<string, number>;
  readonly names: ReadonlyMap<string, Candidate>;
  readonly grams: ReadonlyMap<string, ReadonlySet<string>>;
}
const gitIndices = new WeakMap<readonly Change[], Pick<TreeIndex, "marks" | "counts">>();
const nameIndices = new WeakMap<ReadonlyMap<string, Folder>, Pick<TreeIndex, "names" | "grams">>();
let previousNames:
  | { folders: ReadonlyMap<string, Folder>; index: Pick<TreeIndex, "names" | "grams"> }
  | undefined;
const normalizedNames = new WeakMap<FsEntryView, string>();
const queryIndices = new WeakMap<
  ReadonlyMap<string, Candidate>,
  Map<string, ReadonlyMap<string, readonly Candidate[]>>
>();

/** Built only when listings or Git metadata change, never on expand, focus or scroll. */
export function createTreeIndex(
  folders: ReadonlyMap<string, Folder>,
  changes: readonly Change[],
): TreeIndex {
  let git = gitIndices.get(changes);
  if (!git) {
    const marks = new Map<string, string>();
    const counts = new Map<string, number>();
    for (const c of changes) {
      marks.set(c.path, c.status.trim());
      let parent = parentOf(c.path);
      while (parent) {
        counts.set(parent, (counts.get(parent) ?? 0) + 1);
        parent = parentOf(parent);
      }
    }
    git = { marks, counts };
    gitIndices.set(changes, git);
  }
  let index = nameIndices.get(folders);
  if (
    !index &&
    previousNames &&
    folders.size === previousNames.folders.size &&
    [...folders].every(
      ([path, folder]) => previousNames?.folders.get(path)?.entries === folder.entries,
    )
  )
    index = previousNames.index;
  if (!index) {
    const names = new Map<string, Candidate>();
    const grams = new Map<string, Set<string>>();
    for (const [parent, folder] of folders)
      for (const [ordinal, entry] of folder.entries.entries()) {
        const path = join(parent, entry.rawName);
        let name = normalizedNames.get(entry);
        if (name === undefined) {
          name = entry.name.toLowerCase();
          normalizedNames.set(entry, name);
        }
        names.set(path, {
          path,
          name,
          entry,
          ordinal,
          hidden: path.split("/").some((part) => part.startsWith(".")),
        });
        for (let length = 1; length <= 3; length++)
          for (let start = 0; start + length <= name.length; start++) {
            const gram = name.slice(start, start + length);
            let paths = grams.get(gram);
            if (!paths) {
              paths = new Set();
              grams.set(gram, paths);
            }
            paths.add(path);
          }
      }
    index = { names, grams };
  }
  nameIndices.set(folders, index);
  previousNames = { folders, index };
  return { ...git, ...index };
}

/** Loaded children only. Each query examines indexed matches, not every cached entry. */
export function flatten(
  folders: ReadonlyMap<string, Folder>,
  open: ReadonlySet<string>,
  hidden: boolean,
  query: string,
  source: readonly Change[] | TreeIndex,
): Row[] {
  const index = "marks" in source ? source : createTreeIndex(folders, source);
  const q = query.toLowerCase();
  let matchedChildren: ReadonlyMap<string, readonly Candidate[]> | undefined;
  if (q) {
    let queries = queryIndices.get(index.names);
    if (!queries) {
      queries = new Map();
      queryIndices.set(index.names, queries);
    }
    const key = JSON.stringify([q, hidden]);
    matchedChildren = queries.get(key);
    if (!matchedChildren) {
      let candidates: ReadonlySet<string> | undefined;
      const length = Math.min(q.length, 3);
      for (let start = 0; start + length <= q.length; start++) {
        const paths = index.grams.get(q.slice(start, start + length));
        if (!paths) {
          candidates = new Set();
          break;
        }
        if (!candidates || paths.size < candidates.size) candidates = paths;
      }
      const matches = new Set<string>();
      for (const path of candidates ?? []) {
        const candidate = index.names.get(path);
        if (candidate && (hidden || !candidate.hidden) && candidate.name.includes(q)) {
          let ancestor = path;
          while (ancestor) {
            matches.add(ancestor);
            ancestor = parentOf(ancestor);
          }
        }
      }
      const grouped = new Map<string, Candidate[]>();
      for (const path of matches) {
        const candidate = index.names.get(path);
        if (!candidate) continue;
        const parent = parentOf(path);
        let children = grouped.get(parent);
        if (!children) {
          children = [];
          grouped.set(parent, children);
        }
        children.push(candidate);
      }
      matchedChildren = new Map(
        [...grouped].map(([parent, children]) => [
          parent,
          children.toSorted((a, b) => a.ordinal - b.ordinal),
        ]),
      );
      if (queries.size >= 16) queries.clear();
      queries.set(key, matchedChildren);
    }
  }
  const rows: Row[] = [];
  const visit = (parent: string, depth: number) => {
    const entries = q
      ? (matchedChildren?.get(parent) ?? []).map((candidate) => candidate.entry)
      : (folders.get(parent)?.entries ?? []);
    for (const entry of entries) {
      if (!hidden && entry.rawName.startsWith(".")) continue;
      const path = join(parent, entry.rawName);
      const ready = folders.get(path)?.state === "ready";
      const expanded =
        entry.kind === "dir" && ready && (q ? !!matchedChildren?.has(path) : open.has(path));
      const mark = index.marks.get(path);
      rows.push({
        path,
        entry,
        depth,
        open: expanded,
        count: index.counts.get(path) ?? 0,
        ...(mark ? { mark } : {}),
      });
      if (expanded) visit(path, depth + 1);
    }
  };
  visit("", 0);
  return rows;
}
