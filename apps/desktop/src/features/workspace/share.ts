// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Session sharing as the reference shows it, kept in this window only.
// Sharing needs a relay, which this build does not have: nothing here leaves
// the computer and nothing is written into the terminal. The link and the
// team are placeholders until a relay exists (spec 20).

import type { Workbench } from "@/app/workbench.ts";

import type { PaneId } from "./layout.ts";

export type Role = "view" | "control";
export interface Participant {
  readonly name: string;
  readonly role: Role;
  readonly conn: "connected" | "lost";
}
export type LinkExpiry = "1h" | "24h" | "7d";
export const LINK_EXPIRY: Record<LinkExpiry, string> = {
  "1h": "1 hour",
  "24h": "24 hours",
  "7d": "7 days",
};
/** What viewers see: output from the moment sharing starts, or the whole scrollback. */
export type ShareScope = "now" | "start";
export const SHARE_SCOPE: Record<ShareScope, string> = {
  now: "From now on",
  start: "Whole session",
};

export interface Share {
  readonly active: boolean;
  readonly link: string;
  readonly linkExpiry: LinkExpiry;
  readonly scope: ShareScope;
  readonly participants: readonly Participant[];
  /** Who types into the shell: "You" or a participant's name. */
  readonly controller: string;
  /** Names waiting for control, oldest first. */
  readonly requests: readonly string[];
  /** What the last share's end said, once it ended. */
  readonly ended?: string;
}

export interface Member {
  readonly name: string;
  readonly email: string;
}

/** The people an invite suggests, until accounts exist. */
export const TEAM: readonly Member[] = [
  { name: "Linh", email: "linh@example.com" },
  { name: "Minh", email: "minh.tran@example.com" },
  { name: "Quang", email: "quang@example.com" },
  { name: "Thảo", email: "thao.nguyen@example.com" },
];

const plural = (n: number, word: string) => `${String(n)} ${word}${n === 1 ? "" : "s"}`;
const listNames = (xs: readonly string[]) =>
  xs.length > 1 ? `${xs.slice(0, -1).join(", ")} and ${xs.at(-1) ?? ""}` : (xs[0] ?? "");

export function newShare(
  paneId: PaneId,
  opts: { scope?: ShareScope; linkExpiry?: LinkExpiry } = {},
): Share {
  return {
    active: true,
    link: `https://share.tauminus.dev/s/${paneId.slice(-6)}-k7q2`,
    linkExpiry: opts.linkExpiry ?? "1h",
    scope: opts.scope ?? "now",
    participants: [],
    controller: "You",
    requests: [],
  };
}

/** "Sharing 2 sessions", for the status bar. */
export const sharingStatus = (sessions: number) => `Sharing ${plural(sessions, "session")}`;
/** What ending a share says, counting who was still in it. */
export const endedText = (participants: number) =>
  participants
    ? `Sharing ended. ${plural(participants, "participant")} disconnected`
    : "Sharing ended. Nobody had joined";
/** What the link copy says. */
export const copiedText = (expiry: LinkExpiry) =>
  `Link copied. It joins as a viewer and expires in ${LINK_EXPIRY[expiry]}.`;
/** "From the start of the session" hands over the scrollback, in terminal lines. */
export const scrollbackText = (lines: number) =>
  lines
    ? `Viewers get the whole scrollback, ${plural(lines, "line")}.`
    : "Viewers get the whole scrollback. Nothing has been printed yet.";

/** One line on who is in a share, or null when it is not active. */
export function shareLine(s: Share | undefined): string | null {
  if (!s?.active) return null;
  const on = s.participants.filter((p) => p.conn === "connected");
  if (s.controller !== "You") return `${s.controller} has control`;
  if (!on.length) return "Shared. Nobody has joined yet.";
  return on.length === 1
    ? `${on[0]?.name ?? ""} is viewing`
    : `${on.map((p) => p.name).join(", ")} are viewing`;
}

/**
 * A tab's mark from its panes' shares: null when none is shared. `viewers`
 * counts connected people, `pending` a control request waiting, `tip` says it
 * in words. O(p + people).
 */
export function shareMark(
  list: readonly (Share | undefined)[],
): { viewers: number; pending: boolean; tip: string } | null {
  const on = list.filter((s): s is Share => !!s?.active);
  if (!on.length) return null;
  const viewers = on.reduce(
    (n, s) => n + s.participants.filter((p) => p.conn === "connected").length,
    0,
  );
  const asks = [...new Set(on.flatMap((s) => s.requests))];
  const parts = [
    ...(on.length > 1 ? [`${plural(on.length, "pane")} shared`] : []),
    ...on.map((s) => (shareLine(s) ?? "").replace(/\.$/u, "")),
    ...(asks.length ? [`${listNames(asks)} requested control`] : []),
  ];
  return { viewers, pending: asks.length > 0, tip: `${parts.join(". ")}.` };
}

