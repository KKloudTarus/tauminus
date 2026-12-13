// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { userEvent } from "vitest/browser";

import type {
  GridSize,
  SessionClient,
  SessionEvents,
  SessionSpec,
  TerminalSession,
} from "@/ipc/index.ts";
// The app's styles, so the pane has the size it has in the app.
import "@/app/styles.css";

import { TerminalController } from "./controller.ts";
import { TerminalView } from "./TerminalView.tsx";

/** One session the test answers for the shell. */
class FakeSessions implements SessionClient {
  events: SessionEvents | undefined;
  session = {
    id: 1,
    write: vi.fn<TerminalSession["write"]>(async () => {}),
    writeBytes: vi.fn<TerminalSession["writeBytes"]>(async () => {}),
    resize: vi.fn<TerminalSession["resize"]>(async () => {}),
    acknowledge: vi.fn<TerminalSession["acknowledge"]>(async () => {}),
    close: vi.fn<TerminalSession["close"]>(async () => {}),
  } satisfies TerminalSession;

  open(_spec: SessionSpec, _size: GridSize, events: SessionEvents): Promise<TerminalSession> {
    this.events = events;
    return Promise.resolve(this.session);
  }
}

const SSH: SessionSpec = {
  kind: "host",
  hostId: "db.example",
  label: "db.example",
  target: {
    destination: { user: "ops", host: "db.example", port: 22 },
    route: { kind: "direct" },
  },
};
const PROMPT = "\u001b]133;A\u0007$ \u001b]133;B\u0007";

/** A finished command: its line, its output, its end. */
function command(line: string, output: string): string {
  return `${PROMPT}${line}\r\n\u001b]133;C\u0007${output}\u001b]133;D;0\u0007`;
}

const controllers: TerminalController[] = [];
afterEach(() => {
  for (const controller of controllers.splice(0)) controller.dispose();
});

