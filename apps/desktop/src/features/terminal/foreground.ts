// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * Agent CLIs by the program file name the backend reports, to the name the
 * agents list shows (`cliName`), which picks the mark. A program is matched
 * by its whole name only.
 */
const AGENT_PROGRAMS: Readonly<Record<string, string>> = {
  claude: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  gemini: "Gemini CLI",
  hermes: "Hermes",
  omp: "oh-my-pi",
  pi: "Pi",
  "cursor-agent": "Cursor",
};

/** The agent CLI among `programs`, nearest the shell first; `undefined` for none. O(n). */
export function agentOfPrograms(programs: readonly string[]): string | undefined {
  for (const program of programs) {
    const name = program.toLowerCase();
    if (Object.hasOwn(AGENT_PROGRAMS, name)) return AGENT_PROGRAMS[name];
  }
  return undefined;
}

/** Reads soon after Enter, so a CLI that just started is in the process list. */
export const FIRST_LOOK_MS = 800;
/** Reads again while something runs, so the mark goes once the CLI exits. */
export const RUNNING_LOOK_MS = 3000;

export interface Timers {
  set(run: () => void, ms: number): ReturnType<typeof setTimeout>;
  clear(handle: ReturnType<typeof setTimeout>): void;
}

const browserTimers: Timers = {
  set: (run, ms) => setTimeout(run, ms),
  clear: (handle) => clearTimeout(handle),
};

/**
 * Which agent CLI a plain local shell runs in front of it, such as `claude`
 * typed at its prompt, so its tab shows that CLI's mark. Reads only after
 * the user presses Enter, and then while anything runs: an idle shell costs
 * nothing.
 */
export class ForegroundWatch {
  #agent: string | undefined;
  #timer: ReturnType<typeof setTimeout> | undefined;
  #disposed = false;
  #reading = false;

  readonly #read: () => Promise<readonly string[]>;
  readonly #changed: () => void;
  readonly #timers: Timers;

  constructor(
    read: () => Promise<readonly string[]>,
    changed: () => void,
    timers: Timers = browserTimers,
  ) {
    this.#read = read;
    this.#changed = changed;
    this.#timers = timers;
  }

  /** The agent CLI the shell runs now; `undefined` for none. */
  get agent(): string | undefined {
    return this.#agent;
  }

  /** The user sent a line: look shortly after. */
  poke(): void {
    if (this.#disposed) return;
    this.#schedule(FIRST_LOOK_MS);
  }

  /** The session ended or was replaced: forget what ran in it. */
  reset(): void {
    this.#cancel();
    this.#set(undefined);
  }

  dispose(): void {
    this.#disposed = true;
    this.#cancel();
  }

  #schedule(ms: number): void {
    this.#cancel();
    this.#timer = this.#timers.set(() => {
      this.#timer = undefined;
      void this.#look();
    }, ms);
  }

  #cancel(): void {
    if (this.#timer !== undefined) this.#timers.clear(this.#timer);
    this.#timer = undefined;
  }

  async #look(): Promise<void> {
    if (this.#disposed) return;
    // One read at a time; a look that comes during one waits its turn.
    if (this.#reading) {
      this.#schedule(FIRST_LOOK_MS);
      return;
    }
    this.#reading = true;
    let programs: readonly string[] = [];
    try {
      programs = await this.#read();
    } catch {
      programs = [];
    } finally {
      this.#reading = false;
    }
    if (this.#disposed) return;
    this.#set(agentOfPrograms(programs));
    // A poke while reading scheduled its own look; else keep watching what runs.
    if (programs.length > 0 && this.#timer === undefined) this.#schedule(RUNNING_LOOK_MS);
  }

  #set(agent: string | undefined): void {
    if (agent === this.#agent) return;
    this.#agent = agent;
    this.#changed();
  }
}
