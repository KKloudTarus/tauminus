// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type {
  ObservedAgentClient,
  ObservedAgentFeedView,
  ObservedAgentSnapshotView,
  ObserverCapabilityView,
} from "./sessions.ts";

export class FakeObservedAgentClient implements ObservedAgentClient {
  readonly calls: string[] = [];
  readonly listeners = new Set<(event: ObservedAgentFeedView) => void>();
  support: ObserverCapabilityView = { status: "supported" };
  current: ObservedAgentSnapshotView = { watermark: 0, rows: [] };
  readSnapshot = async (): Promise<ObservedAgentSnapshotView> => this.current;

  async capability(): Promise<ObserverCapabilityView> {
    return this.support;
  }

  async snapshot(): Promise<ObservedAgentSnapshotView> {
    this.calls.push("snapshot");
    return this.readSnapshot();
  }

  async subscribe(receive: (event: ObservedAgentFeedView) => void): Promise<() => Promise<void>> {
    this.calls.push("subscribe");
    this.listeners.add(receive);
    return async () => {
      this.listeners.delete(receive);
    };
  }

  emit(event: ObservedAgentFeedView): void {
    for (const receive of this.listeners) receive(event);
  }
}
