// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Agents region of the sidebar (spec 9.2): the fixed groups of agent
// sessions, each row carrying its mark, its session, its project and host, the
// time it last changed, and a status icon whose name and tooltip say the word.
// A row opens its session (a real button; its menu button is a sibling), and a
// row menu offers Open, Mark read/unread, Session info and Cancel task. The
// list comes from the store; the names around a row come from the hosts, the
// projects.

import {
  memo,
  type ReactElement,
  useId,
  useMemo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import {
  AgentMark,
  AsksInput,
  Check,
  Close,
  Layers,
  Server,
  Info,
  Minus,
  More,
  Offline,
  TerminalMark,
  Warning,
} from "@/design/icons.tsx";
import { IconButton } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { stillAtPick } from "@/design/focus.ts";
import { AgentIcon } from "@/design/BrandMark.tsx";
import { type MenuItem, Menu, useMenu } from "@/design/Menu.tsx";
import { PhoneAgentRow } from "./PhoneAgentRow.tsx";
import { useFrame } from "@/app/Frame.tsx";
import { type AgentRowView, agentKeyId } from "@/ipc/agents.ts";
import type { Workbench } from "@/app/workbench.ts";
import type { HostsState } from "@/features/hosts/hosts-store.ts";
import { durationText } from "@/features/files/transfer-text.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import type { ProjectsSnapshot } from "@/features/hosts/projects-store.ts";

import {
  AGENT_GROUPS,
  attentionCountLabel,
  cliName,
  compareRunOrder,
  compareWorkers,
  displayStatus,
  groupByHost,
  inputKindText,
  type ListedAgent,
  statusLabel,
} from "./agents-list.ts";
import { AgentStatusIcon } from "./AgentStatusIcon.tsx";
import { type ObservedRun, type RunTarget, attentionCount } from "./live-runs.ts";
import { activateRun } from "./run-activation.ts";
import { ObservedAgentRow, observedRunName } from "./ObservedAgentRow.tsx";
import { RegionHead } from "@/features/sidebar/RegionHead.tsx";
import { cancelAgentAction, cancelReason } from "./cancel-action.tsx";
import { AGENTS_DEFAULT, type AgentsStore } from "./agents-store.ts";

export { AGENTS_DEFAULT };

/** Narrowest the Agents region shows, in percent of the sidebar height. */
export const AGENTS_MIN = 20;
/** Widest the Agents region shows, in percent of the sidebar height. */
export const AGENTS_MAX = 75;
/** How far one arrow key moves the divider, in percentage points. */
const AGENTS_STEP = 5;

/** `share` rounded into [`AGENTS_MIN`, `AGENTS_MAX`]; a non-number takes the default. O(1). */
export function clampShare(share: number): number {
  if (!Number.isFinite(share)) return AGENTS_DEFAULT;
  return Math.min(AGENTS_MAX, Math.max(AGENTS_MIN, Math.round(share)));
}

/**
 * The Agents share after one key on the divider, or `undefined` for a key it
 * does not take. Up grows the region, Down shrinks it, both by
 * {@link AGENTS_STEP} and clamped. O(1).
 */
export function keyShare(share: number, key: string): number | undefined {
  switch (key) {
    case "ArrowUp":
      return clampShare(share + AGENTS_STEP);
    case "ArrowDown":
      return clampShare(share - AGENTS_STEP);
    default:
      return undefined;
  }
}

/**
 * The Agents share after a pointer drag of the divider to `y` px from the top
 * of a region `height` px tall: the share below the divider. O(1).
 */
export function dragShare(y: number, height: number): number {
  if (height <= 0) return AGENTS_DEFAULT;
  return clampShare(((height - y) / height) * 100);
}

const noSubscribe = () => () => {};

/**
 * The number every surface shows: managed and observed agents that need
 * attention. O(n) for n agents.
 */
export function useAttentionCount(shell: Workbench): number {
  const rows = useSyncExternalStore(
    shell.agentSessions?.subscribe ?? noSubscribe,
    () => shell.agentSessions?.getSnapshot().rows,
  );
  const { runs } = useSyncExternalStore(
    shell.observedRuns.subscribe,
    shell.observedRuns.getSnapshot,
  );
  return attentionCount(rows ?? [], runs);
}

/** A short relative form of `changedMs` against `now`, or `""` without one. O(1). */
function relativeTime(changedMs: number | null, now: number): string {
  if (changedMs === null) return "";
  const seconds = Math.max(0, Math.round((now - changedMs) / 1000));
  if (seconds < 60) return "now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours}h`;
  return `${Math.round(hours / 24)}d`;
}

/** The Agents list and Needs input show the same name for a session. */
export function agentSessionName(
  row: AgentRowView,
  plainNames: ReadonlyMap<string, string>,
): string {
  if (row.call?.headless) return row.call.firstLine || cliName(row.cli);
  return plainNames.get(agentKeyId(row.key)) ?? cliName(row.cli);
}

function rowTime(row: ListedAgent, now: number): string {
  const call = row.call;
  if (!call?.headless) return relativeTime(row.confirmedMs, now);
  if (call.startedMs === null) return "";
  return durationText(((call.stoppedMs ?? now) - call.startedMs) / 1000);
}

interface Labels {
  readonly sharedProject: (name: string) => boolean;
  readonly host: (hostId: string | null) => string;
  readonly project: (row: AgentRowView) => string | undefined;
}

/** The names around a row, read from the shell's store snapshots. */
export function labelsOf(hosts: HostsState, projects: ProjectsSnapshot): Labels {
  const hostList = hosts.view.hosts;
  const shared = new Set<string>();
  const firstHost = new Map<string, string | null>();
  for (const project of projects.projects) {
    if (firstHost.has(project.name) && firstHost.get(project.name) !== project.host)
      shared.add(project.name);
    else firstHost.set(project.name, project.host);
  }
  return {
    sharedProject: (name) => shared.has(name),
    host: (hostId) =>
      hostId === null
        ? "This computer"
        : (hostList.find((host) => host.id === hostId)?.label ?? hostId),
    project: (row) =>
      projects.projects.find(
        (project) => project.id === row.projectId && project.host === row.key.hostId,
      )?.name,
  };
}

/**
 * Opens a row: shows the tab whose pane holds the agent, also when the agent
 * ended or its host is not connected, and focuses that pane. An agent with no
 * pane gets a tab on its running session. `dismiss` runs once the agent is
 * shown. A dialog or menu opened since the pick keeps the keyboard, and
 * `dismiss` does not run: `noneNewer` says whether there is none, and is passed
 * on for what takes the keyboard later. `accept` is asked first and may refuse.
 * An agent of a workspace held at launch offers Restore session instead.
 */
export function useOpenRow(shell: Workbench, dismiss: (noneNewer: () => boolean) => void) {
  return useCallback(
    (
      { key }: Pick<AgentRowView, "key">,
      accept?: () => boolean,
      noneNewer: () => boolean = stillAtPick(),
    ) => {
      if (accept && !accept()) return;
      const { agentActivity, savedWorkspaces } = shell;
      const worker = shell.agentSessions?.row(key);
      if (worker?.call) {
        if (noneNewer()) {
          savedWorkspaces.supersede();
          agentActivity.opens(key, () =>
            savedWorkspaces.showWorker(worker, shell.settings.workerTabs ? "tab" : "window"),
          );
          if (!shell.getState().workerWindow) dismiss(noneNewer);
        }
        agentActivity.lookedFor(key, true);
        return;
      }
      const saved = agentActivity.agentPane(key) ? "no" : savedWorkspaces.holdsAgent(key);
      if (saved !== "no") {
        const { restore, decline } = agentActivity.offerRestore(key);
        shell.toast(
          `This agent's terminal ${saved === "yes" ? "is" : "may be"} in the last workspace.`,
          {
            onDismiss: decline,
            action: { label: "Restore session", run: () => void restore(), forNotice: true },
          },
        );
        return;
      }
      const held = agentActivity.opens(key, () => {
        if (!savedWorkspaces.showAgent(key, noneNewer)) return false;
        if (noneNewer()) dismiss(noneNewer);
        return true;
      });
      if (held) {
        agentActivity.lookedFor(key, true);
        return;
      }
      void savedWorkspaces.reopenAgent(key, noneNewer).then((shown) => {
        agentActivity.lookedFor(key, shown);
        // `dismiss` must not close a surface other than the one that asked.
        if (shown && noneNewer()) shell.finishPick(() => dismiss(noneNewer));
      });
    },
    [dismiss, shell],
  );
}

/**
 * Focuses an observed run's pane when the user picks its row, and puts the
 * surface away as {@link useOpenRow} does, but only when the focus happened.
 */
export function useOpenRun(shell: Workbench, dismiss: () => void) {
  return useCallback(
    (target: RunTarget) => {
      if (activateRun(shell, target)) dismiss();
    },
    [dismiss, shell],
  );
}

/** One agent session: its mark, session, place, time and status. */
const AgentRow = memo(function AgentRow({
  row,
  depth,
  opener,
  rowId,
  labels,
  when,
  shell,
  store,
  open,
  menuId,
  phone,
}: {
  row: ListedAgent;
  depth: number;
  opener: ListedAgent | ObservedRun | undefined;
  rowId: string;
  labels: Labels;
  when: string;
  shell: Workbench;
  store: AgentsStore;
  open: (row: AgentRowView) => void;
  menuId?: string;
  phone: boolean;
}) {
  const menu = useMenu();
  const [phoneMenu, setPhoneMenu] = useState<symbol | null>(null);
  const activeMenu = menu.at ?? phoneMenu;
  const [muteResult, setMuteResult] = useState<{
    menu: NonNullable<typeof activeMenu>;
    value: boolean | "unavailable";
  }>();
  const muted = muteResult && muteResult.menu === activeMenu ? muteResult.value : "loading";
  const muteWrite = useRef<Promise<void> | undefined>(undefined);
  useEffect(() => {
    if (!activeMenu) return undefined;
    const currentMenu = activeMenu;
    let active = true;
    async function readMute() {
      try {
        await muteWrite.current;
        if (!active) return;
        const value = await store.muteNotices(row.key, null);
        if (active) setMuteResult({ menu: currentMenu, value });
      } catch (error) {
        if (active) {
          setMuteResult({ menu: currentMenu, value: "unavailable" });
          shell.toast(messageOf(error));
        }
      }
    }
    void readMute();
    return () => {
      active = false;
    };
  }, [activeMenu, row.key, shell, store]);
  const host = labels.host(row.key.hostId);
  const project = labels.project(row);
  const place = project === undefined ? host : `${project} on ${host}`;
  const cli = cliName(row.cli);
  const headless = row.call?.headless;
  const where = project && labels.sharedProject(project) ? place : (project ?? host);
  const subtitle = headless
    ? `Headless · ${cli}`
    : row.call?.branch
      ? `${where} · ${row.call.branch}`
      : where;
  const detail = `${cli} \u00b7 ${host}`;
  const kind = displayStatus(row).word === "Needs input" ? inputKindText(row.inputKind) : null;

  // The accessible name (9.2): the session, its CLI, its place and host, the
  // status word, and whether it is unseen and last known.
  const subscribeTabs = useCallback(
    (listener: () => void) => {
      const offWorkspace = shell.workspace.subscribe(listener);
      const offShell = shell.subscribe(listener);
      return () => {
        offWorkspace();
        offShell();
      };
    },
    [shell],
  );
  const tabId = useSyncExternalStore(
    subscribeTabs,
    () => shell.agentActivity.agentPane(row.key)?.tab.id,
  );
  const plainNames = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getAgentNames);
  const session = agentSessionName(row, plainNames);
  const nameParts = [session, `${cli}, ${place}`];
  if (headless) nameParts.push("Headless");
  nameParts.push(statusLabel(row));
  if (headless && when) nameParts.push(when);
  const subscribeOpener = useCallback(
    (listener: () => void) => {
      const offTabs = subscribeTabs(listener);
      const offNames = shell.tabNames.subscribe(listener);
      return () => {
        offTabs();
        offNames();
      };
    },
    [shell, subscribeTabs],
  );
  const openedBy = useSyncExternalStore(subscribeOpener, () => {
    if (!opener) return undefined;
    return "pane" in opener ? observedRunName(shell, opener) : agentSessionName(opener, plainNames);
  });
  if (openedBy) nameParts.push(`Opened by ${openedBy}`);
  if (row.unseen) nameParts.push("Not opened yet");
  if (row.stale) nameParts.push("Last known");
  const accessible = nameParts.join(". ");

  const finished = row.result !== null && row.result !== "cancelled";
  const unavailable = useSyncExternalStore(subscribeTabs, () => cancelReason(shell, row));
  const read: MenuItem = finished
    ? {
        label: row.unseen ? "Mark as read" : "Mark as unread",
        icon: row.unseen ? <Check /> : <Minus />,
        run: () =>
          row.unseen
            ? store.markRead(row.key, (message) => shell.toast(message))
            : store.markUnread(row.key),
      }
    : { label: "Mark as unread", icon: <Minus />, reason: "Only finished results can be unread" };
  const info: MenuItem =
    tabId !== undefined
      ? {
          label: "Session info",
          icon: <Info />,
          run: () => shell.tabs.showSessionInfo(tabId),
        }
      : { label: "Session info", icon: <Info />, reason: "Open the session first" };
  const cancel = cancelAgentAction(shell, row, "Cancel task", session, unavailable);
  const openItem: MenuItem = {
    label: headless ? "Open output" : "Open",
    icon: <TerminalMark />,
    run: () => open(row),
  };

  const notifications: MenuItem =
    typeof muted === "boolean"
      ? {
          label: muted ? "Unmute session notifications" : "Mute session notifications",
          icon: <Info />,
          run: () => {
            muteWrite.current = store.muteNotices(row.key, !muted).then(
              () => {},
              (error: unknown) => shell.toast(messageOf(error)),
            );
          },
        }
      : {
          label: "Session notifications",
          icon: <Info />,
          reason:
            muted === "loading"
              ? "Checking notification setting?"
              : "Notification setting unavailable",
        };
  const entries = [
    openItem,
    notifications,
    read,
    ...(headless ? [] : [info, "sep" as const, cancel]),
    ...(row.call
      ? [
          {
            label: "Close",
            icon: <Close />,
            run: () => shell.tabs.requestCloseWorker(row, session),
          },
        ]
      : []),
  ];

  const content = (
    <button
      type="button"
      data-flyout-row
      data-worker={depth || undefined}
      style={depth ? { paddingInlineStart: phone ? 10 + depth * 10 : 12 + depth * 14 } : undefined}
      data-tip-side={phone ? undefined : "right"}
      onClick={openItem.run}
      aria-label={accessible}
      data-tip={phone ? undefined : detail}
      aria-haspopup={phone ? undefined : menu.triggerProps["aria-haspopup"]}
      onContextMenu={
        phone
          ? undefined
          : (event) => {
              event.currentTarget.focus();
              menu.triggerProps.onContextMenu(event);
            }
      }
      onKeyDown={phone ? undefined : menu.triggerProps.onKeyDown}
      className={cx(
        "flex min-w-0 flex-1 gap-2 text-left outline-none focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus-border",
        "items-center",
        !phone && "rounded-(--tm-row-radius) px-2",
        headless && !phone && "bg-surface-2 hover:bg-hover",
        !phone &&
          (depth
            ? "min-h-[34px] gap-1.5 leading-[13px] pointer-coarse:min-h-(--tm-touch-target)"
            : "min-h-[42px] leading-[15px]"),
        phone && depth > 0 && "relative text-[length:var(--tm-fs-sm)]",
      )}
    >
      {Array.from({ length: depth }, (_, level) => (
        <span
          key={level}
          aria-hidden="true"
          className="pointer-events-none absolute inset-y-0 w-px bg-line-strong"
          style={{ insetInlineStart: phone ? 7 + level * 10 : 15 + level * 14 }}
        />
      ))}
      <span
        // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- an inline SVG icon has no <img> src; the span carries its accessible name
        role="img"
        aria-label={cli}
        data-tip={phone ? cli : detail}
        className={cx("inline-flex shrink-0 text-muted", !phone && "mt-0.5")}
      >
        <AgentIcon
          agent={cli}
          size={depth ? 13 : undefined}
          fallback={<AgentMark className="size-4" aria-hidden />}
        />
      </span>
      <span className={cx("flex min-w-0 flex-1 flex-col", !phone && "gap-px")}>
        <span className="flex items-center gap-1.5">
          <span
            className={cx(
              "truncate",
              row.unseen && !phone ? "font-semibold" : "font-medium",
              !phone && "text-foreground",
              !phone && (depth ? "text-[11.5px]" : "text-[13px]"),
            )}
          >
            {session}
          </span>
        </span>
        {phone ? (
          <span className="truncate text-muted">
            {headless ? subtitle : place}
            {when && `, ${when}`}
          </span>
        ) : (
          <span className={cx("truncate text-muted", depth ? "text-[10px]" : "text-[11px]")}>
            {subtitle}
          </span>
        )}
        {phone && kind !== null && <span className="text-status-attention">{kind}</span>}
      </span>
      {phone && row.stale && (
        <span className="shrink-0 text-[length:var(--tm-fs-sm)] text-muted">last known</span>
      )}
      <span className={cx("inline-flex shrink-0 flex-col items-end", depth ? "gap-0.5" : "gap-1")}>
        {!phone && (
          <span className="min-w-[30px] text-right font-mono text-[11px] leading-none text-faint pointer-fine:group-focus-within:invisible pointer-fine:group-hover:invisible">
            {when}
          </span>
        )}
        <span className="inline-flex items-center gap-1">
          {!phone && row.stale && (
            <>
              <Offline className="size-[11px]" aria-hidden />
              <span className="sr-only">last known</span>
            </>
          )}
          <AgentStatusIcon status={{ kind: "row", row }} />
        </span>
      </span>
    </button>
  );
  if (phone)
    return (
      <PhoneAgentRow
        session={session}
        items={entries}
        sheetOpen={phoneMenu !== null}
        onSheetChange={(shown) => setPhoneMenu(shown ? Symbol() : null)}
        read={read}
        readSwipeLabel={row.unseen ? "Read" : "Unread"}
        cancel={headless ? undefined : cancel}
      >
        {content}
      </PhoneAgentRow>
    );
  return (
    <li
      id={rowId}
      className={cx(
        "group relative mx-1 flex items-center rounded-(--tm-row-radius) hover:bg-hover",
        depth
          ? "pointer-coarse:pr-[calc(var(--tm-touch-target)+2px)]"
          : "pointer-coarse:pr-6 [content-visibility:auto] [contain-intrinsic-block-size:auto_42px]",
      )}
    >
      {content}
      <span
        data-row-actions
        className="absolute top-0 right-0.5 flex opacity-0 group-focus-within:opacity-100 group-hover:opacity-100 has-[[aria-expanded=true]]:opacity-100 pointer-coarse:opacity-100"
      >
        <IconButton
          size="sm"
          label={`Actions for ${session}`}
          icon={<More />}
          {...menu.buttonProps}
        />
      </span>
      {menu.at && (
        <Menu
          {...(menuId ? { id: menuId } : {})}
          x={menu.at.x}
          y={menu.at.y}
          label={`Actions for ${session}`}
          items={entries}
          opener={menu.at.opener}
          onClose={(refocus) => {
            menu.close(false);
            if (refocus) menu.at?.opener.focus();
          }}
        />
      )}
    </li>
  );
});

