// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * The Hosts page status of one host on three separate axes (spec 2.4-R1).
 *
 * Connection reads the link alone. Runtime reads the live snapshot while the
 * link is up and the last known runtime otherwise, as Unverifiable. Freshness
 * says whether the facts are live or when they were last read, so cached
 * facts after a disconnect carry their time.
 */

import type { LinkView } from "@/ipc/index.ts";

import type { HostInventory } from "./inventory-store.ts";

export interface HostAxes {
  readonly connection: string;
  readonly runtime: string;
  readonly freshness: string;
}

export interface HostAxesInput {
  /** `null` for This computer. */
  readonly protocol: string | null;
  readonly link: LinkView | undefined;
  /** When the host state was last read on a live connection. */
  readonly lastLiveMs?: number | undefined;
  /** The persistent runtime last confirmed running, and when. */
  readonly lastConfirmed?: { readonly runtime: string; readonly observedMs: number } | undefined;
  readonly inventory?: HostInventory | undefined;
  /** The current time, to tell today's times from older ones. */
  readonly nowMs: number;
}

const PROTOCOL_NAMES: Readonly<Record<string, string>> = { mosh: "Mosh", telnet: "Telnet" };
const RUNTIME_NAMES: Readonly<Record<string, string>> = { herdr: "Herdr", tmux: "tmux" };

const pad = (value: number) => String(value).padStart(2, "0");

/** `HH:MM` for a time today, `YYYY-MM-DD HH:MM` for an older one. */
export function observedAt(ms: number, nowMs: number): string {
  const date = new Date(ms);
  const now = new Date(nowMs);
  const clock = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  return sameDay
    ? clock
    : `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${clock}`;
}

function runtimeList(names: readonly string[]): string {
  const shown = names.map((name) => RUNTIME_NAMES[name] ?? name);
  return shown.length < 2
    ? shown.join("")
    : `${shown.slice(0, -1).join(", ")} and ${shown.at(-1) ?? ""}`;
}

function connectionText(link: LinkView | undefined, nowMs: number): string {
  switch (link?.kind) {
    case "idle":
      return "Not connected";
    case "connecting":
      return "Connecting";
    case "syncing":
      return "Connecting, reading host state";
    case "connected":
    case "stateUnavailable":
      // SSH is up either way; a state that cannot be read is a runtime issue.
      return "Connected";
    case "reconnecting":
      return `Reconnecting, attempt ${link.attempt}${
        link.retryAtMs === null ? "" : `, next try ${observedAt(link.retryAtMs, nowMs)}`
      }`;
    case "needsAttention":
      return `Needs attention: ${link.reason}`;
    case "unreachable":
      return `Unreachable${
        link.sinceMs === null ? "" : ` since ${observedAt(link.sinceMs, nowMs)}`
      }: ${link.reason}`;
    case "disabled":
      return "Disabled";
    case "removed":
      return "Saved host removed";
    default:
      return "Status unknown";
  }
}

/** The persistent runtimes last seen running, newest evidence first. */
function lastSeenRuntimes(input: HostAxesInput): string[] {
  const view = input.inventory?.view;
  const scanned = view?.runtimes.filter((r) => r.state === "running").map((r) => r.kind) ?? [];
  const confirmed = input.lastConfirmed;
  if (!confirmed) return scanned;
  const scanIsNewer = view?.scannedMs != null && view.scannedMs >= confirmed.observedMs;
  return scanIsNewer ? scanned : [confirmed.runtime];
}

/** The newest time any shown fact of this host was read. */
function lastReadMs(input: HostAxesInput): number | undefined {
  const times = [
    input.lastLiveMs,
    input.lastConfirmed?.observedMs,
    input.inventory?.view?.scannedMs,
  ].filter((ms): ms is number => typeof ms === "number");
  return times.length === 0 ? undefined : Math.max(...times);
}

export function hostAxes(input: HostAxesInput): HostAxes {
  const { protocol, link, nowMs } = input;
  if (protocol === null) return { connection: "Local", runtime: "Local shells", freshness: "Live" };
  if (protocol !== "ssh") {
    const name = PROTOCOL_NAMES[protocol] ?? protocol.toUpperCase();
    return {
      connection: "Connects when a terminal opens",
      runtime: `Not read for ${name} hosts`,
      freshness: "Not read yet",
    };
  }
  const connection = connectionText(link, nowMs);
  if (link?.kind === "connected") {
    const running = link.runtimes ?? [];
    const runtime =
      link.herdrNeedsUpdate ??
      (running.length > 0 ? `Running ${runtimeList(running)}` : "No tmux or Herdr running");
    const freshness =
      link.observedMs == null ? "Live" : `Live, read at ${observedAt(link.observedMs, nowMs)}`;
    return { connection, runtime, freshness };
  }
  const read = lastReadMs(input);
  const freshness = read === undefined ? "Not read yet" : `Cached at ${observedAt(read, nowMs)}`;
  if (link?.kind === "stateUnavailable") {
    return { connection, runtime: `Check failed: ${link.reason}`, freshness };
  }
  // A lost link never proves a runtime stopped: it reads Unverifiable (spec 25).
  const seen = lastSeenRuntimes(input);
  const runtime =
    seen.length > 0
      ? `Unverifiable, last seen running ${runtimeList(seen)}`
      : read === undefined
        ? "Not checked yet"
        : "Unverifiable";
  return { connection, runtime, freshness };
}
