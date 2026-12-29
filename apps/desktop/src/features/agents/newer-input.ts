// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the person does while a clicked notification waits for its session: a
// newer choice drops the click, and an open menu keeps the keyboard.

import type { Workbench } from "@/app/workbench.ts";
import { EDITABLE, LAYER_ATTR, MENU, PRESS_FOCUS_ATTR } from "@/design/focus.ts";

/** What a press chooses: a tab, the terminal it puts the keyboard in, or a key of the phone's. */
const CHOICE = `[role="tab"],[${PRESS_FOCUS_ATTR}],.tm-phone-keys`;
/** Where the app moves the keyboard by itself: a prompt, a dialog, a file that opened. */
const APP_FOCUS = `.xterm,.cm-editor,[data-pane-id],dialog,[${LAYER_ATTR}]`;
const MODIFIERS = new Set(["Alt", "AltGraph", "CapsLock", "Control", "Meta", "Shift"]);

/** Tells `listener` when `popupOpen` may have changed. */
export function subscribePopups(listener: () => void): () => void {
  const observer = new MutationObserver(listener);
  observer.observe(document.body, { childList: true, subtree: true });
  return () => observer.disconnect();
}

/** Typing anywhere, a choice in a menu, or a tab or a terminal that is picked. */
function choosesElsewhere(event: Event): boolean {
  const { target } = event;
  if (!(target instanceof Element)) return false;
  const key = event instanceof KeyboardEvent ? event.key : undefined;
  if (key !== undefined && MODIFIERS.has(key)) return false;
  // Escape only closes a menu.
  if (target.closest(MENU)) return key !== "Escape";
  return (
    target.closest(EDITABLE) !== null ||
    (event.type === "pointerdown" && target.closest(CHOICE) !== null) ||
    ((key === "Enter" || key === " ") && target.closest('[role="tab"]') !== null)
  );
}

/**
 * Calls `chosen` once the person types or picks something else: also when a
 * key or a click of theirs puts the keyboard in a field or a terminal, as Tab
 * into a search does, when a screen reader moves it to a field, or when
 * another pane is shown after they did something. `TabController.showTab`
 * drops the click by itself, also for the tab in front. Retry in a list that
 * failed to load is no such choice.
 */
export function watchNewerInput(app: Workbench, chosen: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const shownPane = () => app.workspace.activeTab?.focused;
  let before: string | undefined;
  let acted = false;
  // Set while a key or a click may move the focus: at once, or in the next
  // frame as `focusActivePane` does. The app also moves it by itself, such as
  // to a prompt.
  let cause: { readonly by: "key" | "press" } | undefined;
  const moves = (event: Event) => {
    if (event instanceof KeyboardEvent && (event.key === "Escape" || MODIFIERS.has(event.key)))
      return;
    const own = { by: event.type === "keydown" ? "key" : "press" } as const;
    cause = own;
    // The timer runs after all that waits for this frame.
    requestAnimationFrame(() =>
      setTimeout(() => {
        if (cause === own) cause = undefined;
      }),
    );
  };
  // The window gives the focus back to the element that had it before.
  let last = document.activeElement;
  const focused = ({ target }: FocusEvent) => {
    if (!(target instanceof Element)) return;
    const back = target === last;
    last = target;
    if (!target.closest(EDITABLE)) return;
    if (!cause) {
      // Assistive technology moves it without a key or a press.
      if (!back && !target.closest(APP_FOCUS)) chosen();
      return;
    }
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