interface ListGroup {
  readonly id: string;
  readonly heading: string;
  readonly colourToken: string;
  readonly rows: readonly ListedAgent[];
}

/**
 * `groups` with each observed run added to the group `place` names. A group
 * only observed runs fall in is added: in the fixed order of
 * {@link AGENT_GROUPS} by status, after the hosts by host. The caller sorts
 * the members of each group together. O(g + r).
 */
function withObserved(
  groups: readonly ListGroup[],
  observed: readonly ObservedRun[],
  place: (run: ObservedRun) => Omit<ListGroup, "rows">,
): (ListGroup & { observed: ObservedRun[] })[] {
  const merged = groups.map((group) => ({ ...group, observed: [] as ObservedRun[] }));
  for (const run of observed) {
    const at = place(run);
    let group = merged.find((item) => item.id === at.id);
    if (!group) {
      group = { ...at, rows: [], observed: [] };
      const order = AGENT_GROUPS.findIndex((item) => item.id === at.id);
      const before =
        order < 0
          ? -1
          : merged.findIndex(
              (item) => AGENT_GROUPS.findIndex((fixed) => fixed.id === item.id) > order,
            );
      if (before < 0) merged.push(group);
      else merged.splice(before, 0, group);
    }
    group.observed.push(run);
  }
  return merged;
}

