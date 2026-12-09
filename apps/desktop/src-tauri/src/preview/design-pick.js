// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Runs only in WebKit's isolated world on the user's request. The result goes
// to the desktop's evaluation callback; the page has no messaging capability.
async function pickDesignElement(expectedOrigin) {
  if (location.origin !== expectedOrigin) return "";
  if (globalThis.cancelDesignPick) globalThis.cancelDesignPick();
  const skip = new Set([
    "SCRIPT",
    "STYLE",
    "TEMPLATE",
    "NOSCRIPT",
    "IFRAME",
    "OBJECT",
    "EMBED",
    "SVG",
    "MATH",
    "HEAD",
    "LINK",
    "META",
    "INPUT",
    "TEXTAREA",
    "SELECT",
    "OPTION",
  ]);
  const safeTags = new Set(
    "a abbr article aside b blockquote button code dd details div dl dt em fieldset figcaption figure footer form h1 h2 h3 h4 h5 h6 header i img label legend li main nav ol p pre section small span strong summary table tbody td th thead tr ul".split(
      " ",
    ),
  );
  const clean = (s, n) =>
    s
      .slice(0, n)
      .replace(/[\p{Cc}\p{Cf}]/gu, " ")
      .trim();
  const escape = (s) =>
    s
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;");
  function hidden(el) {
    const css = getComputedStyle(el);
    const clips = (overflow) => ["hidden", "clip", "scroll", "auto"].includes(overflow);
    return (
      el.isContentEditable ||
      el.hidden ||
      el.getAttribute("aria-hidden") === "true" ||
      css.display === "none" ||
      css.visibility === "hidden" ||
      css.visibility === "collapse" ||
      css.contentVisibility === "hidden" ||
      Number(css.opacity) === 0 ||
      (clips(css.overflowX) && el.clientWidth === 0) ||
      (clips(css.overflowY) && el.clientHeight === 0)
    );
  }
  function snapshot(el) {
    if (!(el instanceof HTMLElement) || !safeTags.has(el.localName)) return "";
    const selector = [];
    for (let node = el; node; node = node.parentElement) {
      if (selector.length === 32 || hidden(node) || skip.has(node.tagName.toUpperCase())) return "";
      let index = 1;
      for (
        let sibling = node.previousElementSibling;
        sibling;
        sibling = sibling.previousElementSibling
      ) {
        if (++index > 2048) return "";
      }
      selector.unshift(CSS.escape(node.localName.slice(0, 80)) + ":nth-child(" + index + ")");
    }
    let remaining = 4096;
    let nodes = 160;
    function html(node, depth) {
      if (--nodes < 0 || remaining < 100 || depth > 12) return "";
      if (node.nodeType === Node.TEXT_NODE) {
        const text = escape(clean(node.substringData(0, 180), 180)).slice(0, remaining);
        remaining -= text.length;
        return text;
      }
      if (!(node instanceof HTMLElement) || skip.has(node.tagName.toUpperCase()) || hidden(node))
        return "";
      const tag = safeTags.has(node.localName) ? node.localName : "span";
      const close = tag === "img" ? "" : "</" + tag + ">";
      let open = "<" + tag;
      for (const name of ["id", "class", "role", "aria-label", "alt"]) {
        const value = clean(node.getAttribute(name) ?? "", 90);
        if (value) open += " " + name + '="' + escape(value) + '"';
      }
      open += ">";
      if (open.length + close.length > remaining) return "";
      remaining -= open.length + close.length;
      let inner = "";
      const collapsed = node instanceof HTMLDetailsElement && !node.open;
      for (
        let child = node.firstChild;
        child && nodes > 0 && remaining >= 100;
        child = child.nextSibling
      ) {
        // A closed disclosure renders only its first summary child.
        if (collapsed && child.nodeName !== "SUMMARY") {
          nodes--;
          continue;
        }
        inner += html(child, depth + 1);
        if (collapsed) break;
      }
      return open + inner + close;
    }
    const styles = {};
    const css = getComputedStyle(el);
    for (const name of [
      "display",
      "position",
      "width",
      "height",
      "color",
      "background-color",
      "font-family",
      "font-size",
      "font-weight",
      "line-height",
      "margin",
      "padding",
      "border-radius",
      "gap",
    ]) {
      styles[name] = clean(css.getPropertyValue(name), 100);
    }
    return JSON.stringify({ selector: selector.join(" > "), html: html(el, 0), styles });
  }
  return await new Promise((resolve) => {
    function finish(value) {
      clearTimeout(timer);
      window.removeEventListener("click", pick, true);
      window.removeEventListener("keydown", key, true);
      window.removeEventListener("pagehide", cancel, true);
      delete globalThis.cancelDesignPick;
      resolve(value);
    }
    const cancel = () => finish("");
    function pick(event) {
      if (!event.isTrusted || event.button !== 0) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      try {
        finish(snapshot(event.target));
      } catch {
        cancel();
      }
    }
    function key(event) {
      if (event.isTrusted && event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        cancel();
      }
    }
    const timer = setTimeout(cancel, 30000);
    globalThis.cancelDesignPick = cancel;
    window.addEventListener("click", pick, true);
    window.addEventListener("keydown", key, true);
    window.addEventListener("pagehide", cancel, true);
  });
}
