// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Rules of docs/design.md that source text can break without a component
// test noticing: one icon adapter, named icon buttons, one infinite
// animation, durations from tokens.

import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";

import { describe, expect, test } from "vitest";

import { iconButtonsWithoutLabel } from "./audit.ts";

const src = join(import.meta.dirname, "..");
const design = import.meta.dirname;

function files(dir: string, ext: RegExp): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return files(path, ext);
    return ext.test(name) ? [path] : [];
  });
}

/** This file names the patterns it checks for, so it is not scanned for them. */
const self = import.meta.filename;
const read = (path: string) => readFileSync(path, "utf8");
const rel = (path: string) => relative(src, path);

describe("icon adapter", () => {
  test("design/icons.tsx is the only file that imports the icon package", () => {
    const importers = files(src, /\.(?:ts|tsx)$/u)
      .filter((path) => path !== self)
      .filter(
        (path) =>
          /from\s+["']@phosphor-icons\//u.test(read(path)) ||
          /import\(["']@phosphor-icons\//u.test(read(path)),
      )
      .map(rel);
    expect(importers).toEqual([join("design", "icons.tsx")]);
  });

  test("the lint rule forbids the package everywhere except the adapter", () => {
    const config = read(join(src, "..", "oxlint.config.ts"));
    expect(config).toContain('group: ["@phosphor-icons/*"]');
    expect(config).toMatch(
      /files: \["src\/design\/icons\.tsx"\],\s*rules: \{ "no-restricted-imports": "off" \}/u,
    );
  });

  test("the check itself catches an import", () => {
    expect(/from\s+["']@phosphor-icons\//u.test('import { X } from "@phosphor-icons/react";')).toBe(
      true,
    );
  });
});

describe("icon-only buttons", () => {
  test("the source check flags an IconButton without a label", () => {
    expect(iconButtonsWithoutLabel("<IconButton icon={<X />} onClick={f} />")).toEqual([1]);
    expect(iconButtonsWithoutLabel("<div>\n<IconButton\n  icon={<X />}\n/></div>")).toEqual([2]);
    expect(iconButtonsWithoutLabel('<IconButton label="Close" icon={<X />} />')).toEqual([]);
    expect(iconButtonsWithoutLabel("<IconButton\n label={name}\n icon={i} />")).toEqual([]);
  });

  test("no source file renders an IconButton without a label", () => {
    const offenders = files(src, /\.tsx$/u)
      .filter((path) => !path.endsWith(".test.tsx"))
      .flatMap((path) => iconButtonsWithoutLabel(read(path)).map((line) => `${rel(path)}:${line}`));
    expect(offenders).toEqual([]);
  });
});

/** Declarations of every rule, with comments removed. */
function declarations(css: string): { selector: string; prop: string; value: string }[] {
  const text = css.replaceAll(/\/\*[\s\S]*?\*\//gu, "");
  const out: { selector: string; prop: string; value: string }[] = [];
  for (const block of text.matchAll(/([^{}]+)\{([^{}]*)\}/gu)) {
    const selector = (block[1] ?? "").trim();
    for (const decl of (block[2] ?? "").split(";")) {
      const colon = decl.indexOf(":");
      if (colon < 0) continue;
      out.push({
        selector,
        prop: decl.slice(0, colon).trim(),
        value: decl.slice(colon + 1).trim(),
      });
    }
  }
  return out;
}

const stylesheets = files(src, /\.css$/u);

describe("motion", () => {
  const infinite = stylesheets.flatMap((path) =>
    declarations(read(path))
      .filter(
        (d) => /^animation(?:-iteration-count)?$/u.test(d.prop) && /\binfinite\b/u.test(d.value),
      )
      .map((d) => ({ path: rel(path), selector: d.selector, prop: d.prop, value: d.value })),
  );

  test("the only infinite CSS animation is the busy spinner", () => {
    expect(infinite).toHaveLength(1);
    expect(infinite[0]?.selector).toBe(".tm-spinner .tm-spinner-arc");
    expect(infinite[0]?.value).toBe("tm-spin 1s linear infinite");
  });

  test("no script or markup starts a repeating animation either", () => {
    const utilities =
      /\banimate-(?:spin|pulse|ping|bounce)\b|animationIterationCount|iterations:\s*(?:Infinity|Number\.POSITIVE_INFINITY)/u;
    const offenders = files(src, /\.(?:tsx|ts)$/u)
      .filter((path) => !path.endsWith(".test.ts") && !path.endsWith(".test.tsx"))
      .filter((path) => utilities.test(read(path)))
      .map(rel);
    expect(offenders).toEqual([]);
  });

  test("the spinner keyframes change transform and nothing else", () => {
    const css = read(join(design, "primitives.css")).replaceAll(/\/\*[\s\S]*?\*\//gu, "");
    const frames = /@keyframes tm-spin\s*\{([\s\S]*?\}\s*)\}/u.exec(css)?.[1] ?? "";
    const props = [...frames.matchAll(/([a-z-]+)\s*:/gu)].map((m) => m[1]);
    expect(props).toEqual(["transform"]);
  });

  test("the spinner is 16 px or less, and the arc is absent under reduced motion", () => {
    const decls = declarations(read(join(design, "primitives.css")));
    const size = (selector: string, prop: string) =>
      decls.filter((d) => d.selector === selector && d.prop === prop).map((d) => d.value);
    expect(size(".tm-spinner", "width")).toEqual(["16px"]);
    expect(size(".tm-spinner", "height")).toEqual(["16px"]);
    expect(size(".tm-spinner svg", "width")).toEqual(["16px"]);
    const css = read(join(design, "primitives.css"));
    expect(css).toMatch(
      /@media \(prefers-reduced-motion: reduce\) \{\s*\.tm-spinner \.tm-spinner-arc \{\s*display: none;\s*animation: none;/u,
    );
    expect(css).toMatch(
      /:root\[data-motion="reduced"\] \.tm-spinner \.tm-spinner-arc \{\s*display: none;\s*animation: none;/u,
    );
    // Never positioned over its surroundings.
    expect(
      decls.filter((d) => d.selector.startsWith(".tm-spinner") && d.prop === "position"),
    ).toEqual([]);
  });

  test("primitives take every duration from a token, except the spinner's turn", () => {
    const offenders = declarations(read(join(design, "primitives.css")))
      .filter((d) => /^(?:transition|animation)(?:-duration)?$/u.test(d.prop))
      .filter((d) => /(?<![\w-])\d*\.?\d+m?s\b/u.test(d.value))
      .filter((d) => d.selector !== ".tm-spinner .tm-spinner-arc");
    expect(offenders).toEqual([]);
  });

  test("focus in the primitives is the neutral ring", () => {
    const css = read(join(design, "primitives.css"));
    expect(css).toContain("outline: var(--tm-focus-ring);");
    expect(css).not.toMatch(/outline[^;]*(?:accent|primary|blue)/u);
    expect(css).not.toMatch(/box-shadow:[^;]*--tm-(?:accent|primary)/u);
  });
});

describe("source files", () => {
  const sources = files(design, /\.(?:ts|tsx|css)$/u).filter((path) => path !== self);
  test("every file under design starts with the SPDX header", () => {
    const missing = sources.filter((path) => {
      const head = read(path).slice(0, 400);
      return !(
        /SPDX-FileCopyrightText: 2026 Tauminus contributors/u.test(head) &&
        /SPDX-License-Identifier: GPL-3.0-or-later/u.test(head)
      );
    });
    expect(missing.map(rel)).toEqual([]);
  });

  test("prose in the primitives has no em dash and no middle-dot connector", () => {
    const offenders = sources.filter((path) => /—| · /u.test(read(path))).map(rel);
    expect(offenders).toEqual([]);
  });
});
