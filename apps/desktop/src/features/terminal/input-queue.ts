// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

type InputChunk =
  | { kind: "text"; data: string }
  | { kind: "automatic"; write: () => Promise<boolean>; finish: (sent: boolean) => void }
  | { kind: "bytes"; data: Uint8Array }
  /**
   * The saved host's password, which the backend types: in turn with the
   * keys around it, never merged. `done` hears how it went.
   */
  | { kind: "secret"; seen: number; done: (error?: unknown) => void };

export interface InputSink {
  writeText(data: string): Promise<void>;
  writeBytes(data: Uint8Array): Promise<void>;
  fillPassword(seen: number): Promise<void>;
}

/**
 * Maximum UTF-8 bytes sent in a single `writeText` sink call. Kept well under
 * the 1 MiB backend IPC string cap while amortizing round trips for large
 * pastes.
 */
export const MAX_CHUNK_BYTES = 256 * 1024;

/**
 * Maximum raw bytes sent in a single `writeBytes` sink call, matching the
 * backend IPC JSON array element cap (`MAX_ARRAY_ITEMS = 65_536`) since
 * `session_write_bytes` serializes bytes as `number[]`.
 */
export const MAX_BYTE_CHUNK = 65_536;

/**
 * How far a new terminal size and input stay apart. A program that finds both
 * at once may take only the input: it misses the size, and goes on drawing for
 * the old one.
 */
export const SIZE_APART_MS = 20;

/**
 * How long a size waits for input on its way. A password manager may ask the
 * person first, and a program may read nothing for a while.
 */
export const SIZE_WAIT_MS = 250;

/**
 * Finds the longest UTF-16 prefix of `text` whose UTF-8 encoding fits within
 * `maxBytes`, without splitting a UTF-16 surrogate pair.
 */
function utf8Prefix(text: string, maxBytes: number): { index: number; bytes: number } {
  let bytes = 0;
  let i = 0;
  while (i < text.length) {
    const code = text.charCodeAt(i);
    if (code < 0x80) {
      if (bytes + 1 > maxBytes) break;
      bytes += 1;
      i += 1;
      continue;
    }
    if (code < 0x800) {
      if (bytes + 2 > maxBytes) break;
      bytes += 2;
      i += 1;
      continue;
    }
    if (code >= 0xd800 && code <= 0xdbff && i + 1 < text.length) {
      const next = text.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        if (bytes + 4 > maxBytes) break;
        bytes += 4;
        i += 2;
        continue;
      }
    }
    if (bytes + 3 > maxBytes) break;
    bytes += 3;
    i += 1;
  }
  return { index: i, bytes };
}

/**
 * Sends terminal input in order, with at most one IPC call in flight.
 *
 * Each `session_write` runs as its own task on the backend, so two calls in
 * flight can reach the shell in either order. This queue sends one call at a
 * time and merges everything typed meanwhile into the next call, splitting
 * bursts larger than `MAX_CHUNK_BYTES` so every call stays under the backend
 * IPC size limit without breaking UTF-16 surrogate pairs.
 *
 * Adjacent chunks of the same kind merge up to `MAX_CHUNK_BYTES`, except text
 * that waited for a new size; text and bytes keep their relative order. The
 * queue is an array with a head index, compacted once the consumed prefix is at
 * least half the array, so `push` and taking a chunk are O(1) amortized.
 */
export class InputQueue {
  readonly #sink: InputSink;
  readonly #onError: (error: unknown) => void;
  #pending: InputChunk[] = [];
  #head = 0;
  #inFlight = false;
  #writing = false;
  #closed = false;
  #resize: (() => Promise<void>) | undefined;
  /** A size that goes out beside input that takes long. */
  #beside: Promise<void> | undefined;
  /** When the last input went out, and the last size. */
  #typedAt = -Infinity;
  #sizedAt = -Infinity;

  constructor(sink: InputSink, onError: (error: unknown) => void) {
    this.#sink = sink;
    this.#onError = onError;
  }

  push(chunk: InputChunk): void {
    if (this.#closed) {
      if (chunk.kind === "secret") chunk.done(new Error("the pane is closed"));
      if (chunk.kind === "automatic") chunk.finish(false);
      return;
    }
    if ((chunk.kind === "text" || chunk.kind === "bytes") && chunk.data.length === 0) {
      return;
    }
    this.#pending.push(chunk);
    if (!this.#inFlight) {
      void this.#drain();
    }
  }

  /**
   * Sends a new size with `resize`, ahead of the input that waits and apart from
   * the input around it, unless that takes long. One that did not go out yet
   * is replaced.
   */
  size(resize: () => Promise<void>): void {
    if (this.#closed) return;
    this.#resize = resize;
    if (!this.#inFlight) void this.#drain();
  }

  /** Sends the size that waits. */
  async #tellSize(): Promise<void> {
    const resize = this.#resize;
    this.#resize = undefined;
    try {
      await resize?.();
    } catch (error) {
      this.#onError(error);
    }
    this.#sizedAt = performance.now();
  }

  /** Drops queued input; later pushes still go out. */
  clear(): void {
    this.#drop();
  }

  /** Drops queued input; later pushes are ignored. */
  close(): void {
    this.#closed = true;
    this.#resize = undefined;
    this.#drop();
  }

  #drop(): void {
    for (const chunk of this.#pending.slice(this.#head)) {
      if (chunk.kind === "secret") chunk.done(new Error("dropped"));
      if (chunk.kind === "automatic") chunk.finish(false);
    }
    this.#pending = [];
    this.#head = 0;
  }

  /** Whether no input waits or is on its way. */
  get idle(): boolean {
    return !this.#writing && this.#head === this.#pending.length;
  }

