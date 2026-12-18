// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** Whether this app runs on Windows, where local sessions run under ConPTY. */
export const onWindows = (): boolean =>
  /\bWindows NT\b/u.test(globalThis.navigator?.userAgent ?? "");

/**
 * What Shift+Enter sends. ConPTY gets a real Shift+Enter key
 * (win32-input-mode, as Windows Terminal sends), so PowerShell and agent
 * CLIs start a new line. Elsewhere Meta+Enter, a new line in Claude Code,
 * Codex and OpenCode.
 */
export function shiftEnterKeys(conpty: boolean): string {
  return conpty ? "\x1b[13;28;13;1;16;1_\x1b[13;28;13;0;16;1_" : "\x1b\r";
}
