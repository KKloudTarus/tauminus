// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it } from "vitest";

import { filePagerCommand } from "./file-pager.ts";

const windows = process.platform === "win32";
const temporary: string[] = [];
afterEach(() => {
  for (const dir of temporary.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function fixture() {
  const base = mkdtempSync(join(tmpdir(), "tauminus-pager-"));
  temporary.push(base);
  const root = join(base, "project");
  const inside = join(root, "folder");
  const outside = join(base, "project-other");
  const tools = join(base, "bin");
  for (const dir of [root, inside, outside, tools]) mkdirSync(dir);
  // Minimal host PATH deliberately has no Python. Real less streams to the pipe.
  if (!windows) {
    for (const name of [
      "awk",
      "base64",
      "cat",
      "dd",
      "gzip",
      "less",
      "od",
      "mktemp",
      "rm",
      "rmdir",
      "tar",
      "sh",
      "tr",
      "uname",
      ...(process.platform === "linux" ? ["realpath", "stat"] : []),
    ]) {
      const found = spawnSync("/bin/sh", ["-c", 'command -v "$1"', "sh", name], {
        encoding: "utf8",
      });
      if (found.status !== 0) throw new Error("Missing host test utility: " + name);
      symlinkSync(found.stdout.trim(), join(tools, name));
    }
  }
  async function page(file: string) {
    const command = await filePagerCommand(root, file);
    const result = windows
      ? spawnSync("powershell.exe", ["-NoProfile", "-Command", command], {
          cwd: base,
          timeout: 15000,
        })
      : spawnSync("/bin/sh", ["-c", command], {
          cwd: base,
          env: { ...process.env, PATH: tools },
          timeout: 15000,
        });
    expect(result.error).toBeUndefined();
    return result;
  }
  return { root, inside, outside, tools, page };
}

it("pages the in-project target of a directory link even from a different cwd", async () => {
  const { root, inside, page } = fixture();
  symlinkSync(inside, join(root, "alias"), windows ? "junction" : "dir");
  const file = "O’Brien 'notes'.txt";
  const content = "line one\n" + "Tiếng Việt ".repeat(140) + "\nlast line";
  writeFileSync(join(inside, file), content);
  const result = await page("alias/" + file);
  expect([result.status, result.stderr.toString()]).toEqual([0, ""]);
  expect(result.stdout.toString()).toBe(content);
}, 25000);

it("rechecks a directory link that changed since the previous open", async () => {
  const { root, inside, outside, page } = fixture();
  const alias = join(root, "alias");
  symlinkSync(inside, alias, windows ? "junction" : "dir");
  writeFileSync(join(inside, "notes.txt"), "inside");
  expect((await page("alias/notes.txt")).stdout.toString()).toBe("inside");
  unlinkSync(alias);
  symlinkSync(outside, alias, windows ? "junction" : "dir");
  writeFileSync(join(outside, "notes.txt"), "harmless neighboring file");
  const result = await page("alias/notes.txt");
  expect(result.status).not.toBe(0);
  expect(result.stderr.toString()).toContain("outside the project");
  expect(result.stdout.length).toBe(0);
}, 25000);

it("checks a neutral filename's UTF-16 header before displaying bytes", async () => {
  const { inside, page } = fixture();
  writeFileSync(
    join(inside, "notes.txt"),
    Buffer.from("\ufeff# sample\r\n\u2003AGE-SECRET-KEY-TEST-FIXTURE\n", "utf16le"),
  );
  const result = await page("folder/notes.txt");
  expect(result.status).not.toBe(0);
  expect(result.stderr.toString()).toContain("Private key contents are never shown");
  expect(result.stdout.length).toBe(0);
}, 25000);

it.skipIf(windows)(
  "checks the resolved filename and replays a binary prefix byte for byte",
  async () => {
    const { root, inside, page } = fixture();
    writeFileSync(join(inside, "fixture.KEY"), "ordinary text");
    symlinkSync(join(inside, "fixture.KEY"), join(root, "alias"));
    const denied = await page("alias");
    expect(denied.status).not.toBe(0);
    expect(denied.stdout.length).toBe(0);
    expect(denied.stderr.toString()).toContain("Private key contents");
    const bytes = Buffer.from(Array.from({ length: 4097 }, (_, i) => i % 256));
    writeFileSync(join(root, "sample.bin"), bytes);
    const result = await page("sample.bin");
    expect([result.status, result.stderr.toString()]).toEqual([0, ""]);
    expect(result.stdout).toEqual(bytes);
  },
);

it.skipIf(windows)(
  "pages the classified snapshot when the source is updated before display",
  async () => {
    const { root, tools, page } = fixture();
    const first = "initial snapshot\n".repeat(128);
    writeFileSync(join(root, "notes"), first);
    unlinkSync(join(tools, "less"));
    writeFileSync(join(tools, "less"), "#!/bin/sh\nprintf updated > notes\ncat\n", { mode: 0o700 });
    const result = await page("notes");
    expect([result.status, result.stderr.toString()]).toEqual([0, ""]);
    expect(result.stdout.toString()).toBe(first);
  },
);

it.skipIf(process.platform !== "linux")("refuses a named pipe with no writer", async () => {
  const { root, page } = fixture();
  expect(spawnSync("mkfifo", [join(root, "pipe")]).status).toBe(0);
  const result = await page("pipe");
  expect(result.status).not.toBe(0);
  expect(result.stdout.length).toBe(0);
});
