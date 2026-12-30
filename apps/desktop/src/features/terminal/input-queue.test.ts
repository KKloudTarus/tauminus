// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  InputQueue,
  type InputSink,
  MAX_BYTE_CHUNK,
  MAX_CHUNK_BYTES,
  SIZE_APART_MS,
  SIZE_WAIT_MS,
  binaryStringToBytes,
} from "./input-queue.ts";

/** A sink whose calls resolve only when the test says so. */
class ManualSink implements InputSink {
  calls: (
    | { kind: "text"; data: string }
    | { kind: "bytes"; data: number[] }
    | { kind: "secret"; data: string }
  )[] = [];
  #resolvers: (() => void)[] = [];
  failNext = false;
  inFlight = 0;
  maxInFlight = 0;

  writeText(data: string): Promise<void> {
    return this.#record({ kind: "text", data });
  }

  writeBytes(data: Uint8Array): Promise<void> {
    return this.#record({ kind: "bytes", data: [...data] });
  }

  fillPassword(seen: number): Promise<void> {
    return this.#record({ kind: "secret", data: String(seen) });
  }

  #record(call: (typeof this.calls)[number]): Promise<void> {
    this.calls.push(call);
    this.inFlight += 1;
    this.maxInFlight = Math.max(this.maxInFlight, this.inFlight);
    const fail = this.failNext;
    this.failNext = false;
    return new Promise((resolve, reject) => {
      this.#resolvers.push(() => {
        this.inFlight -= 1;
        if (fail) {
          reject(new Error("write failed"));
        } else {
          resolve();
        }
      });
    });
  }

  get pendingCount(): number {
    return this.#resolvers.length;
  }

  async complete(): Promise<void> {
    this.#resolvers.shift()?.();
    await Promise.resolve();
    await Promise.resolve();
  }
}

function hasLoneSurrogate(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < value.length ? value.charCodeAt(i + 1) : 0;
      if (next < 0xdc00 || next > 0xdfff) return true;
      i += 1;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return true;
    }
  }
  return false;
}

const text = (data: string) => ({ kind: "text", data }) as const;
const bytes = (...values: number[]) => ({ kind: "bytes", data: new Uint8Array(values) }) as const;

/** The page is busy for longer than the time apart, as a long task makes it. */
function busy() {
  const end = performance.now() + SIZE_APART_MS + 15;
  while (performance.now() < end);
}

/** A queue that notes what goes out, and when. */
function noted() {
  const start = performance.now();
  const sent: [string, number][] = [];
  const note = async (what: string) => {
    sent.push([what, performance.now() - start]);
  };
  const onError = vi.fn<(error: unknown) => void>();
  const queue = new InputQueue(
    { writeText: note, writeBytes: async () => {}, fillPassword: async () => {} },
    onError,
  );
  const size = (cols: number) => queue.size(() => note(`size ${cols}`));
  return { queue, sent, size, onError };
}

