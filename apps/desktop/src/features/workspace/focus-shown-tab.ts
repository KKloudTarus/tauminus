// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { overlayHasFocus } from "@/design/focus.ts";

/**
 * Hands the keyboard to the selected tab of the strip once it is drawn, unless a menu or dialog has
 * it. For a project shown with a file in front: its text would take the next key as an edit.
 */
export function focusShownTab(): void {
  requestAnimationFrame(() => {
    if (overlayHasFocus()) return;
    document.querySelector<HTMLElement>('[role="tab"][data-tab-id][aria-selected="true"]')?.focus();
  });
}
