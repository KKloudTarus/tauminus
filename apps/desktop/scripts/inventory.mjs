// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import path from "node:path";
import { readFileSync, writeFileSync } from "node:fs";
import { SyntaxKind as K } from "typescript/unstable/ast";
import { API } from "typescript/unstable/sync";

const scenarios = {
  design: "Inspect the parent control in its caller",
  app: "Launch the workspace and toggle a sidebar",
  agents: "Group sessions and open a terminal",
  "command-output": "Inspect command output",
  editor: "Open and edit a file",
  files: "Transfer files over SFTP and inspect history",
  forwards: "Configure a tunnel",
  history: "Search command history",
  hosts: "Open Hosts and edit a connection or project",
  inspector: "Switch between Files, Changes and Ports",
  lifecycle: "Close a running session",
  mobile: "Navigate the phone workspace",
  preview: "Preview a file",
  recording: "Open session logs and play a recording",
  serial: "Open a serial connection",
  "settings-dialog": "Change preferences in Settings",
  sidebar: "Navigate host tools",
  snippets: "Edit a snippet",
  ssh: "Connect to an SSH host",
  start: "Open a new tab",
  sync: "Configure sync",
  terminal: "Open a terminal and use Find",
  triggers: "Configure terminal triggers",
  updates: "Check for updates",
  vault: "Unlock the vault",
  workspace: "Open and split tabs",
};

function owner(file) {
  const [, area, feature] = file.split("/");
  return area === "features" ? feature : area;
}

function isTest(file) {
  return /\.(test|spec)\.tsx?$/.test(file);
}

function production(file) {
  return (
    file.startsWith("src/") &&
    !file.startsWith("src/bench/") &&
    !file.includes("/test-support.") &&
    file !== "src/design/gallery.tsx" &&
    !isTest(file)
  );
}

function* components(source) {
  for (const statement of source.statements) {
    if (
      statement.kind === K.FunctionDeclaration &&
      statement.body &&
      /^[A-Z]/.test(statement.name?.text ?? "")
    )
      yield statement;
    if (statement.kind !== K.VariableStatement) continue;
    for (const decl of statement.declarationList.declarations) {
      const init = decl.initializer;
      if (!init || !/^[A-Z]/.test(decl.name.text ?? "")) continue;
      if (
        init.kind === K.ArrowFunction ||
        init.kind === K.FunctionExpression ||
        (init.kind === K.CallExpression &&
          ["memo", "lazy", "forwardRef", "adapt"].includes(
            init.expression.name?.text ?? init.expression.text,
          ))
      )
        yield decl;
    }
  }
}

function link(file, label = path.basename(file)) {
  return "[" + label + "](../apps/desktop/" + file + ")";
}

function comparePaths(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function scan(project, desktop) {
  const relative = (file) => path.relative(desktop, file).split(path.sep).join("/");
  const rows = [];
  for (const root of project.rootFiles) {
    const file = relative(root);
    if (!production(file) || !file.endsWith(".tsx")) continue;
    const source = project.program.getSourceFile(root);
    const exports = new Set(
      project.checker
        .getExportsOfModule(project.checker.getSymbolAtLocation(source))
        .map((s) => s.name),
    );
    for (const { name } of components(source)) {
      const callers = new Set(),
        tests = new Set();
      for (const group of project.checker.getReferencedSymbolsForNode(name, name.getStart())) {
        for (const ref of group.references) {
          const node = ref.resolve(project);
          if (
            node === name ||
            [K.ImportSpecifier, K.ExportSpecifier, K.JsxClosingElement].includes(node.parent.kind)
          )
            continue;
          const target = relative(node.getSourceFile().fileName);
          if (isTest(target)) tests.add(target);
          else if (production(target)) callers.add(target);
        }
      }
      const uses = [...callers].toSorted(comparePaths);
      const area = owner(file);
      const access = exports.has(name.text) ? file.replace("src/", "@/") : "private to this module";
      const context = area === "design" ? uses.find((f) => owner(f) !== "design") : file;
      const scenario = scenarios[context ? owner(context) : area];
      const status = !uses.length
        ? "No caller found. Trace entry or adapter"
        : !tests.size
          ? "No direct test. Exercise the caller and add coverage"
          : "Static references only. Run and inspect";
      rows.push(
        [
          link(file, file) + "#" + name.text,
          area,
          access,
          uses.map((f) => link(f)).join(", ") || "None",
          [...tests]
            .toSorted(comparePaths)
            .map((f) => link(f))
            .join(", ") || "None",
          scenario || "Trace the first caller",
          status,
        ].join(" | "),
      );
    }
  }
  if (!rows.length) throw new Error("No desktop components found");
  return rows.toSorted(comparePaths).join("\n") + "\n";
}

export function inventory(desktop) {
  const api = new API({ cwd: desktop });
  try {
    const config = path.join(desktop, "tsconfig.json");
    const project = api.updateSnapshot({ openProjects: [config] }).getProject(config);
    return (
      `# Desktop component inventory

Generated from apps/desktop. Rebuild from the repository root with
\`pnpm --filter @tauminus/desktop inventory\` and verify with
\`pnpm --filter @tauminus/desktop check:inventory\`.

Search by source path and symbol. The owner is the source area. A private
component belongs to its linked module. Follow its caller there. Prefer an
existing caller's import convention for exported components.

Discovery covers named top-level PascalCase functions, function variables,
memo, lazy, forwardRef and adapted icons in production TSX. Benchmarks,
the gallery and tests are excluded from production callers. A caller is a
static reference including values passed to other components. Dynamic
dispatch and indirect test coverage require inspection. Scenarios are
starting points for review. No row establishes fixture or live results.

Source and symbol | Owner | Import or scope | Callers | Direct tests | Scenario | Evidence gap and next check
--- | --- | --- | --- | --- | --- | ---
` + scan(project, desktop)
    );
  } finally {
    api.close();
  }
}

export function check(output, expected) {
  if (readFileSync(output, "utf8").replaceAll("\r\n", "\n") !== expected)
    throw new Error("Stale component inventory. Run pnpm --filter @tauminus/desktop inventory");
}

if (import.meta.main) {
  const output = "../../docs/component-inventory.md";
  const content = inventory(process.cwd());
  if (process.argv.includes("--write")) writeFileSync(output, content);
  else check(output, content);
}
