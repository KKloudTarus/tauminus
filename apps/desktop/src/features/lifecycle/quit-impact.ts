// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Pure Quit impact summary (spec 10-R13, 25.3).
//
// Computes what stops on This computer (local terminal and agent tabs, active
// port forwards, active transfers, plain SSH sessions per host) and what
// happens on remote hosts with tmux or Herdr (kept only when connected and
// confirmed; offline hosts always state last seen and unknown state).

import type { HostInventory } from "@/features/hosts/inventory-store.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import type { HostView, LinkView, SessionSpec, TransferView } from "@/ipc/index.ts";

export type PersistentRuntime = "tmux" | "herdr";

export interface PlainSshHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly count: number;
}

export interface KeepingHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly runtime: PersistentRuntime;
}

export interface UnknownHostImpact {
  readonly hostId: string;
  readonly hostName: string;
  readonly runtime: PersistentRuntime;
  /** Formatted status line, e.g. `last seen 14:32, state unknown until reconnect`. */
  readonly text: string;
}

export interface QuitImpact {
  readonly localTabs: number;
  readonly activeForwards: number;
  readonly activeTransfers: number;
  readonly plainSshByHost: readonly PlainSshHostImpact[];
  readonly keeping: readonly KeepingHostImpact[];
  readonly unknown: readonly UnknownHostImpact[];
}

export interface QuitImpactInput {
  readonly tabs: readonly Tab[];
  readonly specOf: (paneId: string) => SessionSpec | undefined;
  readonly hosts: readonly HostView[];
  readonly links: ReadonlyMap<string, LinkView>;
  readonly inventory: ReadonlyMap<string, HostInventory>;
  readonly activeForwards: number;
  readonly transfers: readonly TransferView[];
  /** Custom formatter for `last seen <time>` timestamps (defaults to local HH:MM). */
  readonly formatTime?: (ms: number) => string;
}

/** Formats a Unix millisecond timestamp as 24-hour `HH:MM` in local time. */
export function formatLastSeenTime(ms: number): string {
  const date = new Date(ms);
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  return `${hours}:${minutes}`;
}

/**
 * Formats the honest offline message for a host with a persistent runtime.
 * Never claims sessions kept running when the host cannot confirm them.
 */
export function formatOfflineHostText(
  lastSeenMs: number | null | undefined,
  formatTime: (ms: number) => string = formatLastSeenTime,
): string {
  const when = lastSeenMs != null ? formatTime(lastSeenMs) : "earlier";
  return `last seen ${when}, state unknown until reconnect`;
}

function activeTransferCount(transfers: readonly TransferView[]): number {
  let count = 0;
  for (const transfer of transfers) {
    if (
      transfer.status.kind === "transferring" ||
      transfer.status.kind === "queued" ||
      transfer.status.kind === "paused"
    ) {
      count += 1;
    }
  }
  return count;
}

function persistentRuntimeOf(
  inventory: HostInventory | undefined,
  hasOpenTmuxPane: boolean,
): PersistentRuntime | undefined {
  const runtimes = inventory?.view?.runtimes ?? [];
  const hasKnownSessions = (inventory?.view?.sessions.length ?? 0) > 0;
  const herdr = runtimes.find(
    (r) =>
      r.kind === "herdr" && (r.state === "running" || (r.state !== "absent" && hasKnownSessions)),
  );
  if (herdr) return "herdr";
  const tmux = runtimes.find(
    (r) =>
      r.kind === "tmux" && (r.state === "running" || (r.state !== "absent" && hasKnownSessions)),
  );
  if (tmux || hasOpenTmuxPane) return "tmux";
  return undefined;
}

function isConfirmedConnected(
  link: LinkView | undefined,
  inventory: HostInventory | undefined,
  hasOpenTmuxPane: boolean,
): boolean {
  if (link?.kind !== "connected") return false;
  if (inventory?.error) return false;
  if (inventory?.view?.failure) return false;
  if (hasOpenTmuxPane) return true;
  if (!inventory?.view) return false;
  const runtimes = inventory.view.runtimes;
  return runtimes.some(
    (r) =>
      (r.kind === "tmux" || r.kind === "herdr") &&
      (r.state === "running" || (r.state !== "absent" && inventory.view!.sessions.length > 0)),
  );
}

/** Computes the Quit impact lists from current workspace, hosts, forwards, and transfers. */
export function computeQuitImpact(input: QuitImpactInput): QuitImpact {
  const hostById = new Map(input.hosts.map((h) => [h.id, h]));
  let localTabs = 0;
  const plainSshCounts = new Map<string, { hostName: string; count: number }>();
  const hostsWithTmuxPanes = new Set<string>();

  for (const tab of input.tabs) {
    if (tab.host === null && (tab.kind === "terminal" || tab.kind === "agent")) {
      localTabs += 1;
    }
    for (const paneId of paneIds(tab.root)) {
      const spec = input.specOf(paneId);
      if (!spec) continue;
      if (spec.kind === "host") {
        const hostName = hostById.get(spec.hostId)?.label ?? spec.label;
        const prev = plainSshCounts.get(spec.hostId);
        if (prev) {
          prev.count += 1;
        } else {
          plainSshCounts.set(spec.hostId, { hostName, count: 1 });
        }
      } else if (spec.kind === "ssh") {
        const host = spec.target.destination.host;
        const savedId = tab.host ?? `adhoc:${host}`;
        const hostName = (tab.host ? hostById.get(tab.host)?.label : undefined) ?? host;
        const prev = plainSshCounts.get(savedId);
        if (prev) {
          prev.count += 1;
        } else {
          plainSshCounts.set(savedId, { hostName, count: 1 });
        }
      } else if (spec.kind === "tmux") {
        hostsWithTmuxPanes.add(spec.hostId);
      }
    }
  }

  const plainSshByHost: PlainSshHostImpact[] = Array.from(plainSshCounts, ([hostId, entry]) => ({
    hostId,
    hostName: entry.hostName,
    count: entry.count,
  }));

  const keeping: KeepingHostImpact[] = [];
  const unknown: UnknownHostImpact[] = [];
  const formatTime = input.formatTime ?? formatLastSeenTime;

  for (const host of input.hosts) {
    if (host.protocol !== "ssh") continue;
    const inv = input.inventory.get(host.id);
    const hasTmuxPane = hostsWithTmuxPanes.has(host.id);
    const runtime = persistentRuntimeOf(inv, hasTmuxPane);
    if (!runtime) continue;

    const link = input.links.get(host.id);
    if (isConfirmedConnected(link, inv, hasTmuxPane)) {
      keeping.push({ hostId: host.id, hostName: host.label, runtime });
    } else {
      const sinceMs = link?.kind === "unreachable" ? link.sinceMs : null;
      const lastSeenMs = sinceMs ?? inv?.view?.scannedMs ?? null;
      unknown.push({
        hostId: host.id,
        hostName: host.label,
        runtime,
        text: formatOfflineHostText(lastSeenMs, formatTime),
      });
    }
  }

  return {
    localTabs,
    activeForwards: Math.max(0, input.activeForwards),
    activeTransfers: activeTransferCount(input.transfers),
    plainSshByHost,
    keeping,
    unknown,
  };
}
