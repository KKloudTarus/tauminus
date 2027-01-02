// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { AgentIcon } from "@/design/BrandMark.tsx";
import { Button } from "@/design/index.ts";
import { AgentMark } from "@/design/icons.tsx";
import { TerminalDialog } from "@/features/terminal/TerminalDialog.tsx";
import { agentSessionName } from "./AgentsRegion.tsx";
import { AgentStatusIcon } from "./AgentStatusIcon.tsx";
import { cliName, displayStatus } from "./agents-list.ts";

export function WorkerDialog({ shell }: { shell: Workbench }) {
  const pane = useSyncExternalStore(shell.subscribe, () => shell.getState().workerWindow);
  return pane && shell.agentSessions ? <WorkerWindow shell={shell} pane={pane} /> : null;
}

function WorkerWindow({ shell, pane }: { shell: Workbench; pane: string }) {
  const store = shell.agentSessions!;
  const { rows } = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getAgentNames);
  const { projects } = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const retained = useSyncExternalStore(
    shell.workspace.subscribe,
    shell.workspace.getRetainedTerminals,
  );
  const terminal = retained.find((item) => item.paneId === pane)?.terminal;
  const spec = terminal?.spec;
  const session = spec?.kind === "plain-agent" ? spec.worker?.session : undefined;
  const row = rows.find((item) => item.call && item.call.session === session);
  if (!terminal || !row?.call) return null;
  const cli = cliName(row.cli);
  const name = agentSessionName(row, names);
  const project =
    projects.find((p) => p.id === row.projectId && p.host === row.key.hostId)?.name ?? "Home";
  return (
    <TerminalDialog
      shell={shell}
      label={name}
      controller={terminal}
      onClose={() => shell.setState({ ...shell.getState(), workerWindow: undefined })}
      header={
        <>
          <AgentIcon agent={cli} fallback={<AgentMark />} />
          <strong className="min-w-0 truncate">{name}</strong>
          <span className="min-w-0 flex-1 truncate text-muted">
            {[cli, project, row.call.branch].filter(Boolean).join(" · ")}
          </span>
          {row.call.headless && <span className="shrink-0 text-xs">Read-only output</span>}
          <AgentStatusIcon status={{ kind: "row", row }} />
          <span className="shrink-0 max-[480px]:sr-only">{displayStatus(row).word}</span>
          <Button onClick={() => shell.savedWorkspaces.showWorker(row, "tab")}>Open in tab</Button>
        </>
      }
    />
  );
}