  get #waiting(): number {
    return this.#pending.length - this.#head;
  }

  async #drain(): Promise<void> {
    this.#inFlight = true;
    /** How many of the chunks in front waited for a size. */
    let held = 0;
    try {
      while (this.#resize || this.#head < this.#pending.length) {
        const typed = this.#head < this.#pending.length;
        // In turn when both wait: a window that is dragged must not stop input.
        const resize = typed && this.#sizedAt > this.#typedAt ? undefined : this.#resize;
        const last = resize ? this.#typedAt : this.#sizedAt;
        const early = last + SIZE_APART_MS - performance.now();
        if (early > 0) {
          // oxlint-disable-next-line no-await-in-loop -- one after the other
          await new Promise((resolve) => setTimeout(resolve, early));
          held = this.#waiting;
        } else if (resize) {
          // oxlint-disable-next-line no-await-in-loop -- one after the other
          await this.#tellSize();
          // What came meanwhile waited for it, also when the time apart is over by now.
          held = this.#waiting;
        } else {
          const before = this.#waiting;
          const next = this.#takeMerged(held > 0);
          if (!next) break;
          held = Math.max(0, held - (before - this.#waiting));
          const late = setInterval(() => {
            if (this.#resize) this.#beside = this.#tellSize();
          }, SIZE_WAIT_MS);
          this.#writing = true;
          try {
            // oxlint-disable-next-line no-await-in-loop -- sequential by design: order matters
            await this.#send(next);
          } finally {
            clearInterval(late);
            this.#writing = false;
            this.#typedAt = performance.now();
          }
          if (this.#beside) {
            // The input after it stays apart from that size too.
            // oxlint-disable-next-line no-await-in-loop -- one after the other
            await this.#beside;
            this.#beside = undefined;
            held = this.#waiting;
          }
        }
      }
    } finally {
      this.#inFlight = false;
    }
  }

  async #send(next: InputChunk): Promise<void> {
    if (next.kind === "automatic") {
      let sent = false;
      try {
        sent = await next.write();
      } catch (error) {
        this.#onError(error);
      } finally {
        next.finish(sent);
      }
      return;
    }
    if (next.kind === "secret") {
      try {
        await this.#sink.fillPassword(next.seen);
        next.done();
      } catch (error) {
        next.done(error);
      }
      return;
    }
    try {
      await (next.kind === "text"
        ? this.#sink.writeText(next.data)
        : this.#sink.writeBytes(next.data));
    } catch (error) {
      this.#onError(error);
    }
  }

  #compact(): void {
    if (this.#head === this.#pending.length) {
      this.#pending = [];
      this.#head = 0;
    } else if (this.#head * 2 >= this.#pending.length) {
      // Each element moves at most once per halving: O(1) amortized.
      this.#pending = this.#pending.slice(this.#head);
      this.#head = 0;
    }
  }

  /**
   * Removes the leading run of same-kind chunks, bounded by `MAX_CHUNK_BYTES`,
   * and returns it as one chunk. Any overflow remains at the head of the queue.
   * Text that was `held` for a size does not merge with what came after it: an
   * agent takes an Enter that comes with a paste for a part of the paste.
   */
  #takeMerged(held: boolean): InputChunk | undefined {
    const first = this.#pending[this.#head];
    if (!first) {
      return undefined;
    }
    if (first.kind === "secret" || first.kind === "automatic") {
      this.#head += 1;
      this.#compact();
      return first;
    }
    if (first.kind === "text") {
      let text = "";
      let remaining = MAX_CHUNK_BYTES;
      while (this.#head < this.#pending.length && remaining > 0) {
        const chunk = this.#pending[this.#head];
        if (chunk?.kind !== "text" || (held && text)) {
          break;
        }
        const { index, bytes } = utf8Prefix(chunk.data, remaining);
        if (index === 0) {
          break;
        }
        if (index === chunk.data.length) {
          text += chunk.data;
          remaining -= bytes;
          this.#head += 1;
        } else {
          text += chunk.data.slice(0, index);
          this.#pending[this.#head] = { kind: "text", data: chunk.data.slice(index) };
          break;
        }
      }
      this.#compact();
      return { kind: "text", data: text };
    }
    const parts: Uint8Array[] = [];
    let total = 0;
    while (this.#head < this.#pending.length && total < MAX_BYTE_CHUNK) {
      const chunk = this.#pending[this.#head];
      if (chunk?.kind !== "bytes") {
        break;
      }
      const remaining = MAX_BYTE_CHUNK - total;
      if (chunk.data.length <= remaining) {
        parts.push(chunk.data);
        total += chunk.data.length;
        this.#head += 1;
      } else {
        parts.push(chunk.data.subarray(0, remaining));
        total += remaining;
        this.#pending[this.#head] = { kind: "bytes", data: chunk.data.subarray(remaining) };
        break;
      }
    }
    this.#compact();
    if (parts.length === 1 && parts[0]) {
      return { kind: "bytes", data: parts[0] };
    }
    const bytes = new Uint8Array(total);
    let offset = 0;
    for (const part of parts) {
      bytes.set(part, offset);
      offset += part.length;
    }
    return { kind: "bytes", data: bytes };
  }
}

/**
 * xterm.js reports legacy mouse input through `onBinary` as a string whose
 * code units are bytes (0-255). Encoding it as UTF-8 would corrupt values
 * above 127, so map code units to bytes directly. O(n).
 */
export function binaryStringToBytes(data: string): Uint8Array {
  const bytes = new Uint8Array(data.length);
  for (let i = 0; i < data.length; i += 1) {
    bytes[i] = data.charCodeAt(i) & 0xff;
  }
  return bytes;
}
