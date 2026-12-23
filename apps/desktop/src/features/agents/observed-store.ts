// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type {
  ObservedAgentChangeView,
  ObservedAgentEventView,
  ObservedAgentView,
  ObservedSessionsClient,
  ObserverCapabilityView,
  PaneDetectorView,
} from "@/ipc/sessions.ts";

import { ObservedMirror } from "./observed-mirror.ts";

/** What a session's pane shows from the observer. */
export type ObservedPane =
  | { kind: "run"; row: ObservedAgentView }
  /** A product whose adapter is not verified: a name only, never a run. */
  | { kind: "badge"; cliId: string };

/**
 * Changes buffered while a snapshot loads. More means the view fell far
 * behind: it drops them and loads the snapshot again.
 */
export const MAX_BUFFERED = 1024;

/**
 * How far the store's copy can be trusted, apart from the capability (which
 * says whether runs can be observed at all) and from the rows themselves:
 * `live` follows the backend; `loading` waits for a snapshot; `failed` is a
 * transient read error, with the last rows kept until a read succeeds;
 * `off` is stopped, with nothing kept.
 */
export type ObservedReadState = "off" | "loading" | "live" | "failed";

const LEGACY_OFF: PaneDetectorView = { detector: "legacy", reason: "disabled" };

/**
 * The desktop's ephemeral copy of the observed runs and badges (ADR 0051,
 * #1047). It subscribes before it loads the snapshot, buffers the changes
 * that arrive while one loads and reconciles them against its watermark,
 * and loads one again on a gap, a hole or a reconnect. It holds nothing
 * past the page: no storage, notification, history or remote copy, and no
 * timer: it reads only when the backend sends.
 */
export class ObservedAgentsStore {
  readonly #client: ObservedSessionsClient;
  readonly #mirror = new ObservedMirror();
  readonly #listeners = new Set<() => void>();
  #subscription: Promise<number | undefined> | undefined;
  /** Changes received while no snapshot is loaded, in order. */
  #buffer: ObservedAgentChangeView[] = [];
  /** A snapshot is loading; `#again` asks for one more after it. */
  #loading = false;
  #again = false;
  #local: Promise<ObserverCapabilityView | undefined> | undefined;
  #stopped = true;
  /** The last subscription or snapshot read failed. */
  #failed = false;
  #version = 0;

  constructor(client: ObservedSessionsClient) {
    this.#client = client;
  }

