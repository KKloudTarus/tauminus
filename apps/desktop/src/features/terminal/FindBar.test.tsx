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

async function pane() {
  const sessions = new FakeSessions();
  const controller = new TerminalController(sessions, { spec: SSH });
  controllers.push(controller);
  const screen = await render(
    <TerminalView controller={controller} className="h-[400px] w-[700px]" />,
  );
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  const show = async (text: string) => {
    sessions.events?.onOutput(new TextEncoder().encode(text));
    await new Promise<void>((done) => controller.terminal.write("", done));
  };
  const bar = () => screen.container.querySelector<HTMLElement>(".tm-find");
  const field = () => bar()?.querySelector<HTMLInputElement>('input[aria-label="Find"]') ?? null;
  const count = () => bar()?.querySelector("output")?.textContent ?? "";
  const button = (name: string) =>
    bar()?.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`) ?? null;
  return { controller, screen, show, bar, field, count, button, sessions };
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
