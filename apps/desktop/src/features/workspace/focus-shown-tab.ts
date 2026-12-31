// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { flushSync } from "react-dom";

import { overlayHasFocus } from "@/design/focus.ts";

/** Whether the selected tab of the strip took the keyboard. A menu or dialog keeps it. */
function focusTab(): boolean {
  if (overlayHasFocus()) return false;
  const tab = document.querySelector<HTMLElement>(
    '[role="tab"][data-tab-id][aria-selected="true"]',
  );
  tab?.focus();
  return !!tab && document.activeElement === tab;
}

/**
 * Hands the keyboard to the selected tab of the strip, unless a menu or dialog has it. For a project
 * shown with a file in front: its text would take the next key as an edit.
 */
export function focusShownTab(): void {
  // Drawn now: a sheet that closes gives the keyboard back to the text it was opened from, and the
  // next key may come before the next frame.
  flushSync(() => {});
  if (!focusTab()) requestAnimationFrame(focusTab);
}