describe("InputQueue", () => {
  it("holds an automatic write between manual writes and reports its admission result", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const write = vi.fn<() => Promise<boolean>>(async () => {
      await sink.writeText("automatic");
      return false;
    });
    const finish = vi.fn<(sent: boolean) => void>();
    queue.push(text("before"));
    queue.push({ kind: "automatic", write, finish });
    queue.push(text("after"));
    expect(write).not.toHaveBeenCalled();
    await sink.complete();
    expect(sink.calls).toEqual([text("before"), text("automatic")]);
    expect(finish).not.toHaveBeenCalled();
    await sink.complete();
    expect(finish.mock.calls).toEqual([[false]]);
    expect(sink.calls.at(-1)).toEqual(text("after"));
    await sink.complete();
    expect(queue.idle).toBe(true);
  });

  it("settles automatic writes dropped by clear, close, and pushes after close", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const write = vi.fn<() => Promise<boolean>>(async () => true);
    const finishes = [
      vi.fn<(sent: boolean) => void>(),
      vi.fn<(sent: boolean) => void>(),
      vi.fn<(sent: boolean) => void>(),
    ] as const;
    queue.push(text("pending"));
    queue.push({ kind: "automatic", write, finish: finishes[0] });
    queue.clear();
    queue.push({ kind: "automatic", write, finish: finishes[1] });
    queue.close();
    queue.push({ kind: "automatic", write, finish: finishes[2] });
    await sink.complete();
    for (const finish of finishes) expect(finish.mock.calls).toEqual([[false]]);
    expect(write).not.toHaveBeenCalled();
  });

  describe("with a new size", () => {
    beforeEach(() => vi.useFakeTimers());
    afterEach(() => vi.useRealTimers());

    it("sends it at once, and the input after it once it settled", async () => {
      const { queue, sent, size } = noted();
      size(90);
      expect(sent).toEqual([["size 90", 0]]);
      queue.push(text("a"));
      queue.push(text("b"));
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS - 1);
      expect(sent).toHaveLength(1);
      expect(queue.idle).toBe(false);
      await vi.advanceTimersByTimeAsync(1);
      expect(sent).toEqual([
        ["size 90", 0],
        ["a", SIZE_APART_MS],
        ["b", SIZE_APART_MS],
      ]);
      expect(queue.idle).toBe(true);
      // Long after it nothing waits.
      await vi.advanceTimersByTimeAsync(1000);
      queue.push(text("c"));
      expect(sent.at(-1)).toEqual(["c", SIZE_APART_MS + 1000]);
    });

    it("sends what waited for it as it came, a paste and its Enter apart", async () => {
      const { queue, sent, size } = noted();
      size(90);
      queue.push(text("one\rtwo"));
      queue.push(text("\r"));
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS);
      // The same after a size that waited itself.
      queue.push(text("a"));
      size(80);
      queue.push(text("b"));
      queue.push(text("three"));
      queue.push(text("\r"));
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS * 3);
      expect(sent.map(([what]) => what)).toEqual([
        "size 90",
        "one\rtwo",
        "\r",
        "a",
        "size 80",
        "b",
        "three",
        "\r",
      ]);
      // Also a paste that takes more than one write.
      await vi.advanceTimersByTimeAsync(1000);
      size(70);
      queue.push(text("x".repeat(2 * MAX_CHUNK_BYTES + 1)));
      queue.push(text("\r"));
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS * 2);
      const lengths = sent.slice(-4).map(([what]) => what.length);
      expect(lengths).toEqual([MAX_CHUNK_BYTES, MAX_CHUNK_BYTES, 1, 1]);
      expect(sent.at(-1)?.[0]).toBe("\r");
    });

    it("holds it back after input that just went out", async () => {
      const { queue, sent, size } = noted();
      queue.push(text("a"));
      size(90);
      // It is no input that waits.
      expect(queue.idle).toBe(false);
      await vi.advanceTimersByTimeAsync(0);
      expect(queue.idle).toBe(true);
      expect(sent).toEqual([["a", 0]]);
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS);
      expect(sent).toEqual([
        ["a", 0],
        ["size 90", SIZE_APART_MS],
      ]);
    });

    it("sends only the newest that waits, and takes turns with input", async () => {
      const { queue, sent, size } = noted();
      size(90);
      queue.push(text("a"));
      // A window that is dragged: a new size every few milliseconds.
      for (let cols = 89; cols > 80; cols -= 1) {
        size(cols);
        // oxlint-disable-next-line no-await-in-loop -- one step after the other
        await vi.advanceTimersByTimeAsync(SIZE_APART_MS / 5);
      }
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS * 2);
      expect(sent.map(([what]) => what)).toEqual(["size 90", "a", "size 81"]);
      expect(sent[1]?.[1]).toBe(SIZE_APART_MS);
      expect(sent[2]![1] - sent[1]![1]).toBeGreaterThanOrEqual(SIZE_APART_MS);
    });

    it("does not wait until all input is out", async () => {
      const { queue, sent, size } = noted();
      queue.push(text("a"));
      queue.push({
        kind: "automatic",
        write: async () => {
          sent.push(["b", 0]);
          return true;
        },
        finish: () => {},
      });
      size(90);
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS * 2);
      expect(sent.map(([what]) => what)).toEqual(["a", "size 90", "b"]);
      // Nothing runs on that could send a size beside later input.
      expect(vi.getTimerCount()).toBe(0);
    });

    it("keeps it when input is dropped, and not once the pane is closed", async () => {
      const { queue, sent, size, onError } = noted();
      queue.push(text("a"));
      queue.push(text("dropped"));
      size(90);
      queue.clear();
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS);
      expect(sent.map(([what]) => what)).toEqual(["a", "size 90"]);
      queue.push(text("b"));
      size(80);
      queue.close();
      size(70);
      await vi.advanceTimersByTimeAsync(1000);
      expect(sent.map(([what]) => what)).toEqual(["a", "size 90"]);
      expect(onError).not.toHaveBeenCalled();
    });

    it("does not wait for input that takes long, as a password manager may", async () => {
      const { queue, sent, size } = noted();
      let answered!: () => void;
      const write = () => new Promise<boolean>((resolve) => (answered = () => resolve(true)));
      queue.push({ kind: "automatic", write, finish: () => {} });
      size(90);
      await vi.advanceTimersByTimeAsync(SIZE_WAIT_MS - 50);
      expect(sent).toEqual([]);
      size(80);
      await vi.advanceTimersByTimeAsync(50);
      expect(sent).toEqual([["size 80", SIZE_WAIT_MS]]);
      size(70);
      await vi.advanceTimersByTimeAsync(SIZE_WAIT_MS);
      expect(sent.at(-1)).toEqual(["size 70", SIZE_WAIT_MS * 2]);
      // The input after it goes out as ever.
      queue.push(text("a"));
      await vi.advanceTimersByTimeAsync(1000);
      expect(sent).toHaveLength(2);
      answered();
      await vi.advanceTimersByTimeAsync(0);
      expect(sent.at(-1)?.[0]).toBe("a");
      expect(queue.idle).toBe(true);
    });

    it("stays apart from input that went out only just before the limit", async () => {
      const { queue, sent, size } = noted();
      const slow = SIZE_WAIT_MS - SIZE_APART_MS - 5;
      const out = vi.fn<() => void>();
      queue.size(() => new Promise((resolve) => setTimeout(resolve, slow)));
      queue.push({
        kind: "automatic",
        write: () => {
          out();
          return new Promise((resolve) => setTimeout(resolve, 10, true));
        },
        finish: () => {},
      });
      size(80);
      await vi.advanceTimersByTimeAsync(slow + SIZE_APART_MS);
      expect(out).toHaveBeenCalledOnce();
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS + 10);
      expect(sent).toEqual([["size 80", slow + SIZE_APART_MS * 2 + 10]]);
    });

    it("holds input back until a size sent beside slow input is out", async () => {
      const { queue, sent } = noted();
      queue.push({
        kind: "automatic",
        write: () => new Promise((resolve) => setTimeout(resolve, 300, true)),
        finish: () => {},
      });
      queue.size(() => new Promise((resolve) => setTimeout(resolve, 200)));
      queue.push(text("a"));
      await vi.advanceTimersByTimeAsync(1000);
      expect(sent).toEqual([["a", SIZE_WAIT_MS + 200 + SIZE_APART_MS]]);
    });

    it("goes on after one that failed", async () => {
      const { queue, sent, onError } = noted();
      const failure = new Error("resize failed");
      queue.size(() => Promise.reject(failure));
      queue.push(text("a"));
      await vi.advanceTimersByTimeAsync(SIZE_APART_MS);
      expect(onError.mock.calls).toEqual([[failure]]);
      expect(sent.map(([what]) => what)).toEqual(["a"]);
    });

    it("sends a paste and its Enter apart after a size sent beside slow input", async () => {
      const { queue, sent, size } = noted();
      queue.push({
        kind: "automatic",
        write: () => new Promise((resolve) => setTimeout(resolve, SIZE_WAIT_MS + 50, true)),
        finish: () => {},
      });
      size(90);
      await vi.advanceTimersByTimeAsync(100);
      queue.push(text("one\rtwo"));
      queue.push(text("\r"));
      // The size went out beside, longer ago than the time apart once the slow input is done.
      await vi.advanceTimersByTimeAsync(1000);
      expect(sent).toEqual([
        ["size 90", SIZE_WAIT_MS],
        ["one\rtwo", SIZE_WAIT_MS + 50],
        ["\r", SIZE_WAIT_MS + 50],
      ]);
      expect(queue.idle).toBe(true);
    });
  });

  it("sends a paste and its Enter apart that waited for a size, though the page was busy as it went out", async () => {
    const { queue, sent } = noted();
    const resize = vi.fn<() => Promise<void>>(
      () =>
        new Promise((resolve) =>
          setTimeout(() => {
            resolve();
            queueMicrotask(busy);
          }, 5),
        ),
    );
    queue.size(resize);
    queue.push(text("one\rtwo"));
    queue.push(text("\r"));
    await vi.waitFor(() => expect(queue.idle).toBe(true));
    expect(resize).toHaveBeenCalledOnce();
    expect(sent.map(([what]) => what)).toEqual(["one\rtwo", "\r"]);
  });

  it("keeps one write in flight and merges what arrives meanwhile", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    queue.push(text("l"));
    queue.push(text("s"));
    queue.push(text("\r"));
    expect(sink.calls).toEqual([{ kind: "text", data: "l" }]);

    await sink.complete();
    expect(sink.calls).toEqual([
      { kind: "text", data: "l" },
      { kind: "text", data: "s\r" },
    ]);
    await sink.complete();
    expect(queue.idle).toBe(true);
  });

  it("preserves order between text and bytes", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    queue.push(text("a"));
    queue.push(bytes(0x1b, 0xff));
    queue.push(bytes(0x80));
    queue.push(text("b"));
    for (let i = 0; i < 3; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each write completes in order
      await sink.complete();
    }
    expect(sink.calls).toEqual([
      { kind: "text", data: "a" },
      { kind: "bytes", data: [0x1b, 0xff, 0x80] },
      { kind: "text", data: "b" },
    ]);
  });

  it("reports a failed write and keeps sending later input", async () => {
    const sink = new ManualSink();
    const onError = vi.fn<(error: unknown) => void>();
    const queue = new InputQueue(sink, onError);
    sink.failNext = true;
    queue.push(text("x"));
    queue.push(text("y"));
    await sink.complete();
    expect(onError).toHaveBeenCalledOnce();
    expect(sink.calls.at(-1)).toEqual({ kind: "text", data: "y" });
  });

  it("ignores empty chunks and input after close", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    queue.push(text(""));
    expect(sink.calls).toEqual([]);
    queue.push(text("a"));
    queue.push(text("b"));
    queue.close();
    queue.push(text("c"));
    await sink.complete();
    expect(sink.calls).toEqual([{ kind: "text", data: "a" }]);
  });

  it("splits a 2 MiB ASCII paste into chunks under 1 MiB with one write in flight", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const encoder = new TextEncoder();
    const twoMiB = 2 * 1024 * 1024;
    const payload = "A".repeat(twoMiB);

    queue.push(text(payload));
    expect(sink.calls).toHaveLength(1);
    expect(sink.inFlight).toBe(1);

    while (sink.pendingCount > 0) {
      // oxlint-disable-next-line no-await-in-loop -- draining serialized writes one at a time
      await sink.complete();
    }

    expect(queue.idle).toBe(true);
    expect(sink.maxInFlight).toBe(1);
    expect(sink.calls.length).toBeGreaterThan(1);

    let reassembled = "";
    for (const call of sink.calls) {
      expect(call.kind).toBe("text");
      if (call.kind !== "text") continue;
      const utf8Bytes = encoder.encode(call.data).byteLength;
      expect(utf8Bytes).toBeGreaterThan(0);
      expect(utf8Bytes).toBeLessThanOrEqual(MAX_CHUNK_BYTES);
      expect(utf8Bytes).toBeLessThan(1024 * 1024);
      reassembled += call.data;
    }
    expect(reassembled).toBe(payload);
  });

  it("caps coalesced bursts pushed while a write is in flight under 1 MiB", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const encoder = new TextEncoder();
    const part = "B".repeat(200 * 1024);

    queue.push(text("head"));
    // Queue 7 * 200 KiB = 1.4 MiB while "head" is in flight.
    for (let i = 0; i < 7; i += 1) {
      queue.push(text(part));
    }

    while (sink.pendingCount > 0) {
      // oxlint-disable-next-line no-await-in-loop -- draining serialized writes one at a time
      await sink.complete();
    }

    expect(queue.idle).toBe(true);
    expect(sink.maxInFlight).toBe(1);
    let reassembled = "";
    for (const call of sink.calls) {
      expect(call.kind).toBe("text");
      if (call.kind !== "text") continue;
      const utf8Bytes = encoder.encode(call.data).byteLength;
      expect(utf8Bytes).toBeLessThanOrEqual(MAX_CHUNK_BYTES);
      expect(utf8Bytes).toBeLessThan(1024 * 1024);
      reassembled += call.data;
    }
    expect(reassembled).toBe(`head${part.repeat(7)}`);
  });

  it("never splits UTF-16 surrogate pairs or corrupts multi-byte UTF-8 across chunk boundaries", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const encoder = new TextEncoder();
    // Misalign by 1 ASCII byte so 4-byte emoji and 3-byte CJK code points
    // straddle MAX_CHUNK_BYTES boundaries.
    const emojiBlock = "🚀".repeat(Math.ceil(MAX_CHUNK_BYTES / 4) + 5);
    const cjkBlock = "漢".repeat(Math.ceil(MAX_CHUNK_BYTES / 3) + 5);
    const twoByteBlock = "é".repeat(Math.ceil(MAX_CHUNK_BYTES / 2) + 5);
    const payload = `x${emojiBlock}y${cjkBlock}z${twoByteBlock}`;

    queue.push(text(payload));
    while (sink.pendingCount > 0) {
      // oxlint-disable-next-line no-await-in-loop -- draining serialized writes one at a time
      await sink.complete();
    }

    expect(queue.idle).toBe(true);
    expect(sink.maxInFlight).toBe(1);
    expect(sink.calls.length).toBeGreaterThanOrEqual(4);

    let reassembled = "";
    for (const call of sink.calls) {
      expect(call.kind).toBe("text");
      if (call.kind !== "text") continue;
      expect(hasLoneSurrogate(call.data)).toBe(false);
      const utf8Bytes = encoder.encode(call.data).byteLength;
      expect(utf8Bytes).toBeGreaterThan(0);
      expect(utf8Bytes).toBeLessThanOrEqual(MAX_CHUNK_BYTES);
      expect(utf8Bytes).toBeLessThan(1024 * 1024);
      reassembled += call.data;
    }
    expect(reassembled).toBe(payload);
  });

  it("splits large byte writes under MAX_BYTE_CHUNK with one write in flight", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const payload = new Uint8Array(MAX_BYTE_CHUNK * 2 + 123);
    for (let i = 0; i < payload.length; i += 1) {
      payload[i] = i & 0xff;
    }

    queue.push({ kind: "bytes", data: payload });
    expect(sink.calls).toHaveLength(1);
    await sink.complete();
    await sink.complete();
    await sink.complete();
    expect(queue.idle).toBe(true);

    expect(sink.maxInFlight).toBe(1);
    expect(sink.calls).toHaveLength(3);
    const reassembled = new Uint8Array(payload.length);
    let offset = 0;
    for (const call of sink.calls) {
      expect(call.kind).toBe("bytes");
      if (call.kind !== "bytes") continue;
      expect(call.data.length).toBeLessThanOrEqual(MAX_BYTE_CHUNK);
      reassembled.set(call.data, offset);
      offset += call.data.length;
    }
    expect(reassembled).toEqual(payload);
  });

  it("drops remaining pieces of a large paste when clear is called mid-flight", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    queue.push(text("Z".repeat(MAX_CHUNK_BYTES * 3)));
    expect(sink.calls).toHaveLength(1);
    queue.clear();
    await sink.complete();
    expect(queue.idle).toBe(true);
    expect(sink.calls).toHaveLength(1);
  });
});

