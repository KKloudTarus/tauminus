// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { AgentInputConfirmationView, TerminalSession } from "@/ipc/index.ts";

export interface AutomaticAdmission {
  write(session: TerminalSession, data: string): Promise<boolean>;
  finish(sent: boolean): void;
}

interface Target {
  readonly title: string;
  readonly defaultTitle?: string;
  readonly sessionId: number | undefined;
  readonly atSecretPrompt: boolean;
  getStatus(): { kind: string };
  withAutomaticInput(admission: AutomaticAdmission, deliver: () => void): void;
}

export type InputDecision<Key> =
  | { kind: "allowed" }
  | { kind: "skipped"; reason: string; confirmation: Key | null };

export interface SendReport {
  outcome: "skipped" | "sent";
  id: number;
  session: number | undefined;
  target: string;
  action: string;
  reason: string;
  count: number;
  confirmable: boolean;
}

type Check<Key> = (
  session: number,
  confirmed: Key | null,
) => InputDecision<Key> | Promise<InputDecision<Key>>;

/** A write the native side holds until its writer takes the first byte. */
interface InFlight {
  /** Why the write no longer fits its target, if it does not. */
  readonly invalid: () => string | undefined;
  readonly withdraw: () => void;
  /** Set once withdrawn: the reason the user sees. */
  reason?: string;
}

let leases = 0;

export class AutomaticInput {
  readonly #check: Check<AgentInputConfirmationView>;

  constructor(check: Check<AgentInputConfirmationView>) {
    this.#check = check;
  }

  #disposed = false;
  #serial = 0;
  #reports: SendReport[] = [];
  #listeners = new Set<() => void>();
  #pending = new Map<number, () => Promise<boolean>>();
  #tails = new Map<number, Promise<boolean>>();
  #epochs = new WeakMap<Target, number>();
  #depth = new Map<number, number>();
  #inFlight = new Set<InFlight>();

  getSnapshot = () => this.#reports;
  subscribe = (notify: () => void) => {
    this.#listeners.add(notify);
    return () => {
      this.#listeners.delete(notify);
    };
  };

  #publish(reports: SendReport[]) {
    this.#reports = reports;
    for (const notify of this.#listeners) notify();
  }

  dismiss = (id: number) => {
    this.#pending.delete(id);
    this.#publish(this.#reports.filter((entry) => entry.id !== id));
  };

  async confirm(id: number) {
    const retry = this.#pending.get(id);
    if (!retry) return false;
    this.dismiss(id);
    return retry();
  }

  /**
   * Rechecks every write the native side still holds against its target: the
   * session, the broadcast group, a sign-in prompt and the completion's line.
   * One that no longer fits is withdrawn, and refused unless its first byte
   * already left. Call it whenever any of these may have changed.
   */
  recheck() {
    for (const write of this.#inFlight) {
      if (write.reason !== undefined) continue;
      const reason = this.#disposed ? "Session unavailable" : write.invalid();
      if (reason === undefined) continue;
      write.reason = reason;
      write.withdraw();
    }
  }

  dispose() {
    this.#disposed = true;
    this.recheck();
    this.#pending.clear();
    this.#publish([]);
    this.#listeners.clear();
  }

  skipped(target: string, session: number | undefined, action: string, reason: string) {
    this.#record(session, target, action, reason);
  }

