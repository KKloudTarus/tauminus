// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { IBuffer, IMarker } from "@xterm/xterm";

export interface TaskPortChecker {
  readonly branch: string;
  readonly identity: string;
  verify(port: number): Promise<boolean>;
}

/** Node's listen error and Go's net.Listen error both name the failed bind endpoint. */
function diagnosticPort(line: string): number | undefined {
  const node =
    /^Error: listen EADDRINUSE: address already in use (?:127\.0\.0\.1|0\.0\.0\.0):([1-9]\d{0,4})$/u;
  const go =
    /^listen tcp (?:127\.0\.0\.1|0\.0\.0\.0):([1-9]\d{0,4}): bind: address already in use$/u;
  const digits = node.exec(line)?.[1] ?? go.exec(line)?.[1];
  const port = Number(digits);
  return port <= 65535 ? port : undefined;
}

/** Only the command's output following its C mark, bounded independently of scrollback size. */
export function failedBindPort(buffer: IBuffer, start: IMarker): number | undefined {
  if (start.isDisposed || start.line < 0 || buffer.type !== "normal") return undefined;
  const end = buffer.baseY + buffer.cursorY;
  const first = Math.max(start.line, end - 32);
  let line = "";
  for (let i = first; i <= end; i++) {
    const row = buffer.getLine(i);
    if (!row) return undefined;
    // A wrapped continuation at the window boundary cannot be the start of a diagnostic.
    if (i === first && row.isWrapped) line = " ";
    const wraps = buffer.getLine(i + 1)?.isWrapped;
    if (line.length < 256) line += row.translateToString(!wraps, 0, 256 - line.length);
    if (!wraps) {
      const port = line.length < 256 && diagnosticPort(line);
      if (port) return port;
      line = "";
    }
  }
  return undefined;
}

/** Per-pane evidence. No command or output text is retained after the synchronous screen read. */
export class TaskPortDiagnostics {
  #command: { start: IMarker; checker: TaskPortChecker } | undefined;
  #revision = 0;
  #identity: string | undefined;
  #folder: string | undefined;
  #notice: string | undefined;

  readonly #changed: () => void;
  constructor(changed: () => void) {
    this.#changed = changed;
  }

  getNotice = () => this.#notice;

  start(
    folder: string | undefined,
    checker: TaskPortChecker | undefined,
    mark: () => IMarker | undefined,
  ) {
    this.#revision++;
    this.#command?.start.dispose();
    this.#command = undefined;
    this.#folder = folder;
    if (this.#identity !== checker?.identity) this.#publish(undefined);
    this.#identity = checker?.identity;
    const start = checker && mark();
    if (checker && start) this.#command = { start, checker };
  }

  end(data: string, buffer: IBuffer) {
    const command = this.#command;
    this.#command = undefined;
    if (!command) return;
    const failed = /^D;[1-9]\d{0,2}(?:;|$)/u.test(data);
    const port = failed && failedBindPort(buffer, command.start);
    command.start.dispose();
    if (!port) return;
    const revision = this.#revision;
    void command.checker
      .verify(port)
      .then((busy) => {
        if (this.#revision === revision)
          this.#publish(
            busy
              ? `127.0.0.1:${port} was in use after the failed command in ${command.checker.branch}. Local worktrees share this port.`
              : undefined,
          );
      })
      .catch(() => {});
  }

  prompt(folder: string | undefined) {
    if (this.#folder && this.#folder !== folder) this.reset();
  }

  reset() {
    this.#revision++;
    this.#command?.start.dispose();
    this.#command = undefined;
    this.#identity = undefined;
    this.#folder = undefined;
    this.#publish(undefined);
  }

  #publish(notice: string | undefined) {
    if (this.#notice === notice) return;
    this.#notice = notice;
    this.#changed();
  }
}