  /** Subscribes, then loads the first snapshot. Again after {@link stop}. */
  start(): Promise<void> {
    if (!this.#stopped) return Promise.resolve();
    this.#stopped = false;
    return this.#connect();
  }

  /**
   * The link to the backend was replaced: subscribe again and load a new
   * snapshot, as after a gap.
   */
  async reconnect(): Promise<void> {
    if (this.#stopped) return;
    this.#release();
    await this.#connect();
  }

  /**
   * Ends the subscription and drops every row and badge: a rollback to the
   * legacy path, or the window closing.
   */
  stop(): void {
    if (this.#stopped) return;
    this.#stopped = true;
    this.#failed = false;
    this.#release();
    this.#local = undefined;
    this.#mirror.clear();
    this.#changed();
  }

  /** Started and not stopped. */
  get active(): boolean {
    return !this.#stopped;
  }

  get readState(): ObservedReadState {
    if (this.#stopped) return "off";
    if (this.#mirror.watermark !== undefined) return "live";
    return this.#failed ? "failed" : "loading";
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /** Bumps on each change, for `useSyncExternalStore`. */
  getVersion(): number {
    return this.#version;
  }

  /** Every observed run, ordered by observation id. */
  rows(): ObservedAgentView[] {
    return this.#stopped ? [] : this.#mirror.rows();
  }

  /** What a session's pane shows from the observer: a run, a badge or nothing. */
  pane(sessionId: number): ObservedPane | undefined {
    if (this.#stopped) return undefined;
    const row = this.#mirror.run(sessionId);
    if (row) return { kind: "run", row };
    const cliId = this.#mirror.badge(sessionId);
    return cliId === undefined ? undefined : { kind: "badge", cliId };
  }

  /**
   * Which detector owns a pane. With the observer's switch off every pane
   * is the legacy path's, and the backend is not asked for each.
   */
  async detector(sessionId: number): Promise<PaneDetectorView | null> {
    if (this.#stopped) return LEGACY_OFF;
    const capability = await this.capability();
    // The switch is the one reason that holds for every host alike.
    if (capability?.status === "unsupported" && capability.reason === "disabled") return LEGACY_OFF;
    return this.#client.detector(sessionId);
  }

  /**
   * Whether This computer's runs can be observed, read once; `undefined`
   * when the read failed, and read again next time.
   */
  capability(): Promise<ObserverCapabilityView | undefined> {
    this.#local ??= this.#client.capability(null).catch(() => {
      this.#local = undefined;
      return undefined;
    });
    return this.#local;
  }

  async #connect(): Promise<void> {
    this.#mirror.lost();
    this.#buffer = [];
    const subscription = this.#client
      .watch((event) => this.#receive(subscription, event))
      .catch(() => undefined);
    this.#subscription = subscription;
    // Subscribed first, so the snapshot misses nothing the stream will not send.
    const id = await subscription;
    if (this.#subscription !== subscription) return;
    if (id === undefined) {
      // Nothing will arrive on a failed subscription: the next reconnect retries.
      this.#fail();
      return;
    }
    await this.#resnapshot();
  }

  #release(): void {
    const subscription = this.#subscription;
    this.#subscription = undefined;
    this.#buffer = [];
    void subscription
      ?.then((id) => (id === undefined ? undefined : this.#client.release(id)))
      .catch(() => undefined);
  }

  #receive(from: Promise<number | undefined>, event: ObservedAgentEventView): void {
    // A released subscription may still deliver what was in flight.
    if (this.#stopped || from !== this.#subscription) return;
    if (event.kind === "gap") {
      this.#mirror.lost();
      this.#buffer = [];
      void this.#resnapshot();
      return;
    }
    let changed = false;
    for (const change of event.changes) {
      if (this.#mirror.watermark === undefined) {
        this.#buffer.push(change);
        if (this.#buffer.length > MAX_BUFFERED) {
          // Far behind: a snapshot taken from now on covers what was dropped.
          this.#buffer = [];
          void this.#resnapshot();
        } else if (this.#failed) {
          // The backend sent something after a failed read: read again now,
          // driven by the stream and never by a timer.
          void this.#resnapshot();
        }
        continue;
      }
      const applied = this.#mirror.apply(change);
      if (applied === "applied") changed = true;
      if (applied === "needsSnapshot") {
        this.#buffer = [change];
        void this.#resnapshot();
      }
    }
    if (changed) this.#changed();
  }

  /** Loads a snapshot, one at a time; a request during a load runs once after it. */
  async #resnapshot(): Promise<void> {
    if (this.#loading) {
      this.#again = true;
      return;
    }
    this.#loading = true;
    const subscription = this.#subscription;
    try {
      do {
        this.#again = false;
        this.#mirror.lost();
        let snapshot;
        try {
          // oxlint-disable-next-line no-await-in-loop -- one snapshot at a time, by design
          snapshot = await this.#client.snapshot();
        } catch {
          // The next change, gap or reconnect loads again; nothing polls.
          if (!this.#stopped && subscription === this.#subscription) this.#fail();
          return;
        }
        if (this.#stopped || subscription !== this.#subscription) return;
        this.#failed = false;
        this.#mirror.load(snapshot);
        const buffered = this.#buffer;
        this.#buffer = [];
        for (const change of buffered) {
          if (this.#mirror.apply(change) === "needsSnapshot") {
            this.#again = true;
            break;
          }
        }
        this.#changed();
      } while (this.#again);
    } finally {
      this.#loading = false;
    }
  }

  #fail(): void {
    this.#failed = true;
    this.#changed();
  }

  #changed(): void {
    this.#version += 1;
    for (const listener of this.#listeners) listener();
  }
}
