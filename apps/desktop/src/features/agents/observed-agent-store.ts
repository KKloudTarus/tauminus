// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type {
  ObservedAgentClient,
  ObservedAgentFeedView,
  ObservedAgentSnapshotView,
  ObserverCapabilityView,
} from "@/ipc/sessions.ts";

type Row = ObservedAgentSnapshotView["rows"][number];
type Feed = {
  stop?: () => Promise<void>;
  pending: ObservedAgentFeedView[] | undefined;
};

const BUFFER_LIMIT = 256;

/** In-memory, window-local projection of the observation port. */
export class ObservedAgentStore {
  #feed: Feed | undefined;
  #watermark = 0;
  #rows = new Map<string, Row>();
  #sessions = new Map<number, Row>();
  #removed = new Set<string>();
  #capability: ObserverCapabilityView | undefined;
  #failed = false;
  readonly #listeners = new Set<() => void>();

  readonly #client: ObservedAgentClient;

  constructor(client: ObservedAgentClient) {
    this.#client = client;
  }

  get rows(): readonly Row[] {
    return [...this.#rows.values()];
  }

  get capability(): ObserverCapabilityView | undefined {
    return this.#capability;
  }

  get failed(): boolean {
    return this.#failed;
  }

  forSession(session: number): Row | undefined {
    return this.#sessions.get(session);
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /** Also used on reconnect. Old callbacks and snapshots cannot affect the new feed. */
  async connect(): Promise<void> {
    this.disconnect();
    const feed: Feed = { pending: [] };
    this.#feed = feed;
    try {
      const capability = await this.#client.capability();
      if (this.#feed !== feed) return;
      this.#capability = capability;
      this.#notify();
      if (capability.status !== "supported" || this.#feed !== feed) return;
      const stop = await this.#client.subscribe((event) => this.#receive(feed, event));
      if (this.#feed !== feed) {
        await stop();
        return;
      }
      feed.stop = stop;
      await this.#reload(feed);
    } catch {
      this.#fail(feed);
    }
  }

  disconnect(): void {
    const feed = this.#feed;
    this.#feed = undefined;
    this.#capability = undefined;
    this.#failed = false;
    this.#clearRows();
    if (feed?.stop) void feed.stop().catch(() => {});
    this.#notify();
  }

  #receive(feed: Feed, event: ObservedAgentFeedView): void {
    if (this.#feed !== feed) return;
    if (feed.pending) {
      if (feed.pending.length >= BUFFER_LIMIT) feed.pending = [{ kind: "gap" }];
      else feed.pending.push(event);
      return;
    }
    if (this.#apply(event)) {
      this.#notify();
      return;
    }
    feed.pending = [];
    this.#clearRows();
    this.#notify();
    void this.#reload(feed).catch(() => this.#fail(feed));
  }

  async #reload(feed: Feed): Promise<void> {
    while (this.#feed === feed && feed.pending) {
      // Already received changes will be covered by the new snapshot.
      feed.pending = [];
      // oxlint-disable-next-line no-await-in-loop -- Each retry covers events lost during the previous snapshot.
      const snapshot = await this.#client.snapshot();
      if (this.#feed !== feed) return;
      this.#clearRows();
      this.#watermark = snapshot.watermark;
      for (const row of snapshot.rows) this.#upsert(row);
      if (feed.pending.every((event) => this.#apply(event))) {
        feed.pending = undefined;
        this.#notify();
      }
    }
  }

  #apply(event: ObservedAgentFeedView): boolean {
    if (event.kind === "gap") return false;
    const { change } = event;
    if (change.seq <= this.#watermark) return true;
    if (change.seq !== this.#watermark + 1) return false;
    this.#watermark = change.seq;
    if (change.kind === "upsert") {
      this.#upsert(change.row);
    } else {
      this.#removed.add(change.observationId);
      const row = this.#rows.get(change.observationId);
      if (row) {
        this.#rows.delete(row.observationId);
        this.#sessions.delete(row.sessionId);
      }
    }
    return true;
  }

  #upsert(row: Row): void {
    if (this.#removed.has(row.observationId)) return;
    const previous = this.#rows.get(row.observationId);
    const occupant = this.#sessions.get(row.sessionId);
    if (previous && (previous.revision >= row.revision || previous.generation > row.generation))
      return;
    if (occupant && occupant.observationId !== row.observationId) return;
    if (previous) this.#sessions.delete(previous.sessionId);
    this.#rows.set(row.observationId, row);
    this.#sessions.set(row.sessionId, row);
  }

  #clearRows(): void {
    this.#rows.clear();
    this.#sessions.clear();
    this.#removed.clear();
  }

  #fail(feed: Feed): void {
    if (this.#feed !== feed) return;
    this.#feed = undefined;
    this.#failed = true;
    this.#clearRows();
    if (feed.stop) void feed.stop().catch(() => {});
    this.#notify();
  }

  #notify(): void {
    for (const listener of this.#listeners) listener();
  }
}
