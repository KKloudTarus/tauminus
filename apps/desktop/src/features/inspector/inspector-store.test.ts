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
  queryWork,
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
    // Each visited folder spends one unit of the same budget as a candidate name.
    expect(rows.length).toBeGreaterThanOrEqual(CANDIDATE_LIMIT - 10);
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
    expect(tree.getSnapshot().open.has("src")).toBe(true);
    expect(
      flatten(
        tree.getSnapshot().folders,
        tree.getSnapshot().open,
        false,
        "",
        tree.getSnapshot().index,
      ).find((r) => r.path === "src")?.open,
    ).toBe(false);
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

const nested = () => {
  const f = fixture();
  f.rows.set("", [entry("deep", "dir")]);
  f.rows.set("deep", [entry("inner", "dir")]);
  f.rows.set("deep/inner", [entry("file")]);
  return f;
};
const manyFolders = (count: number) => {
  const folders = new Map<string, { entries: FsEntryView[]; state: "ready" }>([
    [
      "",
      {
        state: "ready",
        entries: Array.from({ length: count }, (_, i) => entry(`d${i}`, "dir")),
      },
    ],
  ]);
  for (let i = 0; i < count; i++)
    folders.set(`d${i}`, {
      state: "ready",
      entries: [entry(`alpha-${i}.txt`), entry(`beta-${i}.txt`), entry(`gamma-${i}.txt`)],
    });
  return folders;
};

describe("Inspector tree round 3", () => {
  it("Collapse all while a link target's parent listing is pending leaves the target closed and unsaved", async () => {
    const { client, rows, saved } = nested();
    const tree = new ProjectTree(project, client);
    await tree.load();
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementation(async (_p, path) =>
      path === "deep" ? pending.promise : { path, entries: rows.get(path) ?? [] },
    );
    const opening = tree.openDirectory("deep/inner");
    await vi.waitFor(() =>
      expect(vi.mocked(client.list).mock.calls.map(([, p]) => p)).toContain("deep"),
    );
    tree.collapse();
    pending.resolve({ path: "deep", entries: rows.get("deep") ?? [] });
    expect(await opening).toBe(false);
    await vi.waitFor(() => expect(saved.get("p")).toEqual([]));
    expect([...tree.getSnapshot().open]).toEqual([]);
    expect(vi.mocked(client.saveBranches).mock.calls.every(([, paths]) => paths.length === 0)).toBe(
      true,
    );
    await tree.toggle("deep");
    const state = tree.getSnapshot();
    expect([...state.open]).toEqual(["deep"]);
    expect(
      flatten(state.folders, state.open, false, "", state.index).find(
        (r) => r.path === "deep/inner",
      )?.open,
    ).toBe(false);
  });
  it("Collapse all while a link target's own listing is pending leaves the target closed and unsaved", async () => {
    const { client, rows, saved } = nested();
    const tree = new ProjectTree(project, client);
    await tree.load();
    const pending = deferred<FsListingView>();
    vi.mocked(client.list).mockImplementation(async (_p, path) =>
      path === "deep/inner" ? pending.promise : { path, entries: rows.get(path) ?? [] },
    );
    const opening = tree.openDirectory("deep/inner");
    await vi.waitFor(() =>
      expect(vi.mocked(client.list).mock.calls.map(([, p]) => p)).toContain("deep/inner"),
    );
    tree.collapse();
    pending.resolve({ path: "deep/inner", entries: rows.get("deep/inner") ?? [] });
    expect(await opening).toBe(false);
    await vi.waitFor(() => expect(saved.get("p")).toEqual([]));
    expect([...tree.getSnapshot().open]).toEqual([]);
    expect(
      vi.mocked(client.saveBranches).mock.calls.some(([, paths]) => paths.includes("deep/inner")),
    ).toBe(false);
  });
  it("openDirectory opens the parent chain and target, and never closes an already open folder", async () => {
    const { client, saved } = nested();
    const tree = new ProjectTree(project, client);
    await tree.load();
    expect(await tree.openDirectory("deep/inner")).toBe(true);
    expect(await tree.openDirectory("deep/inner")).toBe(true);
    expect([...tree.getSnapshot().open].toSorted()).toEqual(["deep", "deep/inner"]);
    await vi.waitFor(() => expect(saved.get("p")?.toSorted()).toEqual(["deep", "deep/inner"]));
  });
  it("relist resumes saved branch restoration after an offline restart", async () => {
    const { client, rows, saved } = fixture();
    rows.set("", [entry("src", "dir")]);
    rows.set("src", [entry("inner", "dir")]);
    rows.set("src/inner", [entry("leaf")]);
    saved.set("p", ["src", "src/inner"]);
    vi.mocked(client.list).mockRejectedValueOnce(
      new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
    );
    const tree = new ProjectTree(project, client);
    await tree.load();
    expect(tree.getSnapshot().folders.get("")?.offline).toBe(true);
    expect(tree.getSnapshot().folders.has("src")).toBe(false);
    expect(await tree.relist("")).toBe(true);
    const state = tree.getSnapshot();
    expect(state.folders.get("src")?.state).toBe("ready");
    expect(state.folders.get("src/inner")?.state).toBe("ready");
    expect([...state.open].toSorted()).toEqual(["src", "src/inner"]);
    expect(
      flatten(state.folders, state.open, false, "", state.index).map((r) => [r.path, r.open]),
    ).toEqual([
      ["src", true],
      ["src/inner", true],
      ["src/inner/leaf", false],
    ]);
    await tree.toggle("src");
    const closed = tree.getSnapshot();
    expect(closed.open.has("src")).toBe(false);
    expect(
      flatten(closed.folders, closed.open, false, "", closed.index).map((r) => r.path),
    ).toEqual(["src"]);
  });
});

