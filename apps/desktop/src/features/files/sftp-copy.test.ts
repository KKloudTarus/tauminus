// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { copySelection, restartGroup, type CopyGroup } from "./sftp-copy.ts";

describe("copySelection", () => {
  it("enqueues two files and all the files in a folder in a single group", async () => {
    const client = fakeFiles();
    const upload = vi
      .spyOn(client, "upload")
      .mockResolvedValueOnce(1)
      .mockResolvedValueOnce(2)
      .mockResolvedValueOnce(3);
    const mkdir = vi.spyOn(client, "change");
    const session = (await client.open("db", () => Promise.resolve({ kind: "cancel" }))).id;
    const ids: number[] = [];
    await copySelection(
      client,
      { host: "", path: "/home/me" },
      { host: "db", path: "/home/ops", session },
      [
        { name: "one", kind: "file" },
        { name: "two", kind: "file" },
        { name: "photos", kind: "dir" },
      ],
      false,
      ids,
    );
    expect(ids).toEqual([1, 2, 3]);
    expect(upload.mock.calls.map((args) => args.slice(1, 3))).toEqual([
      ["/home/me/one", "/home/ops"],
      ["/home/me/two", "/home/ops"],
      ["/home/me/photos/cat.jpg", "/home/ops/photos"],
    ]);
    expect(mkdir).toHaveBeenCalledWith(session, {
      kind: "transferMkdir",
      parent: "/home/ops",
      name: "photos",
      local_source: true,
      mode: null,
      modified: null,
    });
  });
  it("rejects copying a directory into itself before creating it", async () => {
    const client = fakeFiles();
    const mkdir = vi.spyOn(client, "localChange");
    await expect(
      copySelection(
        client,
        { host: "", path: "/home/me" },
        { host: "", path: "/home/me/photos" },
        [{ name: "photos", kind: "dir" }],
        false,
        [],
      ),
    ).rejects.toThrow("outside");
    expect(mkdir).not.toHaveBeenCalled();
  });
  it("queues children into the prepared directory and seals it with their transfer IDs", async () => {
    const client = fakeFiles();
    const change = vi
      .spyOn(client, "change")
      .mockResolvedValue({ id: 42, workPath: "/stage/copy" });
    const upload = vi.spyOn(client, "upload").mockResolvedValue(43);
    const seal = vi.spyOn(client, "localChange").mockResolvedValue();
    const ids: number[] = [];
    await copySelection(
      client,
      { host: "", path: "/home/me" },
      { host: "db", path: "/home/ops", session: 1 },
      [{ kind: "dir", name: "photos", mode: 0o700, modified: 1600000000 }],
      false,
      ids,
    );
    expect(change).toHaveBeenCalledWith(1, {
      kind: "transferMkdir",
      parent: "/home/ops",
      name: "photos",
      local_source: true,
      mode: 0o700,
      modified: 1600000000,
    });
    expect(upload).toHaveBeenCalledWith(1, "/home/me/photos/cat.jpg", "/stage/copy", false);
    expect(seal).toHaveBeenCalledWith({ kind: "sealDirectory", id: 42, children: [43] });
    expect(ids).toEqual([42, 43]);
  });
});

it("does not create an incomplete folder when its listing exceeded the host cap", async () => {
  const client = fakeFiles();
  vi.spyOn(client, "localList").mockRejectedValue(
    new Error("The folder contains more than 100000 entries"),
  );
  const make = vi.spyOn(client, "change");
  const queue = vi.spyOn(client, "upload");
  const ids: number[] = [];
  await expect(
    copySelection(
      client,
      { host: "", path: "/home/me" },
      { host: "db", session: 1, path: "/home/ops" },
      [{ name: "photos", kind: "dir" }],
      false,
      ids,
    ),
  ).rejects.toThrow("100000");
  expect(make).not.toHaveBeenCalled();
  expect(queue).not.toHaveBeenCalled();
  expect(ids).toEqual([]);
});

