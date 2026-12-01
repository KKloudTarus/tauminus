// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Type-to-select for a listbox. Pure, so the timing is testable.

export interface TypeaheadState {
  text: string;
  at: number;
}

/** How long a pause ends the current word. */
export const TYPEAHEAD_RESET_MS = 700;

export const EMPTY: TypeaheadState = { text: "", at: 0 };

export function typeaheadPush(state: TypeaheadState, key: string, now: number): TypeaheadState {
  const fresh = now - state.at > TYPEAHEAD_RESET_MS;
  return { text: (fresh ? "" : state.text) + key.toLowerCase(), at: now };
}

/**
 * The index to highlight for `text`, or -1. A repeated single letter cycles
 * through the options that start with it, starting after `current`. A longer
 * word searches from `current` onward and wraps. Disabled options never match.
 * O(n * |text|).
 */
export function typeaheadMatch(
  labels: readonly string[],
  disabled: readonly boolean[],
  current: number,
  text: string,
): number {
  const n = labels.length;
  if (n === 0 || text === "") return -1;
  const cycling = text.split("").every((ch) => ch === text[0]);
  const needle = cycling ? (text[0] ?? "") : text;
  const first = cycling ? current + 1 : current;
  for (let step = 0; step < n; step += 1) {
    const i = (((first + step) % n) + n) % n;
    if (!disabled[i] && (labels[i] ?? "").toLowerCase().startsWith(needle)) return i;
  }
  return -1;
}
