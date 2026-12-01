// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { clampAxis } from "./position.ts";

/** Delay before a tooltip shows on pointer hover. Keyboard focus shows it at once. */
export const TOOLTIP_DELAY_MS = 350;

interface Tip {
  text: string;
  kbd: string | undefined;
  /** The anchor's box, read when the tooltip was scheduled. */
  left: number;
  right: number;
  top: number;
  bottom: number;
}

function unavailable(el: HTMLElement): boolean {
  return el.hasAttribute("disabled") || el.getAttribute("aria-disabled") === "true";
}

function visibleText(el: HTMLElement): string {
  return (el.querySelector(".tm-btn-text") ?? el).textContent?.trim() ?? "";
}

/**
 * What a tooltip says for an element: the data-tip text, else the
 * aria-label of a button with no visible text, else the visible text of an
 * unavailable control that has a data-reason. An unavailable control appends
 * its data-reason. Returns null for an element that gets no tooltip.
 */
export function tooltipText(el: HTMLElement): string | null {
  const off = unavailable(el);
  const reason = off ? el.dataset["reason"] : undefined;
  const own =
    el.dataset["tip"] ?? el.getAttribute("aria-label") ?? (reason ? visibleText(el) || null : null);
  if (!own) return null;
  return reason ? `${own}. ${reason}` : own;
}

function target(node: EventTarget | null): HTMLElement | null {
  if (!(node instanceof Element)) return null;
  const el = node.closest<HTMLElement>("[data-tip], button[aria-label], [data-reason]");
  if (!el) return null;
  // Menus and listboxes print a reason beside the item; no second copy.
  if (el.closest('[role="menu"],[role="listbox"]')) return null;
  if (el.dataset["tip"]) return el;
  // A button with visible text names itself; it gets a tooltip only for its reason.
  if (visibleText(el) !== "" && !(unavailable(el) && el.dataset["reason"])) return null;
  return el;
}

/**
 * One tooltip for the whole document, driven by attributes: `data-tip`,
 * `data-reason` and `data-kbd`, or the aria-label of an icon button. Mount it
 * once near the root. A tooltip never takes focus.
 */
export function TooltipLayer() {
  const [tip, setTip] = useState<Tip | null>(null);
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const hide = () => {
      clearTimeout(timer);
      setTip(null);
    };
    const show = (el: HTMLElement, delay: number) => {
      clearTimeout(timer);
      const open = () => {
        const text = tooltipText(el);
        if (text === null) return;
        const r = el.getBoundingClientRect();
        setTip({
          text,
          kbd: el.dataset["kbd"],
          left: r.left,
          right: r.right,
          top: r.top,
          bottom: r.bottom,
        });
      };
      if (delay === 0) open();
      else timer = setTimeout(open, delay);
    };
    const over = (e: PointerEvent) => {
      if (e.pointerType === "touch") return;
      const el = target(e.target);
      if (el) show(el, TOOLTIP_DELAY_MS);
      else hide();
    };
    const focus = (e: FocusEvent) => {
      const el = target(e.target);
      if (el && e.target instanceof Element && e.target.matches(":focus-visible")) show(el, 0);
      else hide();
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") hide();
    };
    document.addEventListener("pointerover", over);
    document.addEventListener("focusin", focus);
    document.addEventListener("focusout", hide);
    document.addEventListener("pointerdown", hide);
    document.addEventListener("keydown", key);
    window.addEventListener("scroll", hide, true);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("pointerover", over);
      document.removeEventListener("focusin", focus);
      document.removeEventListener("focusout", hide);
      document.removeEventListener("pointerdown", hide);
      document.removeEventListener("keydown", key);
      window.removeEventListener("scroll", hide, true);
    };
  }, []);

  // Place the tooltip centred under its anchor, above when the window has no
  // room below, and 8 px inside the window. Constant work per show.
  useLayoutEffect(() => {
    const el = box.current;
    if (!tip || !el) return;
    const w = el.offsetWidth;
    const h = el.offsetHeight;
    const below = tip.bottom + 6 + h + 8 <= window.innerHeight || tip.top - 6 - h < 8;
    el.style.left = `${clampAxis((tip.left + tip.right) / 2 - w / 2, w, window.innerWidth)}px`;
    el.style.top = `${clampAxis(below ? tip.bottom + 6 : tip.top - 6 - h, h, window.innerHeight)}px`;
  }, [tip]);

  if (!tip) return null;
  return createPortal(
    <div ref={box} className="tm-tooltip" role="tooltip">
      {tip.text}
      {tip.kbd ? <kbd>{tip.kbd}</kbd> : null}
    </div>,
    document.body,
  );
}
