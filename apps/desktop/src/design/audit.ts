// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Accessible-name checks that run on rendered DOM, so a test (or a dev
// overlay) can fail on a control a screen reader cannot name.

/** Buttons with neither visible text nor an accessible name, such as an icon-only button without aria-label. */
export function unnamedButtons(root: ParentNode): HTMLElement[] {
  return Array.from(
    root.querySelectorAll<HTMLElement>("button,[role='button'],[role='switch']"),
  ).filter((el) => {
    const named =
      el.getAttribute("aria-label")?.trim() ||
      el.getAttribute("aria-labelledby") ||
      el.getAttribute("title")?.trim();
    if (named) return false;
    // aria-hidden content such as a decorative icon is not text.
    const text = Array.from(el.childNodes)
      .map((n) =>
        n instanceof Element && n.closest("[aria-hidden='true']") ? "" : (n.textContent ?? ""),
      )
      .join("")
      .trim();
    return text === "";
  });
}

/**
 * Source-level check for the same rule: every `<IconButton` element in `source`
 * has a `label` attribute. Returns the 1-based line of each one without.
 */
export function iconButtonsWithoutLabel(source: string): number[] {
  const lines: number[] = [];
  for (const match of source.matchAll(/<IconButton\b([^>]*?)(?:\/>|>)/gsu)) {
    const attrs = match[1] ?? "";
    if (!/\blabel\s*=/u.test(attrs) && !/\{\.\.\./u.test(attrs)) {
      lines.push(source.slice(0, match.index).split("\n").length);
    }
  }
  return lines;
}