  #record(
    session: number | undefined,
    target: string,
    action: string,
    reason: string,
    retry?: () => Promise<boolean>,
    outcome: "skipped" | "sent" = "skipped",
  ) {
    if (this.#disposed) return false;
    const previous = this.#reports.find(
      (row) =>
        !retry &&
        !row.confirmable &&
        row.target === target &&
        row.outcome === outcome &&
        row.session === session &&
        row.action === action &&
        row.reason === reason,
    );
    if (previous) this.#pending.delete(previous.id);
    const id = ++this.#serial;
    const reports = this.#reports.filter((row) => row !== previous);
    if (reports.length >= 64) this.#pending.delete(reports.shift()!.id);
    if (retry) this.#pending.set(id, retry);
    this.#publish([
      ...reports,
      {
        id,
        outcome,
        target,
        action,
        session,
        reason,
        count: (previous?.count ?? 0) + 1,
        confirmable: !!retry,
      },
    ]);
    return false;
  }

  interrupt(
    controller: Target,
    action: string,
    deliver: () => void,
    valid = () => true,
  ): Promise<boolean> {
    this.#epochs.set(controller, (this.#epochs.get(controller) ?? 0) + 1);
    // Earlier keys still held by the native writer must not follow it.
    this.recheck();
    const session = controller.sessionId;
    if (session !== undefined) this.#tails.delete(session);
    return this.send(controller, action, deliver, valid, false, false, true);
  }

  send(
    controller: Target,
    action: string,
    deliver: () => void,
    valid = () => true,
    confirmable = false,
    reportSent = false,
    priority = false,
    afterSource?: Promise<boolean>,
  ): Promise<boolean> {
    const session = controller.sessionId;
    const target = controller.title || controller.defaultTitle || "Terminal";
    const epoch = this.#epochs.get(controller);
    const skip = (reason: string, retry?: () => Promise<boolean>) =>
      this.#record(session, target, action, reason, retry);
    // A sign-in prompt is named before the caller's own checks, which also
    // fail there: the report says why the pane took nothing.
    const invalid = () =>
      this.#epochs.get(controller) !== epoch ||
      controller.sessionId !== session ||
      controller.getStatus().kind !== "running"
        ? "Session unavailable"
        : controller.atSecretPrompt
          ? "Authentication prompt"
          : valid()
            ? undefined
            : "Session unavailable";
    const blocked = invalid();
    if (this.#disposed || session === undefined || blocked)
      return Promise.resolve(skip(blocked ?? "Session unavailable"));
    const run = async (confirmed: AgentInputConfirmationView | null): Promise<boolean> => {
      // Reserve this position at acceptance. Later peer input stays behind the
      // suffix, and a refusal on its source cancels this copy.
      if (afterSource && !(await afterSource)) return false;
      const before = invalid();
      if (this.#disposed || before) return skip(before ?? "Session unavailable");
      const refuse = (
        decision: Extract<InputDecision<AgentInputConfirmationView>, { kind: "skipped" }>,
      ) => {
        const token = decision.confirmation;
        return skip(decision.reason, confirmable && token ? () => enqueue(token) : undefined);
      };
      // Confirmation is checked and consumed only by the native write. Probing with it
      // here could spend it while a paste or production guard still awaits a decision.
      if (confirmed === null) {
        let timer: ReturnType<typeof setTimeout> | undefined;
        try {
          const probe = this.#check(session, null);
          const verdict =
            "kind" in probe
              ? probe
              : await Promise.race([
                  probe,
                  new Promise<never>((_, reject) => {
                    timer = setTimeout(() => reject(Error("Status unreadable")), 1500);
                  }),
                ]);
          if (verdict.kind === "skipped") return refuse(verdict);
        } catch {
          return skip("Status unreadable");
        } finally {
          clearTimeout(timer);
        }
      }
      const after = invalid();
      if (this.#disposed || after) return skip(after ?? "Session unavailable");
      return new Promise<boolean>((resolve) => {
        let reported = false;
        const admission: AutomaticAdmission = {
          write: async (stream, data) => {
            const changed = invalid();
            if (this.#disposed || changed || stream.id !== session || !stream.writeAutomatic) {
              reported = true;
              return skip(changed ?? "Session unavailable");
            }
            const lease = `automatic-${++leases}`;
            const write: InFlight = {
              invalid,
              withdraw: () => {
                stream.withdrawAutomatic?.(lease).catch(() => {});
              },
            };
            this.#inFlight.add(write);
            try {
              const verdict = await stream.writeAutomatic(data, confirmed, lease);
              if (verdict.kind === "allowed") return true;
              reported = true;
              // A withdrawal names its own cause; the native reason is generic.
              return write.reason === undefined ? refuse(verdict) : skip(write.reason);
            } catch {
              reported = true;
              return skip("Automatic write could not be verified");
            } finally {
              this.#inFlight.delete(write);
            }
          },
          finish: (sent) => {
            if (sent && reportSent) this.#record(session, target, action, "", undefined, "sent");
            if (!sent && !reported) skip("Input was cancelled");
            resolve(sent);
          },
        };
        controller.withAutomaticInput(admission, deliver);
      });
    };
    const enqueue = (key: AgentInputConfirmationView | null): Promise<boolean> => {
      const tail = this.#tails.get(session);
      const depth = this.#depth.get(session) ?? 0;
      if (!priority && depth >= 64) return Promise.resolve(skip("Input busy"));
      this.#depth.set(session, depth + 1);
      const next = tail
        ? tail.then(
            () => run(key),
            () => run(key),
          )
        : run(key);
      this.#tails.set(session, next);
      const release = () => {
        const remaining = (this.#depth.get(session) ?? 1) - 1;
        if (remaining) this.#depth.set(session, remaining);
        else this.#depth.delete(session);
        if (this.#tails.get(session) === next) this.#tails.delete(session);
      };
      void next.then(release, release);
      return next;
    };
    return enqueue(null);
  }
}
