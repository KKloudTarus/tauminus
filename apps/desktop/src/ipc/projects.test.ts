// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import type { CommandError, ProjectView } from "./bindings.ts";

const calls = vi.hoisted(() => [] as [string, unknown[]][]);
const outcome = vi.hoisted(() => ({
  value: { status: "ok", data: [] } as
    | { status: "ok"; data: unknown }
    | { status: "error"; error: unknown },
}));

const record = vi.hoisted(() => (name: string) => (...args: unknown[]) => {
  calls.push([name, args]);
  return Promise.resolve(outcome.value);
});

vi.mock("@tauri-apps/api/core", () => ({ Channel: vi.fn<() => void>() }));

vi.mock("./bindings.ts", () => {
  return {
    commands: {
      projectsList: record("projectsList"),
      projectAdd: record("projectAdd"),
      projectRename: record("projectRename"),
      projectSetPath: record("projectSetPath"),
      projectRemove: record("projectRemove"),
      projectMove: record("projectMove"),
      projectCheck: record("projectCheck"),
    },
  };
});

const { errorField, tauriProjects } = await import("./projects.ts");
const { fakeProjects, normalisePath } = await import("./fake-projects.ts");
const { SessionCommandError } = await import("./sessions.ts");

async function failure(
  promise: Promise<unknown>,
): Promise<InstanceType<typeof SessionCommandError>> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof SessionCommandError) return error;
    throw error;
  }
  throw new Error("expected the call to fail");
}

describe("tauriProjects", () => {
  it("passes each call to its command with the arguments by name", async () => {
    calls.length = 0;
    outcome.value = { status: "ok", data: [] };
    await tauriProjects.list();
    await tauriProjects.add({ host: "web", path: "/srv/api" });
    await tauriProjects.rename("p1", "api");
    await tauriProjects.setPath("p1", "/srv/web");
    await tauriProjects.remove("p1");
    await tauriProjects.move("p1", 2);
    await tauriProjects.check("p1");
    expect(calls).toEqual([
      ["projectsList", []],
      ["projectAdd", [{ host: "web", path: "/srv/api" }]],
      ["projectRename", ["p1", "api"]],
      ["projectSetPath", ["p1", "/srv/web"]],
      ["projectRemove", ["p1"]],
      ["projectMove", ["p1", 2]],
      ["projectCheck", ["p1"]],
    ]);
  });

  it("throws the backend's code and message, and names the field", async () => {
    const error: CommandError = {
      code: "invalid_argument",
      message: "path: the folder does not exist",
    };
    outcome.value = { status: "error", error };
    const thrown = await failure(tauriProjects.add({ path: "/nope" }));
    expect(thrown.code).toBe("invalid_argument");
    expect(thrown.message).toBe(error.message);
    expect(errorField(thrown)).toBe("path");
    expect(errorField(new Error("name: name must be 1 to 128 characters"))).toBe("name");
    expect(errorField(new Error("disk full"))).toBeNull();
    expect(errorField("path: x")).toBeNull();
  });
});

describe("normalisePath", () => {
  it("treats C:/Work and c:\\work as equal on Windows, and /srv/App and /srv/app as two on Linux", async () => {
    expect(normalisePath("windows", "c:/Work/")).toBe("C:\\Work");
    const client = fakeProjects({
      localWindows: true,
      folders: [{ host: null, path: "C:\\Work" }],
    });
    await client.add({ path: "C:/Work" });
    const again = await failure(client.add({ path: "c:\\work" }));
    expect(again.message).toBe('path: this folder is already the project "Work"');

    const linux = fakeProjects({
      folders: [
        { host: null, path: "/srv/App" },
        { host: null, path: "/srv/app" },
      ],
    });
    await linux.add({ path: "/srv/App" });
    const second = await linux.add({ path: "/srv/app" });
    expect(second.projects).toHaveLength(2);
  });

  it("resolves dots, trailing separators and roots as the backend does", () => {
    expect(normalisePath("posix", "/a/./b/../c//")).toBe("/a/c");
    expect(normalisePath("posix", "/../..")).toBe("/");
    expect(normalisePath("windows", "C:/")).toBe("C:\\");
    expect(normalisePath("windows", "C:\\a\\..\\..\\b")).toBe("C:\\b");
    expect(normalisePath("windows", "//srv/share/x/../y/")).toBe("\\\\srv\\share\\y");
    expect(normalisePath("windows", "\\\\srv\\share\\..\\..")).toBe("\\\\srv\\share");
  });

  it("refuses relative, control, reserved and long paths", () => {
    for (const bad of ["", "src", "./src", "~", "/a\u0000b", "/a\nb", "/a\u007f"]) {
      expect(() => normalisePath("posix", bad)).toThrow(/^path: /u);
    }
    for (const bad of ["work", "C:work", "C:", "\\\\srv", "C:\\a<b", "\\\\?\\C:\\x", "C:\\f:s"]) {
      expect(() => normalisePath("windows", bad)).toThrow(/^path: /u);
    }
    expect(() => normalisePath("posix", `/${"a".repeat(4096)}`)).toThrow(/at most 4096/u);
    expect(normalisePath("posix", `/${"a".repeat(4095)}`)).toHaveLength(4096);
    // The limit counts bytes.
    expect(() => normalisePath("posix", `/${"é".repeat(2048)}`)).toThrow(/at most 4096/u);
  });
});

