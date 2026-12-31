// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { IBuffer } from "@xterm/xterm";

export const RECOVERY_OBSTACLES =
  'dialog, [role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"], [role="tooltip"], [data-block-obstacle]';

/** The recovery notice as visible characters, independent of its old ANSI grid. */
export function screenText(buffer: IBuffer): string {
  const lines: string[] = [];
  for (let line = 0; line < buffer.length; line++)
    lines.push(buffer.getLine(line)?.translateToString(true) ?? "");
  while (lines.at(-1) === "") lines.pop();
  return lines.join("\r\n");
}

type OccupiedRow = { row: number; first: number; last: number };

/** Locate the actual notice at the end of the buffer, leaving older output alone. */
function warningCells(
  buffer: IBuffer,
  cols: number,
  rows: number,
  expected?: string,
): OccupiedRow[] | undefined {
  const target = expected === undefined ? undefined : Array.from(expected.replace(/\s/g, ""));
  if (target?.length === 0) return undefined;
  const start = target ? Math.max(0, buffer.length - rows - target.length - 1) : buffer.viewportY;
  const end = target ? buffer.length : Math.min(buffer.length, buffer.viewportY + rows);
  const characters: { char: string; row: number; first: number; last: number }[] = [];
  for (let row = start; row < end; row++) {
    const line = buffer.getLine(row);
    if (!line?.translateToString(true).trim()) continue;
    for (let col = 0; col < Math.min(cols, line.length); col++) {
      const cell = line.getCell(col);
      if (!cell) continue;
      for (const char of cell.getChars()) {
        if (/\s/.test(char)) continue;
        characters.push({ char, row, first: col, last: col + Math.max(1, cell.getWidth()) });
      }
    }
  }
  const matched = target ? characters.slice(-target.length) : characters;
  if (
    target &&
    (matched.length !== target.length || matched.some((cell, index) => cell.char !== target[index]))
  )
    return undefined;
  const occupied = new Map<number, OccupiedRow>();
  for (const cell of matched) {
    const row = occupied.get(cell.row);
    if (row) row.last = Math.max(row.last, cell.last);
    else occupied.set(cell.row, { row: cell.row, first: cell.first, last: cell.last });
  }
  return [...occupied.values()];
}

/** A narrow terminal may have reflowed warning lines above its viewport. */
export function screenTextIsVisible(buffer: IBuffer, rows: number, expected?: string): boolean {
  if (expected !== undefined) {
    const occupied = warningCells(buffer, buffer.getLine(0)?.length ?? 0, rows, expected);
    return (
      occupied !== undefined &&
      occupied.every((cell) => cell.row >= buffer.viewportY && cell.row < buffer.viewportY + rows)
    );
  }
  for (let line = 0; line < buffer.length; line++) {
    if (line >= buffer.viewportY && line < buffer.viewportY + rows) continue;
    if (buffer.getLine(line)?.translateToString(true).trim()) return false;
  }
  return true;
}

/** Require the checkpoint's screen, including wrapped warning lines, to fit. */
export function screenIsVisible(
  host: HTMLElement,
  buffer: IBuffer,
  cols: number,
  rows: number,
  expected?: string,
): boolean {
  for (const dialog of host.ownerDocument.querySelectorAll(
    'dialog[open], [role="dialog"][aria-modal="true"], [role="alertdialog"][aria-modal="true"]',
  )) {
    if (dialog.getClientRects().length && !dialog.contains(host)) return false;
  }
  const screen = host.querySelector<HTMLElement>(".xterm-screen");
  if (!screen) return false;
  const bounds = screen.getBoundingClientRect();
  if (bounds.width <= 0 || bounds.height <= 0) return false;
  const view = host.ownerDocument.defaultView;
  if (!view) return false;
  const cells = warningCells(buffer, cols, rows, expected);
  if (
    !cells ||
    cells.some((cell) => cell.row < buffer.viewportY || cell.row >= buffer.viewportY + rows)
  )
    return false;
  const occupied = cells.map((cell) => ({
    left: bounds.left + (cell.first * bounds.width) / cols,
    right: bounds.left + (cell.last * bounds.width) / cols,
    top: bounds.top + ((cell.row - buffer.viewportY) * bounds.height) / rows,
    bottom: bounds.top + ((cell.row - buffer.viewportY + 1) * bounds.height) / rows,
  }));
  if (occupied.length === 0) return false;
  for (const control of host.ownerDocument.querySelectorAll<HTMLElement>(RECOVERY_OBSTACLES)) {
    if (control.contains(screen) || !control.getClientRects().length) continue;
    const style = view.getComputedStyle(control);
    if (style.visibility !== "visible" || Number(style.opacity) === 0) continue;
    const cover = control.getBoundingClientRect();
    if (
      occupied.some(
        (text) =>
          cover.left < text.right - 0.5 &&
          cover.right > text.left + 0.5 &&
          cover.top < text.bottom - 0.5 &&
          cover.bottom > text.top + 0.5,
      )
    )
      return false;
  }
  let left = 0;
  let top = 0;
  let right = view.innerWidth;
  let bottom = view.innerHeight;
  let containingBlock: Element | null | undefined;
  for (let parent: HTMLElement | null = screen; parent; parent = parent.parentElement) {
    const style = view.getComputedStyle(parent);
    if (style.visibility !== "visible" || style.display === "none") return false;
    // Static ancestors between an absolute pane and its containing block do not clip it.
    if (containingBlock !== undefined && parent !== containingBlock) continue;
    containingBlock = undefined;
    if (style.position === "absolute") containingBlock = parent.offsetParent;
    const rect = parent.getBoundingClientRect();
    if (style.overflowX !== "visible") {
      left = Math.max(left, rect.left + parent.clientLeft);
      right = Math.min(right, rect.left + parent.clientLeft + parent.clientWidth);
    }
    if (style.overflowY !== "visible") {
      top = Math.max(top, rect.top + parent.clientTop);
      bottom = Math.min(bottom, rect.top + parent.clientTop + parent.clientHeight);
    }
  }
  // Layout and client sizes round differently at fractional split boundaries.
  const rounding = 0.5;
  return (
    bounds.left >= left - rounding &&
    bounds.top >= top - rounding &&
    bounds.right <= right + rounding &&
    bounds.bottom <= bottom + rounding
  );
}
