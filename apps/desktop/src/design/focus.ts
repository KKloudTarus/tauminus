// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type KeyboardEvent, type RefObject, useEffect } from "react";

/** Elements the Tab key can reach. A button with aria-disabled stays reachable so its reason can show. */
export const FOCUSABLE =
  'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])';

/** Marks the root of a dialog, sheet, menu or listbox: focus inside any layer is never pulled back. */
export const LAYER_ATTR = "data-tm-layer";

function shown(el: HTMLElement): boolean {
  return el.getClientRects().length > 0;
}

export function focusables(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(shown);
}

/**
 * Where focus goes when a dialog opens: the element marked data-autofocus,
 * else the first field of the body, else the primary button of the footer,
 * else the first focusable element.
 */
export function initialFocusTarget(root: HTMLElement): HTMLElement | null {
  const visible = (selector: string) =>
    Array.from(root.querySelectorAll<HTMLElement>(selector)).find(shown) ?? null;
  return (
    visible("[data-autofocus]") ??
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
  const last = els[els.length - 1];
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
  } else if (!root.contains(active)) {
    e.preventDefault();
    first.focus();
  }
}

/**
 * Modal focus: moves focus in when mounted, pulls it back when it leaves for
 * the page behind, and returns it to the opener on unmount.
 */
export function useModalFocus(ref: RefObject<HTMLElement | null>): void {
  useEffect(() => {
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const root = ref.current;
    if (root) (initialFocusTarget(root) ?? root).focus();
    const guard = (e: FocusEvent) => {
      const target = e.target;
      const current = ref.current;
      if (!current || !(target instanceof Element)) return;
      if (current.contains(target) || target.closest(`[${LAYER_ATTR}]`)) return;
      (initialFocusTarget(current) ?? current).focus();
    };
    document.addEventListener("focusin", guard);
    return () => {
      document.removeEventListener("focusin", guard);
      if (opener?.isConnected) opener.focus();
    };
  }, [ref]);
}
