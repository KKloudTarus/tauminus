// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { createPortal, flushSync } from "react-dom";

import type { Workbench } from "@/app/workbench.ts";
import { AgentMark, AsksInput } from "@/design/icons.tsx";
import { AgentIcon } from "@/design/BrandMark.tsx";
import { handKeyboard } from "@/design/focus.ts";
import { connectionDetail, connectionOf, isLostConnection } from "@/features/hosts/host-status.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { useFlyout } from "@/features/sidebar/Flyout.tsx";
import { visibleText } from "@/features/terminal/visible-text.ts";
import { agentKeyId, type FilesClient, type TransferView } from "@/ipc/index.ts";

import type { Tab } from "@/features/workspace/workspace.ts";
import { useTabActivity, TAB_ACTIVITY_LABEL } from "@/features/workspace/tab-activity.ts";
import { reportedAttentionLabel } from "./agents-store.ts";
import { AgentStatusIcon } from "./AgentStatusIcon.tsx";
import {
  agentSessionName,
  labelsOf,
  useAttentionCount,
  useOpenRow,
  useOpenRun,
} from "./AgentsRegion.tsx";
import {
  attentionRows,
  cliName,
  displayStatus,
  questionTime,
  statusLabel,
  type ListedAgent,
} from "./agents-list.ts";
import { needsUser, refOf } from "./live-runs.ts";
import { observedRunName } from "./ObservedAgentRow.tsx";

const noSubscribe = () => () => {};

export function NeedsInputButton({
  shell,
  phone = false,
  onShowWorkspace,
}: {
  shell: Workbench;
  phone?: boolean;
  /** Puts away the navigation over the terminals. */
  onShowWorkspace: (mayFocus: () => boolean) => void;
}) {
  const [button, setButton] = useState<HTMLButtonElement | null>(null);
  const target = useSyncExternalStore(shell.subscribe, () => shell.getState().notificationTarget);
  const loaded = useSyncExternalStore(
    shell.agentSessions?.subscribe ?? noSubscribe,
    () => shell.agentSessions?.getSnapshot().loaded,
  );
  const failed = useSyncExternalStore(
    shell.agentSessions?.subscribe ?? noSubscribe,
    () => shell.agentSessions?.getSnapshot().error !== undefined,
  );
  const openNotice = useOpenRow(shell, (noneNewer) => {
    const tab = shell.workspace.activeTab;
    onShowWorkspace(noneNewer);
    if (tab) shell.tabs.revealTab(tab.id);
  });
  const listed = useSyncExternalStore(
    shell.agentSessions?.subscribe ?? noSubscribe,
    () =>
      target !== undefined &&
      shell.agentSessions
        ?.backendRows()
        .some((item) => agentKeyId(item.key) === agentKeyId(target)) === true,
  );
  const hasPane = useSyncExternalStore(
    target ? shell.agentActivity.subscribePanes : noSubscribe,
    () => target !== undefined && shell.agentActivity.agentPane(target) !== undefined,
  );
  useEffect(() => {
    if (!target || !loaded) return;
    const { agentActivity } = shell;
    // The pane of an agent that has ended keeps its last screen.
    const known = listed || hasPane;
    // A list that failed says nothing about other agents: the notice waits for Retry.
    if (!known && failed) return;
    if (known) {
      if (!hasPane && agentActivity.waitsForPane) return;
      openNotice(
        { key: target },
        () => agentActivity.takeNotificationTarget(target),
        agentActivity.noneSinceNotice,
      );
    } else if (agentActivity.takeNotificationTarget(target, true)) {
      shell.savedWorkspaces.supersede();
      shell.toast("This agent session has ended");
    }
  }, [failed, hasPane, listed, loaded, openNotice, shell, target]);
  const open = useSyncExternalStore(shell.subscribe, () => shell.getState().needsInputOpen);
  const snapshot = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  const count = useAttentionCount(shell);
  const { runs } = useSyncExternalStore(
    shell.observedRuns.subscribe,
    shell.observedRuns.getSnapshot,
  );
  return (
    <>
      {(!phone || !snapshot?.loaded || snapshot.error || open) && (
        <button
          type="button"
          ref={setButton}
          aria-haspopup="dialog"
          aria-expanded={open}
          className="inline-flex items-center gap-1 whitespace-nowrap hover:text-foreground"
          onClick={() => shell.agentActivity.setNeedsInputOpen(!open)}
        >
          <AsksInput
            aria-hidden
            className={count > 0 ? "size-3 text-status-attention" : "size-3"}
          />
          {reportedAttentionLabel(snapshot, runs)}
        </button>
      )}
      {open && button && <NeedsInputPopover shell={shell} opener={button} />}
    </>
  );
}

