// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * The reason a control is unavailable, for screen readers. It sits next to the
 * control, not inside it, so it describes the control (aria-describedby) and
 * does not become part of its accessible name.
 */
export function Reason({ id, children }: { id: string; children: string }) {
  return (
    <span id={id} className="tm-sr">
      {children}
    </span>
  );
}
