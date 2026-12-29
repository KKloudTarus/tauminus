// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** Show the current result as seen immediately, but send each pane's marks in order. */
export class ShownResults {
  readonly serials = new Map<string, string>();
  readonly #pending = new Map<string, Promise<void>>();

  async mark(
    id: string,
    serial: string,
    changed: () => void,
    send: () => Promise<void>,
  ): Promise<void> {
    if (this.serials.get(id) === serial) return;
    this.serials.set(id, serial);
    changed();
    const previous = this.#pending.get(id);
    let reply: Promise<void> | undefined;
    try {
      reply = previous ? previous.then(send, send) : send();
      this.#pending.set(id, reply);
      await reply;
    } catch (error) {
      if (this.serials.get(id) === serial) {
        this.serials.delete(id);
        changed();
      }
      throw error;
    } finally {
      if (this.#pending.get(id) === reply) this.#pending.delete(id);
    }
  }
}