function memberOrder(member: ListedAgent | ObservedRun): {
  readonly unseen: boolean;
  readonly startOrder: string;
  readonly key: string;
} {
  return "pane" in member
    ? {
        unseen: member.row.unseen,
        startOrder: member.row.startOrder,
        key: member.row.observationId,
      }
    : { unseen: member.unseen, startOrder: member.startOrder, key: agentKeyId(member.key) };
}

interface AgentsListProps {
  byHost?: boolean;
  phone?: boolean;
  store: AgentsStore;
  shell: Workbench;
  open: (row: AgentRowView) => void;
  /** Focuses an observed run's pane; see {@link useOpenRun}. */
  openRun?: (target: RunTarget) => void;
  /** The flyout's menu id, so a row menu's portal does not read as outside it. */
  menuId?: string;
}

/**
 * The Agents list body: the load error, the empty line, or the non-empty
 * groups of rows. The sidebar region and the rail flyout render the same
 * rows through this. It reads the store, the names around a row and a live
 * clock, so the relative times advance once a minute.
 */
export function AgentsList({
  byHost = false,
  store,
  shell,
  open,
  openRun,
  menuId,
  phone = false,
}: AgentsListProps) {
  const listId = useId();
  const listRef = useRef<HTMLUListElement>(null);
  const previousGrouping = useRef(byHost);
  useLayoutEffect(() => {
    const body = listRef.current?.parentElement;
    if (body && !phone && previousGrouping.current !== byHost) body.scrollTop = 0;
    previousGrouping.current = byHost;
  }, [byHost, phone]);
  const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot);
  // Runs found in ordinary terminals, each once.
  const { runs: observed } = useSyncExternalStore(
    shell.observedRuns.subscribe,
    shell.observedRuns.getSnapshot,
  );
  // Re-read the names around a row whenever the hosts or projects change.
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const projects = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const labels = useMemo(() => labelsOf(hosts, projects), [hosts, projects]);
  // A live clock: the relative times advance once a minute, and never lag the last event.
  const [now, setNow] = useState(() => Date.now());
  const timing = snapshot.rows.some(
    ({ call }) => call?.headless && call.startedMs !== null && call.stoppedMs === null,
  );
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), timing ? 1000 : 60_000);
    return () => clearInterval(timer);
  }, [timing]);
  const at = Math.max(now, snapshot.at);

  // One line, as the reference: a small icon, the dim cause, a text Retry;
  // the whole message in the tooltip. Observed runs still show under it.
  const failed = snapshot.error !== undefined && (
    <div
      role="alert"
      className="flex min-w-0 items-center gap-2 px-3.5 py-1.5 text-[12px] text-muted"
      data-tip={`Could not load agent sessions: ${snapshot.error}`}
    >
      <Warning size={12} aria-hidden className="shrink-0 text-error" />
      <span className="min-w-0 truncate">{snapshot.error}</span>
      <button
        type="button"
        data-to-agents=""
        onClick={() => shell.agentActivity.retry()}
        className="h-5 shrink-0 rounded-sm px-1 text-[12px] font-medium text-accent hover:bg-hover hover:text-foreground"
      >
        Retry
      </button>
    </div>
  );
  if (failed && observed.length === 0) return failed;
  if (!snapshot.loaded && observed.length === 0) return null;
  if (snapshot.groups.length === 0 && observed.length === 0)
    return <p className="px-3.5 py-1.5 text-[12px] text-muted">No agent sessions</p>;
  // Sibling keys keep session controls mounted when a row changes group.
  // Phone groups keep their own surface and never switch to host ordering.
  const shellWorkers = new Map(observed.map(({ row }) => [row.sessionId, [] as ListedAgent[]]));
  const managed = failed ? [] : byHost ? groupByHost(snapshot.rows, labels.host) : snapshot.groups;
  const roots = managed.flatMap((group) => {
    const rows = group.rows.filter((row) => {
      const by = row.call?.openedBy;
      const children = typeof by === "string" ? shellWorkers.get(by) : undefined;
      if (!children) return true;
      children.push(row);
      return false;
    });
    return rows.length ? [{ ...group, rows }] : [];
  });
  const groups = withObserved(
    roots,
    observed,
    byHost
      ? (run) => {
          const tab = shell.workspace.tab(run.tabId);
          const host = tab ? shell.tabs.tabPlace(tab).host : null;
          return {
            id: host === null ? "local" : "host-" + encodeURIComponent(host),
            heading: labels.host(host),
            colourToken: "--tm-muted",
          };
        }
      : (run) => AGENT_GROUPS.find((group) => group.id === displayStatus(run.row).group)!,
  );
  const items = groups.flatMap((group) => {
    const heading = (
      <h3
        id={`agents-group-${group.id}`}
        aria-label={`${group.heading} (${group.rows.length + group.observed.length})`}
        className={cx(
          "flex items-center gap-2 font-semibold",
          phone
            ? "px-3.5 pt-2 pb-1 text-[length:var(--tm-fs-sm)]"
            : "mx-1 px-2 py-1 text-[12px] leading-4",
        )}
        style={{ color: `var(${group.colourToken})` }}
      >
        {phone ? group.heading : <span className="truncate">{group.heading}</span>}
        <span className="sr-only"> (</span>
        <span className="ml-auto font-normal text-faint">
          {group.rows.length + group.observed.length}
        </span>
        <span className="sr-only">)</span>
      </h3>
    );
    const ids: string[] = [];
    // Unseen first, then oldest start across both sources (spec 9.2).
    const members = [...group.rows, ...group.observed].toSorted((a, b) =>
      compareRunOrder(memberOrder(a), memberOrder(b), (row) => row.key),
    );
    const rows: ReactElement[] = [];
    function append(
      member: ListedAgent | ObservedRun,
      depth: number,
      opener?: ListedAgent | ObservedRun,
    ) {
      if ("pane" in member) {
        const rowId = listId + "-o-" + encodeURIComponent(member.row.observationId);
        ids.push(rowId);
        rows.push(
          <ObservedAgentRow
            key={"o:" + member.row.observationId}
            rowId={rowId}
            run={member}
            shell={shell}
            phone={phone}
            {...(openRun ? { openRun } : {})}
          />,
        );
        for (const child of shellWorkers.get(member.row.sessionId)!.toSorted(compareWorkers)) {
          append(child, 1, member);
        }
        return;
      }
      const key = agentKeyId(member.key);
      const rowId = listId + "-" + encodeURIComponent(key);
      ids.push(rowId);
      rows.push(
        <AgentRow
          key={key}
          depth={depth}
          opener={opener}
          rowId={rowId}
          row={member}
          labels={labels}
          when={rowTime(member, at)}
          shell={shell}
          store={store}
          open={open}
          phone={phone}
          {...(menuId ? { menuId } : {})}
        />,
      );
      for (const child of member.workers ?? []) append(child, depth + 1, member);
    }
    for (const member of members) append(member, 0);
    if (phone)
      return [
        <section key={group.id} aria-labelledby={`agents-group-${group.id}`}>
          {heading}
          <ul className="tm-phone-agent-group">{rows}</ul>
        </section>,
      ];
    rows.unshift(
      <li role="presentation" key={group.id}>
        <section aria-labelledby={`agents-group-${group.id}`}>
          {heading}
          {/* Expose the same grouping to assistive technology without remounting sessions. */}
          <ul aria-owns={ids.join(" ")} className="m-0 list-none p-0" />
        </section>
      </li>,
    );
    return rows;
  });
  return phone ? (
    <>
      {failed}
      {items}
    </>
  ) : (
    <>
      {failed}
      <ul ref={listRef} aria-label="Agent sessions" className="m-0 list-none p-0">
        {items}
      </ul>
    </>
  );
}

