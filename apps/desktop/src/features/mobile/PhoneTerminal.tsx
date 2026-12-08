// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { GitClient, GitRefreshTriggerSpec } from "@/ipc/git.ts";
import { onGitRefresh } from "@/ipc/git-refresh.ts";
import { sessionHost, type AppShell } from "@/app/shell.ts";
import { IconButton } from "@/design/Button.tsx";
import { Search } from "@/design/icons.tsx";
import { Sheet } from "@/design/Sheet.tsx";
import {
  AgentMark,
  Check,
  ChevronDown,
  File,
  Plus,
  TerminalMark,
  WebPage,
} from "@/design/icons.tsx";
import { connectionName, connectionOf } from "@/features/hosts/host-status.ts";
import { Launcher } from "@/features/workspace/Launcher.tsx";
import { paneIds } from "@/features/workspace/layout.ts";
import { type Tab } from "@/features/workspace/workspace.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { PhoneHeader } from "./PhoneHeader.tsx";
import "./phone-terminal.css";

const noSubscribe = () => () => {};
const icons = { terminal: TerminalMark, agent: AgentMark, preview: WebPage, diff: File };

function PaneName({
  terminal,
  number,
}: {
  terminal: TerminalController | undefined;
  number: number;
}) {
  const title = useSyncExternalStore(
    terminal?.subscribe ?? noSubscribe,
    () => terminal?.title || terminal?.defaultTitle,
  );
  return (
    <>
      Pane {number}
      {title ? " · " + title : ""}
    </>
  );
}