async function pane(size = "h-[400px] w-[700px]") {
  const sessions = new FakeSessions();
  const controller = new TerminalController(sessions, { spec: SSH });
  controllers.push(controller);
  const screen = await render(<TerminalView controller={controller} className={size} />);
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  const show = async (text: string) => {
    sessions.events?.onOutput(new TextEncoder().encode(text));
    await new Promise<void>((done) => controller.terminal.write("", done));
  };
  const bar = () => screen.container.querySelector<HTMLElement>(".tm-find");
  const field = () => bar()?.querySelector<HTMLInputElement>('input[aria-label="Find"]') ?? null;
  const count = () => bar()?.querySelector(".tm-find-count")?.textContent ?? "";
  const button = (name: string) =>
    bar()?.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`) ?? null;
  return { controller, screen, show, bar, field, count, button, sessions };
}

/** Waits for the pane's grid to keep its size: a reflow after would move what a test wrote. */
async function settled(controller: TerminalController): Promise<void> {
  await document.fonts.ready;
  await vi.waitFor(async () => {
    const size = `${controller.terminal.cols}x${controller.terminal.rows}`;
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(`${controller.terminal.cols}x${controller.terminal.rows}`).toBe(size);
  });
}

/** The buffer row the terminal's selection starts on, or none. */
function selectedRow(controller: TerminalController): number | undefined {
  return controller.terminal.getSelectionPosition()?.start.y;
}

describe("the find bar", () => {
  it("opens with the field focused, counts as you type, and steps round both ways", async () => {
    const { controller, show, bar, field, count } = await pane();
    await show("one hit\r\ntwo\r\nhit three hit\r\n");
    expect(bar()).toBeNull();
    controller.openFind();
    await vi.waitFor(() => expect(document.activeElement).toBe(field()));
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
    await userEvent.keyboard("{Enter}");
    expect(count()).toBe("2 of 3");
    await userEvent.keyboard("{Enter}{Enter}");
    // Past the last, back to the first.
    expect(count()).toBe("1 of 3");
    await userEvent.keyboard("{Shift>}{Enter}{/Shift}");
    expect(count()).toBe("3 of 3");
    await userEvent.keyboard("{F3}");
    expect(count()).toBe("1 of 3");
    // The terminal's own selection is not used to show the match.
    expect(selectedRow(controller)).toBeUndefined();
    expect(controller.find.held).toBe(3);
  });

  it("closes on Escape, clears what it drew, gives the focus back, and keeps the term", async () => {
    const { controller, show, bar, field } = await pane();
    await show("needle\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("needle");
    await vi.waitFor(() => expect(controller.find.held).toBe(1));
    await userEvent.keyboard("{Escape}");
    await vi.waitFor(() => expect(bar()).toBeNull());
    expect(controller.find.held).toBe(0);
    expect(document.activeElement?.closest(".xterm")).not.toBeNull();
    controller.openFind();
    await vi.waitFor(() => expect(field()?.value).toBe("needle"));
    // Selected, so typing replaces it.
    expect(field()?.selectionStart).toBe(0);
    expect(field()?.selectionEnd).toBe(6);
  });

  it("takes a one-line selection as the term, but not a longer one", async () => {
    const { controller, show, field } = await pane();
    await show("alpha beta\r\ngamma\r\n");
    controller.terminal.select(6, 0, 4);
    controller.openFind();
    await vi.waitFor(() => expect(field()?.value).toBe("beta"));
    controller.closeFind();
    controller.terminal.selectLines(0, 1);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    expect(field()?.value).toBe("beta");
  });

  it("matches case and regular expressions when asked, and says when a pattern is not one", async () => {
    const { controller, show, field, count, button } = await pane();
    await show("Error error ERROR id=42\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("error");
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
    button("Match case")?.click();
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    expect(button("Match case")?.getAttribute("aria-pressed")).toBe("true");
    // The button keeps the focus in the field.
    expect(document.activeElement).toBe(field());
    await userEvent.clear(field()!);
    await userEvent.keyboard("id=\\d+");
    await vi.waitFor(() => expect(count()).toBe("No results"));
    button("Regular expression")?.click();
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    await userEvent.keyboard("(");
    await vi.waitFor(() => expect(count()).toBe("Not a valid regular expression"));
    expect(field()?.getAttribute("aria-invalid")).toBe("true");
    expect(controller.find.held).toBe(0);
  });

  it("searches only the chosen command's block when asked, else the whole terminal", async () => {
    const { controller, show, field, count, button } = await pane();
    await show(command("echo first", "hit one\r\nhit two\r\n"));
    await show(command("echo second", "hit three\r\n"));
    await show(PROMPT);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
    // The first command, chosen by a jump back.
    controller.jumpToCommand(-1);
    controller.jumpToCommand(-1);
    await vi.waitFor(() =>
      expect(button("In this command")?.getAttribute("aria-disabled")).toBe("false"),
    );
    button("In this command")?.click();
    await vi.waitFor(() => expect(count()).toBe("1 of 2"));
    expect(button("In this command")?.getAttribute("aria-pressed")).toBe("true");
    button("In this command")?.click();
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
  });

  it("searches a command by cell, not the next prompt that shares its last row", async () => {
    const { controller, show, field, count, button } = await pane();
    // `printf ok` ends without a newline: the next prompt and command go on its output's row.
    await show(`${PROMPT}printf ok\r\n\u001b]133;C\u0007ok\u001b]133;D;0\u0007`);
    await show(command("echo later", "later\r\n"));
    await show(PROMPT);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("later");
    await vi.waitFor(() => expect(count()).toBe("1 of 2"));
    controller.jumpToCommand(-1);
    controller.jumpToCommand(-1);
    await vi.waitFor(() =>
      expect(button("In this command")?.getAttribute("aria-disabled")).toBe("false"),
    );
    button("In this command")?.click();
    await vi.waitFor(() => expect(controller.find.state.scoped).toBe(true));
    await vi.waitFor(() => expect(count()).toBe("No results"));
    // The second command starts after the first one's output on that row.
    controller.find.setQuery({ term: "ok" });
    await vi.waitFor(() => expect(count()).toBe("1 of 2"));
    controller.jumpToCommand(1);
    controller.find.setScoped(true);
    await vi.waitFor(() => expect(count()).toBe("No results"));
  });

  it("searches a command typed after a prompt that wraps, but not the prompt", async () => {
    const { controller, show, field, count, button } = await pane();
    await settled(controller);
    const long = `\u001b]133;A\u0007${"p".repeat(controller.terminal.cols + 3)}$ \u001b]133;B\u0007`;
    await show(`${long}echo hit\r\n\u001b]133;C\u0007hit\r\n\u001b]133;D;0\u0007`);
    await show(PROMPT);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() =>
      expect(button("In this command")?.getAttribute("aria-disabled")).toBe("false"),
    );
    button("In this command")?.click();
    await vi.waitFor(() => expect(controller.find.state.scoped).toBe(true));
    await vi.waitFor(() => expect(count()).toBe("1 of 2"));
    controller.find.setQuery({ term: "p" });
    await vi.waitFor(() => expect(count()).toBe("No results"));
  });

  it("offers no command to search in without the shell's marks", async () => {
    const { controller, show, field, button } = await pane();
    await show("hit\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    expect(button("In this command")?.getAttribute("aria-disabled")).toBe("true");
    button("In this command")?.click();
    expect(controller.find.state.scoped).toBe(false);
  });

  it("searches the whole terminal again once the block it searched is gone", async () => {
    const { controller, show, field, count, button } = await pane();
    await show(command("echo one", "hit\r\n"));
    await show("hit outside\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    button("In this command")?.click();
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    // Clearing the screen takes the blocks on it.
    await show("\u001b[H\u001b[2Jhit\r\n");
    await vi.waitFor(() => expect(controller.find.state.scoped).toBe(false));
    expect(count()).toBe("1 of 1");
    expect(button("In this command")?.getAttribute("aria-pressed")).toBe("false");
  });

  it("decorates only the matches on screen, and follows a scroll", async () => {
    const { controller, show, field, count } = await pane();
    await show(Array.from({ length: 300 }, (_, line) => `hit ${line}`).join("\r\n"));
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    const rows = controller.terminal.rows;
    const buffer = controller.terminal.buffer.active;
    // The current match is the first one in view: line 300 − rows.
    await vi.waitFor(() => expect(count()).toBe(`${301 - rows} of 300`));
    expect(buffer.viewportY).toBe(300 - rows);
    expect(controller.find.held).toBe(rows);
    controller.terminal.scrollToTop();
    await vi.waitFor(() => expect(buffer.viewportY).toBe(0));
    await vi.waitFor(() => expect(controller.find.held).toBe(rows));
    // A step goes on from the current match, and scrolls it a third down the view.
    await userEvent.keyboard("{Shift>}{Enter}{/Shift}");
    expect(count()).toBe(`${300 - rows} of 300`);
    expect(buffer.viewportY).toBe(299 - rows - Math.floor(rows / 3));
    expect(controller.find.held).toBe(rows);
  });

  it("finds new output while open and keeps the current match", async () => {
    const { controller, show, field, count } = await pane();
    await show("hit a\r\nhit b\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit{Enter}");
    await vi.waitFor(() => expect(count()).toBe("2 of 2"));
    await show("hit c\r\n");
    await vi.waitFor(() => expect(count()).toBe("2 of 3"));
  });

  it("searches a full-screen program's screen, without commands to search in", async () => {
    const { controller, show, field, count, button } = await pane();
    await show(command("vim", "hit below\r\n"));
    await show("\u001b[?1049h\u001b[Hhit on the other screen");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    expect(button("In this command")?.getAttribute("aria-disabled")).toBe("true");
    await show("\u001b[?1049l");
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    expect(controller.find.state.scoped).toBe(false);
  });
});

describe("the find bar's keys and focus", () => {
  it("closes on Escape and steps on F3 from its buttons, where Enter presses the button", async () => {
    const { controller, show, bar, field, count, button } = await pane();
    await show("hit a\r\nhit b\r\nhit c\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
    button("Match case")?.focus();
    await userEvent.keyboard("{F3}");
    expect(count()).toBe("2 of 3");
    // Enter presses the button, which finds again from the view: not a step to 3.
    await userEvent.keyboard("{Enter}");
    expect(button("Match case")?.getAttribute("aria-pressed")).toBe("true");
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
    await userEvent.keyboard("{Escape}");
    await vi.waitFor(() => expect(bar()).toBeNull());
    expect(document.activeElement?.closest(".xterm")).not.toBeNull();
  });

  it("leaves Enter and Escape to an input method while it composes", async () => {
    const { controller, show, bar, field, count } = await pane();
    await show("hit a\r\nhit b\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 2"));
    const press = (key: string, init: KeyboardEventInit = {}) =>
      field()?.dispatchEvent(
        new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init }),
      );
    for (const init of [{ isComposing: true }, { keyCode: 229 }]) {
      press("Enter", init);
      press("Escape", init);
    }
    expect(controller.find.state).toMatchObject({ open: true, index: 0 });
    // Once the composition ends, the same keys are the bar's.
    press("Enter");
    expect(controller.find.state.index).toBe(1);
    press("Escape");
    expect(controller.find.state.open).toBe(false);
    await vi.waitFor(() => expect(bar()).toBeNull());
  });

  it("does not take the focus when shown again with its tab, and draws its matches again", async () => {
    const { controller, show, field, screen } = await pane();
    await show("hit\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(document.activeElement).toBe(field()));
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(controller.find.held).toBe(1));
    controller.focus();
    // The tab goes out of view and back: the pane unmounts, the controller detaches.
    await screen.rerender(<div />);
    expect(screen.container.querySelector(".tm-find")).toBeNull();
    await screen.rerender(<TerminalView controller={controller} className="h-[400px] w-[700px]" />);
    await vi.waitFor(() => expect(screen.container.querySelector(".tm-find")).not.toBeNull());
    await vi.waitFor(() => expect(controller.find.held).toBe(1));
    expect(document.activeElement?.closest(".tm-find")).toBeNull();
  });

  it("stops a pattern that backtracks without end, and the page goes on meanwhile", async () => {
    const { controller, show, field, count } = await pane();
    const words = "error while loading shared libraries libssl so cannot open shared object file";
    await show(`${words.repeat(3)}:\r\n`);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    controller.find.setQuery({ regex: true });
    controller.find.setQuery({ term: String.raw`(\w+\s?)+$` });
    // The page's timers still run on time while the worker is stuck.
    const started = performance.now();
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(performance.now() - started).toBeLessThan(600);
    await vi.waitFor(() => expect(count()).toBe("Pattern too slow"), { timeout: 5000 });
    expect(field()?.getAttribute("aria-describedby")).toBe(
      field()?.parentElement?.querySelector(".tm-find-count")?.id,
    );
    // A pattern that is fine runs in a new worker.
    controller.find.setQuery({ term: "libssl" });
    await vi.waitFor(() => expect(count()).toBe("1 of 3"));
  });

  it("names the problem with a pattern from the field, and dims what cannot be used", async () => {
    const { controller, field, count, button } = await pane();
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    button("Regular expression")?.click();
    await userEvent.keyboard("(");
    await vi.waitFor(() => expect(count()).toBe("Not a valid regular expression"));
    const described = field()?.getAttribute("aria-describedby");
    expect(described && document.getElementById(described)?.textContent).toBe(count());
    expect(getComputedStyle(button("Next match")!).opacity).toBe("0.5");
  });

  it("finds a selection as it reads in regular-expression mode", async () => {
    const { controller, show, field, count, button } = await pane();
    await show("cost $5.00 (net)\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    button("Regular expression")?.click();
    controller.closeFind();
    controller.terminal.select(5, 0, 11);
    controller.openFind();
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    expect(field()?.value).toBe(String.raw`\$5\.00 \(net\)`);
  });

  it("moves to the bottom off a match on the first row that no scroll can reveal", async () => {
    const { controller, screen, show, bar, field, count } = await pane();
    await settled(controller);
    // The only match, at the top right of a terminal without scrollback.
    await show(`\u001b[1;${controller.terminal.cols - 3}Hhit\u001b[3;1H`);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    expect(bar()?.getAttribute("data-dodge")).toBe("true");
    const area = screen.container.querySelector(".tm-terminal-view")!.getBoundingClientRect();
    expect(bar()!.getBoundingClientRect().top).toBeGreaterThan(area.top + area.height / 2);
    // A term with no match there: back at the top.
    await userEvent.keyboard("{Backspace}{Backspace}{Backspace}none");
    await vi.waitFor(() => expect(count()).toBe("No results"));
    expect(bar()?.getAttribute("data-dodge")).toBe("false");
  });

  it("stays inside a narrow split pane", async () => {
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, { spec: SSH });
    controllers.push(controller);
    const screen = await render(
      <section data-pane-id="p1" className="relative">
        <div data-pane-controls>
          <button type="button">Close pane</button>
        </div>
        <TerminalView controller={controller} className="h-[300px] w-[240px]" />
      </section>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.openFind();
    const found = await vi.waitFor(() => {
      const element = screen.container.querySelector<HTMLElement>(".tm-find");
      expect(element).not.toBeNull();
      return element!;
    });
    const area = screen.container.querySelector(".tm-terminal-view")!.getBoundingClientRect();
    for (const element of [found, ...found.children]) {
      const box = element.getBoundingClientRect();
      if (box.width === 0) continue;
      expect(box.left).toBeGreaterThanOrEqual(area.left);
      expect(box.right).toBeLessThanOrEqual(area.right);
    }
  });

  it("sits below a broadcasting pane's badge", async () => {
    const sessions = new FakeSessions();
    const controller = new TerminalController(sessions, { spec: SSH });
    controllers.push(controller);
    const screen = await render(
      <section data-pane-id="p1" data-broadcast="true" className="relative">
        <span data-testid="broadcast-badge" className="absolute top-2 right-3 z-10">
          Broadcast
        </span>
        <TerminalView controller={controller} className="h-[400px] w-[700px]" />
      </section>,
    );
    await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
    controller.openFind();
    const found = await vi.waitFor(() => {
      const element = screen.container.querySelector<HTMLElement>(".tm-find");
      expect(element).not.toBeNull();
      return element!;
    });
    const badge = screen.container.querySelector('[data-testid="broadcast-badge"]')!;
    expect(found.getBoundingClientRect().top).toBeGreaterThanOrEqual(
      badge.getBoundingClientRect().bottom,
    );
  });

  it("draws its matches again in the new theme's colours", async () => {
    const { controller, show, field } = await pane();
    await show("hit\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(controller.find.held).toBe(1));
    const drawn = vi.spyOn(controller.terminal, "registerDecoration");
    const root = document.documentElement;
    root.style.setProperty("--terminal-find-active", "#123456");
    try {
      controller.refreshTheme();
      expect(drawn.mock.calls.map(([options]) => options.backgroundColor)).toEqual(["#123456"]);
    } finally {
      root.style.removeProperty("--terminal-find-active");
    }
  });

  it("keeps what was typed when finding again from the bar, and takes a selection from the terminal", async () => {
    const { controller, show, field } = await pane();
    await show("hit other\r\n");
    controller.terminal.select(0, 0, 3);
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    expect(controller.find.state.term).toBe("hit");
    await vi.waitFor(() => expect(document.activeElement).toBe(field()));
    await userEvent.keyboard("{Control>}a{/Control}zzz");
    expect(controller.find.state.term).toBe("zzz");
    // Find again, from the bar: what was typed stays.
    controller.openFind();
    expect(controller.find.state.term).toBe("zzz");
    // From the terminal, its selection is the term again.
    controller.terminal.focus();
    controller.openFind();
    expect(controller.find.state.term).toBe("hit");
  });

  it("sits below the REC badge, and below both badges on a broadcasting pane", async () => {
    const recording = {
      id: "r1",
      title: "db.example",
      host: null,
      project: null,
      session: null,
      startedMs: null,
      durationMs: null,
      bytes: null,
      truncated: false,
      complete: false,
    };
    for (const broadcasting of [false, true]) {
      const sessions = new FakeSessions();
      const controller = new TerminalController(sessions, { spec: SSH });
      controllers.push(controller);
      // oxlint-disable-next-line no-await-in-loop -- one pane at a time
      const screen = await render(
        <section data-pane-id="p1" data-broadcast={broadcasting} className="relative">
          <TerminalView controller={controller} className="h-[400px] w-[700px]" />
        </section>,
      );
      // oxlint-disable-next-line no-await-in-loop -- one pane at a time
      await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
      controller.setRecording(recording);
      controller.openFind();
      // oxlint-disable-next-line no-await-in-loop -- one pane at a time
      const [found, rec] = await vi.waitFor(() => {
        const bar = screen.container.querySelector<HTMLElement>(".tm-find");
        const badge = screen.container.querySelector<HTMLElement>(
          '[data-testid="recording-status"]',
        );
        expect(bar).not.toBeNull();
        expect(badge).not.toBeNull();
        return [bar!, badge!];
      });
      expect(found.getBoundingClientRect().top).toBeGreaterThanOrEqual(
        rec.getBoundingClientRect().bottom,
      );
      // oxlint-disable-next-line no-await-in-loop -- one pane at a time
      await screen.unmount();
    }
  });

  it("stops finding while its pane is out of sight, and finds again when it shows", async () => {
    const { controller, show, field, count } = await pane();
    await show("hit\r\n");
    controller.openFind();
    await vi.waitFor(() => expect(field()).not.toBeNull());
    await userEvent.keyboard("hit");
    await vi.waitFor(() => expect(count()).toBe("1 of 1"));
    controller.setUnseen(true);
    expect(controller.find.held).toBe(0);
    await show("hit again\r\n");
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(controller.find.state.count).toBe(1);
    controller.setUnseen(false);
    await vi.waitFor(() => expect(controller.find.state.count).toBe(2));
    expect(controller.find.held).toBe(2);
  });
});
