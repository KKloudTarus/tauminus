// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { check, inventory } from "./inventory.mjs";

test("inventory tracks aliases, private components, test references and drift", (t) => {
  const root = mkdtempSync(path.join(tmpdir(), "desktop-inventory-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.join(root, "src/design"), { recursive: true });
  function write(file, source) {
    writeFileSync(path.join(root, file), source);
  }
  write(
    "tsconfig.json",
    JSON.stringify({ compilerOptions: { jsx: "preserve" }, include: ["src"] }),
  );
  write("src/design/Button.tsx", "export function Button(){return <button/>}");
  write("src/design/index.ts", 'export { Button } from "./Button";');
  write("src/design/gallery.tsx", "function Gallery(){return null}");
  write("src/design/test-support.tsx", "function TestOnly(){return null}");
  write("src/design/Button.test.tsx", 'import {Button} from "./Button"; const test = <Button/>;');
  write(
    "src/app.tsx",
    'import {Button as Save} from "./design/index"; const Row = memo(()=> <Save/>); export function App(){return <Row/>}',
  );
  const expected = inventory(root);
  assert.doesNotMatch(expected, /Gallery|TestOnly/);
  assert.match(expected, /#Row .*private to this module.*app.tsx/);
  assert.match(
    expected,
    /#Button .*@\/design\/Button.tsx.*app.tsx.*Button.test.tsx.*Static references/,
  );
  const file = path.join(root, "inventory.md");
  write("inventory.md", expected);
  check(file, inventory(root));
  write("src/app.tsx", "export function App(){return null}");
  assert.throws(() => check(file, inventory(root)), /Stale component inventory/);
});
