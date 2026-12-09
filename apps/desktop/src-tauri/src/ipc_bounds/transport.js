// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Tauri initializes this closure before application scripts in each document.
(() => {
  const key = __INVOKE_KEY__;
  const api = window.__TAURI_INTERNALS__;
  const queued = [];
  const encode = new TextEncoder();
  const epoch = crypto.getRandomValues(new Uint32Array(4)).join("-");
  const frameSize = 24 * 1024;
  let available;
  let signingKey;
  let addFallback = Promise.resolve();
  let serial = 0;

  // The native message is only a wake-up. A trusted fixed expression in the
  // receiver pulls a primitive string with an enforced maximum result length.
  Object.defineProperty(window, "__TAUMINUS_PULL__", {
    value(ticket, offset, permit) {
      const head = queued[0];
      if (!head) return null;
      if (ticket === null) return head.meta;
      if (ticket !== head.ticket || permit !== head.permit) return null;
      if (offset === -1) {
        clearTimeout(head.timeout);
        queued.shift();
        if (queued.length) window.ipc.postMessage("");
        return ticket;
      }
      return btoa(String.fromCharCode(...head.bytes.subarray(offset, offset + frameSize)));
    },
  });

  Object.defineProperty(window, "__TAUMINUS_REPLY__", {
    value: Object.freeze({
      epoch,
      deliver(id, value) {
        api.runCallback(id, value);
      },
    }),
  });

  function serialized(value) {
    return JSON.stringify(value, (_key, val) => {
      if (val instanceof Map) return Object.fromEntries(val);
      if (val instanceof Uint8Array) return Array.from(val);
      if (val instanceof ArrayBuffer) return Array.from(new Uint8Array(val));
      if (val && typeof val === "object" && typeof val.__TAURI_TO_IPC_KEY__ === "function") {
        return val.__TAURI_TO_IPC_KEY__();
      }
      return val;
    });
  }

  async function send({ cmd, callback, error, payload, options }) {
    try {
      const uri = command => api.convertFileSrc(command, "ipc");
      // HEAD needs no CORS preflight on WebView2. Tauri answers it with 405
      // without dispatching a command. A lost POST must never be replayed.
      available ??= Promise.resolve().then(() => fetch(uri("transport"), { method: "HEAD" }))
        .then(response => response.status === 405, () => false);
      const headers = new Headers(options?.headers);
      if (cmd === "recording_save_checkpoints" && typeof payload?.checkpoints === "string") {
        headers.set("x-tauminus-recording-id", payload.id);
        payload = encode.encode(payload.checkpoints);
      }
      const raw = payload instanceof ArrayBuffer || ArrayBuffer.isView(payload) || Array.isArray(payload);
      const contentType = raw ? "application/octet-stream" : "application/json";
      const data = raw ? (Array.isArray(payload) ? new Uint8Array(payload) : payload) : serialized(payload);
      headers.set("Content-Type", contentType);
      // Capture a caller-owned typed array before the asynchronous transport
      // probe; producers may reuse the buffer immediately after invoking.
      const wire = raw ? (data instanceof ArrayBuffer ? new Uint8Array(data.slice(0))
        : new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice()) : data;
      if (await available) {
        headers.set("Tauri-Callback", callback);
        headers.set("Tauri-Error", error);
        headers.set("Tauri-Invoke-Key", key);
        let response;
        try {
          response = await fetch(uri(cmd), { method: "POST", headers, body: wire });
        } catch (cause) {
          available = Promise.resolve(false);
          throw cause;
        }
        const type = (response.headers.get("content-type") || "").split(",")[0];
        const value = type === "application/json" ? await response.json()
          : type === "text/plain" ? await response.text() : await response.arrayBuffer();
        api.runCallback(response.headers.get("Tauri-Response") === "ok" ? callback : error, value);
        return;
      }
      const bytes = raw ? wire : encode.encode(wire);
      const enqueue = addFallback.then(async () => {
        const ticket = epoch + "-" + ++serial;
        const descriptor = JSON.stringify({ ticket, cmd, callback, error, size: bytes.length,
          headers: Object.fromEntries(headers) });
        signingKey ??= crypto.subtle.importKey("raw", encode.encode(key),
          { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
        const mac = await crypto.subtle.sign("HMAC", await signingKey, encode.encode(descriptor));
        const meta = JSON.stringify([descriptor, btoa(String.fromCharCode(...new Uint8Array(mac)))]);
        if (meta.length > 48 * 1024 || queued.length >= 256) throw new Error("IPC queue or metadata limit reached");
        const permit = btoa(String.fromCharCode(...new Uint8Array(await crypto.subtle.sign(
          "HMAC", await signingKey, encode.encode("pull:" + ticket),
        ))));
        const timeout = setTimeout(() => {
          const index = queued.findIndex(item => item.ticket === ticket);
          if (index >= 0) {
            queued.splice(index, 1);
            api.runCallback(error, { code: "unavailable", message: "IPC receiver unavailable" });
            if (index === 0 && queued.length) window.ipc.postMessage("");
          }
        }, 120000);
        queued.push({ ticket, meta, bytes, timeout, permit });
        if (queued.length === 1) window.ipc.postMessage("");
      });
      addFallback = enqueue.catch(() => {});
      await enqueue;
    } catch (cause) {
      api.runCallback(error, { code: "invalid_argument", message: String(cause?.message ?? "IPC request failed") });
    }
  }

  Object.defineProperty(api, "postMessage", { value: send });
})();
