// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { GuardClass, GuardFinding, GuardVerdict } from "@/ipc/index.ts";

import {
  type Marker,
  type Screen,
  SECRET_PROMPT,
  SUBMIT,
  afterPrompts,
  readLine,
} from "./screen-line.ts";

/** Where the guard's answers come from: the saved host behind a terminal. */
export interface GuardSource {
  /** Whether commands are checked now. Follows the host's tags and settings. */
  active(): boolean;
  /** Whether the host carries the `prod` tag now. */
  prod(): boolean;
  /** The host's name as the host list shows it now: what the user types to confirm. */
  name(): string;
  subscribe(listener: () => void): () => void;
  /** Checks several readings of one line in one call; `incomplete` comes from the first. */
  check(lines: string[]): Promise<GuardVerdict>;
}

/** What the user is asked to confirm. */
export interface GuardRequest {
  readonly kind: "command" | "paste";
  /** The exact text: the command line as the screen shows it, or the paste. */
  readonly text: string;
  readonly findings: readonly GuardFinding[];
  /** The host's name when the question was asked. */
  readonly host: string;
  /**
   * The verdict is high impact (ADR 0006): a finding on a host tagged
   * `prod`. The user types the host's name to run it.
   */
  readonly typed: boolean;
}

export interface GuardDelivery {
  send(data: string): Promise<boolean>;
  drop(): void;
}

type GuardSend = (data: string, accepted?: () => void) => Promise<void>;

interface GuardHost {
  send(data: string): void;
  screen(): Screen;
  /** Marks the cursor's row. */
  mark(): Marker | undefined;
  /** Asks the user; true runs the command or the paste. */
  ask(request: GuardRequest): Promise<boolean>;
  /** Counts the times the terminal finished parsing output. */
  parsed(): number;
  /** Identity of the latest primary shell prompt, when the shell supplies one. */
  promptMarker?(): object | undefined;
  /** Whether the shell's current primary prompt has an empty input line. */
  emptyPrompt?(): boolean;
  /** Resolves true at the next parse, or false after `ms`. */
  nextParse(ms: number): Promise<boolean>;
}

/** Where the user started typing: after the prompt. */
interface Anchor {
  readonly marker: Marker | undefined;
  readonly x: number;
  readonly buffer: Screen["type"];
}

/** Ctrl+X Ctrl+E: bash and zsh open the line in an editor and run what it saves. */
const EDIT_PREFIX = "\u0018";
const EDIT_KEY = "\u0005";
/** Escape then `v` does the same in vi editing mode. */
const VI_EDIT = "v";
/** Alt+#: bash comments the line out, or with an argument back in, and runs it. */
const COMMENT_AND_RUN = "\u001b#";
/** How long a check may take before the user is asked instead. */
export const CHECK_TIMEOUT_MS = 3000;
/** Most texts one check sends; the backend accepts no more. */
const MAX_READINGS = 8;

const INTERRUPT = "\u0003";
const ERASE = new Set(["\u007f", "\b"]);
const KILL_LINE = "\u0015";
const KILL_WORD = "\u0017";
/**
 * How long Enter waits for the echo of the keys before it, when none has
 * arrived: on a slow link the screen lags the shell's line, and the screen
 * is what gets checked.
 */
export const ECHO_WAIT_MS = 500;
/** A gap in output this long ends a burst of echo. */
const ECHO_QUIET_MS = 30;
const PASTE_START = "\u001b[200~";
const PASTE_END = "\u001b[201~";

/** Classes from least to most asked, as the domain orders them. */
const RANK: Record<GuardClass, number> = { clean: 0, ask: 1, unread: 2, highImpact: 3 };

/**
 * The class `findings` give on a host with or without the `prod` tag, as
 * the domain's `VerdictClass::of` gives it: the pane's own findings
 * (`unchecked`, `edit-and-run`, ...) count as the backend's do. O(f).
 */
