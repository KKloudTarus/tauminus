// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { copySelection } from "./sftp-copy.ts";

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
      mode: null,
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
