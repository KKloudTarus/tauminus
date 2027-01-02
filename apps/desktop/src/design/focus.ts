// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type RefObject,
  useEffect,
  useEffectEvent,
  useLayoutEffect,
  useRef,
  useState,
} from "react";

/** Follows the presses and the keyboard. Text inputs match :focus-visible even after one, including through a label. */
export function useFieldFocus() {
  useEffect(() => {
    const root = document.documentElement;
    const keyboard = () => root.removeAttribute("data-pointer-focus");
    const pointer = ({ pointerType }: PointerEvent) => {
      presses += 1;
      // A finger may be about to scroll: its press counts once it is a tap, with the click.
      if (pointerType !== "touch") noteInput();
      root.toggleAttribute("data-pointer-focus", true);
      window.addEventListener("keydown", keyboard, { capture: true, once: true });
    };
    const moved = ({ target, relatedTarget: from }: FocusEvent) => {
      if (!(target instanceof Element) || target.closest(OVERLAY)) return;
      outside = new WeakRef(target);
      if (from instanceof Element && !from.closest(OVERLAY) && isTextField(target)) moves += 1;
    };
    window.addEventListener("pointerdown", pointer, true);
    window.addEventListener("click", noteInput, true);
    window.addEventListener("focusin", moved, true);
    return () => {
      window.removeEventListener("pointerdown", pointer, true);
      window.removeEventListener("click", noteInput, true);
      window.removeEventListener("focusin", moved, true);
      window.removeEventListener("keydown", keyboard, true);
      keyboard();
    };
  }, []);
}

/** Elements the Tab key can reach. A control with aria-disabled stays reachable so its reason can show. */
export const FOCUSABLE =
  'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])';

/** Marks a control that focuses its own input when pressed, such as a terminal. */
export const PRESS_FOCUS_ATTR = "data-tm-press-focus";

/** Marks the root of a dialog, sheet, menu or listbox: focus inside any layer is never pulled back. */
export const LAYER_ATTR = "data-tm-layer";

/** A destructive dialog ignores Enter for this long after it opens, so the Enter that opened it cannot confirm. */
export const ENTER_GUARD_MS = 300;

/** What lies over the page and may have the keyboard: a dialog, flyout, sheet, menu or listbox. */
const OVERLAY = `dialog, [role="dialog"], [${LAYER_ATTR}]`;

/** Whether one of those has the keyboard. */
export const overlayHasFocus = () => !!document.activeElement?.closest(OVERLAY);

/** A deferred handoff may leave its original overlay, but not a newly focused one. */
export function noNewOverlaySince(): () => boolean {
  if (typeof document === "undefined") return () => true;
  const current = document.activeElement?.closest(OVERLAY);
  const original = current && new WeakRef(current);
  return () => {
    const active = document.activeElement?.closest(OVERLAY);
    return !active || active === original?.deref();
  };
}

const onPage = (selector: string) =>
  typeof document === "undefined" ? [] : Array.from(document.querySelectorAll(selector));

const openOverlays = () => onPage(OVERLAY).filter((one) => !one.matches("dialog:not([open])"));

/** A field that edits text, other than the terminal's own input. */
export function isTextField(target: EventTarget | null | undefined): boolean {
  if (!(target instanceof HTMLElement) || target.closest(".xterm")) return false;
  return (
    target instanceof HTMLTextAreaElement ||
    (target instanceof HTMLInputElement &&
      !["button", "checkbox", "radio"].includes(target.type)) ||
    target.isContentEditable
  );
}

/** Counts the presses of the pointer in this window. */
let presses = 0;

/** Counts the moves of the keyboard into a text field from another place on the page. */
let moves = 0;

/** What had the keyboard last, not counting what lies over the page. */
let outside: WeakRef<Element> | undefined;