const visits = (folders: ReturnType<typeof manyFolders>, query: string) => {
  const index = createTreeIndex(folders, []);
  queryWork.folders = 0;
  const rows = flatten(folders, new Set(), false, query, index);
  return { folders: queryWork.folders, rows };
};

describe("Inspector filter index scale", () => {
  it("an absent query visits no folders however many are cached", () => {
    const small = visits(manyFolders(64), "zzzz");
    const large = visits(manyFolders(512), "zzzz");
    expect(small).toEqual({ folders: 0, rows: [] });
    expect(large).toEqual({ folders: 0, rows: [] });
  });
  it("a name present in one folder visits only that folder and shows its ancestors", () => {
    const folders = manyFolders(512);
    const { folders: visited, rows } = visits(folders, "gamma-300.txt");
    expect(visited).toBeLessThanOrEqual(2);
    expect(rows.map((r) => r.path)).toEqual(["d300", "d300/gamma-300.txt"]);
  });
  it("keeps the incremental gram index equal to a fresh one as listings change", () => {
    const first = manyFolders(8);
    const before = createTreeIndex(first, []);
    const next = new Map(first);
    next.set("d3", { state: "ready", entries: [entry("renamed-3.txt")] });
    next.delete("d5");
    next.set("d9", { state: "ready", entries: [entry("gamma-9.txt")] });
    const incremental = createTreeIndex(next, [], before);
    const fresh = createTreeIndex(new Map(next), []);
    for (const query of ["gamma", "renamed", "beta-3", "beta-5", "gamma-9", "alpha-3"])
      expect(flatten(next, new Set(), false, query, incremental).map((r) => r.path)).toEqual(
        flatten(next, new Set(), false, query, fresh).map((r) => r.path),
      );
  });
  it("hidden folders and entries do not spend the budget while hidden files are off", () => {
    const names = (n: number) =>
      Array.from({ length: 5000 }, (_, i) => entry(`needle.txt-${n}-${i}`));
    const folders = new Map<string, { entries: FsEntryView[]; state: "ready" }>([
      [
        "",
        {
          state: "ready",
          entries: [".a", ".b", ".c", ".d", "src"].map((name) => entry(name, "dir")),
        },
      ],
      ...[".a", ".b", ".c", ".d"].map(
        (name, n) => [name, { state: "ready" as const, entries: names(n) }] as const,
      ),
      ["src", { state: "ready" as const, entries: [entry("needle.txt")] }] as const,
    ]);
    const index = createTreeIndex(folders, []);
    expect(flatten(folders, new Set(), false, "needle.txt", index).map((r) => r.path)).toEqual([
      "src",
      "src/needle.txt",
    ]);
    expect(filterLimited(index, "needle.txt", false)).toBe(false);
    expect(filterLimited(index, "needle.txt", true)).toBe(true);
    const mixed = new Map(folders);
    mixed.set("src", {
      state: "ready",
      entries: [
        entry("needle.txt"),
        ...Array.from({ length: 4000 }, (_, i) => entry(`.needle.txt-${i}`)),
      ],
    });
    const mixedIndex = createTreeIndex(mixed, []);
    expect(filterLimited(mixedIndex, "needle.txt", false)).toBe(false);
  });
});

