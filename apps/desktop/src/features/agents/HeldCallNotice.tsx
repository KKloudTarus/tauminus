// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";
import type { AppShell } from "@/app/shell.ts";
import { approvalId } from "@/ipc/guard.ts";
import { cliName } from "./agents-list.ts";
import { HeldCallDialog } from "./HeldCallDialog.tsx";

const noSubscribe = () => () => {};
export function HeldCallNotice({ shell }: { shell: AppShell }) {
  const calls = useSyncExternalStore(shell.heldCalls.subscribe, shell.heldCalls.getSnapshot);
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const agents = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  const call = shell.heldCalls.active();
  if (!calls.length) return null;
  const row =
    call &&
    agents?.rows.find((item) => item.key.hostId === call.hostId && item.agent === call.agent);
  const host = hosts.view.hosts.find((h) => h.id === call?.hostId);
  const project = projects.projects.find((p) => p.id === row?.projectId && p.host === call?.hostId);
  return (
    <>
      <button
        type="button"
        aria-haspopup="dialog"
        className="text-status-attention hover:underline"
        onClick={() => shell.heldCalls.open()}
      >
        {calls.length} held tool {calls.length === 1 ? "call" : "calls"}
      </button>
      {call && (
        <HeldCallDialog
          key={approvalId(call)}
          call={call}
          count={calls.length}
          agentName={row ? cliName(row.cli) : call.agent}
          hostName={host?.label}
          project={project?.name}
          onClose={() => shell.heldCalls.close()}
          onReply={(decision, typed) => shell.heldCalls.answer(call, decision, typed)}
        />
      )}
    </>
  );
}