/**
 * Answers whether the person went to no text field after this call. After a press of the pointer any
 * field with the keyboard counts, as a menu or a button may have moved it there. Without one only an
 * input that was on the page counts: a screen reader moves the keyboard so. A new input may have
 * taken it by itself. One that has it now, or gets it back from a dialog or with the window, is no
 * newer choice, unless the keyboard went elsewhere on the page and came back. Nor is an editor,
 * which takes it once its file is there.
 */
export function noFieldSince(): () => boolean {
  if (typeof document === "undefined") return () => true;
  const [pressesThen, movesThen] = [presses, moves];
  // Weak, as the answer may be kept for long.
  const inputs = new WeakSet(onPage("input, textarea"));
  const own = new WeakSet([document.activeElement, outside?.deref()].filter((one) => !!one));
  return () => {
    const active = document.activeElement;
    if (!active || !isTextField(active)) return true;
    if (presses !== pressesThen) return false;
    return !inputs.has(active) || (own.has(active) && moves === movesThen);
  };
}

/** Counts the person's keys, typing and presses in this window: each is a choice of theirs. */
let inputs = 0;

/** Counts one of those, also where the keyboard already was. */
export function noteInput(): void {
  inputs += 1;
}

/** Orders the picks and what the app hands the keyboard to. */
let clock = 0;

/** What the app gave the keyboard to last as the rest of a pick, when, and from what. */
let handed:
  | {
      readonly element: WeakRef<Element>;
      readonly at: number;
      readonly visits: number;
      readonly from?: WeakRef<Element>;
      left: boolean;
    }
  | undefined;

let watcher: MutationObserver | undefined;

/** Records a removal, even if a remount already brought the handed element back. */
function noteHandedRemoval(records: MutationRecord[]): void {
  const element = handed?.element.deref();
  if (!handed || !element) return;
  handed.left ||= records.some(({ removedNodes }) =>
    Array.from(removedNodes).some((node) => node.contains(element)),
  );
}

/** Whether the handed element left the page since, even if a remount brought it back. */
function handedLeft(): boolean {
  noteHandedRemoval(watcher?.takeRecords() ?? []);
  return !handed || handed.left || gone(handed.element.deref());
}

/** Notes a removal of the handed element, as StrictMode detaches and reattaches it. */
function watchHanded(element: Element): void {
  watcher ??= new MutationObserver(noteHandedRemoval);
  watcher.disconnect();
  for (let node = element.parentNode; node; node = node.parentNode)
    watcher.observe(node, { childList: true });
}

/**
 * Runs `move`, the app's own handoff of the keyboard: where it lands is no newer place of the
 * person's. With `from`, the element that lost the keyboard, it counts only for a pick made there.
 */
export function handKeyboard(move: () => void, from?: Element): void {
  const before = typeof document === "undefined" ? null : document.activeElement;
  move();
  const after = typeof document === "undefined" ? null : document.activeElement;
  if (after && after !== before && after !== document.body) {
    handed = {
      element: new WeakRef(after),
      at: (clock += 1),
      visits,
      left: false,
      ...(from && { from: new WeakRef(from) }),
    };
    watchHanded(after);
  }
}

/** Counts the moves of the keyboard from one element to another, however they came. */
let visits = 0;

/** What the last of those moves went to. */
let visited: WeakRef<Element> | undefined;

function countVisits(): void {
  if (visited) return;
  visited = new WeakRef(document.activeElement ?? document.body);
  window.addEventListener(
    "focusin",
    ({ target }) => {
      if (!(target instanceof Element) || target === visited?.deref()) return;
      visited = new WeakRef(target);
      visits += 1;
    },
    true,
  );
}

/** Whether `element` can no longer have the keyboard: it left the page, or it is hidden. */
const gone = (element: Element | undefined) =>
  !element?.isConnected ||
  (element instanceof HTMLElement && (!element.checkVisibility() || !!element.closest("[inert]")));

/**
 * Whether the person is still at the pick: no input or new layer since, and the keyboard where it
 * was, never gone elsewhere meanwhile, or where the app handed it. A pick whose element left the
 * page still counts after a fallback.
 */
