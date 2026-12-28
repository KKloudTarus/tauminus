// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the person does while a clicked notification waits for its session: a
// newer choice drops the click, and an open menu keeps the keyboard.

import type { Workbench } from "@/app/workbench.ts";
import { LAYER_ATTR, PRESS_FOCUS_ATTR } from "@/design/focus.ts";

const MENU = `[${LAYER_ATTR}]:is([role="menu"],[role="listbox"])`;
const EDITABLE = 'input,textarea,select,[contenteditable]:not([contenteditable="false"])';
/** What a press chooses: a tab, the terminal it puts the keyboard in, or a key of the phone's. */
const CHOICE = `[role="tab"],[${PRESS_FOCUS_ATTR}],.tm-phone-keys`;
const MODIFIERS = new Set(["Alt", "AltGraph", "CapsLock", "Control", "Meta", "Shift"]);

/** Whether a menu or a list of choices is open and has the keyboard. */
export function menuOpen(): boolean {
  return document.querySelector(MENU) !== null;
}

/** Tells `listener` when {@link menuOpen} may have changed. */
export function subscribeMenus(listener: () => void): () => void {
  const observer = new MutationObserver(listener);
  observer.observe(document.body, { childList: true, subtree: true });
  return () => observer.disconnect();
}

/** Typing anywhere, a choice in a menu, or a press on a tab or a terminal. */
function choosesElsewhere(event: Event): boolean {
  const { target } = event;
  if (!(target instanceof Element)) return false;
  const key = event instanceof KeyboardEvent ? event.key : undefined;
  if (key !== undefined && MODIFIERS.has(key)) return false;
  // Escape only closes a menu.
  if (target.closest(MENU)) return key !== "Escape";
  return (
    target.closest(EDITABLE) !== null ||
    (event.type === "pointerdown" && target.closest(CHOICE) !== null)
  );
}

/**
 * Calls `chosen` once the person types or picks something else: also when a
 * key or a click of theirs puts the keyboard in a field or a terminal, as Tab
 * into a search does, or when another pane is shown after they did something,
 * such as pick a row of the tree. Retry in a list that failed to load is no
 * such choice.
 */
export function watchNewerInput(app: Workbench, chosen: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const shownPane = () => app.workspace.activeTab?.focused;
  let before: string | undefined;
  let acted = false;
  // Set while a key or a click may move the focus: at once, or in the next
  // frame as `focusActivePane` does. The app also moves it by itself, such as
  // to a prompt.
  let cause: { readonly by: "key" | "row" | "press" } | undefined;
  const moves = (event: Event) => {
    if (event instanceof KeyboardEvent && (event.key === "Escape" || MODIFIERS.has(event.key)))
      return;
    const inRow = event.target instanceof Element && event.target.closest('[role="treeitem"]');
    const own = { by: event.type === "keydown" ? "key" : inRow ? "row" : "press" } as const;
    cause = own;
    // The timer runs after all that waits for this frame.
    requestAnimationFrame(() =>
      setTimeout(() => {
        if (cause === own) cause = undefined;
      }),
    );
  };
  const focused = ({ target }: FocusEvent) => {
    if (!cause || !(target instanceof Element) || !target.closest(EDITABLE)) return;
    // A press on the window's own parts gives the keyboard back to the terminal.
    if (cause.by !== "press" || !target.closest(".xterm")) chosen();
  };
  const input = (event: Event) => {
    if (choosesElsewhere(event)) chosen();
    else {
      acted = true;
      before = shownPane();
    }
  };
  const events = ["keydown", "beforeinput", "pointerdown"] as const;
  for (const event of events) window.addEventListener(event, input, true);
  for (const event of ["keydown", "click"]) window.addEventListener(event, moves, true);
  window.addEventListener("focusin", focused, true);
  const stopWorkspace = app.workspace.subscribe(() => {
    if (!acted || app.savedWorkspaces.openingSaved) return;
    if (before !== undefined && shownPane() !== before) chosen();
  });
  return () => {
    for (const event of events) window.removeEventListener(event, input, true);
    for (const event of ["keydown", "click"]) window.removeEventListener(event, moves, true);
    window.removeEventListener("focusin", focused, true);
    stopWorkspace();
  };
}
