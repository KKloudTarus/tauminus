// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Shared by the primitive tests: the stylesheets a real page loads, and a
// switch for the theme class on the root element.

import "./tokens.css";
import "./primitives.css";

export const THEMES = ["light", "dark"] as const;
export type Theme = (typeof THEMES)[number];

export function setTheme(theme: Theme): void {
  const root = document.documentElement;
  root.classList.remove("light", "dark");
  root.classList.add(theme);
  root.removeAttribute("data-motion");
}

export function resetTheme(): void {
  const root = document.documentElement;
  root.classList.remove("light", "dark");
  root.removeAttribute("data-motion");
}

/** The resolved value of a token on the root, to prove a theme class took effect. */
export function token(name: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** An element known to be an HTMLElement, or a failure with a clear message. */
export function html(el: Element | null | undefined): HTMLElement {
  if (!(el instanceof HTMLElement)) throw new Error("expected an HTMLElement");
  return el;
}

/** A value that must be present. */
export function must<T>(value: T | null | undefined): T {
  if (value === null || value === undefined) throw new Error("expected a value");
  return value;
}

/** The tooltip, menu or dialog an assertion looks for, found without a role query that a closed layer would fail. */
export function byRole(role: string): HTMLElement | null {
  return document.body.querySelector<HTMLElement>(`[role="${role}"]`);
}