export function stillAtPick(): () => boolean {
  if (typeof document === "undefined") return () => true;
  countVisits();
  const [inputsThen, at, visitsThen] = [inputs, (clock += 1), visits];
  // Weak, as the answer may be kept for long: a dialog that closes meanwhile goes, with what was typed.
  const then = new WeakSet(openOverlays());
  const active = document.activeElement;
  const pick = active === null ? undefined : new WeakRef(active);
  return () => {
    if (inputs !== inputsThen || !openOverlays().every((one) => then.has(one))) return false;
    const now = document.activeElement;
    const there = pick?.deref();
    // Back from elsewhere is a newer choice; the same element again, as with the window, is not.
    if (now === there && visits === visitsThen) return true;
    const fromPick = !handed?.from || handed.from.deref() === there;
    if (handed && handed.at > at && handed.element.deref() === now && fromPick) return true;
    // A restored shell can receive the app's initial focus and disappear as
    // the requested agent mounts. That fallback completes the same pick only
    // if focus visited nowhere else after the automatic handoff.
    if (
      handed &&
      handed.at > at &&
      fromPick &&
      visits === handed.visits &&
      handedLeft() &&
      focusFellBack()
    )
      return true;
    return gone(there) && focusFellBack();
  };
}

const DISMISS = "tm-dismiss";

/**
 * Closes every menu, listbox and flyout that is open, without a place for the keyboard: something
 * else takes it now, and none of them may look as if it still had it.
 */
export function dismissFloating(): void {
  window.dispatchEvent(new Event(DISMISS));
}

/**
 * Runs `close` on {@link dismissFloating}. It listens without a gap from mount to unmount: an
 * effect of another component may dismiss in the same commit that gives `close` a new value.
 */
export function useDismissal(close: () => void): void {
  const dismissed = useEffectEvent(close);
  useEffect(() => {
    const listener = () => dismissed();
    window.addEventListener(DISMISS, listener);
    return () => window.removeEventListener(DISMISS, listener);
  }, []);
}

/** True while a dialog, sheet, menu or listbox is open. Global shortcuts check it. */
export function layerOpen(): boolean {
  return document.querySelector(`[${LAYER_ATTR}]`) !== null;
}

/** An input method is composing: Escape and Enter belong to it, not to the layer. */
export function composing(e: { isComposing?: boolean; keyCode?: number }): boolean {
  return e.isComposing === true || e.keyCode === 229;
}

/** The element has a box on screen: false inside a hidden or display: none ancestor. */
export function shown(el: HTMLElement): boolean {
  return el.getClientRects().length > 0;
}

function focusables(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(shown);
}

/**
 * Where focus goes when a dialog opens: the element marked data-autofocus,
 * else the first field of the body, else the primary button of the footer,
 * else the first focusable element. A destructive dialog skips the primary
 * button and lands on Cancel instead.
 */
export function initialFocusTarget(root: HTMLElement, destructive = false): HTMLElement | null {
  const visible = (selector: string) =>
    Array.from(root.querySelectorAll<HTMLElement>(selector)).find(shown) ?? null;
  const marked = visible("[data-autofocus]");
  if (marked) return marked;
  if (destructive) {
    const cancel = visible(".tm-dialog-foot .tm-btn:not(.tm-btn-primary):not(.tm-btn-danger)");
    if (cancel) return cancel;
  }
  return (
    visible(
      '.tm-dialog-body input:not([disabled]):not([type="hidden"]),.tm-dialog-body textarea:not([disabled]),.tm-dialog-body select:not([disabled]),.tm-dialog-body [data-field]',
    ) ??
    visible(".tm-dialog-foot .tm-btn-primary") ??
    focusables(root)[0] ??
    null
  );
}

