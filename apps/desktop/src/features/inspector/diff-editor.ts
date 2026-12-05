// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { MergeView, unifiedMergeView, getChunks } from "@codemirror/merge";
import { EditorState, Text } from "@codemirror/state";
import { EditorView, gutter, GutterMarker, lineNumbers } from "@codemirror/view";
import { language as activeLanguage, syntaxHighlighting } from "@codemirror/language";
import { highlightCode } from "@lezer/highlight";
import type { GitDiffHunkView } from "@/ipc/git.ts";
import { languageOf } from "@/features/editor/languages.ts";
import { editorTheme, highlightStyle } from "@/features/editor/theme.ts";

class Coordinates extends GutterMarker {
  readonly text: string;
  constructor(text: string) {
    super();
    this.text = text;
  }
  override eq(other: Coordinates) {
    return this.text === other.text;
  }
  override toDOM() {
    const node = document.createElement("span");
    node.textContent = this.text;
    return node;
  }
}

function appendDiffRecord(
  parent: HTMLElement,
  line: GitDiffHunkView["lines"][number],
  coordinates: string,
  tokens: DocumentFragment | undefined,
) {
  const row = document.createElement("div");
  row.className = "diff-record " + line.kind;
  const number = document.createElement("span");
  number.className = "diff-coordinate";
  number.textContent = coordinates;
  const sign = document.createElement("span");
  sign.textContent = line.kind === "addition" ? "+" : line.kind === "deletion" ? "\u2212" : " ";
  const code = document.createElement("code");
  code.append(tokens ?? line.text);
  row.append(number, sign, code);
  parent.append(row);
  if (line.noNewline) {
    const note = document.createElement("small");
    note.textContent = "No newline at end of file";
    parent.append(note);
  }
}

