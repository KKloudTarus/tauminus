// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// When each chunk loads, as the app runs. bundle.test.ts checks the built
// chunk graph; this checks that a loader runs only on first use. A mocked
// module's factory runs the first time anything imports it, so `loaded`
// records each package as it is imported, and its real exports are used.

import "@/app/styles.css";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { page } from "vitest/browser";

import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";

import { EditorStore, type OpenRequest } from "./editor-store.ts";
import { EditorPane } from "./EditorPane.tsx";

const loaded = vi.hoisted(() => [] as string[]);

// One per chunk loaded with import(): the editor's, and each language's.
vi.mock("./codemirror.ts", async (original) => {
  loaded.push("editor");
  return await original();
});
vi.mock("@codemirror/lang-javascript", async (original) => {
  loaded.push("javascript");
  return await original();
});
vi.mock("@codemirror/lang-python", async (original) => {
  loaded.push("python");
  return await original();
});
vi.mock("@codemirror/lang-rust", async (original) => {
  loaded.push("rust");
  return await original();
});
vi.mock("@codemirror/lang-go", async (original) => {
  loaded.push("go");
  return await original();
});
vi.mock("@codemirror/lang-json", async (original) => {
  loaded.push("json");
  return await original();
});
vi.mock("@codemirror/lang-yaml", async (original) => {
  loaded.push("yaml");
  return await original();
});
vi.mock("@codemirror/lang-markdown", async (original) => {
  loaded.push("markdown");
  return await original();
});
vi.mock("@codemirror/lang-css", async (original) => {
  loaded.push("css");
  return await original();
});
vi.mock("@codemirror/lang-html", async (original) => {
  loaded.push("html");
  return await original();
});
vi.mock("@codemirror/lang-sql", async (original) => {
  loaded.push("sql");
  return await original();
});
vi.mock("@codemirror/legacy-modes/mode/shell", async (original) => {
  loaded.push("shell");
  return await original();
});
vi.mock("@codemirror/legacy-modes/mode/toml", async (original) => {
  loaded.push("toml");
  return await original();
});

const shells: AppShell[] = [];
afterEach(() => {
  for (const shell of shells.splice(0)) shell.dispose();
});

it("loads the editor on the first open, and each language on its first file", async () => {
  const files = new FakeProjectFilesClient();
  for (const [path, text] of Object.entries({
    "notes.txt": "plain\n",
    "main.py": "def f():\n    pass\n",
    "lib.py": "x = 1\n",
    "app.ts": "const a = 1;\n",
    "build.sh": "echo hi\n",
  }))
    // oxlint-disable-next-line no-await-in-loop -- the fake writes in order
    await files.write("p", path, text);
  const shell = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    forwards: fakeForwards((_host, rule) => rule),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  const client = {
    read: (project: string, path: string) => files.read(project, path),
    readRange: (project: string, path: string, offset: number, length: number) =>
      files.readRange(project, path, offset, length),
    write: () => Promise.reject(new Error("This test never saves.")),
  };
  const request = (path: string): OpenRequest => ({
    projectId: "p",
    projectName: "Work",
    host: "This computer",
    scope: { host: null, root: "/p", context: "test" },
    files: client,
    path,
  });
  const store = new EditorStore();
  await render(
    <div style={{ position: "relative", width: 640, height: 360 }}>
      <EditorPane store={store} projectId="p" shell={shell} />
    </div>,
  );
  // Nothing opened, nothing loaded.
  expect(loaded).toEqual([]);

  // Opens one file and waits until its grammar, if any, has been asked for.
  const open = async (path: string, expected: readonly string[]) => {
    store.open(request(path));
    await expect.element(page.getByRole("textbox", { name: `Edit ${path}` })).toBeVisible();
    await expect.poll(() => [...loaded]).toEqual(expected);
  };
  await open("notes.txt", ["editor"]);
  await open("main.py", ["editor", "python"]);
  // A second file of a type already loaded loads nothing more.
  await open("lib.py", ["editor", "python"]);
  await open("app.ts", ["editor", "python", "javascript"]);
  await open("build.sh", ["editor", "python", "javascript", "shell"]);
  // Give a late import time to show up, then check nothing else came.
  await new Promise((resolve) => setTimeout(resolve, 200));
  expect(loaded).toEqual(["editor", "python", "javascript", "shell"]);
});