export function classOf(findings: readonly GuardFinding[], prod: boolean): GuardClass {
  if (findings.length === 0) return "clean";
  if (prod) return "highImpact";
  return findings.some((f) => f.rule === "unreadable" || f.rule === UNCHECKED.rule)
    ? "unread"
    : "ask";
}

/** The class that asks more. */
function higher(a: GuardClass, b: GuardClass): GuardClass {
  return RANK[a] >= RANK[b] ? a : b;
}

/** Shown when the backend could not check a line; the user decides. */
const UNCHECKED: GuardFinding = {
  rule: "unchecked",
  reason: "could not be checked",
  command: "",
};
const EDIT: GuardFinding = {
  rule: "edit-and-run",
  reason: "opens the line in an editor, and what the editor saves runs without a check",
  command: "",
};
const COMMENTED: GuardFinding = {
  rule: "comment-and-run",
  reason: "toggles a comment on the line and runs it",
  command: "",
};
const CONTROLS: GuardFinding = {
  rule: "control-characters",
  reason: "holds control characters, such as Ctrl+C or Escape, that the shell reads as keys",
  command: "",
};

/**
 * The prod guard in the terminal: holds back a submitted line until the
 * backend has checked it, and asks the user when the check finds a reason.
 *
 * The line is read from the screen, not rebuilt from keystrokes, so history
 * recall, completion, and editing keys all count: it runs from where the
 * user started typing to the end of the cursor's wrapped line. When that
 * start is lost, the whole line is read, prompt included, and both are
 * checked. A line the shell will continue (an open quote, a trailing `|`)
 * is kept and checked again with the next one.
 *
 * The rows with text right below the cursor's line are checked too: a
 * recalled multi-line command may run on past the cursor.
 *
 * On a slow link the screen lags: Enter waits up to 500 ms for the echo of
 * the keys before it, and the printable keys typed since the prompt are
 * checked as well, so a line typed faster than it echoes is still seen.
 *
 * Input stays in order: while a check or a question is pending, later input
 * waits behind it. A multi-line paste always asks, with its findings.
 */
export class CommandGuard {
  readonly #source: GuardSource;
  readonly #host: GuardHost;
  #tail: Promise<void> = Promise.resolve();
  #queued = 0;
  #anchor: Anchor | undefined;
  /** Lines the shell is still waiting to complete. */
  #pending = "";
  /** Printable keys typed since the prompt, while only such keys and erasing were used. */
  #typed = "";
  #typedValid = true;
  /** `parsed()` when the last key went out; equal means its echo has not arrived. */
  #sentParse: number | undefined;
  #lastKey = "";
  #disposed = false;
  #uncheckedLine: { prompt: object | undefined; submitted: boolean } | undefined;
  /** Counts interrupts: input queued before one is dropped, as the shell would drop it. */
  #epoch = 0;
  readonly #deliveries = new Set<GuardDelivery>();

  constructor(source: GuardSource, host: GuardHost) {
    this.#source = source;
    this.#host = host;
  }

  /** Whether a check or confirmation is currently queued in this guard. */
  get pending(): boolean {
    return this.#queued > 0;
  }

