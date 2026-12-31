// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** Show the current result as seen immediately, keeping only the latest waiting mark per pane. */
export class ShownResults {
  readonly serials = new Map<string, string>();
  readonly #pending = new Map<string, { next?: (send: boolean) => void }>();

  async mark(
    id: string,
    serial: string,
    changed: () => void,
    send: () => Promise<void>,
  ): Promise<void> {
    if (this.serials.get(id) === serial) return;
    this.serials.set(id, serial);
    const pending = this.#pending.get(id);
    const pane = pending ?? {};
    let turn: Promise<boolean> | undefined;
    if (pending) {
      turn = new Promise<boolean>((resolve) => {
        pending.next?.(false);
        pending.next = resolve;
      });
    } else {
      this.#pending.set(id, pane);
    }
    changed();
    if (turn && !(await turn)) return;
    try {
      if (!pane.next) await send();
    } catch (error) {
      if (this.serials.get(id) === serial) {
        this.serials.delete(id);
        changed();
      }
      throw error;
    } finally {
      if (pane.next) {
        pane.next(true);
        delete pane.next;
      } else {
        this.#pending.delete(id);
      }
    }
  }
}