/** Lower case without accents: "Thảo" matches "thao". */
const fold = (x: string) =>
  x.normalize("NFD").replace(/\p{M}/gu, "").replace(/đ/gu, "d").toLowerCase().trim();
const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/u;

/** Members whose name or email holds the query, accents ignored, minus `taken`. At most 6. */
export function inviteMatches(
  query: string,
  team: readonly Member[],
  taken: readonly string[],
): Member[] {
  const k = fold(query);
  return team
    .filter(
      (m) =>
        !taken.includes(m.name) && (!k || fold(m.name).includes(k) || fold(m.email).includes(k)),
    )
    .slice(0, 6);
}

/** Typed text to one member; an email outside the team joins by link instead. Null for blank text. */
export function resolveInvitee(
  text: string,
  team: readonly Member[],
  taken: readonly string[],
): { member: Member } | { error: string } | null {
  const k = fold(text);
  if (!k) return null;
  const exact = team.find((m) => fold(m.name) === k || fold(m.email) === k);
  if (exact) {
    return taken.includes(exact.name)
      ? { error: `${exact.name} is already invited` }
      : { member: exact };
  }
  if (EMAIL.test(text.trim())) return { error: "Not on this team. Send them the link instead." };
  const some = inviteMatches(text, team, taken);
  if (some.length === 1 && some[0]) return { member: some[0] };
  return {
    error: some.length
      ? `More than one member matches “${text.trim()}”. Pick one from the list.`
      : `No team member matches “${text.trim()}”`,
  };
}

export type ShareAction =
  | { t: "invite"; name: string; role: Role }
  | { t: "role"; name: string; role: Role }
  | { t: "request"; name: string }
  | { t: "allow"; name: string }
  | { t: "deny"; name: string }
  | { t: "revoke"; name: string }
  | { t: "take-back" }
  | { t: "end" }
  | { t: "expiry"; value: LinkExpiry };

/** A share after one action. Pure. */
export function shareAct(s: Share, a: ShareAction): Share {
  const set = (name: string, p: Partial<Participant>) =>
    s.participants.map((x) => (x.name === name ? { ...x, ...p } : x));
  const without = (name: string) => s.requests.filter((r) => r !== name);
  switch (a.t) {
    case "invite":
      return s.participants.some((p) => p.name === a.name)
        ? s
        : {
            ...s,
            participants: [...s.participants, { name: a.name, role: a.role, conn: "connected" }],
          };
    case "role":
      return {
        ...s,
        participants: set(a.name, { role: a.role }),
        controller: a.role === "view" && s.controller === a.name ? "You" : s.controller,
      };
    case "request":
      return s.requests.includes(a.name) ||
        !s.participants.some((p) => p.name === a.name && p.conn === "connected")
        ? s
        : { ...s, requests: [...s.requests, a.name] };
    case "allow":
      return {
        ...s,
        participants: set(a.name, { role: "control" }),
        controller: a.name,
        requests: without(a.name),
      };
    case "deny":
      return { ...s, requests: without(a.name) };
    case "revoke":
      return {
        ...s,
        participants: s.participants.filter((p) => p.name !== a.name),
        controller: s.controller === a.name ? "You" : s.controller,
        requests: without(a.name),
      };
    case "take-back":
      return { ...s, controller: "You" };
    case "expiry":
      return { ...s, linkExpiry: a.value };
    case "end":
      return {
        ...s,
        active: false,
        participants: [],
        requests: [],
        controller: "You",
        ended: endedText(s.participants.length),
      };
    default:
      return s;
  }
}

/** The shares of one window, by pane. Subscribable for React. */
export class ShareStore {
  #shares = new Map<PaneId, Share>();
  #snapshot: ReadonlyMap<PaneId, Share> = new Map();
  #listeners = new Set<() => void>();

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): ReadonlyMap<PaneId, Share> => this.#snapshot;

  get(paneId: PaneId): Share | undefined {
    return this.#shares.get(paneId);
  }

  /** Starts sharing a pane with the scope and expiry chosen first. */
  start(paneId: PaneId, opts: { scope: ShareScope; linkExpiry: LinkExpiry }): void {
    if (this.#shares.get(paneId)?.active) return;
    this.#set(paneId, newShare(paneId, opts));
  }

  act(paneId: PaneId, action: ShareAction): void {
    const current = this.#shares.get(paneId);
    if (current) this.#set(paneId, shareAct(current, action));
  }

  /** Panes shared now, in the order they started. */
  active(): PaneId[] {
    return [...this.#shares].filter(([, s]) => s.active).map(([id]) => id);
  }

  #set(paneId: PaneId, share: Share): void {
    this.#shares.set(paneId, share);
    this.#snapshot = new Map(this.#shares);
    for (const listener of this.#listeners) listener();
  }
}

const stores = new WeakMap<Workbench, ShareStore>();
/** The window's shares. */
export function sharesOf(shell: Workbench): ShareStore {
  let store = stores.get(shell);
  if (!store) {
    store = new ShareStore();
    stores.set(shell, store);
  }
  return store;
}
