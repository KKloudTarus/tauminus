// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";

import type { AppShell } from "@/app/shell.ts";
import { AgentMark, AsksInput } from "@/design/icons.tsx";
import { connectionDetail, connectionOf } from "@/features/hosts/host-status.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { useFlyout } from "@/features/sidebar/HostFlyout.tsx";
import { agentKeyId, type FilesClient, type TransferView } from "@/ipc/index.ts";

import { reportedInputLabel } from "./agents-store.ts";
import { labelsOf, useOpenRow } from "./AgentsRegion.tsx";
import { cliName, inputRows, questionTime, statusLabel } from "./agents-list.ts";

const noSubscribe = () => () => {};

export function NeedsInputButton({ shell }: { shell: AppShell }) {
  const [button, setButton] = useState<HTMLButtonElement | null>(null);
  const target = useSyncExternalStore(shell.subscribe, () => shell.getState().notificationTarget);
  const loaded = useSyncExternalStore(
    shell.agentSessions?.subscribe ?? noSubscribe,
    () => shell.agentSessions?.getSnapshot().loaded,
  );
  const notice = useOpenRow(shell, () => {
    const tab = shell.workspace.activeTab;
    if (tab) shell.revealTab(tab.id);
    shell.focusShownPane();
  });
  useEffect(() => {
    if (!target || !loaded || !shell.takeNotificationTarget()) return;
    const row = shell.agentSessions
      ?.backendRows()
      .find((item) => agentKeyId(item.key) === agentKeyId(target));
    if (row)
      void notice.open({
        row,
        session: row.key.runtimeId,
        place: row.key.hostId ?? "This computer",
      });
    else shell.toast("This agent session has ended");
  }, [loaded, notice, shell, target]);
  const open = useSyncExternalStore(shell.subscribe, () => shell.getState().needsInputOpen);
  const snapshot = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  return (
    <>
      <button
        type="button"
        ref={setButton}
        aria-haspopup="dialog"
        aria-expanded={open}
        className="inline-flex items-center gap-1 whitespace-nowrap hover:text-foreground"
        onClick={() => shell.setNeedsInputOpen(!open)}
      >
        <AsksInput
          aria-hidden
          className={snapshot?.needsInput ? "size-3 text-status-attention" : "size-3"}
        />
        {reportedInputLabel(snapshot)}
      </button>
      {notice.dialog}
      {open && button && <NeedsInputPopover shell={shell} opener={button} />}
    </>
  );
}

