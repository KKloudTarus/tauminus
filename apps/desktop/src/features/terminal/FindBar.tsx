// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type KeyboardEvent, useEffect, useRef, useSyncExternalStore } from "react";

import { ArrowDown, ArrowUp, Close, TerminalMark } from "@/design/icons.tsx";

import type { TerminalController } from "./controller.ts";
import { countLabel } from "./find.ts";
import "./find.css";

/** Buttons keep the focus in the field, so typing goes on after a click. */
function keep(event: { preventDefault(): void }): void {
  event.preventDefault();
}

/**
 * Find in a pane's terminal: a small bar at its top right while open. Enter
 * and F3 go to the next match, with Shift to the previous; Escape closes it
 * and gives the terminal the focus again. "In this command" searches only
 * the block of the command chosen or at the top of the view.
 */
export function FindBar({ controller }: { controller: TerminalController }) {
  const { find } = controller;
  const state = useSyncExternalStore(find.subscribe, find.getState);
  const input = useRef<HTMLInputElement>(null);
  const focused = useRef(0);

  // Each open, and each Find again while open, selects the term to type over.
  useEffect(() => {
    if (!state.open || focused.current === state.focusRequest) return;
    focused.current = state.focusRequest;
    input.current?.focus();
    input.current?.select();
  }, [state.open, state.focusRequest]);

  if (!state.open) return null;

  const keyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      controller.closeFind();
    } else if (event.key === "Enter" || event.key === "F3") {
      event.preventDefault();
      find.step(event.shiftKey ? -1 : 1);
    }
  };
  const said =
    state.error !== undefined
      ? "Not a valid regular expression"
      : state.term === ""
        ? ""
        : countLabel(state.index, state.count, state.capped);
  const none = state.count === 0;
  return (
    <search
      className="tm-find"
      aria-label="Find in terminal"
      // The press is the bar's, not a click on the pane that focuses the terminal.
      onPointerDown={(event) => event.stopPropagation()}
    >
      <input
        ref={input}
        className="tm-input tm-find-input"
        type="text"
        spellCheck={false}
        autoComplete="off"
        placeholder="Find"
        aria-label="Find"
        aria-invalid={state.error !== undefined}
        {...(state.error === undefined ? {} : { "data-tip": state.error })}
        value={state.term}
        onChange={(event) => find.setQuery({ term: event.target.value })}
        onKeyDown={keyDown}
      />
      <output className="tm-find-count" aria-live="polite" data-invalid={state.error !== undefined}>
        {said}
      </output>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm tm-find-toggle"
        aria-label="Match case"
        data-tip="Match case"
        aria-pressed={state.matchCase}
        onMouseDown={keep}
        onClick={() => find.setQuery({ matchCase: !state.matchCase })}
      >
        <span aria-hidden>Aa</span>
      </button>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm tm-find-toggle"
        aria-label="Regular expression"
        data-tip="Regular expression"
        aria-pressed={state.regex}
        onMouseDown={keep}
        onClick={() => find.setQuery({ regex: !state.regex })}
      >
        <span aria-hidden>.*</span>
      </button>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm"
        aria-label="In this command"
        data-tip={state.canScope ? "In this command" : "No finished command here"}
        aria-pressed={state.scoped}
        aria-disabled={!state.canScope}
        onMouseDown={keep}
        onClick={() => {
          if (state.canScope) find.setScoped(!state.scoped);
        }}
      >
        <TerminalMark aria-hidden />
      </button>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm"
        aria-label="Previous match"
        data-tip="Previous match (Shift+Enter)"
        aria-disabled={none}
        onMouseDown={keep}
        onClick={() => find.step(-1)}
      >
        <ArrowUp aria-hidden />
      </button>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm"
        aria-label="Next match"
        data-tip="Next match (Enter)"
        aria-disabled={none}
        onMouseDown={keep}
        onClick={() => find.step(1)}
      >
        <ArrowDown aria-hidden />
      </button>
      <button
        type="button"
        className="tm-icon-btn tm-icon-btn-sm"
        aria-label="Close find"
        data-tip="Close (Escape)"
        onMouseDown={keep}
        onClick={() => controller.closeFind()}
      >
        <Close aria-hidden />
      </button>
    </search>
  );
}