/** Runs `step(0)` to `step(count - 1)` one after the other. */
function sequentially(count: number, step: (index: number) => Promise<unknown>): Promise<unknown> {
  return Array.from({ length: count }).reduce<Promise<unknown>>(
    (done, _, index) => done.then(() => step(index)),
    Promise.resolve(),
  );
}

function names(projects: readonly ProjectView[]): string[] {
  return projects.map((p) => p.name);
}

const FOLDERS = [
  { host: "web", path: "/srv/api" },
  { host: "web", path: "/srv/web" },
  { host: "web", path: "/srv/docs" },
  { host: "db", path: "/srv/api" },
  { host: null, path: "/srv/api" },
  { host: null, path: "/home/me" },
] as const;

function rig(hosts: string[] = ["web", "db"]) {
  const current = hosts;
  return {
    current,
    client: fakeProjects({
      folders: FOLDERS,
      hosts: () => current,
      home: "/home/me",
      repos: [
        { host: "web", root: "/srv/api", branch: "main" },
        { host: "db", root: "/srv", branch: null },
      ],
    }),
  };
}

describe("fakeProjects", () => {
  it("refuses the same folder twice on a host, naming the existing project", async () => {
    const { client } = rig();
    await client.add({ host: "web", path: "/srv/api", name: "API" });
    const again = await failure(client.add({ host: "web", path: "/srv//api/../api/" }));
    expect(again.code).toBe("invalid_argument");
    expect(again.message).toBe('path: this folder is already the project "API"');
    expect(errorField(again)).toBe("path");
  });

  it("gives the same repository path on two hosts two projects", async () => {
    const { client } = rig();
    await client.add({ host: "web", path: "/srv/api" });
    await client.add({ host: "db", path: "/srv/api" });
    const added = await client.add({ path: "/srv/api" });
    expect(added.projects.filter((p) => p.path === "/srv/api")).toHaveLength(3);
  });

  it("fails with a path field error for a missing, unreadable or non-folder path", async () => {
    const client = fakeProjects({
      folders: [
        { host: null, path: "/secret", problem: "unreadable" },
        { host: null, path: "/file", problem: "notADirectory" },
      ],
    });
    const cases = [
      ["/gone", "the folder does not exist"],
      ["/secret", "the folder cannot be read"],
      ["/file", "the path is not a folder"],
    ] as const;
    const errors = await Promise.all(cases.map(([path]) => failure(client.add({ path }))));
    expect(errors.map((e) => [e.code, e.message])).toEqual(
      cases.map(([, text]) => ["invalid_argument", `path: ${text}`]),
    );
    expect(await client.list()).toEqual([]);
  });

  it("reads the Git root and branch, and a folder without Git still works", async () => {
    const { client } = rig();
    const repo = await client.add({ host: "web", path: "/srv/api" });
    expect(repo.git).toEqual({ root: "/srv/api", branch: "main" });
    const detached = await client.add({ host: "db", path: "/srv/api" });
    expect(detached.git).toEqual({ root: "/srv", branch: null });
    const plain = await client.add({ host: "web", path: "/srv/docs" });
    expect(plain.git).toBeNull();
    expect(plain.added.name).toBe("docs");
    expect(await client.check(plain.added.id)).toEqual({ problem: null, git: null });
  });

  it("removes without running anything on the host", async () => {
    const { client } = rig();
    const { added } = await client.add({ host: "web", path: "/srv/api" });
    const before = client.commandsRun();
    const after = await client.remove(added.id);
    expect(client.commandsRun()).toBe(before);
    expect(names(after)).toEqual(["Home"]);
    expect((await failure(client.remove(added.id))).code).toBe("not_found");
  });

  it("reports why a folder is gone and accepts a new path", async () => {
    const client = fakeProjects({
      folders: [
        { host: "web", path: "/srv/api" },
        { host: "web", path: "/srv/new" },
      ],
      hosts: () => ["web"],
    });
    const { added } = await client.add({ host: "web", path: "/srv/api" });
    client.removeFolder("web", "/srv/api");
    const checked = await client.check(added.id);
    expect(checked.problem?.kind).toBe("missing");
    expect(checked.git).toBeNull();
    client.setFolder({ host: "web", path: "/srv/api", problem: "unreadable" });
    expect((await client.check(added.id)).problem?.kind).toBe("unreadable");
    client.removeFolder("web", "/srv/api");
    const gone = await failure(client.setPath(added.id, "/srv/nowhere"));
    expect(gone.message).toBe("path: the folder does not exist");
    expect((await client.list())[0]?.path).toBe("/srv/api");
    const moved = await client.setPath(added.id, "/srv/new/");
    expect(moved[0]?.path).toBe("/srv/new");
    expect(moved[0]?.id).toBe(added.id);
    expect((await client.check(added.id)).problem).toBeNull();
  });

  it("refuses a new path another project on the host has", async () => {
    const { client } = rig();
    const a = await client.add({ host: "web", path: "/srv/api", name: "api" });
    await client.add({ host: "web", path: "/srv/web", name: "web" });
    const error = await failure(client.setPath(a.added.id, "/srv/web"));
    expect(error.message).toBe('path: this folder is already the project "web"');
  });

  it("keeps a project whose host is gone and flags it", async () => {
    const { client, current } = rig();
    await client.add({ host: "web", path: "/srv/api" });
    current.splice(current.indexOf("web"), 1);
    const [home, kept] = await client.list();
    expect(home?.home).toBe(true);
    expect(kept?.hostKnown).toBe(false);
    expect(kept?.path).toBe("/srv/api");
    // It cannot get new projects, but can be renamed and removed.
    expect((await failure(client.add({ host: "web", path: "/srv/web" }))).code).toBe("not_found");
    const renamed = await client.rename(kept?.id ?? "", "kept");
    expect(renamed[1]?.name).toBe("kept");
    expect(await client.remove(kept?.id ?? "")).toHaveLength(1);
  });

  it("reorders within one host and never moves Home", async () => {
    const { client } = rig();
    const a = await client.add({ host: "web", path: "/srv/api", name: "a" });
    const b = await client.add({ host: "web", path: "/srv/web", name: "b" });
    await client.add({ host: "web", path: "/srv/docs", name: "c" });
    await client.add({ host: "db", path: "/srv/api", name: "x" });
    await client.add({ path: "/srv/api", name: "local" });
    const moved = await client.move(a.added.id, 2);
    expect(names(moved)).toEqual(["Home", "local", "x", "b", "c", "a"]);
    expect(moved.filter((p) => p.host === "web").map((p) => p.order)).toEqual([0, 1, 2]);
    const first = await client.move(b.added.id, 0);
    expect(names(first)).toEqual(["Home", "local", "x", "b", "c", "a"]);
    expect((await failure(client.move(b.added.id, 3))).code).toBe("invalid_argument");
    expect((await failure(client.move("home", 0))).code).toBe("not_allowed");
    expect((await failure(client.remove("home"))).code).toBe("not_allowed");
    expect((await failure(client.rename("home", "x"))).code).toBe("not_allowed");
    expect((await failure(client.setPath("home", "/tmp"))).code).toBe("not_allowed");
    expect((await client.list())[0]?.id).toBe("home");
  });

  it("checks names and keeps origin apart from anything a tab runs", async () => {
    const { client } = rig();
    const error = await failure(client.add({ host: "web", path: "/srv/api", name: "a\nb" }));
    expect(errorField(error)).toBe("name");
    const made = await client.add({
      host: "web",
      path: "/srv/web",
      name: "  Site ",
      origin: "assignSession",
    });
    expect(made.added.name).toBe("Site");
    expect(made.added.origin).toEqual({ kind: "assignSession" });
    expect((await client.add({ host: "web", path: "/srv/api" })).added.origin).toEqual({
      kind: "manual",
    });
  });

  it("stops at 512 projects on a host and 2 000 in all", async () => {
    const hosts = ["h0", "h1", "h2", "h3", "h4"];
    const folders = hosts.flatMap((host) =>
      Array.from({ length: 520 }, (_, i) => ({ host, path: `/p${i}` })),
    );
    const client = fakeProjects({ folders, hosts: () => hosts });
    await sequentially(512, (i) => client.add({ host: "h0", path: `/p${i}` }));
    const perHost = await failure(client.add({ host: "h0", path: "/p512" }));
    expect(perHost.code).toBe("limit_reached");
    // 512 on each of h1 to h3 would pass 2 000, so h3 gets what is left.
    await sequentially(512, (i) => client.add({ host: "h1", path: `/p${i}` }));
    await sequentially(512, (i) => client.add({ host: "h2", path: `/p${i}` }));
    await sequentially(464, (i) => client.add({ host: "h3", path: `/p${i}` }));
    expect(await client.list()).toHaveLength(2000);
    const all = await failure(client.add({ host: "h4", path: "/p519" }));
    expect(all.code).toBe("limit_reached");
  });
});