function NeedsInputPopover({ shell, opener }: { shell: AppShell; opener: HTMLElement }) {
  const close = (refocus: boolean) => {
    shell.setNeedsInputOpen(false);
    if (refocus) opener.focus();
  };
  const { open, opening, dialog } = useOpenRow(shell, () => {
    const tab = shell.workspace.activeTab;
    if (tab) shell.revealTab(tab.id);
    close(false);
    shell.focusShownPane();
  });
  const snapshot = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const inventory = useSyncExternalStore(shell.inventory?.subscribe ?? noSubscribe, () =>
    shell.inventory?.getSnapshot(),
  );
  const links = useSyncExternalStore(shell.subscribe, () => shell.getState().hostLinks);
  const labels = labelsOf(hosts, projects, inventory);
  const rows = inputRows(snapshot?.rows ?? []);
  const lost = hosts.view.hosts.flatMap((host) => {
    const link = connectionOf(links.get(host.id));
    return link &&
      (link.kind === "unreachable" ||
        link.kind === "needsAttention" ||
        link.kind === "reconnecting")
      ? [{ id: host.id, name: host.label, description: connectionDetail(link) }]
      : [];
  });

  if (dialog) return dialog;
  return (
    <AttentionPanel opener={opener} close={close}>
      <h2 className="tm-flyout-head py-2 font-semibold">
        Needs input{" "}
        {snapshot?.loaded && snapshot.error === undefined && (
          <span className="text-muted">{rows.length}</span>
        )}
      </h2>
      <div className="tm-flyout-body">
        {rows.length === 0 && (
          <p className="px-2 py-2 text-muted">
            {snapshot?.error ??
              (snapshot && !snapshot.loaded
                ? "Loading agent sessions…"
                : reportedInputLabel(snapshot))}
          </p>
        )}
        <ul>
          {rows.map((row) => {
            const id = agentKeyId(row.key);
            const listed = labels.session(row);
            const plain = shell.plainAgentPane(row.key);
            const session = listed?.name ?? (plain && names.get(plain.tab.id)) ?? row.key.runtimeId;
            const host = labels.host(row.key.hostId);
            const project = labels.project(row, listed);
            const place = project ? `${project} on ${host}` : host;
            const asked = questionTime(row);
            const time = asked === null ? undefined : new Date(asked);
            return (
              <li key={id}>
                <button
                  type="button"
                  data-flyout-row
                  className="tm-flyout-row gap-2 py-1.5 text-left"
                  onClick={() => void open({ row, session, place })}
                >
                  <AgentMark aria-hidden className="size-4 shrink-0" />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate" title={row.question ?? undefined}>
                      {row.question ?? cliName(row.cli)} · {session}
                    </span>
                    <span className="block truncate text-xs text-muted">
                      {row.question && `${cliName(row.cli)} · `}
                      {statusLabel(row)}
                      {row.stale ? " (last known)" : ""} · {place}
                    </span>
                  </span>
                  {opening === id
                    ? "Attaching…"
                    : time && (
                        <time
                          className="text-xs text-muted"
                          dateTime={time.toISOString()}
                          title={time.toLocaleString()}
                        >
                          {time.toLocaleTimeString(undefined, {
                            hour: "2-digit",
                            minute: "2-digit",
                          })}
                        </time>
                      )}
                </button>
              </li>
            );
          })}
        </ul>
        {lost.length > 0 && (
          <section aria-label="Lost connections" className="mt-1 border-t border-line p-2">
            <h3 className="font-semibold">Lost connections</h3>
            <ul>
              {lost.map((host) => (
                <li key={host.id}>
                  {host.name} · {host.description}
                </li>
              ))}
            </ul>
          </section>
        )}
        {shell.files && <FailedTransfers client={shell.files} />}
      </div>
    </AttentionPanel>
  );
}

function AttentionPanel({
  opener,
  close,
  children,
}: {
  opener: HTMLElement;
  close: (refocus: boolean) => void;
  children: React.ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useFlyout(ref, opener, close, undefined, "above-end");
  return createPortal(
    <dialog
      ref={ref}
      open
      tabIndex={-1}
      aria-label="Needs input"
      className="tm-flyout"
      style={{ width: 360, visibility: "hidden" }}
    >
      {children}
    </dialog>,
    document.body,
  );
}

/** Read the local transfer queue only while the popover is shown. No acknowledgements are sent. */
function FailedTransfers({ client }: { client: FilesClient }) {
  const [failed, setFailed] = useState<TransferView[]>([]);
  const [error, setError] = useState<string>();
  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    const read = async () => {
      try {
        const rows = await client.transfers();
        if (active) {
          setFailed(rows.filter((row) => row.status.kind === "failed"));
          setError(undefined);
        }
      } catch (reason) {
        if (active) setError(messageOf(reason));
      } finally {
        if (active) timer = setTimeout(() => void read(), 1500);
      }
    };
    void read();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [client]);
  if (!failed.length && !error) return null;
  return (
    <section aria-label="Failed transfers" className="mt-1 border-t border-line p-2">
      <h3 className="font-semibold">Failed transfers</h3>
      {error && <p>Could not refresh transfers: {error}</p>}
      <ul>
        {failed.map((row) => (
          <li key={row.id}>
            {row.name} · {row.status.kind === "failed" && row.status.reason}
          </li>
        ))}
      </ul>
    </section>
  );
}
