// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { CheckCircle, CloseCircle, Dot, StatusRing, Working } from "@/design/icons.tsx";
import { Spinner } from "@/design/Button.tsx";
import {
  type ListedAgent,
  type StatusRow,
  type StatusWord,
  displayStatus,
  statusName,
} from "./agents-list.ts";
import type { ObservedAgentView } from "@/ipc/observed-agents.ts";

// The x and the check are drawn thicker than the icon set's line, to read at 12 px.
const CUT = "[&_path+path]:[stroke-width:2.75]";

/** The status mark: its own shape per word, so none is told apart by colour alone. */
const STATUS_ICON: Record<StatusWord, React.JSX.Element> = {
  "Needs input": <Dot size={8} weight="fill" />,
  Failed: <CloseCircle size={12} weight="fill" className={CUT} />,
  Done: <CheckCircle size={12} weight="fill" className={CUT} />,
  Working: <Spinner className="size-3 [&_svg]:size-3" />,
  Idle: <StatusRing size={12} />,
  Unknown: <StatusRing size={12} dashed />,
};

export type AgentStatus =
  | { readonly kind: "row"; readonly row: ListedAgent }
  /** A run found in an ordinary terminal: shown, never controlled (ADR 0051). */
  | { readonly kind: "observed"; readonly row: ObservedAgentView }
  | { readonly kind: "placeholder"; readonly word: "Starting" | "Unknown" };

/** A pane that waits for its agent has no row yet. */
function placeholder(word: "Starting" | "Unknown"): StatusRow {
  const activity = word === "Starting" ? "starting" : "unknown";
  return { activity, result: null, unseen: false, stale: false, inputKind: null };
}

export function AgentStatusIcon({ status, id }: { status: AgentStatus; id?: string | undefined }) {
  const row: StatusRow = status.kind === "placeholder" ? placeholder(status.word) : status.row;
  const { group, word, tip } = displayStatus(row);
  const lastKnown = (text: string) =>
    row.stale && !text.toLowerCase().includes("last known") ? `${text} (last known)` : text;
  // A request that still waits wins over its cancel.
  const cancelling = row.cancelling === true && word === "Working";
  return (
    <span
      id={id}
      // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- the span names an inline SVG
      role="img"
      aria-label={lastKnown(statusName(row))}
      data-tip={lastKnown(tip)}
      style={{ color: `var(--tm-status-${group})` }}
      className="inline-flex shrink-0 items-center gap-1"
    >
      <span className="inline-flex size-3 items-center justify-center">
        {
          // Stale evidence may be of a run that ended: no spinner claims it works.
          word === "Working" && row.stale ? <Working size={12} /> : STATUS_ICON[word]
        }
      </span>
      <span
        aria-hidden="true"
        className={cancelling ? "text-muted" : "hidden text-muted any-pointer-coarse:inline"}
      >
        {cancelling ? tip : word}
      </span>
    </span>
  );
}