// Only the displayed hunks are available. Start a new comparison at each
// hunk, so the omitted ranges never become invented context or line numbers.
export async function mountDiff(
  parent: HTMLElement,
  hunks: GitDiffHunkView[],
  path: string,
  wide: boolean,
  signal: AbortSignal,
) {
  const { languageExtension } = await import("@/features/editor/codemirror.ts");
  const language = await languageExtension(languageOf(path).id);
  if (signal.aborted) return;
  const base = [
    language,
    syntaxHighlighting(highlightStyle),
    editorTheme,
    EditorState.readOnly.of(true),
    EditorView.editable.of(false),
  ];
  if (highlightStyle.module) {
    const style = document.createElement("style");
    style.textContent = highlightStyle.module.getRules();
    parent.append(style);
  }
  const documents = new Map<Element, GitDiffHunkView>();
  const mounted = new Map<Element, { destroy(): void }>();
  const observer = new IntersectionObserver(
    (entries) => {
      for (const { target, isIntersecting } of entries) {
        if (!(target instanceof HTMLElement)) continue;
        if (isIntersecting && !mounted.has(target)) {
          const hunk = documents.get(target);
          if (hunk) mounted.set(target, mountHunk(target, hunk));
        } else if (!isIntersecting && mounted.has(target)) {
          target.style.minHeight = target.offsetHeight + "px";
          mounted.get(target)?.destroy();
          mounted.delete(target);
        }
      }
    },
    { root: parent.closest(".git-diff-tab"), rootMargin: "320px 0px" },
  );
  signal.addEventListener(
    "abort",
    () => {
      observer.disconnect();
      for (const view of mounted.values()) view.destroy();
    },
    { once: true },
  );
  for (const hunk of hunks) {
    const section = document.createElement("section");
    const heading = document.createElement("header");
    heading.textContent = hunk.header;
    const body = document.createElement("div");
    body.style.minHeight =
      (wide ? Math.max(hunk.oldCount, hunk.newCount) : hunk.lines.length) * 20 + 8 + "px";
    section.append(heading, body);
    parent.append(section);
    documents.set(body, hunk);
    observer.observe(body);
  }

  function highlightLines(doc: Text): DocumentFragment[] {
    const parser = EditorState.create({ extensions: language }).facet(activeLanguage)?.parser;
    if (!parser) return [];
    const source = doc.toString();
    let row = document.createDocumentFragment();
    const rows = [row];
    highlightCode(
      source,
      parser.parse(source),
      highlightStyle,
      (text, classes) => {
        if (classes) {
          const token = document.createElement("span");
          token.className = classes;
          token.textContent = text;
          row.append(token);
        } else {
          row.append(text);
        }
      },
      () => {
        row = document.createDocumentFragment();
        rows.push(row);
      },
    );
    return rows;
  }

  function mountHunk(section: HTMLElement, hunk: GitDiffHunkView) {
    section.style.minHeight = "";
    const old = hunk.lines.filter((l) => l.oldLine !== null);
    const next = hunk.lines.filter((l) => l.newLine !== null);
    const doc = (lines: typeof old) =>
      Text.of(lines.length ? lines.map((line) => line.text) : [""]);
    const original = doc(old);
    const modified = doc(next);
    // CodeMirror represents both an empty document and a single empty line
    // as "". It also cannot distinguish two equal line bodies whose only
    // change is a final newline once joined. Render those Git records directly.
    if (
      hunk.lines.some((line) => line.kind !== "context" && line.noNewline) ||
      (original.eq(modified) && hunk.lines.some((line) => line.kind !== "context"))
    ) {
      const grid = document.createElement("div");
      grid.className = wide ? "diff-exact split" : "diff-exact";
      const beforeTokens = highlightLines(original);
      const afterTokens = highlightLines(modified);
      if (wide) {
        const before = document.createElement("div"),
          after = document.createElement("div");
        for (const [i, line] of old.entries())
          appendDiffRecord(before, line, String(line.oldLine), beforeTokens[i]);
        for (const [i, line] of next.entries())
          appendDiffRecord(after, line, String(line.newLine), afterTokens[i]);
        grid.append(before, after);
      } else {
        for (const line of hunk.lines)
          appendDiffRecord(
            grid,
            line,
            String(line.oldLine ?? "") + "\t" + String(line.newLine ?? ""),
            line.newLine === null
              ? beforeTokens[line.oldLine! - hunk.oldStart]
              : afterTokens[line.newLine - hunk.newStart],
          );
      }
      section.append(grid);
      return { destroy: () => grid.remove() };
    }
    const numbers = (lines: typeof old, side: "oldLine" | "newLine") =>
      lineNumbers({ formatNumber: (n) => String(lines[n - 1]?.[side] ?? "") });
    const comparison = wide
      ? new MergeView({
          parent: section,
          a: { doc: original, extensions: [base, numbers(old, "oldLine")] },
          b: { doc: modified, extensions: [base, numbers(next, "newLine")] },
          gutter: true,
        })
      : new EditorView({
          parent: section,
          doc: modified,
          extensions: [
            base,
            gutter({
              class: "diff-coordinates",
              lineMarker(view, line) {
                const number = view.state.doc.lineAt(line.from).number;
                const source = next[number - 1];
                return source
                  ? new Coordinates(String(source.oldLine ?? "") + "\t" + source.newLine)
                  : null;
              },
              widgetMarker(view, _widget, block) {
                const change = getChunks(view.state)?.chunks.find((c) => c.fromB === block.from);
                if (!change) return null;
                if (change.fromA === change.toA) return null;
                const first = original.lineAt(Math.min(change.fromA, original.length)).number - 1;
                const last = original.lineAt(Math.min(change.endA, original.length)).number;
                return new Coordinates(
                  old
                    .slice(first, last)
                    .map((l) => String(l.oldLine) + "\t")
                    .join("\n"),
                );
              },
            }),
            unifiedMergeView({
              original,
              mergeControls: false,
              allowInlineDiffs: false,
              deletedChunkMaxLines: Number.MAX_SAFE_INTEGER,
            }),
          ],
        });
    const note = document.createElement("small");
    if (hunk.lines.some((line) => line.noNewline)) {
      note.textContent = "No newline at end of file";
      section.append(note);
    }
    return {
      destroy() {
        comparison.destroy();
        note.remove();
      },
    };
  }
}