/** Tab and Shift+Tab wrap inside `root`. */
export function trapTab(e: KeyboardEvent, root: HTMLElement): void {
  if (e.key !== "Tab") return;
  const els = focusables(root);
  const first = els[0];
  // A narrow footer uses flex-visual reading order. Native Tab visits its
  // primary button first, so wrapping must use the same last control.
  const end = els.at(-1);
  const footer = end?.closest<HTMLElement>(".tm-dialog-foot");
  const last =
    footer && getComputedStyle(footer).getPropertyValue("reading-flow") === "flex-visual"
      ? els
          .filter((el) => footer.contains(el))
          .toSorted((a, b) => {
            const boxA = a.getBoundingClientRect();
            const boxB = b.getBoundingClientRect();
            return boxA.top - boxB.top || boxA.left - boxB.left;
          })
          .at(-1)
      : end;
  if (!first || !last) {
    e.preventDefault();
    root.focus();
    return;
  }
  const active = document.activeElement;
  if (e.shiftKey && (active === first || active === root)) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && active === last) {
    e.preventDefault();
    first.focus();
  } else if (!(active instanceof Node && root.contains(active))) {
    e.preventDefault();
    first.focus();
  }
}

/** Open modal roots, innermost last. Only the innermost traps Tab and takes Escape. */
const layers: HTMLElement[] = [];

function captureOpener(): HTMLElement | null {
  const active = document.activeElement;
  return active instanceof HTMLElement && active !== document.body ? active : null;
}

/**
 * Focus for a panel that is not modal. Render it inside `panel`, before anything
 * that takes focus. When the panel goes with focus still in it, the control
 * that had focus before gets it back, or the main landmark when that control is
 * no longer on screen. Focus the user moved elsewhere is left alone.
 */
export function ReturnFocus({ panel }: { panel: RefObject<HTMLElement | null> }): null {
  const root = useRef<HTMLElement>(null);
  const held = useRef(false);
  const firstOpener = useRef<HTMLElement | null | undefined>(undefined);
  // Read while the panel is still in the document: removing it drops focus.
  useLayoutEffect(
    () => () => {
      held.current = !!root.current?.isConnected && root.current.contains(document.activeElement);
    },
    [],
  );
  useEffect(() => {
    // `panel` is set only after this component's layout effects have run, and
    // cleared before their cleanup, so the element is kept here.
    root.current = panel.current;
    // Read here, not while rendering: a panel this one replaces has given its
    // focus back by now, so the opener is never a field that is gone.
    // StrictMode replays this effect after the panel's fields take focus.
    // Keep the first opener, including when there was none.
    if (firstOpener.current === undefined) firstOpener.current = captureOpener();
    const opener = firstOpener.current;
    return () => {
      if (!held.current || !focusFellBack()) return;
      if (opener && shown(opener)) opener.focus();
      if (document.activeElement !== opener) fallbackTarget()?.focus();
    };
  }, [panel]);
  return null;
}

/** Where focus goes when the opener has been removed: the main landmark. */
function fallbackTarget(): HTMLElement | null {
  const main = document.querySelector<HTMLElement>("main, [role='main']");
  if (main && !main.hasAttribute("tabindex")) main.setAttribute("tabindex", "-1");
  return main;
}

/**
 * Whether a closed layer left focus nowhere of its own: on the page body, or
 * on the main landmark it falls back to when its opener is gone.
 */
export function focusFellBack(): boolean {
  const active = document.activeElement;
  return active === null || active === document.body || active.matches("main, [role='main']");
}

/** A window caption press keeps the current dialog field and its selection. */
function useKeepFocusOnCaptionPress(enabled = true): void {
  useEffect(() => {
    if (!enabled) return undefined;
    const keepFocus = (e: MouseEvent) => {
      if (e.target instanceof Element && e.target.closest("[data-tauri-drag-region]"))
        e.preventDefault();
    };
    document.addEventListener("mousedown", keepFocus);
    return () => document.removeEventListener("mousedown", keepFocus);
  }, [enabled]);
}

