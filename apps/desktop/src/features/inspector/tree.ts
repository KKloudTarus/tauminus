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
  readonly name: string;
  readonly hidden: boolean;
  readonly entry: FsEntryView;
  readonly ordinal: number;
}
/** Index of one listing; immutable because it is keyed by that listing's `entries` array. */
interface FolderIndex {
  readonly names: readonly Candidate[];
  readonly grams: ReadonlyMap<string, readonly number[]>;
  readonly dirs: ReadonlyMap<string, number>;
}
interface IndexedFolder {
  readonly hidden: boolean;
  readonly index: FolderIndex;
}
export interface TreeIndex {
  readonly marks: ReadonlyMap<string, string>;
  readonly counts: ReadonlyMap<string, number>;
  readonly folders: ReadonlyMap<string, IndexedFolder>;
}
const GRAM_MAX = 4;
const gitIndices = new WeakMap<readonly Change[], Pick<TreeIndex, "marks" | "counts">>();
const composedFolders = new WeakMap<ReadonlyMap<string, Folder>, TreeIndex["folders"]>();
const folderIndices = new WeakMap<readonly FsEntryView[], FolderIndex>();
const queryIndices = new WeakMap<TreeIndex["folders"], Map<string, Matched>>();

function indexFolder(entries: readonly FsEntryView[]): FolderIndex {
  let index = folderIndices.get(entries);
  if (index) return index;
  const names: Candidate[] = [];
  const grams = new Map<string, number[]>();
  const dirs = new Map<string, number>();
  for (const [ordinal, entry] of entries.entries()) {
    const raw = entry.rawName;
    const name = entry.name.toLowerCase();
    names.push({ name, entry, ordinal, hidden: raw.startsWith(".") });
    if (entry.kind === "dir") dirs.set(raw, ordinal);
    for (let length = 1; length <= GRAM_MAX; length++)
      for (let start = 0; start + length <= name.length; start++) {
        const gram = name.slice(start, start + length);
        let postings = grams.get(gram);
        if (!postings) {
          postings = [];
          grams.set(gram, postings);
        }
        if (postings.at(-1) !== ordinal) postings.push(ordinal);
      }
  }
  index = { names, grams, dirs };
  folderIndices.set(entries, index);
  return index;
}

/** Built only when listings or Git metadata change; a new listing indexes only its own folder. */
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
  let composed = composedFolders.get(folders);
  if (!composed) {
    const map = new Map<string, IndexedFolder>();
    for (const [path, folder] of folders)
      map.set(path, {
        hidden: path.split("/").some((part) => part.startsWith(".")),
        index: indexFolder(folder.entries),
      });
    composed = map;
    composedFolders.set(folders, composed);
  }
  return { ...git, folders: composed };
}

/** Most names one query may examine across all folders; beyond it the filter is "limited". */
export const CANDIDATE_LIMIT = 20_000;
interface Matched {
  readonly children: ReadonlyMap<string, readonly Candidate[]>;
  readonly limited: boolean;
}
function match(index: TreeIndex, q: string, hidden: boolean): Matched {
  let queries = queryIndices.get(index.folders);
  if (!queries) {
    queries = new Map();
    queryIndices.set(index.folders, queries);
  }
  const key = JSON.stringify([q, hidden]);
  const cached = queries.get(key);
  if (cached) return cached;
  const length = Math.min(q.length, GRAM_MAX);
  const matched = new Map<string, Candidate>();
  let examined = 0;
  let limited = false;
  const add = (parent: string, candidate: Candidate) => {
    matched.set(join(parent, candidate.entry.rawName), candidate);
    // Ancestors are directories listed by their own parent folder.
    let ancestor = parent;
    while (ancestor && !matched.has(ancestor)) {
      const up = parentOf(ancestor);
      const ordinal = index.folders.get(up)?.index.dirs.get(ancestor.slice(up ? up.length + 1 : 0));
      const entry = ordinal === undefined ? undefined : index.folders.get(up)?.index.names[ordinal];
      if (entry) matched.set(ancestor, entry);
      ancestor = up;
    }
  };
  scan: for (const [parent, folder] of index.folders) {
    let candidates: readonly number[] | undefined;
    for (let start = 0; start + length <= q.length; start++) {
      const postings = folder.index.grams.get(q.slice(start, start + length));
      if (!postings) {
        candidates = undefined;
        break;
      }
      if (!candidates || postings.length < candidates.length) candidates = postings;
    }
    for (const ordinal of candidates ?? []) {
      if (examined >= CANDIDATE_LIMIT) {
        limited = true;
        break scan;
      }
      examined++;
      const candidate = folder.index.names[ordinal];
      if (
        candidate &&
        (hidden || !(folder.hidden || candidate.hidden)) &&
        candidate.name.includes(q)
      )
        add(parent, candidate);
    }
  }
  const grouped = new Map<string, Candidate[]>();
  for (const [path, candidate] of matched) {
    const parent = parentOf(path);
    let children = grouped.get(parent);
    if (!children) {
      children = [];
      grouped.set(parent, children);
    }
    children.push(candidate);
  }
  const result: Matched = {
    children: new Map(
      [...grouped].map(([parent, children]) => [
        parent,
        children.toSorted((a, b) => a.ordinal - b.ordinal),
      ]),
    ),
    limited,
  };
  if (queries.size >= 16) queries.clear();
  queries.set(key, result);
  return result;
}

/** True when the query hit CANDIDATE_LIMIT before examining every candidate, so results may be partial. */
export function filterLimited(index: TreeIndex, query: string, hidden: boolean): boolean {
  return query ? match(index, query.toLowerCase(), hidden).limited : false;
}

/** Loaded children only. Each query examines a bounded number of indexed candidates. */
export function flatten(
  folders: ReadonlyMap<string, Folder>,
  open: ReadonlySet<string>,
  hidden: boolean,
  query: string,
  source: readonly Change[] | TreeIndex,
): Row[] {
  const index = "marks" in source ? source : createTreeIndex(folders, source);
  const q = query.toLowerCase();
  const matchedChildren = q ? match(index, q, hidden).children : undefined;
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
