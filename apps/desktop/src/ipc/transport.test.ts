// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { readFileSync } from "node:fs";
import { createContext, runInContext } from "node:vm";
import { expect, it, vi } from "vitest";

const source = readFileSync(
  new URL("../../src-tauri/src/ipc_bounds/transport.js", import.meta.url),
  "utf8",
);
const key = "receiver-test";
const appUrl = "tauri://localhost/";
const replyTemplate = readFileSync(
  new URL("../../src-tauri/src/ipc_bounds/dispatch-reply.js.in", import.meta.url),
  "utf8",
);
type Send = (options: {
  cmd: string;
  callback: number;
  error: number;
  payload: unknown;
}) => Promise<void>;

function fixture(fetch: typeof globalThis.fetch) {
  const runCallback = vi.fn<(id: number, value: unknown) => void>();
  const postMessage = vi.fn<(value: string) => void>();
  const api: {
    convertFileSrc: (cmd: string) => string;
    runCallback: typeof runCallback;
    postMessage?: Send;
  } = {
    convertFileSrc: (cmd) => "ipc://localhost/" + cmd,
    runCallback,
  };
  type Pull = (ticket: string | null, offset: number, permit?: string) => string | null;
  const window: {
    __TAURI_INTERNALS__: typeof api;
    ipc: { postMessage: typeof postMessage };
    __TAUMINUS_PULL__?: Pull;
    __TAUMINUS_REPLY__?: { readonly epoch: string };
    location: { href: string };
  } = {
    __TAURI_INTERNALS__: api,
    ipc: { postMessage },
    location: { href: appUrl },
  };
  const parse = vi.fn<(text: string) => unknown>((text) => JSON.parse(text));
  const decode = vi.fn<typeof atob>(atob);
  const context = createContext({
    window,
    fetch,
    Headers,
    TextEncoder,
    crypto,
    Uint8Array,
    ArrayBuffer,
    btoa,
    atob: decode,
    JSON: { stringify: JSON.stringify, parse },
    setTimeout,
    clearTimeout,
  });
  runInContext(source.replace("__INVOKE_KEY__", JSON.stringify(key)), context);
  const { __TAUMINUS_PULL__: pull, __TAUMINUS_REPLY__: reply } = window;
  if (!api.postMessage || !pull || !reply) throw new Error("transport did not initialize");
  return {
    send: api.postMessage,
    pull,
    postMessage,
    runCallback,
    epoch: reply.epoch,
    evaluate: (script: string) => runInContext(script, context) as unknown,
    parse,
    decode,
  };
}

it("decodes delayed replies only in the document that issued the request", () => {
  const origin = fixture(fetch);
  const reloaded = fixture(fetch);
  expect(reloaded.epoch).not.toBe(origin.epoch);

  const json = JSON.stringify({ message: "ready" });
  const replies = [
    `JSON.parse(${JSON.stringify(json)})`,
    "Uint8Array.from(atob('AQI='), c => c.charCodeAt(0)).buffer",
  ];
  for (const value of replies) {
    const script = replyTemplate
      .replace("{url}", JSON.stringify(appUrl))
      .replace("{epoch}", JSON.stringify(origin.epoch))
      .replace("{id}", "7")
      .replace("{value}", value);
    origin.evaluate(script);
    reloaded.evaluate(script);
  }
  expect(origin.parse).toHaveBeenCalledOnce();
  expect(origin.decode).toHaveBeenCalledOnce();
  expect(origin.runCallback.mock.calls).toEqual([
    [7, { message: "ready" }],
    [7, new Uint8Array([1, 2]).buffer],
  ]);
  expect(reloaded.parse).not.toHaveBeenCalled();
  expect(reloaded.decode).not.toHaveBeenCalled();
  expect(reloaded.runCallback).not.toHaveBeenCalled();
});

it("a definitive refusal calls the error callback exactly once without retrying", async () => {
  const attempts: string[] = [];
  const receiver = fixture(async (_url, options) => {
    attempts.push(String(options?.method));
    if (options?.method === "OPTIONS") return new Response(null, { status: 200 });
    return Response.json(
      { code: "invalid_argument" },
      { status: 413, headers: { "Tauri-Response": "error" } },
    );
  });
  await receiver.send({ cmd: "hosts_list", callback: 1, error: 2, payload: {} });
  expect(attempts).toEqual(["OPTIONS", "POST"]);
  expect(receiver.runCallback.mock.calls).toEqual([[2, { code: "invalid_argument" }]]);
  expect(receiver.postMessage).not.toHaveBeenCalled();
});

it("fallback carries bounded raw frames and keeps checkpoint data out of metadata", async () => {
  const receiver = fixture(async () => {
    throw new TypeError("protocol unavailable");
  });
  const checkpoints = "r".repeat(240 * 1024);
  await receiver.send({
    cmd: "recording_save_checkpoints",
    callback: 1,
    error: 2,
    payload: { id: "a".repeat(32), checkpoints },
  });
  expect(receiver.postMessage.mock.calls).toEqual([[""]]);
  const signed: unknown = JSON.parse(receiver.pull(null, 0) ?? "null");
  if (!Array.isArray(signed) || typeof signed[0] !== "string" || typeof signed[1] !== "string") {
    throw new Error("missing signed descriptor");
  }
  const descriptor: string = signed[0];
  const tag: string = signed[1];
  const meta: unknown = JSON.parse(descriptor);
  if (
    typeof meta !== "object" ||
    meta === null ||
    !("ticket" in meta) ||
    typeof meta.ticket !== "string" ||
    !("size" in meta) ||
    typeof meta.size !== "number" ||
    !("headers" in meta) ||
    typeof meta.headers !== "object" ||
    meta.headers === null ||
    !("content-type" in meta.headers)
  ) {
    throw new Error("missing fallback metadata");
  }
  expect(meta.size).toBe(checkpoints.length);
  expect(meta.headers["content-type"]).toBe("application/octet-stream");
  expect(descriptor).not.toContain(key);
  expect(descriptor).not.toContain(checkpoints.slice(0, 100));
  const signing = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(key),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  async function sign(text: string) {
    return btoa(
      String.fromCharCode(
        ...new Uint8Array(
          await crypto.subtle.sign("HMAC", signing, new TextEncoder().encode(text)),
        ),
      ),
    );
  }
  expect(tag).toBe(await sign(descriptor));
  expect(receiver.pull(meta.ticket, 0)).toBeNull();
  const permit = await sign("pull:" + meta.ticket);
  let copied = "";
  for (let offset = 0; offset < meta.size; offset += 24 * 1024) {
    const chunk = atob(receiver.pull(meta.ticket, offset, permit) ?? "");
    expect(chunk.length).toBeLessThanOrEqual(24 * 1024);
    copied += chunk;
  }
  expect(copied).toBe(checkpoints);
  expect(receiver.pull(meta.ticket, -1, permit)).toBe(meta.ticket);
  expect(receiver.pull(null, 0)).toBeNull();
});