/**
 * The Agents region: a heading and the non-empty groups of sessions. Empty,
 * it says so on a muted line. It shows no search and no filter (9.2).
 */
export function AgentsRegion({ store, shell }: { store: AgentsStore; shell: Workbench }) {
  const chrome = useSyncExternalStore(store.subscribeChrome, store.getChrome);
  const { byHost } = chrome;
  const waiting = useAttentionCount(shell);
  // A positive count can be known before the managed list has loaded.
  const loaded = useSyncExternalStore(store.subscribe, () => store.getSnapshot().loaded);
  // The sheet's dismiss, so a successful open puts an open sheet away.
  const { dismiss } = useFrame();
  const putAway = () => dismiss();
  const open = useOpenRow(shell, putAway);
  const openRun = useOpenRun(shell, putAway);

  const heading = (
    <RegionHead
      label="Agents"
      count={loaded || waiting > 0 ? waiting : undefined}
      open={!chrome.collapsed}
      onToggle={() => store.setCollapsed(!chrome.collapsed)}
      badge={
        // The rows show waiting sessions. Keep the count visible when the list is collapsed.
        waiting > 0 && (
          <span
            // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- an inline SVG icon has no <img> src; the span carries its accessible name
            role="img"
            aria-label={attentionCountLabel(waiting)}
            data-tip={attentionCountLabel(waiting)}
            className={cx(
              "ml-auto inline-flex pl-2 text-status-attention [&_svg]:size-3.5",
              !chrome.collapsed &&
                "opacity-0 group-hover/region:opacity-100 group-focus-within/region:opacity-100 pointer-coarse:opacity-100",
            )}
          >
            <AsksInput aria-hidden />
          </span>
        )
      }
    >
      <AgentGrouping store={store} byHost={byHost} />
    </RegionHead>
  );

  if (chrome.collapsed) {
    return (
      <section
        aria-label="Agents"
        data-to-agents=""
        className="flex shrink-0 flex-col bg-surface-1 text-[13px]"
      >
        {heading}
      </section>
    );
  }

  return (
    <section
      aria-label="Agents"
      data-to-agents=""
      className="flex min-h-0 flex-1 flex-col bg-surface-1 text-[13px]"
    >
      {heading}
      <div className="min-h-0 flex-1 overflow-y-auto">
        <AgentsList byHost={byHost} store={store} shell={shell} open={open} openRun={openRun} />
      </div>
    </section>
  );
}

export function AgentGrouping({ store, byHost }: { store: AgentsStore; byHost: boolean }) {
  return (
    <IconButton
      size="sm"
      label={byHost ? "Group agents by status" : "Group agents by host"}
      icon={byHost ? <Server /> : <Layers />}
      onClick={() => store.toggleGrouping()}
    />
  );
}
