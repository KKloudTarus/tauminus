// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Two rules of docs/design.md that a stylesheet can break without any test
// noticing: colors are written only in tokens.css, and no font is fetched.

import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

import { expect, test } from "vitest";

const src = join(import.meta.dirname, "..");

function files(dir: string, ext: RegExp): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return files(path, ext);
    return ext.test(name) ? [path] : [];
  });
}

const RAW = /#[\da-f]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch|hwb)\(/iu;

test("no stylesheet except tokens.css writes a color value", () => {
  const offenders = files(src, /\.css$/u)
    .filter((path) => !path.endsWith(join("design", "tokens.css")))
    .filter((path) => RAW.test(readFileSync(path, "utf8")));
  expect(offenders).toEqual([]);
});

test("fonts come from bundled packages, never from the network", () => {
  // An inline SVG carries its xmlns, which is a name and not a request.
  const sheets = files(src, /\.css$/u).map((path) =>
    readFileSync(path, "utf8").replaceAll(/url\("data:[^"]*"\)/gu, ""),
  );
  for (const sheet of sheets) {
    expect(sheet).not.toMatch(/https?:\/\//u);
    expect(sheet).not.toMatch(/fonts\.googleapis|fonts\.gstatic/u);
  }
  const html = readFileSync(join(src, "..", "index.html"), "utf8");
  expect(html).not.toMatch(/fonts\.googleapis|fonts\.gstatic/u);
});

test("every font the app preloads is declared by a bundled package", () => {
  const main = readFileSync(join(src, "main.tsx"), "utf8");
  const families = [...main.matchAll(/fonts\.load\('[^"']*"([^"]+)"/gu)].map((m) => m[1] ?? "");
  expect(families.length).toBeGreaterThan(0);
  const styles = readFileSync(join(src, "app", "styles.css"), "utf8");
  for (const family of families) {
    const pkg = family.replace(" Variable", "").toLowerCase().replaceAll(" ", "-");
    expect(styles).toContain(`@fontsource-variable/${pkg}/`);
  }
});

test("focus is neutral and the appearance attributes rewrite the scales", () => {
  const tokens = readFileSync(join(src, "design", "tokens.css"), "utf8");
  const styles = readFileSync(join(src, "app", "styles.css"), "utf8");
  expect(tokens).toMatch(/--tm-focus-ring:\s*1px solid var\(--tm-muted\)/u);
  expect(styles).not.toMatch(/outline:[^;]*accent/u);
  expect(styles).not.toMatch(/\.field:focus \{[^}]*accent/u);
  for (const selector of [
    '[data-ui-size="small"]',
    '[data-ui-size="large"]',
    '[data-density="compact"]',
    '[data-density="comfortable"]',
    '[data-motion="reduced"]',
  ]) {
    expect(tokens).toContain(`:root${selector} {`);
  }
  for (const name of ["attention", "progress", "completed", "idle"]) {
    expect(tokens).toContain(`--tm-status-${name}:`);
  }
});