function NeedsInputPopover({ shell, opener }: { shell: Workbench; opener: HTMLElement }) {
  const close = (refocus: boolean) => {
    shell.agentActivity.setNeedsInputOpen(false);
    if (refocus) opener.focus();
  };
  const showHosts = () => {
    // Mount the docked tree or its narrow sheet before the reveal scrolls to the row.
    flushSync(() => {
      close(false);
      shell.savedWorkspaces.closeStart(false);
      shell.windowLayout.showTree();
    });
  };
  const opened = () => {
    const tab = shell.workspace.activeTab;
    showHosts();
    if (tab) shell.tabs.revealTab(tab.id);
    if (!shell.getState().navSheet) shell.focusShownPane();
  };
  const open = useOpenRow(shell, opened);
  const openRun = useOpenRun(shell, opened);
  const { runs } = useSyncExternalStore(
    shell.observedRuns.subscribe,
    shell.observedRuns.getSnapshot,
  );
  const found = runs.filter((run) => needsUser(run.row));
  const snapshot = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const plainNames = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getAgentNames);
  const links = useSyncExternalStore(shell.subscribe, () => shell.getState().hostLinks);
  const labels = labelsOf(hosts, projects);
  const rows = attentionRows(snapshot?.rows ?? []);
  const { tabs, activeTabId } = useSyncExternalStore(
    shell.workspace.subscribe,
    shell.workspace.getSnapshot,
  );
  const running = (snapshot?.rows ?? []).filter((row) => displayStatus(row).group === "working");
  const runningFound = runs.filter((run) => displayStatus(run.row).group === "working");
  const describe = (row: ListedAgent) => {
    const session = agentSessionName(row, plainNames);
    const host = labels.host(row.key.hostId);
    const project = labels.project(row);
    return { session, place: project ? `${project} on ${host}` : host };
  };
  const lost = hosts.view.hosts.flatMap((host) => {
    const link = connectionOf(links.get(host.id));
    return link && isLostConnection(link)
      ? [{ id: host.id, name: host.label, description: connectionDetail(link) }]
      : [];
  });

  return (
    <AttentionPanel opener={opener} close={close}>
      <h2 className="tm-flyout-head py-2 font-semibold">
        {snapshot?.loaded && snapshot.error === undefined
          ? reportedAttentionLabel(snapshot, runs)
          : "Needs input"}
      </h2>
      <div className="tm-flyout-body">
        {rows.length + found.length === 0 && (!snapshot?.loaded || snapshot.error) && (
          <p className="px-2 py-2 text-muted">
            {snapshot?.error ? visibleText(snapshot.error) : "Loading agent sessions…"}
          </p>
        )}
        <ul>
          {rows.map((row) => {
            const id = agentKeyId(row.key);
            const { session, place } = describe(row);
            const question = row.question === null ? undefined : visibleText(row.question);
            const asked = questionTime(row);
            const time = asked === null ? undefined : new Date(asked);
            return (
              <li key={id}>
                <button
                  type="button"
                  data-flyout-row
                  className="tm-flyout-row gap-2 py-1.5 text-left"
                  onClick={() => open(row)}
                >
                  <AgentIcon
                    agent={cliName(row.cli)}
                    className="shrink-0"
                    fallback={<AgentMark aria-hidden className="size-4 shrink-0" />}
                  />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate" title={question}>
                      {question ?? cliName(row.cli)} · {visibleText(session)}
                    </span>
                    <span className="block truncate text-xs text-muted">
                      {row.question && `${cliName(row.cli)} · `}
                      {statusLabel(row)}
                      {row.stale ? " (last known)" : ""} · {visibleText(place)}
                    </span>
                  </span>
                  {time && (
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
                  <AgentStatusIcon status={{ kind: "row", row }} />
                </button>
              </li>
            );
          })}
          {found.map((run) => (
            <li key={run.row.observationId}>
              <button
                type="button"
                data-flyout-row
                className="tm-flyout-row gap-2 py-1.5 text-left"
                onClick={() => openRun({ kind: "observed", ref: refOf(run.row) })}
              >
                <AgentIcon
                  agent={cliName(run.row.cliId)}
                  className="shrink-0"
                  fallback={<AgentMark aria-hidden className="size-4 shrink-0" />}
                />
                <span className="min-w-0 flex-1">
                  <span className="block truncate">
                    {cliName(run.row.cliId)} · {visibleText(observedRunName(shell, run))}
                  </span>
                  <span className="block truncate text-xs text-muted">
                    {statusLabel(run.row)} · found in terminal
                  </span>
                </span>
                <AgentStatusIcon status={{ kind: "observed", row: run.row }} />
              </button>
            </li>
          ))}
        </ul>
        {running.length + runningFound.length > 0 && (
          <section aria-label="Running sessions" className="mt-1 border-t border-line p-2">
            <h3 className="font-semibold">Running sessions</h3>
            <ul>
              {running.map((row) => {
                const target = describe(row);
                return (
                  <li key={agentKeyId(row.key)}>
                    <button
                      type="button"
                      data-flyout-row
                      className="tm-flyout-row gap-2 text-left"
                      onClick={() => open(row)}
                    >
                      <span className="min-w-0 flex-1 truncate">
                        {cliName(row.cli)} · {visibleText(target.session)} · {statusLabel(row)}
                        {row.stale && " (last known)"} · {visibleText(target.place)}
                      </span>
                      <AgentStatusIcon status={{ kind: "row", row }} />
                    </button>
                  </li>
                );
              })}
              {runningFound.map((run) => (
                <li key={run.row.observationId}>
                  <button
                    type="button"
                    data-flyout-row
                    className="tm-flyout-row gap-2 text-left"
                    onClick={() => openRun({ kind: "observed", ref: refOf(run.row) })}
                  >
                    <span className="min-w-0 flex-1 truncate">
                      {cliName(run.row.cliId)} · {visibleText(observedRunName(shell, run))} ·{" "}
                      {statusLabel(run.row)}
                      {run.row.stale && " (last known)"} · found in terminal
                    </span>
                    <AgentStatusIcon status={{ kind: "observed", row: run.row }} />
                  </button>
                </li>
              ))}
            </ul>
          </section>
        )}
        <section
          aria-label="Tab activity"
          className="mt-1 border-t border-line p-2 [&:not(:has(li))]:hidden"
        >
          <h3 className="font-semibold">Tab activity</h3>
          <ul>
            {tabs
              .filter((tab) => tab.id !== activeTabId)
              .map((tab) => (
                <MarkedTab
                  key={tab.id}
                  tab={tab}
                  shell={shell}
                  title={names.get(tab.id) || "Terminal"}
                  onShowHosts={showHosts}
                />
              ))}
          </ul>
        </section>
        {lost.length > 0 && (
          <section aria-label="Lost connections" className="mt-1 border-t border-line p-2">
            <h3 className="font-semibold">Lost connections</h3>
            <ul>
              {lost.map((host) => (
                <li key={host.id}>
                  <button
                    data-flyout-row
                    className="tm-flyout-row text-left"
                    type="button"
                    onClick={() => {
                      showHosts();
                      shell.tree.revealHost(host.id);
                    }}
                  >
                    {visibleText(host.name)} · {visibleText(host.description)}
                  </button>
                </li>
              ))}
            </ul>
          </section>
        )}
        {shell.files && (
          <FailedTransfers
            client={shell.files}
            onOpen={() => {
              close(false);
              shell.hostActions.openTransferQueue();
            }}
          />
        )}
      </div>
    </AttentionPanel>
  );
}

function MarkedTab({
  tab,
  shell,
  title,
  onShowHosts,
}: {
  tab: Tab;
  shell: Workbench;
  title: string;
  onShowHosts: () => void;
}) {
  const activity = useTabActivity(shell, tab);
  if (activity === "idle") return null;
  return (
    <li>
      <button
        type="button"
        data-flyout-row
        className="tm-flyout-row text-left"
        onClick={() => {
          onShowHosts();
          shell.tabs.showTabFromPalette(tab.id);
        }}
      >
        {visibleText(title)} · {TAB_ACTIVITY_LABEL[activity]} ·{" "}
        {visibleText(shell.tabs.placeLabel(tab))}
      </button>
    </li>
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
  // A live row can leave while focused without dispatching a focus event.
  // Restore focus only when the browser left it on the body after that removal.
  const focused = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    const root = ref.current;
    if (!root) return undefined;
    const remember = (event: FocusEvent) => {
      if (event.target instanceof HTMLElement) focused.current = event.target;
    };
    root.addEventListener("focusin", remember);
    const observer = new MutationObserver(() => {
      if (
        focused.current &&
        !focused.current.isConnected &&
        document.activeElement === document.body
      ) {
        const row = root.querySelector<HTMLElement>("[data-flyout-row]") ?? root;
        handKeyboard(() => row.focus(), focused.current);
      }
    });
    observer.observe(root, { childList: true, subtree: true });
    return () => {
      observer.disconnect();
      root.removeEventListener("focusin", remember);
    };
  }, []);
  useFlyout(ref, opener, close, undefined, "above-end");
  return createPortal(
    <dialog
      ref={ref}
      open
      tabIndex={-1}
      aria-label="Needs input"
      className="tm-flyout tm-status-flyout"
      style={{ width: 360, visibility: "hidden" }}
    >
      {children}
    </dialog>,
    document.body,
  );
}

/** Read the local transfer queue only while the popover is shown. No acknowledgements are sent. */
function FailedTransfers({ client, onOpen }: { client: FilesClient; onOpen: () => void }) {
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
      {error && <p>Could not refresh transfers: {visibleText(error)}</p>}
      <ul>
        {failed.map((row) => (
          <li key={row.id}>
            <button
              type="button"
              data-flyout-row
              className="tm-flyout-row text-left"
              onClick={onOpen}
            >
              {visibleText(row.name)} ·{" "}
              {row.status.kind === "failed" && visibleText(row.status.reason)}
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}