  /** An unguarded write may have edited or continued a command without echo. */
  get uncheckedLine(): boolean {
    if (!this.#uncheckedLine) return false;
    const current = this.#host.promptMarker?.();
    // Recheck the evidence at delivery as well as before opening confirmation.
    return !(
      this.#uncheckedLine.submitted &&
      current &&
      current !== this.#uncheckedLine.prompt &&
      this.#host.emptyPrompt?.()
    );
  }

  #noteUnchecked(data: string): void {
    this.#forget();
    this.#uncheckedLine =
      data === INTERRUPT
        ? undefined
        : { prompt: this.#host.promptMarker?.(), submitted: SUBMIT.has(data) };
  }

  /** Input from the terminal: keystrokes, pastes, and terminal replies. */
  input(
    data: string,
    onSent?: () => void,
    delivery?: GuardDelivery,
    snippetAsk?: GuardHost["ask"],
    forcePaste = false,
  ): void {
    if (this.#disposed) {
      delivery?.drop();
      return;
    }
    if (this.#queued === 0 && !this.#source.active() && !(snippetAsk && this.#source.prod())) {
      if (delivery) {
        void delivery.send(data).then((sent) => {
          if (sent) {
            this.#noteUnchecked(data);
            onSent?.();
          }
        });
      } else {
        this.#noteUnchecked(data);
        this.#host.send(data);
        onSent?.();
      }
      return;
    }
    if (delivery) this.#deliveries.add(delivery);
    const epoch = this.#epoch;
    const send: GuardSend = async (text, accepted) => {
      if (delivery) {
        if (
          !this.#deliveries.delete(delivery) ||
          !(await delivery.send(text)) ||
          epoch !== this.#epoch
        )
          return;
        accepted?.();
      } else {
        accepted?.();
        this.#host.send(text);
      }
      onSent?.();
    };
    this.#queued += 1;
    this.#tail = this.#tail
      .then(() =>
        epoch === this.#epoch ? this.#handle(data, send, snippetAsk, forcePaste) : undefined,
      )
      .catch((error: unknown) => console.error("prod guard failed:", errorKind(error)))
      .finally(() => {
        this.#queued -= 1;
        if (delivery && this.#deliveries.delete(delivery)) delivery.drop();
      });
  }

  #cancelPending(): void {
    this.#epoch += 1;
    for (const delivery of this.#deliveries) delivery.drop();
    this.#deliveries.clear();
  }

  /**
   * Ctrl+C at once, ahead of any input waiting on a check: the shell
   * clears the line, so what waited is dropped, not sent after it. A
   * question already shown stays for the user to answer.
   */
  interrupt(delivery?: GuardDelivery): void {
    if (this.#disposed) {
      delivery?.drop();
      return;
    }
    this.#cancelPending();
    if (delivery) {
      const epoch = this.#epoch;
      const sent = delivery.send(INTERRUPT).then((accepted) => {
        if (accepted && this.#epoch === epoch) this.#noteUnchecked(INTERRUPT);
      });
      this.#tail = Promise.all([this.#tail, sent]).then(() => {});
    } else {
      this.#noteUnchecked(INTERRUPT);
      this.#host.send(INTERRUPT);
    }
  }

  /**
   * The session went away: input waiting on a check is dropped and the
   * typed line forgotten, as for Ctrl+C, but nothing is sent.
   */
  reset(): void {
    if (this.#disposed) return;
    this.#cancelPending();
    this.#noteUnchecked(INTERRUPT);
  }

  /** Settles when every input so far has been sent or dropped. For tests. */
  settled(): Promise<void> {
    return this.#tail;
  }

  dispose(): void {
    this.#disposed = true;
    this.#cancelPending();
    this.#forget();
  }

  async #handle(
    data: string,
    send: GuardSend,
    snippetAsk?: GuardHost["ask"],
    forcePaste = false,
  ): Promise<void> {
    if (this.#disposed) return;
    if (snippetAsk && (this.#source.active() || this.#source.prod())) {
      if (!this.uncheckedLine) await this.#paste(data, send, snippetAsk);
      return;
    }
    if (!this.#source.active()) {
      await send(data, () => this.#noteUnchecked(data));
      return;
    }
    const edits =
      (data === EDIT_KEY && this.#lastKey === EDIT_PREFIX) ||
      (data === VI_EDIT && this.#lastKey === "\u001b") ||
      data === `\u001b${VI_EDIT}`;
    if (!forcePaste && (SUBMIT.has(data) || edits || data === COMMENT_AND_RUN)) {
      const always = edits ? [EDIT] : data === COMMENT_AND_RUN ? [COMMENTED] : [];
      await this.#submit(data, always, send);
    } else if (forcePaste || pasted(unbracketed(data))) {
      await this.#paste(data, send);
    } else {
      if (data === INTERRUPT) await send(data, () => this.#forget());
      else await this.#sendKeys(data, send, () => this.#type(data));
    }
  }

  /** Capture the line before its echo arrives, and track only keys the shell accepted. */
  async #sendKeys(data: string, send: GuardSend, track: () => void): Promise<void> {
    const anchor = this.#anchor ? undefined : this.#mark();
    const parsed = this.#host.parsed();
    let kept = false;
    try {
      await send(data, () => {
        this.#anchor ??= anchor;
        kept = true;
        this.#lastKey = data;
        this.#sentParse = parsed;
        track();
      });
    } finally {
      if (!kept) anchor?.marker?.dispose();
    }
  }

  /** Follows the keys a line editor treats alike; anything else makes the copy unusable. */
  #type(data: string): void {
    if (ERASE.has(data)) {
      this.#typed = Array.from(this.#typed).slice(0, -1).join("");
    } else if (data === KILL_LINE) {
      this.#typed = "";
    } else if (data === KILL_WORD) {
      this.#typed = this.#typed.replace(/\S*\s*$/u, "");
    } else if (data !== "" && !ANY_CONTROL.test(data)) {
      this.#typed += data;
    } else {
      this.#typedValid = false;
    }
  }

  /** Waits for the echo of the last key, then for its burst to end. At most about 0.8 s. */
  async #settle(): Promise<void> {
    if (this.#sentParse === undefined || this.#host.parsed() !== this.#sentParse) return;
    if (!(await this.#host.nextParse(ECHO_WAIT_MS))) return;
    for (let burst = 0; burst < 10; burst += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each wait depends on the one before
      if (!(await this.#host.nextParse(ECHO_QUIET_MS))) return;
    }
  }

  /** `always` are findings that ask whatever the check says. */
  async #submit(key: string, always: GuardFinding[], send: GuardSend): Promise<void> {
    const epoch = this.#epoch;
    await this.#settle();
    if (this.#disposed || epoch !== this.#epoch) return;
    const { anchored, whole, below } = readLine(this.#host.screen(), this.#anchorPosition());
    // A secret typed at a prompt that hides it: only printable keys, none of
    // them shown even after the echo wait. Recalled or pasted lines, which
    // could be commands typed before the prompt redrew, are still checked.
    const secret =
      always.length === 0 &&
      anchored === "" &&
      this.#typedValid &&
      this.#typed !== "" &&
      SECRET_PROMPT.test(whole);
    if (secret) {
      await send(key, () => this.#forget());
      return;
    }
    const prefix = this.#pending ? `${this.#pending}\n` : "";
    const text = prefix + anchored;
    const typed = this.#typedValid && this.#typed.trim() !== "" ? prefix + this.#typed : "";
    // The first candidate decides whether the shell waits for more.
    // Without a start of typing, what follows each prompt ending stands in
    // for it; with one, those endings would be read out of quoted text.
    const lost = this.#anchorPosition() === undefined ? afterPrompts(whole) : [];
    const candidates = [...new Set([text, whole, below, typed, ...lost])]
      .filter((c) => c.trim() !== "")
      .slice(0, MAX_READINGS);
    const [first] = candidates;
    if (first === undefined && always.length === 0) {
      await send(key, () => this.#forget());
      return;
    }
    const verdict = await this.#check(candidates);
    // Ctrl+C while it was checked: the line is gone, so nothing is asked or sent.
    if (this.#disposed || epoch !== this.#epoch) return;
    const findings = merge([...always, ...verdict.findings]);
    if (
      findings.length > 0 &&
      !(await this.#host.ask(this.#request("command", first ?? "", findings, verdict.class)))
    ) {
      // The line stays on screen for the user to edit or clear.
      return;
    }
    // Ctrl+C while the question was open cleared the line it was about.
    if (this.#disposed || epoch !== this.#epoch) return;
    const pending = first !== undefined && verdict.incomplete ? first : "";
    await send(key, () => {
      this.#forget();
      this.#pending = pending;
    });
  }

  async #paste(data: string, send: GuardSend, snippetAsk?: GuardHost["ask"]): Promise<void> {
    const epoch = this.#epoch;
    const bracketed = data.startsWith(PASTE_START) && data.endsWith(PASTE_END);
    const inner = bracketed ? data.slice(PASTE_START.length, -PASTE_END.length) : data;
    const lines = inner.replaceAll("\r\n", "\n").replaceAll("\r", "\n");
    // A paste that ends a line runs what was on it before the paste too:
    // that is checked and shown with it, as Enter would read it.
    // Recovery already verified an empty line. The previous command's input
    // anchor belongs to another prompt and cannot supply a prefix here.
    const recovered = snippetAsk && this.#uncheckedLine && !this.uncheckedLine;
    const text = lines.includes("\n") && !recovered ? (await this.#lineSoFar()) + lines : lines;
    if (this.#disposed) return;
    // A control such as Ctrl+C acts as a key: the shell drops what came
    // before it. Each piece between them is checked as its own line.
    const controls = hasControl(text);
    const all = splitAtControls(text).filter((p) => p.trim() !== "");
    // The backend reads at most `MAX_READINGS` texts; the rest go in the last.
    const pieces = [
      ...all.slice(0, MAX_READINGS - 1),
      ...(all.length >= MAX_READINGS ? [all.slice(MAX_READINGS - 1).join("\n")] : []),
    ];
    const verdict = pieces.length > 0 ? await this.#check(pieces) : undefined;
    if (this.#disposed || epoch !== this.#epoch) return;
    const findings = merge([...(controls ? [CONTROLS] : []), ...(verdict?.findings ?? [])]);
    const request = this.#request(
      snippetAsk ? "command" : "paste",
      text,
      findings,
      verdict?.class ?? "clean",
    );
    const accepted = snippetAsk
      ? await snippetAsk({ ...request, typed: request.typed || this.#source.prod() })
      : await this.#host.ask(request);
    if (accepted) {
      // Ctrl+C meanwhile: the text shown is no longer what would run.
      if (this.#disposed || epoch !== this.#epoch) return;
      // Where typing started still counts: the next Enter reads from there,
      // not from the whole line, whose prompt could hide the command.
      const prompt = this.#host.promptMarker?.();
      await this.#sendKeys(data, send, () => {
        this.#typedValid = false;
        // Enter may have reached a continuation prompt. Only a new, empty
        // primary prompt or an interrupt establishes what the next run submits.
        if (snippetAsk && this.#source.prod() && lines.includes("\n")) {
          this.#uncheckedLine = { prompt, submitted: true };
        }
      });
    }
  }

  /** What the shell holds before the cursor's line ends: continued lines and the line typed so far. */
  async #lineSoFar(): Promise<string> {
    await this.#settle();
    // The keys typed are exact, trailing spaces included; a recalled or
    // edited line is read from the screen.
    const position = this.#anchorPosition();
    const line =
      this.#typedValid && this.#typed !== ""
        ? this.#typed
        : position !== undefined
          ? readLine(this.#host.screen(), position).anchored
          : "";
    return this.#pending ? `${this.#pending}\n${line}` : line;
  }

  /**
   * The question for `findings`: the typed host name when the backend's
   * class or the findings, read with the host's `prod` tag as it is now,
   * make it high impact. Either source can only raise the class.
   */
  #request(
    kind: GuardRequest["kind"],
    text: string,
    findings: readonly GuardFinding[],
    checked: GuardClass,
  ): GuardRequest {
    const prod = this.#source.prod();
    const level = higher(checked, classOf(findings, prod));
    return { kind, text, findings, host: this.#source.name(), typed: level === "highImpact" };
  }

  async #check(lines: string[]): Promise<GuardVerdict> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error("the check timed out")), CHECK_TIMEOUT_MS);
    });
    try {
      return await Promise.race([this.#source.check(lines), timeout]);
    } catch (error) {
      // Only the kind of error: its message may quote the line, which can
      // hold a secret typed on the command line.
      console.error("prod guard check failed:", errorKind(error));
      return {
        findings: [{ ...UNCHECKED, command: (lines[0] ?? "").slice(0, 200) }],
        incomplete: false,
        // As the domain's `pane_decision` treats a failed check: a person
        // decides, with the typed host name on a prod host.
        class: this.#source.prod() ? "highImpact" : "unread",
      };
    } finally {
      clearTimeout(timer);
    }
  }

  #mark(): Anchor {
    const screen = this.#host.screen();
    return { marker: this.#host.mark(), x: screen.cursorX, buffer: screen.type };
  }

  #anchorPosition(): { line: number; x: number } | undefined {
    const anchor = this.#anchor;
    if (!anchor?.marker || anchor.marker.line < 0) return undefined;
    if (anchor.buffer !== this.#host.screen().type) return undefined;
    return { line: anchor.marker.line, x: anchor.x };
  }

  #forget(): void {
    this.#lastKey = "";
    this.#anchor?.marker?.dispose();
    this.#anchor = undefined;
    this.#pending = "";
    this.#typed = "";
    this.#typedValid = true;
  }
}

/**
 * What failed, without the message: an error's message may quote the line
 * checked. A backend error's code, else the error's name. O(1).
 */
export function errorKind(error: unknown): string {
  if (typeof error === "object" && error !== null) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string") return code;
    if (error instanceof Error) return error.name;
  }
  return typeof error;
}

/** Findings without repeats, in the order the backend gave them. */
function merge(findings: readonly GuardFinding[]): GuardFinding[] {
  const seen = new Set<string>();
  return findings.filter((f) => {
    const key = `${f.rule}\u0000${f.command}`;
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

/**
 * C0 controls and DEL. A pasted line keeps tab and newline as text, and a
 * line editor reads the rest as keys.
 */
/** C0 controls and DEL, but tab and newline: what acts as a key, not text. */
// oxlint-disable-next-line no-control-regex -- matching controls is the point
const CONTROL = /[\u0000-\u0008\u000b-\u001f\u007f]/u;
/** The same, tab and newline included. */
// oxlint-disable-next-line no-control-regex -- matching controls is the point
const ANY_CONTROL = /[\u0000-\u001f\u007f]/u;

/** One regex pass: a 1 MiB paste costs milliseconds, in each guarded pane it reaches. */
function hasControl(text: string): boolean {
  return CONTROL.test(text);
}

/**
 * One escape sequence, as a key or a terminal reply sends it: ESC and
 * printable characters (CSI, SS3), or OSC, DCS, APC, PM, and SOS with a
 * printable body up to BEL or ST.
 */
function isSequence(data: string): boolean {
  if (!data.startsWith("\u001b")) return false;
  // Alt with any key, including Alt+Backspace and Ctrl+Alt+letter.
  if (Array.from(data).length === 2) return true;
  const body = data.slice(1);
  if (!hasControl(body)) return true;
  const end = body.endsWith("\u0007") ? 1 : body.endsWith("\u001b\\") ? 2 : 0;
  return end > 0 && "]P_^X".includes(body.charAt(0)) && !hasControl(body.slice(0, -end));
}

/**
 * Input that did not come from one key: a paste, or a chunk the shell would
 * read as several keys. A newline runs a line; any other control would act
 * as an editing key.
 */
function pasted(data: string): boolean {
  if (data.includes("\r") || data.includes("\n")) return true;
  return data.length > 1 && hasControl(data) && !isSequence(data);
}

/** The text of a bracketed paste, or `data` itself. */
function unbracketed(data: string): string {
  return data.startsWith(PASTE_START) && data.endsWith(PASTE_END)
    ? data.slice(PASTE_START.length, -PASTE_END.length)
    : data;
}

/** The text between controls other than tab and newline. */
function splitAtControls(text: string): string[] {
  return text.split(CONTROL);
}
