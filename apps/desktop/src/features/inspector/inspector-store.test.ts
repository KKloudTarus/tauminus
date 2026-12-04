// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import type { InspectorClient } from "@/ipc/inspector.ts";
import type { FsEntryView, FsListingView } from "@/ipc/project-files.ts";
import type { ProjectView } from "@/ipc/projects.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";
import { InspectorStore, ProjectTree } from "./inspector-store.ts";
import {
  CANDIDATE_LIMIT,
  flatten,
  filterLimited,
  sorted,
  createTreeIndex,
  type TreeIndex,
} from "./tree.ts";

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
    context: async () => "test",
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
      skipped: 0,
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
/** Counts how many candidate names a query examines across all folder indexes. */
function countingNames(index: TreeIndex) {
  let gets = 0;
  const folders = new Map(
    [...index.folders].map(([path, folder]) => [
      path,
      {
        ...folder,
        index: {
          ...folder.index,
          names: new Proxy(folder.index.names, {
            get(target, prop) {
              if (typeof prop === "string" && /^\d+$/.test(prop)) gets++;
              return Reflect.get(target, prop, target) as unknown;
            },
          }),
        },
      },
    ]),
  );
  return { index: { ...index, folders }, gets: () => gets };
}
function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe("Inspector tree", () => {
  it("settles an explicitly requested Git refresh after hide and allows later refresh", async () => {
    const { client } = fixture();
    const pending = deferred<Awaited<ReturnType<InspectorClient["status"]>>>();
    vi.mocked(client.status).mockReturnValueOnce(pending.promise);
    const tree = new ProjectTree(project, client);
    const git = tree.git();
    tree.deactivate();
    pending.resolve({ branch: "main", changes: [], skipped: 0 });
    await git;
    expect(tree.getSnapshot().git).toBe("ready");
    await tree.load();
    await tree.git();
    expect(client.status).toHaveBeenCalledTimes(2);
  });
  it("does not let a late Git refresh overwrite a failed live-only revalidation", async () => {
    const { client } = fixture();
    const tree = new ProjectTree(project, client);
    await tree.load();
    const pending = deferred<Awaited<ReturnType<InspectorClient["status"]>>>();
    vi.mocked(client.status).mockReturnValueOnce(pending.promise);
    const git = tree.git();
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
    );
    await tree.list("", true);
    pending.resolve({ branch: "main", changes: [], skipped: 0 });
    await git;
    expect(tree.getSnapshot().git).toBe("unavailable");
    expect(tree.getSnapshot().folders.get("")?.offline).toBe(true);
  });
  it("retries a root whose previous activation was cancelled while its response was pending", async () => {
    const { client } = fixture();
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockReturnValueOnce(pending.promise);
    const tree = new ProjectTree(project, client);
    const first = tree.load();
    await vi.waitFor(() => expect(client.list).toHaveBeenCalledOnce());
    tree.deactivate();
    const next = tree.load();
    pending.resolve({ path: "", entries: [entry("old")] });
    await Promise.all([first, next]);
    expect(client.list).toHaveBeenCalledTimes(2);
    expect(tree.getSnapshot().folders.get("")?.state).toBe("ready");
    expect(
      tree
        .getSnapshot()
        .folders.get("")
        ?.entries.map((e) => e.rawName),
    ).toEqual(["src", "README"]);
  });
  it("selective filtering visits matches rather than all cached siblings", () => {
    let reads = 0;
    const entries = Array.from({ length: 5000 }, (_, i) => {
      const value = entry(`f${i}`);
      Object.defineProperty(value, "rawName", {
        get() {
          reads++;
          return `f${i}`;
        },
      });
      return value;
    });
    const folders = new Map([["", { entries, state: "ready" as const }]]);
    const index = createTreeIndex(folders, []);
    reads = 0;
    expect(flatten(folders, new Set(), false, "f4999", index)).toHaveLength(1);
    expect(reads).toBeLessThan(5);
  });
  it("indexes a newly listed folder without re-reading already indexed folders", () => {
    const reads = { a: 0, b: 0 };
    const make = (tag: "a" | "b", count: number) =>
      Array.from({ length: count }, (_, i) => {
        const value = entry(`${tag}${i}`);
        for (const key of ["rawName", "name"] as const)
          Object.defineProperty(value, key, {
            get() {
              reads[tag]++;
              return `${tag}${i}`;
            },
          });
        return value;
      });
    const first = { entries: [...make("a", 3000), entry("d", "dir")], state: "ready" as const };
    const before = new Map([["", first]]);
    createTreeIndex(before, []);
    expect(reads.a).toBeGreaterThan(0);
    reads.a = 0;
    const after = new Map([
      ["", first],
      ["d", { entries: make("b", 3000), state: "ready" as const }],
    ]);
    const index = createTreeIndex(after, []);
    expect(reads.a).toBe(0);
    expect(reads.b).toBeGreaterThan(0);
    expect(flatten(after, new Set(), false, "b2999", index)).toHaveLength(2);
    expect(reads.a).toBe(0);
  });
  it("bounds candidate work for a no-match query built from common grams", () => {
    const folders = new Map(
      Array.from({ length: 20 }, (_unused, f) => [
        f === 0 ? "" : `d${f}`,
        {
          state: "ready" as const,
          entries: Array.from({ length: 5000 }, (_, i) => entry(`abc-${f}-${i}-bcd.txt`)),
        },
      ]),
    );
    const index = createTreeIndex(folders, []);
    const counter = countingNames(index);
    const counted = counter.index;
    expect(flatten(folders, new Set(), false, "abcd", counted)).toEqual([]);
    expect(counter.gets()).toBeLessThan(10);
    expect(filterLimited(counted, "abcd", false)).toBe(false);
    expect(flatten(folders, new Set(), false, "abc-0-4999-bcd", index)).toHaveLength(1);
  });
  it("caps candidate examination across folders and reports a limited filter", () => {
    const folders = new Map(
      Array.from({ length: 5 }, (_unused, f) => [
        f === 0 ? "" : `d${f}`,
        {
          state: "ready" as const,
          entries: [
            ...(f === 0 ? [1, 2, 3, 4].map((d) => entry(`d${d}`, "dir")) : []),
            ...Array.from({ length: f === 0 ? 4996 : 5000 }, (_, i) => entry(`abcd-${f}-${i}.txt`)),
          ],
        },
      ]),
    );
    const index = createTreeIndex(folders, []);
    const counter = countingNames(index);
    const counted = counter.index;
    const rows = flatten(folders, new Set(), false, "abcd", counted);
    expect(rows.length).toBeGreaterThanOrEqual(CANDIDATE_LIMIT);
    expect(rows.length).toBeLessThanOrEqual(CANDIDATE_LIMIT + 4);
    // Ancestor directory lookups for the (at most 4) matched folders add a few extra reads.
    expect(counter.gets()).toBeLessThanOrEqual(CANDIDATE_LIMIT + 4);
    expect(filterLimited(counted, "abcd", false)).toBe(true);
    expect(filterLimited(counted, "abcd-3-", false)).toBe(false);
  });
  it("collapsing during a reveal's pending listing does not reopen or persist the parent", async () => {
    const { client, rows, saved } = fixture();
    rows.set("", [entry("deep", "dir")]);
    rows.set("deep", [entry("file")]);
    const tree = new ProjectTree(project, client);
    await tree.load();
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementationOnce(() => pending.promise);
    const revealing = tree.reveal("deep/file");
    await vi.waitFor(() => expect(client.list).toHaveBeenCalledTimes(2));
    tree.collapse();
    pending.resolve({ path: "deep", entries: [entry("file")] });
    expect(await revealing).toBe(false);
    await vi.waitFor(() => expect(saved.get("p")).toEqual([]));
    expect([...tree.getSnapshot().open]).toEqual([]);
    expect(vi.mocked(client.saveBranches).mock.calls.every(([, paths]) => paths.length === 0)).toBe(
      true,
    );
  });
  it("collapsing during restoration's first branch listing skips queued siblings", async () => {
    const { client, rows, saved } = fixture();
    rows.set("", [entry("a", "dir"), entry("b", "dir")]);
    rows.set("a", [entry("x")]);
    rows.set("b", [entry("y")]);
    saved.set("p", ["a", "b"]);
    const tree = new ProjectTree(project, client);
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementation(async (_p, path) =>
      path === "a" ? pending.promise : { path, entries: rows.get(path) ?? [] },
    );
    const loading = tree.load();
    await vi.waitFor(() =>
      expect(vi.mocked(client.list).mock.calls.map(([, p]) => p)).toContain("a"),
    );
    tree.collapse();
    pending.resolve({ path: "a", entries: [entry("x")] });
    await loading;
    expect(vi.mocked(client.list).mock.calls.map(([, p]) => p)).not.toContain("b");
    expect([...tree.getSnapshot().open]).toEqual([]);
    expect(vi.mocked(client.saveBranches).mock.calls.every(([, paths]) => paths.length === 0)).toBe(
      true,
    );
  });
  it("does not restore late branches after Collapse all", async () => {
    const { client } = fixture();
    const reply = deferred<readonly string[]>();
    vi.mocked(client.branches).mockReturnValue(reply.promise);
    const tree = new ProjectTree(project, client);
    const loading = tree.load();
    tree.collapse();
    reply.resolve(["src"]);
    await loading;
    expect([...tree.getSnapshot().open]).toEqual([]);
    expect(vi.mocked(client.list).mock.calls.map(([, p]) => p)).not.toContain("src");
  });
  it("revalidates a cached remote root on the next activation", async () => {
    const { client } = fixture();
    const tree = new ProjectTree({ ...project, host: "remote" }, client);
    await tree.load();
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
    );
    await tree.load();
    expect(tree.getSnapshot().folders.get("")?.offline).toBe(true);
    expect(client.list).toHaveBeenCalledTimes(2);
  });
  it("never expands a denied folder merely because its name matches the filter", async () => {
    const { client } = fixture();
    const tree = new ProjectTree(project, client);
    await tree.load();
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "not_allowed", message: "Denied" }),
    );
    await tree.toggle("src");
    const rows = flatten(tree.getSnapshot().folders, tree.getSnapshot().open, false, "src", []);
    expect(rows[0]?.open).toBe(false);
  });
  it("does not rebuild all Git aggregates when only the visible expansion changes", () => {
    let reads = 0;
    const changes = Array.from({ length: 100_000 }, (_, i) => ({
      get path() {
        reads++;
        return `src/f${i}`;
      },
      status: " M",
    }));
    const folders = new Map([["", { state: "ready" as const, entries: [entry("src", "dir")] }]]);
    flatten(folders, new Set(), false, "", changes);
    reads = 0;
    expect(flatten(folders, new Set(), false, "", changes)).toHaveLength(1);
    expect(reads).toBe(0);
  });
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