describe("binaryStringToBytes", () => {
  it("maps code units to bytes without UTF-8 encoding", () => {
    expect([...binaryStringToBytes("\x1b[M\xff\x80")]).toEqual([0x1b, 0x5b, 0x4d, 0xff, 0x80]);
  });

  it("returns an empty array for an empty string", () => {
    expect(binaryStringToBytes("")).toHaveLength(0);
  });

  it("sends a fill in turn with the keys around it, never merged, and says how it went", async () => {
    const sink = new ManualSink();
    const queue = new InputQueue(sink, vi.fn<(error: unknown) => void>());
    const outcomes: string[] = [];
    queue.push(text("a"));
    queue.push({ kind: "secret", seen: 7, done: (e) => outcomes.push(e ? "failed" : "ok") });
    queue.push(text("b"));
    queue.push(text("c"));
    await sink.complete();
    await sink.complete();
    await sink.complete();
    expect(sink.calls).toEqual([text("a"), { kind: "secret", data: "7" }, text("bc")]);
    expect(outcomes).toEqual(["ok"]);
    // Dropped before it went: it hears that too.
    sink.failNext = false;
    queue.push(text("x"));
    queue.push({ kind: "secret", seen: 9, done: (e) => outcomes.push(e ? "dropped" : "ok") });
    queue.clear();
    await sink.complete();
    expect(outcomes).toEqual(["ok", "dropped"]);
  });
});
