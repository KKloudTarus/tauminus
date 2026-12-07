// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { EntryView, FilesClient, Listing } from "@/ipc/index.ts";
import { joinPath } from "./files-store.ts";

export interface Location {
  host: string;
  session?: number | undefined;
  path: string;
}
export type Picked = Pick<EntryView, "name" | "kind"> &
  Partial<Pick<EntryView, "mode" | "modified">>;
export async function listAt(client: FilesClient, loc: Location): Promise<Listing> {
  return loc.host ? client.list(handle(loc), loc.path) : client.localList(loc.path);
}
function handle(loc: Location): number {
  if (loc.session === undefined) throw new Error("Connect to browse this host.");
  return loc.session;
}
function copyFile(client: FilesClient, source: Location, dest: Location, replace: boolean) {
  if (!source.host && !dest.host) return client.localCopy(source.path, dest.path);
  if (!source.host) return client.upload(handle(dest), source.path, dest.path, replace);
  if (!dest.host) return client.download(handle(source), source.path, dest.path, replace);
  return client.copy(handle(source), source.path, handle(dest), dest.path, replace);
}
function canonical(path: string) {
  const normalized = (/^[a-z]:|^\\\\/i.test(path) ? path.replaceAll("\\", "/") : path).replace(
    /\/+$/,
    "",
  );
  return /^[A-Za-z]:|^\/\//.test(normalized) ? normalized.toLowerCase() : normalized;
}
/** Each selected folder is enumerated without following links; directories exist before children are queued. */
export async function copySelection(
  client: FilesClient,
  source: Location,
  dest: Location,
  entries: readonly Picked[],
  replace: boolean,
  ids: number[],
  onDirectory?: () => void,
): Promise<void> {
  const directories: { id: number; start: number; depth: number }[] = [];
  const pending = entries
    .map((entry) => ({ entry, from: source.path, into: dest.path, depth: 0 }))
    .toReversed();
  async function seal(depth: number) {
    while (directories.length && directories[directories.length - 1]!.depth >= depth) {
      const dir = directories[directories.length - 1]!;
      // oxlint-disable-next-line no-await-in-loop -- register descendants before their parent.
      await client.localChange({
        kind: "sealDirectory",
        id: dir.id,
        children: ids.slice(dir.start),
      });
      directories.pop();
    }
  }
  try {
    while (pending.length) {
      const { entry, from, into, depth } = pending.pop()!;
      // oxlint-disable-next-line no-await-in-loop -- close completed subtrees in postorder.
      await seal(depth);
      if (
        !entry.name ||
        /[/\0]/.test(entry.name) ||
        (((!dest.host && source.host) || /^[A-Za-z]:|^\\\\/.test(from)) &&
          entry.name.includes("\\")) ||
        entry.name === "." ||
        entry.name === ".."
      )
        throw new Error("Invalid entry name.");
      const path = joinPath(from, entry.name);
      const target = joinPath(into, entry.name);
      if (
        source.host === dest.host &&
        (canonical(path) === canonical(target) ||
          (entry.kind === "dir" && canonical(target).startsWith(canonical(path) + "/")))
      )
        throw new Error("Choose a destination outside the source.");
      if (entry.kind === "file") {
        // oxlint-disable-next-line no-await-in-loop -- queue each file in selection order.
        ids.push(await copyFile(client, { ...source, path }, { ...dest, path: into }, replace));
        continue;
      }
      if (entry.kind !== "dir") throw new Error("Only regular files and folders can be copied.");
      // oxlint-disable-next-line no-await-in-loop -- read before creating a destination.
      const children = await listAt(client, { ...source, path });
      const mkdir = {
        kind: "transferMkdir" as const,
        parent: into,
        name: entry.name,
        local_source: !source.host,
        mode: entry.mode ?? null,
        modified: entry.modified ?? null,
      };
      // oxlint-disable-next-line no-await-in-loop -- create the parent before queueing its descendants.
      const result = await (dest.host
        ? client.change(handle(dest), mkdir)
        : client.localChange(mkdir));
      const id = typeof result === "object" && result ? result.id : result;
      const workPath = typeof result === "object" && result ? result.workPath : target;
      if (typeof id === "number") {
        ids.push(id);
        directories.push({ id, start: ids.length, depth });
      }
      onDirectory?.();
      for (const child of children.entries.toReversed())
        if (child.kind === "dir" || child.kind === "file")
          pending.push({ entry: child, from: path, into: workPath, depth: depth + 1 });
    }
    await seal(0);
  } catch (error) {
    // An open ancestor is incomplete. Its staged descendants cannot be published.
    const root = directories[0];
    if (root) await client.cancelGroup(ids.slice(root.start - 1));
    throw error;
  }
}

