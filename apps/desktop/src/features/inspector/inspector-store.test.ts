// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import type { InspectorClient } from "@/ipc/inspector.ts";
import type { FsEntryView, FsListingView } from "@/ipc/project-files.ts";
import type { ProjectView } from "@/ipc/projects.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";
import { InspectorStore, ProjectTree } from "./inspector-store.ts";
import { flatten, sorted } from "./tree.ts";

export const project: ProjectView = {
  id: "p",
  host: null,
  hostKnown: true,
  path: "/work",
  name: "Work",
  origin: { kind: "manual" },
  order: 0,
  home: false,
};
export const entry = (
  rawName: string,
  kind: FsEntryView["kind"] = "file",
  name = rawName,
): FsEntryView => ({
  rawName,
  name,
  kind,
  size: 0,
  modified: null,
  mode: null,
  uid: null,
  gid: null,
  owner: null,
  group: null,
  sizeClass: null,
});
export function fixture() {
  const rows = new Map<string, FsEntryView[]>([
    ["", [entry("src", "dir"), entry("README")]],
    ["src", [entry("a"), entry("b"), entry("c")]],
  ]);
  const saved = new Map<string, readonly string[]>();
  const client: InspectorClient = {
    list: vi.fn<InspectorClient["list"]>(async (_project, path) => ({
      path,
      entries: rows.get(path) ?? [],
    })),
    read: vi.fn<InspectorClient["read"]>(async () => ({
      kind: "metadataOnly" as const,
      entry: entry("README"),
      reason: "binary" as const,
    })),
    readRange: async () => ({
      entry: entry("large"),
      offset: 0,
      length: 0,
      eof: true,
      bytes: new Uint8Array(),
    }),
    status: vi.fn<InspectorClient["status"]>(async () => ({
      branch: "main",
      changes: ["a", "b", "c"].map((name) => ({ path: `src/${name}`, status: " M" })),
    })),
    diff: vi.fn<InspectorClient["diff"]>(async () => new Uint8Array()),
    branches: vi.fn<InspectorClient["branches"]>(async (id) => saved.get(id) ?? []),
    saveBranches: vi.fn<InspectorClient["saveBranches"]>(async (id, paths) => {
      saved.set(id, [...paths]);
    }),
    linkTarget: async (_project, path) => ({ path, directory: false }),
    reveal: vi.fn<InspectorClient["reveal"]>(async () => {}),
  };
  return { rows, saved, client };
}
function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe("Inspector tree", () => {
  it("sorts folders first case-insensitively and keeps raw names distinct", () => {
    expect(
      sorted([entry("z"), entry("b", "dir"), entry("A"), entry("a", "dir")]).map((e) => e.rawName),
    ).toEqual(["a", "b", "A", "z"]);
    const folders = new Map([
      [
        "",
        {
          state: "ready" as const,
          entries: [entry("raw1", "file", "same"), entry("raw2", "file", "same")],
        },
      ],
    ]);
    expect(flatten(folders, new Set(), false, "", []).map((r) => r.path)).toEqual(["raw1", "raw2"]);
  });
  it("mount listing never probes Git or reads files; expands once and counts all changed children", async () => {
    const { client } = fixture();
    const tree = new ProjectTree(project, client);
    await tree.load();
    await tree.toggle("src");
    await tree.toggle("src");
    expect(client.list).toHaveBeenCalledTimes(2);
    expect(client.status).not.toHaveBeenCalled();
    expect(client.read).not.toHaveBeenCalled();
    await tree.git();
    expect(
      flatten(
        tree.getSnapshot().folders,
        tree.getSnapshot().open,
        false,
        "",
        tree.getSnapshot().changes,
      )[0]?.count,
    ).toBe(3);
  });
  it("filters loaded collapsed children with ancestors, preserves expansion and hides dotfiles until asked", async () => {
    const { client, rows } = fixture();
    rows.get("src")!.push(entry(".hidden"));
    const tree = new ProjectTree(project, client);
    await tree.load();
    await tree.toggle("src");
    await tree.toggle("src");
    const before = vi.mocked(client.list).mock.calls.length;
    const state = tree.getSnapshot();
    expect(flatten(state.folders, state.open, false, "b", []).map((r) => r.path)).toEqual([
      "src",
      "src/b",
    ]);
    expect(flatten(state.folders, state.open, false, "hidden", [])).toEqual([]);
    expect(flatten(state.folders, state.open, true, "hidden", []).map((r) => r.path)).toEqual([
      "src",
      "src/.hidden",
    ]);
    expect(tree.getSnapshot().open.size).toBe(0);
    expect(client.list).toHaveBeenCalledTimes(before);
  });
  it("keeps permission-denied folders closed, retries, and retains stale rows only offline", async () => {
    const { client } = fixture();
    const tree = new ProjectTree(project, client);
    await tree.load();
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "not_allowed", message: "Remote host: permission denied" }),
    );
    await tree.toggle("src");
    expect(tree.getSnapshot().open.has("src")).toBe(false);
    expect(tree.getSnapshot().folders.get("src")?.error).toContain("permission denied");
    await tree.toggle("src");
    expect(tree.getSnapshot().open.has("src")).toBe(true);
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "connect_failed", message: "Listing needs a connection" }),
    );
    await tree.git();
    await tree.list("src", true);
    expect(tree.getSnapshot().git).toBe("unavailable");
    expect(tree.getSnapshot().gitReason).toContain("last known");
    expect(tree.getSnapshot().changes).toHaveLength(3);
    expect(tree.getSnapshot().folders.get("src")?.entries).toHaveLength(3);
    expect(tree.getSnapshot().folders.get("src")?.offline).toBe(true);
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "not_allowed", message: "Denied" }),
    );
    await tree.list("src", true);
    expect(tree.getSnapshot().folders.get("src")?.entries).toEqual([]);
    expect(tree.getSnapshot().open.has("src")).toBe(false);
  });
  it("restores saved branches on a new controller and keeps project caches independent", async () => {
    const { client, saved } = fixture();
    const store = new InspectorStore(client);
    const first = store.tree(project);
    await first.load();
    await first.toggle("src");
    await vi.waitFor(() => expect(saved.get("p")).toEqual(["src"]));
    expect(store.tree({ ...project, id: "other" }).getSnapshot().open.size).toBe(0);
    expect(store.tree(project)).toBe(first);
    const restored = new InspectorStore(client).tree(project);
    await restored.load();
    expect(restored.getSnapshot().open.has("src")).toBe(true);
    expect(restored.getSnapshot().folders.get("src")?.entries).toHaveLength(3);
  });
  it("does not reopen a delayed folder after Collapse all; unrelated sibling expansions both finish", async () => {
    const { client, rows } = fixture();
    rows.get("")!.push(entry("lib", "dir"));
    const tree = new ProjectTree(project, client);
    await tree.load();
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementationOnce(() => pending.promise);
    const opening = tree.toggle("src");
    tree.collapse();
    pending.resolve({ path: "src", entries: [entry("x")] });
    await opening;
    expect(tree.getSnapshot().open.size).toBe(0);
    const pending2 = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementationOnce(() => pending2.promise);
    const a = tree.toggle("lib");
    await tree.toggle("src");
    pending2.resolve({ path: "lib", entries: [] });
    await a;
    expect([...tree.getSnapshot().open].toSorted()).toEqual(["lib", "src"]);
  });
  it("rejects old endpoint replies and queued persistence after same-id repoint", async () => {
    const { client } = fixture();
    const store = new InspectorStore(client);
    const a = store.tree(project, "A");
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementationOnce(() => pending.promise);
    const load = a.list("");
    const b = store.tree(project, "B");
    await b.load();
    pending.resolve({ path: "", entries: [entry("from-A")] });
    await load;
    expect(a.getSnapshot().folders.get("")?.entries).toEqual([]);
    expect(
      b
        .getSnapshot()
        .folders.get("")
        ?.entries.some((e) => e.rawName === "from-A"),
    ).toBe(false);
  });
  it("caps each folder at 5000 without listing more while filtering", async () => {
    const { client, rows } = fixture();
    rows.set(
      "",
      Array.from({ length: 5100 }, (_, i) => entry(String(i).padStart(5, "0"))),
    );
    const tree = new ProjectTree(project, client);
    await tree.load();
    expect(tree.getSnapshot().folders.get("")?.entries).toHaveLength(5000);
    expect(tree.getSnapshot().folders.get("")?.more).toBe(100);
    expect(flatten(tree.getSnapshot().folders, new Set(), true, "05099", [])).toEqual([]);
    expect(client.list).toHaveBeenCalledTimes(1);
  });
});
