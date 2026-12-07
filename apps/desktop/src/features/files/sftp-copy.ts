// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { EntryView, FilesClient, Listing } from "@/ipc/index.ts";
import { joinPath } from "./files-store.ts";

export interface Location {
  host: string;
  session?: number | undefined;
  path: string;
}
export type Picked = Pick<EntryView, "name" | "kind">;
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
  const pending = entries
    .map((entry) => ({ entry, from: source.path, into: dest.path }))
    .toReversed();
  while (pending.length) {
    const { entry, from, into } = pending.pop()!;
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
    // oxlint-disable-next-line no-await-in-loop -- never traverse a pre-existing link at the destination.
    await (dest.host
      ? client.change(handle(dest), { kind: "mkdir", path: target })
      : client.localChange(
          source.host
            ? { kind: "transferMkdir", parent: into, name: entry.name }
            : { kind: "mkdir", path: target },
        ));
    onDirectory?.();
    for (const child of children.entries.toReversed())
      if (child.kind === "dir" || child.kind === "file")
        pending.push({ entry: child, from: path, into: target });
  }
}
