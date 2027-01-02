// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ReactNode } from "react";
import { useUiText } from "@/design/language.ts";
import { ArrowLeft, Plus } from "@/design/icons.tsx";
import {
  type AgentGroupRows,
  attentionCountLabel,
  displayStatus,
} from "@/features/agents/agents-list.ts";
import { attentionCount, type ObservedRun } from "@/features/agents/live-runs.ts";
import type { MainScreen, SubScreen } from "./phone-routes.ts";
import "./phone-header.css";

const parentOf = {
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
} as const satisfies Record<SubScreen, MainScreen>;

type ListHeaderProps =
  | {
      screen: "Agents";
      groups: readonly AgentGroupRows[] | undefined;
      /** The runs found in ordinary terminals, counted with the groups' rows. */
      observed?: readonly ObservedRun[];
    }
  | { screen: "Hosts"; hosts: number | undefined; connected: number | undefined; onAdd: () => void }
  | { screen: "More" };

type HeaderProps =
  | {
      screen: "Terminal";
      title: string;
      trailing?: ReactNode;
    }
  | ListHeaderProps
  | {
      screen: SubScreen;
      onBack: (parent: MainScreen) => void;
      backLabel?: string;
      title?: string;
      trailing?: ReactNode;
    };

const NO_RUNS: readonly ObservedRun[] = [];

function AgentSummary({
  groups,
  observed = NO_RUNS,
}: {
  groups: readonly AgentGroupRows[];
  observed: readonly ObservedRun[] | undefined;
}) {
  const rows = groups.flatMap((group) => group.rows);
  // The group headings count roots. The phone chips count every session.
  for (const row of rows) {
    if (row.workers) rows.push(...row.workers);
  }
  const attention = attentionCount(rows, observed);
  const running =
    rows.filter((row) => displayStatus(row).group === "working").length +
    observed.filter((run) => displayStatus(run.row).group === "working").length;
  return (
    <>
      {attention > 0 && (
        <span className="tm-phone-chip attention">{attentionCountLabel(attention)}</span>
      )}
      {running > 0 && <span className="tm-phone-chip running">{running} running</span>}
      <span className="tm-phone-chip">all hosts</span>
    </>
  );
}

/** Content of the phone frame's header landmark. */
export function PhoneHeader(props: HeaderProps) {
  const t = useUiText();
  if (props.screen === "Terminal") {
    return (
      <div className="tm-screen-head terminal">
        <div className="tm-screen-context">
          <h1>{props.title}</h1>
        </div>
        {props.trailing}
      </div>
    );
  }
  if ("onBack" in props) {
    const parent = parentOf[props.screen];
    const label = props.backLabel ?? parent;
    return (
      <div className="tm-screen-head compact">
        <button
          type="button"
          className="tm-screen-back"
          aria-label={`${t("Back to")} ${t(label)}`}
          onClick={() => props.onBack(parent)}
        >
          <ArrowLeft />
          {t(label)}
        </button>
        <h1 tabIndex={-1}>{props.title ?? t(props.screen)}</h1>
        <div className="tm-screen-trailing">{props.trailing}</div>
      </div>
    );
  }
  const summary =
    props.screen === "Agents" && props.groups ? (
      <AgentSummary groups={props.groups} observed={props.observed} />
    ) : props.screen === "Hosts" && props.hosts !== undefined ? (
      `${props.hosts} ${props.hosts === 1 ? "host" : "hosts"}${props.connected === undefined ? "" : `, ${props.connected} connected`}`
    ) : undefined;
  return (
    <div className="tm-screen-head large">
      <div className="tm-screen-titles">
        <h1>{t(props.screen)}</h1>
        {summary && <p>{summary}</p>}
      </div>
      {props.screen === "Hosts" && (
        <button
          type="button"
          className="tm-screen-action"
          aria-label={t("Add host")}
          onClick={props.onAdd}
        >
          <Plus size={18} />
        </button>
      )}
    </div>
  );
}
