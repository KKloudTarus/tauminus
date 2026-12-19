// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { readdirSync, readFileSync } from "node:fs";
import { join, posix } from "node:path";

import { normalizePath, parseSync } from "vite";
import { expect, test } from "vitest";

function imports(file: string, source: string) {
  const { module, errors } = parseSync(file, source);
  if (errors.length) throw new Error(`Cannot parse ${file}: ${errors[0]?.message}`);
  const paths = module.staticImports.map((item) => item.moduleRequest.value);
  for (const item of module.staticExports) {
    for (const entry of item.entries) {
      if (entry.moduleRequest) paths.push(entry.moduleRequest.value);
    }
  }
  for (const { moduleRequest } of module.dynamicImports) {
    const literal = source.slice(moduleRequest.start, moduleRequest.end);
    if (!/^(['"`])[^'"\\$`]+\1$/u.test(literal)) throw new Error(`Computed import in ${file}`);
    paths.push(literal.slice(1, -1));
  }
  return paths.flatMap((path) => {
    if (path.startsWith("@tauri-apps/")) throw new Error(`${file} imports ${path}`);
    if (!path.startsWith(".") && !path.startsWith("@/") && !path.startsWith("/")) return [];
    const target = path.startsWith("@/")
      ? posix.normalize(path.slice(2))
      : posix.join(posix.dirname(file), path);
    if (!target.startsWith("design/") || path.startsWith("/") || /[/-]stores?[./-]/u.test(target))
      throw new Error(`${file} imports ${path}`);
    return [target];
  });
}

function checkGraph(sources: Map<string, string>) {
  const checked = new Set<string>();
  const stack = new Set<string>();
  function visit(file: string) {
    if (checked.has(file)) return;
    if (stack.has(file)) throw new Error(`Cycle: ${[...stack, file].join(" -> ")}`);
    stack.add(file);
    const source = sources.get(file);
    if (source === undefined) throw new Error(`Unexpected design dependency: ${file}`);
    for (const target of imports(file, source)) visit(target);
    stack.delete(file);
    checked.add(file);
  }
  for (const file of sources.keys()) visit(file);
}

test("shared controls form an acyclic graph inside design", () => {
  const sources = new Map<string, string>();
  for (const name of readdirSync(import.meta.dirname, { recursive: true, encoding: "utf8" })) {
    if (
      !/\.tsx?$/u.test(name) ||
      /(?:\.test|test-support|select-testing|gallery)\.tsx?$/u.test(name)
    )
      continue;
    sources.set(
      `design/${normalizePath(name)}`,
      readFileSync(join(import.meta.dirname, name), "utf8"),
    );
  }
  expect(() => checkGraph(sources)).not.toThrow();
});

test.each([
  'import type { Shell } from "@/app/shell.ts";',
  'export * from "../features/hosts/index.ts";',
  'import("./nested/../../ipc/index.ts");',
  'import "./session-store.ts";',
  'import "@tauri-apps/api/core";',
  "import(name);",
])("rejects %s", (source) => {
  expect(() => imports("design/control.ts", source)).toThrow(/import/u);
});

test("allows shared leaves and detects a cycle through a re-export", () => {
  const sources = new Map([
    ["design/index.ts", 'export * from "./control.ts"; import "./tokens.ts";'],
    ["design/control.ts", 'import "react"; import("@/design/tokens.ts");'],
    ["design/tokens.ts", ""],
  ]);
  expect(() => checkGraph(sources)).not.toThrow();
  sources.set("design/tokens.ts", 'import "./index.ts";');
  expect(() => checkGraph(sources)).toThrow(/Cycle/u);
});