export interface CopyRoot {
  host: string;
  parent: string;
  name: string;
  kind: Picked["kind"];
}
export interface CopyGroup {
  ids: number[];
  name: "Source" | "Destination";
  host: string;
  path: string;
  roots: CopyRoot[];
}

// Retain the source paths while this window's queue exists. Browse session
// handles expire as panes close and are always obtained again on restart.
const copyGroups = new WeakMap<FilesClient, CopyGroup[]>();
export function groupsFor(client: FilesClient): CopyGroup[] {
  return copyGroups.get(client) ?? [];
}
export function rememberGroup(client: FilesClient, group: CopyGroup, listed: ReadonlySet<number>) {
  const groups = groupsFor(client).filter((g) => g.ids.some((id) => listed.has(id)));
  const next = [...groups, group];
  copyGroups.set(client, next);
  return next;
}

/** Restart into a newly created directory. No entry in the uncertain tree is opened for writing. */
export async function restartGroup(
  client: FilesClient,
  group: CopyGroup,
  folder: string,
  destination: Location,
  sourceFor: (host: string) => Location | undefined,
  ids: number[],
  created: () => void,
) {
  if (!folder.trim() || folder === "." || folder === ".." || /[/\\\0]/u.test(folder))
    throw new Error("Choose a new folder name, without path separators.");
  if (group.host !== destination.host)
    throw new Error("Reconnect the original destination host before restarting.");
  const path = joinPath(group.path, folder);
  if (group.roots.some((root) => canonical(joinPath(group.path, root.name)) === canonical(path)))
    throw new Error("Use a folder name different from the original destination.");
  const entries: { source: Location; entry: Picked }[] = [];
  const listings = new Map<string, Map<string, Picked>>();
  async function original(source: Location, name: string) {
    if (!source.host) return client.localEntry(joinPath(source.path, name));
    const key = JSON.stringify([source.host, source.path]);
    let listing = listings.get(key);
    if (!listing) {
      listing = new Map((await listAt(client, source)).entries.map((entry) => [entry.name, entry]));
      listings.set(key, listing);
    }
    return listing.get(name);
  }
  for (const root of group.roots) {
    const live = sourceFor(root.host);
    if (!live) throw new Error("Reconnect the original source host before restarting.");
    const source = { ...live, path: root.parent };
    const from = joinPath(root.parent, root.name);
    if (
      root.host === destination.host &&
      root.kind === "dir" &&
      (canonical(path) === canonical(from) || canonical(path).startsWith(canonical(from) + "/"))
    )
      throw new Error("Choose a destination outside the source.");
    // oxlint-disable-next-line no-await-in-loop -- verify each location before creating the new target
    const entry = await original(source, root.name);
    if (!entry || entry.name !== root.name || entry.kind !== root.kind)
      throw new Error("The original source changed: " + from);
    entries.push({ source, entry });
  }
  const mkdir = {
    kind: "transferMkdir" as const,
    parent: group.path,
    name: folder,
    local_source: false,
    mode: 0o700,
    modified: null,
  };
  const receipt = destination.host
    ? await client.change(handle(destination), mkdir)
    : await client.localChange(mkdir);
  if (
    !receipt ||
    typeof receipt !== "object" ||
    !receipt.workPath ||
    canonical(receipt.workPath) === canonical(path)
  ) {
    if (typeof receipt === "number") await client.cancelGroup([receipt]);
    else if (receipt && typeof receipt === "object") await client.cancelGroup([receipt.id]);
    throw new Error(
      "The destination did not provide a private staging directory for this restart.",
    );
  }
  const { id: wrapper, workPath: work } = receipt;
  ids.push(wrapper);
  created();
  try {
    for (const { source, entry } of entries) {
      // oxlint-disable-next-line no-await-in-loop -- queue the original roots in order before sealing the new wrapper
      await copySelection(
        client,
        source,
        { ...destination, path: work },
        [entry],
        false,
        ids,
        created,
      );
    }
    await client.localChange({ kind: "sealDirectory", id: wrapper, children: ids.slice(1) });
  } catch (error) {
    if (ids.length) await client.cancelGroup(ids);
    throw error;
  }
}