it("cancels only the incomplete subtree when a nested listing fails", async () => {
  const client = fakeFiles();
  const child = { name: "ok.txt", kind: "file" as const, size: 1, modified: null, mode: null };
  vi.spyOn(client, "localList")
    .mockResolvedValueOnce({
      path: "/src/package",
      parent: "/src",
      entries: [child, { ...child, name: "nested", kind: "dir" }],
    })
    .mockRejectedValueOnce(new Error("Could not list nested folder"));
  vi.spyOn(client, "change").mockResolvedValue({ id: 20, workPath: "/stage/package" });
  vi.spyOn(client, "upload").mockResolvedValueOnce(19).mockResolvedValueOnce(21);
  const cancel = vi.spyOn(client, "cancelGroup").mockResolvedValue(2);
  const seal = vi.spyOn(client, "localChange");
  await expect(
    copySelection(
      client,
      { host: "", path: "/src" },
      { host: "db", path: "/target", session: 1 },
      [child, { kind: "dir", name: "package" }],
      false,
      [],
    ),
  ).rejects.toThrow("Could not list nested folder");
  expect(cancel).toHaveBeenCalledWith([20, 21]);
  expect(seal).not.toHaveBeenCalled();
});

it("copies regular descendants on either side of a link and retains Unix backslashes", async () => {
  const client = fakeFiles();
  vi.spyOn(client, "localList").mockResolvedValue({
    path: "/local/folder",
    parent: "/local",
    entries: [
      { kind: "file", name: "before", modified: null, size: 1, mode: null },
      { kind: "link", name: "alias", modified: null, size: null, mode: null },
      { kind: "file", name: "after\\name", modified: null, size: 1, mode: null },
    ],
  });
  vi.spyOn(client, "change").mockResolvedValue();
  const upload = vi.spyOn(client, "upload").mockResolvedValue(1);
  await copySelection(
    client,
    { host: "", path: "/local" },
    { host: "remote", session: 1, path: "/target" },
    [{ kind: "dir", name: "folder" }],
    false,
    [],
  );
  expect(upload.mock.calls.map((call) => call[1])).toEqual([
    "/local/folder/before",
    "/local/folder/after\\name",
  ]);
});

it("seals inner and empty folders before their parent and preserves file retries after close", async () => {
  const client = fakeFiles({ tickMs: 10, failOnce: ["cat.jpg"] });
  await client.localChange({ kind: "mkdir", path: "/home/me/photos/empty" });
  await client.localChange({ kind: "chmod", path: "/home/me/photos/empty", mode: 0o500 });
  const session = (await client.open("db", () => Promise.resolve({ kind: "cancel" }))).id;
  const ids: number[] = [];
  await copySelection(
    client,
    { host: "", path: "/home/me" },
    { host: "db", session, path: "/home/ops" },
    [{ kind: "dir", name: "photos", mode: 0o555 }],
    false,
    ids,
  );
  await client.close(session);
  await vi.waitFor(async () =>
    expect((await client.transfers()).find((row) => row.name === "cat.jpg")?.status.kind).toBe(
      "failed",
    ),
  );
  const listing = () => client.list(session, "/home/ops");
  expect((await listing()).entries.find((row) => row.name === "photos")?.mode).toBe(0o700);
  const file = (await client.transfers()).find((row) => row.name === "cat.jpg")!;
  await client.clearHistory();
  expect((await client.transfers()).find((row) => row.id === file.id)?.status.kind).toBe("failed");
  await client.retry(file.id, async () => ({ kind: "cancel" }));
  await vi.waitFor(async () =>
    expect((await listing()).entries.find((row) => row.name === "photos")?.mode).toBe(0o555),
  );
  expect(
    (await client.list(session, "/home/ops/photos")).entries.find((row) => row.name === "empty")
      ?.mode,
  ).toBe(0o500);
});

it("refuses reuse of a destination folder and never copies into an unverified staging path", async () => {
  const client = fakeFiles();
  const session = (await client.open("db", () => Promise.resolve({ kind: "cancel" }))).id;
  const source = { host: "", path: "/home/me" };
  const destination = { host: "db", session, path: "/home/ops" };
  const group: CopyGroup = {
    host: "db",
    name: "Destination",
    path: destination.path,
    ids: [1],
    roots: [{ host: "", parent: source.path, name: "notes.txt", kind: "file" }],
  };
  const upload = vi.spyOn(client, "upload");
  await expect(
    restartGroup(
      client,
      group,
      "deploy",
      destination,
      () => source,
      [],
      () => {},
    ),
  ).rejects.toThrow("exists");
  vi.spyOn(client, "change").mockResolvedValueOnce(undefined);
  await expect(
    restartGroup(
      client,
      group,
      "another",
      destination,
      () => source,
      [],
      () => {},
    ),
  ).rejects.toThrow("private staging");
  expect(upload).not.toHaveBeenCalled();
});
