// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, useRef, useState } from "react";
import { ArrowLeft, Plus } from "@/design/icons.tsx";
import type { AgentGroupRows } from "@/features/agents/agents-list.ts";
import "./phone-header.css";

export type MainScreen = "Terminal" | "Agents" | "Hosts" | "More";
export const parentOf = {
  "New tab": "Terminal",
  Tabs: "Terminal",
  Compose: "Terminal",
  "Needs input": "Agents",
  "Host settings": "Hosts",
  Files: "More",
  Changes: "More",
  Ports: "More",
  Transfers: "More",
  Preview: "More",
  "Host tools": "More",
  Settings: "More",
  "Session sharing": "More",
  Start: "More",
} as const satisfies Record<string, MainScreen>;
export type SubScreen = keyof typeof parentOf;

export type ListHeaderProps =
  | { screen: "Agents"; groups: readonly AgentGroupRows[] | undefined }
  | { screen: "Hosts"; hosts: number | undefined; connected: number | undefined; onAdd: () => void }
  | { screen: "More" };

type HeaderProps =
  | {
      screen: "Terminal";
      title: string;
      context?: ReactNode;
      trailing?: ReactNode;
      onTabs?: () => void;
    }
  | (ListHeaderProps & { collapsed: boolean })
  | {
      screen: SubScreen;
      onBack: (parent: MainScreen) => void;
      title?: string;
      trailing?: ReactNode;
    };

/** The list and its sticky header share one scroll position. Key by screen on navigation. */
export function PhoneListScreen({
  header,
  children,
}: {
  header: ListHeaderProps;
  children: ReactNode;
}) {
  const [reserve, setReserve] = useState<number | null>(null);
  const banner = useRef<HTMLElement>(null);
  return (
    <div
      className="tm-phone-list-screen"
      onScroll={(event) => {
        if (event.currentTarget.scrollTop <= 40) {
          if (reserve !== null) setReserve(null);
        } else if (reserve === null) {
          // Keep the list at its original offset. Shrinking its scroll range at the
          // threshold would send short lists back across it and reopen the header.
          const expanded = banner.current?.firstElementChild?.getBoundingClientRect().height ?? 52;
          setReserve(Math.max(0, expanded - 52));
        }
      }}
    >
      <header className="tm-phone-list-banner" ref={banner}>
        <PhoneHeader {...header} collapsed={reserve !== null} />
      </header>
      <main aria-label={header.screen} style={{ paddingTop: reserve ?? 0 }}>
        {children}
      </main>
    </div>
  );
}

function AgentSummary({ groups }: { groups: readonly AgentGroupRows[] }) {
  const attention = groups.find((group) => group.id === "attention")?.rows.length ?? 0;
  const running = groups.find((group) => group.id === "progress")?.rows.length ?? 0;
  return (
    <>
      {attention > 0 && <span className="tm-phone-chip attention">{attention} need attention</span>}
      {running > 0 && <span className="tm-phone-chip running">{running} running</span>}
      <span className="tm-phone-chip">all hosts</span>
    </>
  );
}

/** Content of the phone frame's header landmark. */
export function PhoneHeader(props: HeaderProps) {
  if (props.screen === "Terminal") {
    return (
      <div className="tm-screen-head terminal">
        <div className="tm-screen-context">
          {props.onTabs ? (
            <button
              type="button"
              aria-label={`Show tabs and panes for ${props.title}`}
              onClick={props.onTabs}
            >
              {props.title}
            </button>
          ) : (
            <h1>{props.title}</h1>
          )}
          {props.context}
        </div>
        {props.trailing}
      </div>
    );
  }
  if ("onBack" in props) {
    const parent = parentOf[props.screen];
    return (
      <div className="tm-screen-head compact">
        <button
          type="button"
          className="tm-screen-back"
          aria-label={`Back to ${parent}`}
          onClick={() => props.onBack(parent)}
        >
          <ArrowLeft />
          {parent}
        </button>
        <h1>{props.title ?? props.screen}</h1>
        <div className="tm-screen-trailing">{props.trailing}</div>
      </div>
    );
  }
  const summary =
    props.screen === "Agents" && props.groups ? (
      <AgentSummary groups={props.groups} />
    ) : props.screen === "Hosts" && props.hosts !== undefined ? (
      `${props.hosts} ${props.hosts === 1 ? "host" : "hosts"}${props.connected === undefined ? "" : `, ${props.connected} connected`}`
    ) : undefined;
  return (
    <div className="tm-screen-head large" data-collapsed={props.collapsed}>
      <div className="tm-screen-titles">
        <h1>{props.screen}</h1>
        {summary && <p aria-hidden={props.collapsed}>{summary}</p>}
      </div>
      {props.screen === "Hosts" && (
        <button
          type="button"
          className="tm-screen-action"
          aria-label="Add host"
          onClick={props.onAdd}
        >
          <Plus size={18} />
        </button>
      )}
    </div>
  );
}