interface ModalFocusOptions {
  /** A successful navigation can choose where the keyboard goes on unmount. */
  returnFocusRef?: RefObject<(() => void) | null> | undefined;
  /** Escape was pressed in the innermost layer, also when focus had fallen to the page body. */
  onEscape: () => void;
  destructive?: boolean;
}

/**
 * Modal focus. The opener is read while rendering, before any child can take
 * focus with autoFocus. On mount focus moves in (unless a child already holds
 * it). One document listener per layer handles Tab and Escape for the
 * innermost layer only, so a nested dialog, or a menu or listbox opened from a
 * dialog, never reaches the outer trap. Focus that leaves for the page behind is
 * pulled back, and the opener gets focus again on unmount, or the main landmark
 * when the opener is gone; a layer closing under another leaves focus alone.
 */
export function useModalFocus(
  ref: RefObject<HTMLElement | null>,
  { onEscape, destructive = false, returnFocusRef }: ModalFocusOptions,
): void {
  const [opener] = useState(captureOpener);
  const escape = useEffectEvent(onEscape);
  const restoreFocus = useEffectEvent(() => {
    if (returnFocusRef?.current) {
      returnFocusRef.current();
      if (!focusFellBack()) return;
    }
    // Responsive layouts can remount an equivalent launcher while a modal is open.
    const replacement =
      !opener?.isConnected && opener?.hasAttribute("data-restore-on-remount")
        ? document.getElementById(opener.id)
        : null;
    (opener?.isConnected ? opener : (replacement ?? fallbackTarget()))?.focus();
  });
  useKeepFocusOnCaptionPress();
  useEffect(() => {
    const root = ref.current;
    if (!root) return undefined;
    const mounted = performance.now();
    layers.push(root);
    if (!root.contains(document.activeElement)) {
      (initialFocusTarget(root, destructive) ?? root).focus();
    }
    let offered: KeyboardEvent | undefined;
    const onEscapeUnhandled = (e: KeyboardEvent) => {
      if (offered !== e) return;
      offered = undefined;
      if (e.defaultPrevented) return;
      e.preventDefault();
      e.stopPropagation();
      escape();
    };
    const onKey = (e: KeyboardEvent) => {
      if (layers[layers.length - 1] !== root || composing(e)) return;
      const target = e.target;
      const inside = target instanceof Node && root.contains(target);
      // Focus that fell to the body (its element was removed) still belongs to the top layer.
      const loose = target === document.body || target === document.documentElement;
      if (!inside && !loose) return;
      // A native dialog opened from inside this layer owns its own keys.
      const nested = target instanceof Element ? target.closest("dialog") : null;
      if (nested && nested !== root && root.contains(nested)) return;
      if (e.key === "Enter" && destructive && performance.now() - mounted < ENTER_GUARD_MS) {
        e.preventDefault();
        e.stopPropagation();
      } else if (e.key === "Escape") {
        if (inside) {
          // A control inside the layer may use Escape first, as a search
          // field does to clear its query; the bubble listener below closes
          // the layer only when nothing did.
          offered = e;
          return;
        }
        e.preventDefault();
        e.stopPropagation();
        escape();
      } else if (e.key === "Tab") {
        trapTab(e, root);
      }
    };
    const guard = (e: FocusEvent) => {
      const target = e.target;
      if (layers[layers.length - 1] !== root || !(target instanceof Element)) return;
      if (root.contains(target) || target.closest(`[${LAYER_ATTR}]`)) return;
      (initialFocusTarget(root, destructive) ?? root).focus();
    };
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("keydown", onEscapeUnhandled);
    document.addEventListener("focusin", guard);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("keydown", onEscapeUnhandled);
      document.removeEventListener("focusin", guard);
      const at = layers.lastIndexOf(root);
      if (at >= 0) layers.splice(at, 1);
      // A layer that closes under another, as a sheet does when the window
      // widens, leaves focus with the layer on top: moving it out would make
      // that layer pull it back to its first field.
      if (at >= 0 && at < layers.length) return;
      restoreFocus();
    };
  }, [ref, destructive]);
}
