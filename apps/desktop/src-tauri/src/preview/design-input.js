// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Installed at document start in the isolated world, before the page can
// register capture listeners. Normal input passes through while idle.
if (!globalThis.armDesignInput) {
  let active;
  const consume = (event) => {
    if (!active || !event.isTrusted) return;
    if (event.type === "keydown") {
      if (event.key !== "Escape") return;
    } else if ("button" in event && event.button !== 0) {
      return;
    }
    // Keep the browser's compatibility click for touch selection, while
    // keeping the page's touch handlers out of the in-progress gesture.
    if (!event.type.startsWith("touch")) event.preventDefault();
    event.stopImmediatePropagation();
    if (event.type === "click") active.select(event.target);
    if (event.type === "keydown") active.cancel();
  };
  for (const type of ["pointerdown", "mousedown", "touchstart", "touchmove", "pointerup", "mouseup", "touchend", "touchcancel", "click", "keydown"]) {
    window.addEventListener(type, consume, { capture: true, passive: false });
  }
  globalThis.armDesignInput = (select, cancel) => {
    const pick = { select, cancel };
    active = pick;
    return () => {
      if (active === pick) active = undefined;
    };
  };
}
