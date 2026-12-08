// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useId, useState, useSyncExternalStore } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import type { LaunchModeView } from "@/ipc/agents.ts";
import { paneAgent } from "./AgentTabStatus.tsx";
import type { PaneId } from "./layout.ts";

export function AgentModeInfo({ shell, paneId }: { shell: Workbench; paneId: PaneId }) {
  const id = useId();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const terminal = shell.workspace.terminal(paneId);
  const subscribe = useCallback(
    (listener: () => void) => {
      const stops = [
        shell.agentSessions?.subscribe(listener),
        shell.runtimeTabs.subscribe(listener),
        terminal?.subscribeSpec(listener),
        terminal?.subscribe(listener),
      ];
      return () => {
        for (const stop of stops) stop?.();
      };
    },
    [shell, terminal],
  );
  const row = useSyncExternalStore(subscribe, () => {
    const candidate = paneAgent(shell, paneId, true);
    if (!candidate || terminal?.spec.kind === "plain-agent") return candidate;
    // A PTY can show any window in its session. Only a bound control pane
    // identifies which process the launch settings belong to.
    const boundPane =
      terminal?.getStatus().kind === "cached" ? terminal.lastAttachedTmuxPane : terminal?.tmuxPane;
    return boundPane !== undefined && candidate.pane === boundPane ? candidate : undefined;
  });
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  if (!row) return null;
  const hostId = row.key.hostId;
  const host = hosts.view.hosts.find((entry) => entry.id === hostId);
  const launchMode = row.launchMode ?? null;
  const supervised = launchMode === "supervised";
  const fullAccess = launchMode === "fullAccess";
  const unknownMode = launchMode === null;
  const hostGuarded = Boolean(host?.guarded);
  const guardUnknown = hostId !== null && !host;
  const supervisedDisabled = !row.attached || busy;
  const fullAccessDisabled = !row.attached || busy || hostGuarded || guardUnknown;
  const fullDescription = host?.guarded
    ? `${host.label} is guarded. Agents can only run supervised here.`
    : guardUnknown
      ? "The host's guard setting is unknown."
      : "Runs without asking for approval. Requires confirmation.";

  const selectMode = async (nextMode: LaunchModeView) => {
    if (busy || !row.attached || launchMode === nextMode) return;
    if (nextMode === "fullAccess" && (hostGuarded || guardUnknown)) return;
    setBusy(true);
    setError(null);
    try {
      const client = shell.agentSessions?.client ?? (await shell.agents());
      await client.setSessionMode(row.key, nextMode);
    } catch (err: unknown) {
      setError(messageOf(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <fieldset aria-label="Agent mode" className="mt-4 grid gap-2 text-[13px]">
      <legend className="mb-1.5 text-[12px] font-semibold tracking-wide text-muted uppercase">
        Launch mode
      </legend>
      <label className="flex items-start gap-2">
        <input
          type="radio"
          name={id}
          disabled={supervisedDisabled}
          checked={supervised}
          onChange={() => void selectMode("supervised")}
          aria-label="Supervised"
          aria-describedby={`${id}-supervised`}
        />
        <span>
          Supervised
          <small className="block text-muted" id={`${id}-supervised`}>
            Actions the agent holds for approval wait for you.
          </small>
        </span>
      </label>
      <label className="flex items-start gap-2">
        <input
          type="radio"
          name={id}
          disabled={fullAccessDisabled}
          checked={fullAccess}
          onChange={() => void selectMode("fullAccess")}
          aria-label="Full access"
          aria-describedby={`${id}-full`}
        />
        <span>
          Full access
          <small className="block text-muted" id={`${id}-full`}>
            {fullDescription}
          </small>
        </span>
      </label>
      {row.guardedFullAccess && (
        <p role="alert" className="text-error">
          This host is now guarded. Shell calls are denied until this session is restarted
          supervised.
        </p>
      )}
      {unknownMode && <p className="text-muted">Launch mode unknown for this session.</p>}
      {!row.attached && (
        <p className="text-muted">The mode is locked while the session is detached.</p>
      )}
      {error !== null && (
        <p role="alert" className="text-error">
          {error}
        </p>
      )}
    </fieldset>
  );
}
