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

const NAMED = new Set(
  (
    "aliceblue antiquewhite aqua aquamarine azure beige bisque black blanchedalmond blue blueviolet brown " +
    "burlywood cadetblue chartreuse chocolate coral cornflowerblue cornsilk crimson cyan darkblue darkcyan " +
    "darkgoldenrod darkgray darkgreen darkgrey darkkhaki darkmagenta darkolivegreen darkorange darkorchid " +
    "darkred darksalmon darkseagreen darkslateblue darkslategray darkslategrey darkturquoise darkviolet " +
    "deeppink deepskyblue dimgray dimgrey dodgerblue firebrick floralwhite forestgreen fuchsia gainsboro " +
    "ghostwhite gold goldenrod gray green greenyellow grey honeydew hotpink indianred indigo ivory khaki " +
    "lavender lavenderblush lawngreen lemonchiffon lightblue lightcoral lightcyan lightgoldenrodyellow " +
    "lightgray lightgreen lightgrey lightpink lightsalmon lightseagreen lightskyblue lightslategray " +
    "lightslategrey lightsteelblue lightyellow lime limegreen linen magenta maroon mediumaquamarine " +
    "mediumblue mediumorchid mediumpurple mediumseagreen mediumslateblue mediumspringgreen mediumturquoise " +
    "mediumvioletred midnightblue mintcream mistyrose moccasin navajowhite navy oldlace olive olivedrab " +
    "orange orangered orchid palegoldenrod palegreen paleturquoise palevioletred papayawhip peachpuff peru " +
    "pink plum powderblue purple rebeccapurple red rosybrown royalblue saddlebrown salmon sandybrown " +
    "seagreen seashell sienna silver skyblue slateblue slategray slategrey snow springgreen steelblue tan " +
    "teal thistle tomato turquoise violet wheat white whitesmoke yellow yellowgreen"
  ).split(" "),
);

const COLOR_PROPS =
  /^(?:color|background(?:-color)?|border(?:-(?:top|right|bottom|left|inline|block)(?:-\w+)?)?(?:-color)?|outline(?:-color)?|fill|stroke|box-shadow|text-shadow|text-decoration(?:-color)?|accent-color|caret-color|column-rule(?:-color)?)$/u;

/** Comments and inline SVG removed: they hold prose and attribute values, not styles. */
function bare(css: string): string {
  return css.replaceAll(/\/\*[\s\S]*?\*\//gu, "").replaceAll(/url\("data:[^"]*"\)/gu, "");
}

const FUNCTIONS = /#[\da-f]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch|hwb|color)\(/iu;

/** What a stylesheet writes as a color value: a hex, a color function, or a named color. */
export function rawColors(css: string): string[] {
  const found: string[] = [];
  const text = bare(css);
  const hit = FUNCTIONS.exec(text);
  if (hit) found.push(hit[0]);
  for (const decl of text.matchAll(/(?:^|[;{\s])([a-z-]+)\s*:\s*([^;{}]+)/gu)) {
    if (!COLOR_PROPS.test(decl[1] ?? "")) continue;
    for (const word of (decl[2] ?? "").toLowerCase().matchAll(/[a-z]+/gu)) {
      if (NAMED.has(word[0])) found.push(`${decl[1]}: ${word[0]}`);
    }
  }
  return found;
}

test("the color check catches hex, functions and named colors", () => {
  expect(rawColors("a { color: red; }")).toEqual(["color: red"]);
  expect(rawColors("a { background: white url(x.png); }")).toEqual(["background: white"]);
  expect(rawColors("a { color: color(srgb 1 0 0); }")).not.toEqual([]);
  expect(rawColors("a { color: #fff; }")).not.toEqual([]);
  expect(rawColors("a { box-shadow: 0 0 0 1px rgb(0 0 0); }")).not.toEqual([]);
  expect(rawColors("a { color: var(--tm-text); border-color: transparent; }")).toEqual([]);
  expect(rawColors("a { background: color-mix(in srgb, var(--a) 40%, transparent); }")).toEqual([]);
  expect(rawColors("/* color(red) is prose */ a { margin: 0; }")).toEqual([]);
});

test("no stylesheet except tokens.css writes a color value", () => {
  const offenders = files(src, /\.css$/u)
    .filter((path) => !path.endsWith(join("design", "tokens.css")))
    .map((path) => [path, rawColors(readFileSync(path, "utf8"))] as const)
    .filter(([, colors]) => colors.length > 0);
  expect(offenders).toEqual([]);
});

test("the Tauri CSP keeps fonts and styles local", () => {
  const conf = JSON.parse(readFileSync(join(src, "..", "src-tauri", "tauri.conf.json"), "utf8"));
  const csp: Record<string, string> = conf.app.security.csp;
  expect(csp["default-src"]).toBe("'self'");
  expect(csp["font-src"]).toBe("'self' data:");
  expect(csp["style-src"]).toBe("'self' 'unsafe-inline'");
  for (const [directive, value] of Object.entries(csp)) {
    // The one remote-looking origin is the IPC bridge.
    expect(`${directive}: ${value.replace("http://ipc.localhost", "")}`).not.toMatch(/https?:|\*/u);
  }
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