describe("Inspector latest review regressions", () => {
  it("prunes collapsed descendants before restart so a nested folder opens on its first click", async () => {
    const { client, saved } = nested();
    const tree = new ProjectTree(project, client);
    await tree.load();
    await tree.toggle("deep");
    await tree.toggle("deep/inner");
    await tree.toggle("deep");
    expect([...tree.getSnapshot().open]).toEqual([]);
    await vi.waitFor(() => expect(saved.get("p")).toEqual([]));
    const restarted = new ProjectTree(project, client);
    await restarted.load();
    await restarted.toggle("deep");
    await restarted.toggle("deep/inner");
    expect(restarted.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
    expect(restarted.getSnapshot().open.has("deep/inner")).toBe(true);
  });
  it("discards orphaned descendant bits from older saves", async () => {
    const { client, saved } = nested();
    saved.set("p", ["deep/inner"]);
    const tree = new ProjectTree(project, client);
    await tree.load();
    expect([...tree.getSnapshot().open]).toEqual([]);
    await tree.toggle("deep");
    await tree.toggle("deep/inner");
    expect(tree.getSnapshot().open.has("deep/inner")).toBe(true);
    expect(tree.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
  });
  it("unfiltered traversal visits visible entries only after indexing a mostly hidden listing", () => {
    let entryVisits = 0;
    const entries = Array.from({ length: 5000 }, (_, i) => {
      const raw = i === 4999 ? "visible.txt" : `.hidden-${i}`;
      return {
        ...entry(raw),
        get rawName() {
          entryVisits++;
          return raw;
        },
      };
    });
    const folders = new Map([
      ["", { entries: [entry("src", "dir")], state: "ready" as const }],
      ["src", { entries, state: "ready" as const }],
    ]);
    const index = createTreeIndex(folders, []);
    entryVisits = 0;
    expect(flatten(folders, new Set(["src"]), false, "", index).map((r) => r.path)).toEqual([
      "src",
      "src/visible.txt",
    ]);
    expect(entryVisits).toBeLessThan(5);
    expect(flatten(folders, new Set(["src"]), true, "", index)).toHaveLength(5001);
  });
});

it("collapsing an ancestor cancels a pending directory target before it can create an orphan", async () => {
  const { client, rows, saved } = nested();
  const tree = new ProjectTree(project, client);
  await tree.load();
  await tree.toggle("deep");
  const pending = deferred<FsListingView>();
  vi.mocked(client.list).mockImplementationOnce(() => pending.promise);
  const opening = tree.openDirectory("deep/inner");
  await vi.waitFor(() => expect(client.list).toHaveBeenCalledWith("p", "deep/inner"));
  await tree.toggle("deep");
  pending.resolve({ path: "deep/inner", entries: rows.get("deep/inner") ?? [] });
  expect(await opening).toBe(false);
  expect([...tree.getSnapshot().open]).toEqual([]);
  await vi.waitFor(() => expect(saved.get("p")).toEqual([]));
});

it("a failed parent retains expansion intent and Retry restores descendants without manual reopening", async () => {
  const { client, saved, rows } = nested();
  rows.get("")!.push(entry("sibling", "dir"));
  saved.set("p", ["deep", "deep/inner"]);
  const original = vi.mocked(client.list).getMockImplementation()!;
  vi.mocked(client.list).mockImplementation(async (id, path) => {
    if (path === "deep") throw new Error("Temporarily denied");
    return original(id, path);
  });
  const tree = new ProjectTree(project, client);
  await tree.load();
  expect([...tree.getSnapshot().open]).toEqual(["deep", "deep/inner"]);
  for (const query of ["", "deep"]) {
    const state = tree.getSnapshot();
    expect(
      flatten(state.folders, state.open, false, query, state.index).find((r) => r.path === "deep")
        ?.open,
    ).toBe(false);
  }
  const deniedRequests = vi
    .mocked(client.list)
    .mock.calls.filter(([, path]) => path === "deep").length;
  await tree.toggle("sibling");
  await vi.waitFor(() =>
    expect(saved.get("p")?.toSorted()).toEqual(["deep", "deep/inner", "sibling"]),
  );
  expect(vi.mocked(client.list).mock.calls.filter(([, path]) => path === "deep")).toHaveLength(
    deniedRequests,
  );
  vi.mocked(client.list).mockImplementation(original);
  // Matches the Inspector Retry action: one toggle must reopen the whole saved subtree.
  await tree.toggle("deep");
  expect(tree.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
  const recovered = tree.getSnapshot();
  expect(
    flatten(recovered.folders, recovered.open, false, "", recovered.index).find(
      (r) => r.path === "deep/inner",
    )?.open,
  ).toBe(true);
  await tree.toggle("sibling");
  await vi.waitFor(() => expect(saved.get("p")).toEqual(["deep", "deep/inner"]));
  const restarted = new ProjectTree(project, client);
  await restarted.load();
  expect(restarted.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
  expect(restarted.getSnapshot().open.has("deep/inner")).toBe(true);
});

it("an intent captured before a hide stays cancelled after reopening", async () => {
  const { client } = fixture();
  const tree = new ProjectTree(project, client);
  await tree.load();
  const current = tree.captureIntent();
  tree.deactivate();
  await tree.load();
  expect(current()).toBe(false);
  expect(await tree.openDirectory("src", current)).toBe(false);
  expect(tree.getSnapshot().open.size).toBe(0);
});

it("collapsing one branch preserves unrelated restoration and pending expansions", async () => {
  const { client, saved, rows } = fixture();
  rows.set(
    "",
    ["a", "b", "c"].map((name) => entry(name, "dir")),
  );
  for (const name of ["a", "b", "c"]) rows.set(name, [entry("leaf")]);
  saved.set("p", ["a", "b", "c"]);
  const pending = deferred<FsListingView>();
  vi.mocked(client.list).mockImplementation(async (_p, path) =>
    path === "b" ? pending.promise : { path, entries: rows.get(path) ?? [] },
  );
  const tree = new ProjectTree(project, client);
  const loading = tree.load();
  await vi.waitFor(() => expect(client.list).toHaveBeenCalledWith("p", "b"));
  await tree.toggle("a");
  pending.resolve({ path: "b", entries: rows.get("b")! });
  await loading;
  expect([...tree.getSnapshot().open].toSorted()).toEqual(["b", "c"]);
  expect(tree.getSnapshot().folders.get("c")?.state).toBe("ready");
  await tree.toggle("c");
  expect(tree.getSnapshot().open.has("c")).toBe(false);
  const token = tree.captureIntent();
  await tree.toggle("b");
  expect(token("c")).toBe(true);
  expect(token("b/leaf")).toBe(false);
});

it("collapsing a folder does not cancel another folder's pending user expansion", async () => {
  const { client, rows } = fixture();
  rows.set("", [entry("a", "dir"), entry("b", "dir")]);
  const tree = new ProjectTree(project, client);
  await tree.load();
  await tree.toggle("a");
  const pending = deferred<FsListingView>();
  vi.mocked(client.list).mockReturnValueOnce(pending.promise);
  const opening = tree.toggle("b");
  await tree.toggle("a");
  pending.resolve({ path: "b", entries: [entry("leaf")] });
  await opening;
  expect([...tree.getSnapshot().open]).toEqual(["b"]);
});

it("a cancelled old toggle cannot clear the first new expansion after hide and reopen", async () => {
  const { client } = fixture();
  const tree = new ProjectTree(project, client);
  await tree.load();
  const old = deferred<FsListingView>();
  vi.mocked(client.list).mockReturnValueOnce(old.promise);
  const first = tree.toggle("src");
  tree.deactivate();
  await tree.load();
  const next = tree.toggle("src");
  old.resolve({ path: "src", entries: [entry("obsolete")] });
  await Promise.all([first, next]);
  expect(tree.getSnapshot().open.has("src")).toBe(true);
  expect(
    tree
      .getSnapshot()
      .folders.get("src")
      ?.entries.map((e) => e.rawName),
  ).toEqual(["a", "b", "c"]);
});

it("retains saved nested expansion intent through a temporary root failure, Retry, and later saves", async () => {
  const { client, saved, rows } = nested();
  rows.get("")!.push(entry("sibling", "dir"));
  rows.set("sibling", [entry("other")]);
  saved.set("p", ["deep", "deep/inner"]);
  vi.mocked(client.list).mockRejectedValueOnce(
    new SessionCommandError({ code: "not_allowed", message: "Temporary permission failure" }),
  );
  const tree = new ProjectTree(project, client);
  await tree.load();
  expect(tree.getSnapshot().folders.get("")?.state).toBe("failed");
  expect([...tree.getSnapshot().open]).toEqual(["deep", "deep/inner"]);
  expect(client.saveBranches).not.toHaveBeenCalled();
  expect(await tree.relist("")).toBe(true);
  expect(tree.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
  expect([...tree.getSnapshot().open]).toEqual(["deep", "deep/inner"]);
  await tree.toggle("sibling");
  await vi.waitFor(() =>
    expect(saved.get("p")?.toSorted()).toEqual(["deep", "deep/inner", "sibling"]),
  );
  const restarted = new ProjectTree(project, client);
  await restarted.load();
  expect(restarted.getSnapshot().folders.get("deep/inner")?.state).toBe("ready");
  expect(restarted.getSnapshot().open.has("deep/inner")).toBe(true);
});

it("Files refresh preserves descendants behind an unavailable ancestor through later save and Retry", async () => {
  const { client, saved, rows } = nested();
  rows.set("deep/inner", [entry("more", "dir")]);
  rows.set("deep/inner/more", [entry("leaf")]);
  rows.get("")!.push(entry("sibling", "dir"));
  saved.set("p", ["deep", "deep/inner", "deep/inner/more"]);
  const tree = new ProjectTree(project, client);
  await tree.load();
  const original = vi.mocked(client.list).getMockImplementation()!;
  vi.mocked(client.list)
    .mockClear()
    .mockImplementation(async (id, path) => {
      if (path === "deep") throw new Error("Temporarily denied");
      return original(id, path);
    });
  await tree.refresh();
  expect([...tree.getSnapshot().open]).toEqual(["deep", "deep/inner", "deep/inner/more"]);
  expect(vi.mocked(client.list).mock.calls.map(([, path]) => path)).toEqual(["", "deep"]);
  await tree.toggle("sibling");
  await vi.waitFor(() =>
    expect(saved.get("p")).toEqual(["deep", "deep/inner", "deep/inner/more", "sibling"]),
  );
  vi.mocked(client.list).mockImplementation(original);
  await tree.toggle("deep");
  const state = tree.getSnapshot();
  expect(
    flatten(state.folders, state.open, false, "", state.index).find(
      (r) => r.path === "deep/inner/more",
    )?.open,
  ).toBe(true);
  const restarted = new ProjectTree(project, client);
  await restarted.load();
  expect(restarted.getSnapshot().open.has("deep/inner/more")).toBe(true);
  expect(restarted.getSnapshot().folders.get("deep/inner/more")?.state).toBe("ready");
});