export function PhoneTerminal({
  shell,
  git,
  onSearch,
  children,
}: {
  shell: AppShell;
  git?: GitClient | undefined;
  onSearch: () => void;
  children: ReactNode;
}) {
  const { workspace } = shell;
  const { tabs, activeTabId } = useSyncExternalStore(workspace.subscribe, workspace.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const { hostLinks, pickedProject, pickedHost, tabLauncher } = useSyncExternalStore(
    shell.subscribe,
    shell.getState,
  );
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const active = tabs.find((tab) => tab.id === activeTabId);
  const group = active && workspace.groupKey(active);
  const visibleTabs = active ? tabs.filter((tab) => workspace.groupKey(tab) === group) : [];
  const place = active && shell.tabPlace(active);
  const project = projects.projects.find(
    (item) => item.id === (place ? place.project : pickedProject),
  );
  const terminal = active && workspace.terminal(active.focused);
  const target = sessionHost(terminal?.spec);
  const tabHost = place ? place.host : project ? project.host : (pickedHost?.id ?? null);
  const host =
    hosts.view.hosts.find((item) => item.id === tabHost)?.label ??
    place?.hostLabel ??
    pickedHost?.label ??
    (tabHost === null ? "This computer" : "Saved host");
  const inputHost =
    target && (hosts.view.hosts.find((item) => item.id === target.id)?.label ?? target.label);
  const status = useSyncExternalStore(terminal?.subscribe ?? noSubscribe, () =>
    terminal?.getStatus(),
  );
  const paneLink = useSyncExternalStore(
    terminal?.subscribe ?? noSubscribe,
    () => terminal?.hostLink,
  );
  // A tab retains its placement while its focused pane can belong to a different host.
  const inputLink = target && connectionOf(hostLinks.get(target.id) ?? paneLink);
  const tabLink =
    tabHost === null
      ? undefined
      : (connectionOf(hostLinks.get(tabHost)) ?? (target?.id === tabHost ? inputLink : undefined));
  const state = tabLink
    ? connectionName(tabLink)
    : tabHost === null || (target?.id === tabHost && status?.kind === "running")
      ? "Connected"
      : "Connection unknown";
  const locked =
    !!target && (inputLink ? inputLink.kind !== "connected" : status?.kind !== "running");
  const [sheet, setSheet] = useState(false);
  const drag = useRef<{ id: number; x: number; y: number } | undefined>(undefined);
  const swiped = useRef(false);
  const launcher = tabLauncher;
  const [repository, setRepository] = useState<{
    project: typeof project;
    branch: string | null;
  }>();
  const canReadBranch =
    !!project?.path &&
    (project.host === null || (project.host === tabHost && state === "Connected"));
  useEffect(() => {
    if (!git || !project || !canReadBranch) return undefined;
    let revision = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = (trigger: GitRefreshTriggerSpec, ticket: number) => {
      // Saved-host reads use an existing lease. An offline cache cannot confirm the branch.
      void git.status(project.id, trigger, false).then(
        (result) => {
          if (ticket === revision)
            setRepository({ project, branch: result.stale ? null : result.branch.name });
        },
        () => {
          if (ticket === revision) setRepository({ project, branch: null });
        },
      );
    };
    read("openChanges", ++revision);
    const unsubscribe = onGitRefresh((id, trigger) => {
      if (id !== project.id) return;
      const ticket = ++revision;
      clearTimeout(timer);
      timer = setTimeout(() => read(trigger, ticket), 100);
    });
    return () => {
      ++revision;
      clearTimeout(timer);
      unsubscribe();
    };
  }, [canReadBranch, git, project]);
  const branch = canReadBranch && repository?.project === project ? repository?.branch : undefined;
  const title = active ? names.get(active.id) || "Terminal" : "Terminal";
  const Icon = icons[active?.kind ?? "terminal"];
  const choose = (tab: Tab, pane?: string) => {
    workspace.activateTab(tab.id);
    if (pane) workspace.focusPane(pane);
    setSheet(false);
    requestAnimationFrame(() => shell.focusActivePane());
  };
  const openLauncher = (opener: HTMLElement) => shell.openTabLauncher(opener);
  const back = () => {
    shell.closeTabLauncher(false);
    requestAnimationFrame(() => document.getElementById("phone-terminal-new-tab")?.focus());
  };
  return (
    <>
      <header className="tm-phone-screen-banner">
        {launcher ? (
          <PhoneHeader screen="New tab" onBack={back} />
        ) : (
          <div
            className="tm-phone-terminal-head"
            onPointerDown={(event) => {
              if (!event.isPrimary || event.button !== 0) return;
              swiped.current = false;
              drag.current = { id: event.pointerId, x: event.clientX, y: event.clientY };
              if (event.target instanceof Element) event.target.setPointerCapture(event.pointerId);
            }}
            onPointerCancel={() => {
              drag.current = undefined;
            }}
            onPointerUp={(event) => {
              const start = drag.current;
              if (start?.id !== event.pointerId) return;
              drag.current = undefined;
              const dx = event.clientX - start.x;
              if (Math.abs(dx) < 50 || Math.abs(dx) <= Math.abs(event.clientY - start.y)) return;
              swiped.current = true;
              const index = visibleTabs.findIndex((tab) => tab.id === activeTabId);
              const next = visibleTabs[index + (dx < 0 ? 1 : -1)];
              if (next) choose(next);
            }}
            onClickCapture={(event) => {
              if (swiped.current && event.detail !== 0) {
                swiped.current = false;
                event.preventDefault();
                event.stopPropagation();
              }
            }}
          >
            <h1 className="tm-phone-tab-heading" aria-label={title}>
              <button
                className="tm-phone-tab-context"
                type="button"
                disabled={!active}
                onClick={() => setSheet(true)}
                aria-haspopup="dialog"
                aria-expanded={sheet}
              >
                <span className="tm-phone-tab-icon">
                  <Icon size={18} />
                </span>
                <span className="tm-phone-tab-text">
                  <strong>
                    {title} <ChevronDown size={14} />
                  </strong>
                  <small>
                    <span
                      aria-hidden="true"
                      className="tm-phone-link"
                      data-connected={state === "Connected"}
                    />
                    <span className="sr-only">{state}. </span>
                    <span className="tm-phone-tab-place">
                      {project ? project.name + " on " : ""}
                      {host}
                    </span>
                    {branch && <span className="tm-phone-tab-branch">{branch}</span>}
                  </small>
                </span>
              </button>
            </h1>
            <IconButton label="Search commands" icon={<Search />} onClick={onSearch} />
            <button
              className="tm-phone-tab-count"
              type="button"
              aria-label={`Show ${visibleTabs.length} ${visibleTabs.length === 1 ? "tab" : "tabs"}`}
              aria-haspopup="dialog"
              disabled={!active}
              onClick={() => setSheet(true)}
            >
              <span>{visibleTabs.length}</span>
            </button>
            <button
              className="tm-phone-new-tab"
              type="button"
              aria-label="New tab"
              id="phone-terminal-new-tab"
              onClick={(event) => openLauncher(event.currentTarget)}
            >
              <Plus size={20} />
            </button>
          </div>
        )}
      </header>
      <main
        aria-label={launcher ? "New tab" : "Terminal"}
        className="tm-phone-main tm-phone-terminal"
      >
        {launcher ? (
          <Launcher shell={shell} launcher={launcher} screen />
        ) : active ? (
          <>
            <div className="tm-phone-pane-slot">{children}</div>
            {locked && (
              <input
                aria-label="Terminal input locked"
                className="tm-phone-input-locked"
                disabled
                placeholder={`Input locked: ${inputHost} is not connected`}
              />
            )}
          </>
        ) : (
          <section className="tm-phone-empty-project" aria-label="No open tabs">
            <strong>No open tabs</strong>
            <span>
              {project?.path ? project.path + " on " : ""}
              {host}
            </span>
            <button
              className="btn btn-primary"
              type="button"
              onClick={(event) => openLauncher(event.currentTarget)}
            >
              New tab
            </button>
          </section>
        )}
      </main>
      {sheet && active && !launcher && (
        <Sheet
          side="bottom"
          label={`Tabs in ${project?.name ?? host}`}
          onClose={() => setSheet(false)}
          className="tm-phone-tabs-sheet"
        >
          <h2>Tabs in {project?.name ?? host}</h2>
          <ul>
            {visibleTabs.map((tab) => {
              const Mark = icons[tab.kind];
              const picked = tab.id === active.id;
              return (
                <li key={tab.id}>
                  <button
                    type="button"
                    aria-current={picked ? "page" : undefined}
                    onClick={() => choose(tab)}
                  >
                    <Mark size={17} />
                    <span>{names.get(tab.id) || "Terminal"}</span>
                    {picked && <Check size={16} />}
                  </button>
                  {tab.root.kind === "split" && (
                    <ul>
                      {paneIds(tab.root).map((pane, index) => (
                        <li key={pane}>
                          <button
                            type="button"
                            aria-current={picked && tab.focused === pane ? "true" : undefined}
                            onClick={() => choose(tab, pane)}
                          >
                            <TerminalMark size={15} />
                            <span>
                              <PaneName terminal={workspace.terminal(pane)} number={index + 1} />
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </li>
              );
            })}
          </ul>
        </Sheet>
      )}
    </>
  );
}
