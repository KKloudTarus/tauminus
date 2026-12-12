// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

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
const PROMPT = "\u001b]7;file://db.example/srv/app\u001b\\\u001b]133;A\u0007$ \u001b]133;B\u0007";

const controllers: TerminalController[] = [];
afterEach(() => {
  for (const controller of controllers.splice(0)) controller.dispose();
});

async function pane(spec: SessionSpec = SSH) {
  const sessions = new FakeSessions();
  const copied: string[] = [];
  const controller = new TerminalController(sessions, {
    spec,
    copy: (text) => copied.push(text),
  });
  controllers.push(controller);
  const screen = await render(
    <TerminalView controller={controller} className="h-[400px] w-[700px]" />,
  );
  await vi.waitFor(() => expect(controller.status.kind).toBe("running"));
  const show = async (text: string) => {
    sessions.events?.onOutput(new TextEncoder().encode(text));
    await new Promise<void>((done) => controller.terminal.write("", done));
  };
  return { controller, screen, show, copied };
}

describe("a shell pane", () => {
  it("focuses the terminal on a click in the pane's padding, outside its cells", async () => {
    const { screen } = await pane();
    const host = screen.container.querySelector<HTMLElement>('[data-testid="terminal-host"]')!;
    const box = host.getBoundingClientRect();
    host.dispatchEvent(
      new MouseEvent("mouseup", {
        bubbles: true,
        button: 0,
        clientX: box.left + 2,
        clientY: box.top + 2,
      }),
    );
    expect(document.activeElement?.closest(".xterm")).not.toBeNull();
  });
});

describe("a command's block", () => {
  it("shows its folder and time on hover, and copies its command and output", async () => {
    const { show, controller, screen, copied } = await pane();
    await show(`${PROMPT}printf 'a\\nb\\n'\r\n\u001b]133;C\u0007a\r\nb\r\n\u001b]133;D;0\u0007`);
    await show(PROMPT);
    const rows = screen.container.querySelector<HTMLElement>(".xterm-screen")!;
    const cell = controller.cellSize();
    const rect = rows.getBoundingClientRect();
    rows.dispatchEvent(
      new PointerEvent("pointermove", {
        bubbles: true,
        clientX: rect.left + 10,
        clientY: rect.top + cell.height * 1.5,
      }),
    );
    const bar = await vi.waitFor(() => {
      const found = screen.container.querySelector<HTMLElement>(".tm-block-bar");
      expect(found).not.toBeNull();
      return found!;
    });
    expect(bar.getAttribute("aria-label")).toMatch(/^Command in \/srv\/app, ran in \d/u);
    bar.querySelector<HTMLButtonElement>('[aria-label="Copy command"]')!.click();
    bar.querySelector<HTMLButtonElement>('[aria-label="Copy output"]')!.click();
    await vi.waitFor(() => expect(copied).toEqual(["printf 'a\\nb\\n'", "a\nb"]));
    // Below the last block, on the waiting prompt, there is none.
    rows.dispatchEvent(
      new PointerEvent("pointermove", {
        bubbles: true,
        clientX: rect.left + 10,
        clientY: rect.top + cell.height * 3.5,
      }),
    );
    await vi.waitFor(() => expect(screen.container.querySelector(".tm-block-bar")).toBeNull());
  });

  it("reads a command typed in the terminal from the screen", async () => {
    const { show, controller } = await pane();
    await show(`${PROMPT}uname\r\n\u001b]133;C\u0007Linux\r\n\u001b]133;D;0\u0007${PROMPT}`);
    const rect = controller.terminal
      .element!.querySelector(".xterm-screen")!
      .getBoundingClientRect();
    const block = controller.blockAtPoint(
      rect.left + 5,
      rect.top + controller.cellSize().height / 2,
    );
    expect(block).toMatchObject({ rows: 2, hasOutput: true, exit: 0 });
  });

  it("forgets the blocks a cleared screen erased, but not for a full-screen program's screen", async () => {
    const { show, controller } = await pane();
    await show(`${PROMPT}uname\r\n\u001b]133;C\u0007Linux\r\n\u001b]133;D;0\u0007${PROMPT}`);
    const rect = controller.terminal
      .element!.querySelector(".xterm-screen")!
      .getBoundingClientRect();
    const first = () =>
      controller.blockAtPoint(rect.left + 5, rect.top + controller.cellSize().height / 2);
    const before = first()?.id;
    expect(before).toBeDefined();
    // A full-screen program clears its own screen.
    await show("\u001b[?1049h\u001b[2J\u001b[?1049l");
    expect(first()?.id).toBe(before);
    // ConPTY's `cls`: each line blanked, then the history cleared.
    const blank = "\u001b[K\r\n".repeat(controller.terminal.rows - 1);
    const cls = `\u001b[H${blank}\u001b[K\u001b[H\u001b[3J`;
    await show(`cls\r\n\u001b]133;C\u0007${cls}\u001b]133;D;0\u0007${PROMPT}`);
    expect(first()).toBeUndefined();
    // The next command's block is the only one on those lines.
    await show(`pwd\r\n\u001b]133;C\u0007/srv/app\r\n\u001b]133;D;0\u0007${PROMPT}`);
    expect(first()).toMatchObject({ rows: 2, hasOutput: true, exit: 0 });
    expect(first()?.id).not.toBe(before);
    // Clearing only the scrollback leaves the shown blocks.
    const kept = first()?.id;
    await show("\u001b[3J");
    expect(first()?.id).toBe(kept);
  });

  it("takes the folder a prompt reports after a line that ran nothing, and without command marks", async () => {
    const { show, controller } = await pane();
    await show(prompt("/srv/app"));
    expect(controller.folder).toBe("/srv/app");
    // A line that ran nothing ends no command.
    await show(`\r\n${prompt("/srv/app")}`);
    expect(controller.folder).toBe("/srv/app");
    // A shell that marks only its prompts (bash 3.2) changes folder.
    await show(`cd /tmp\r\n${prompt("/tmp")}`);
    expect(controller.folder).toBe("/tmp");
  });

  it("forgets a block that began in the scrollback when the screen is erased", async () => {
    const { show, controller } = await pane();
    const lines = Array.from({ length: controller.terminal.rows + 5 }, (_, i) => `line ${i}`);
    await show(
      `${PROMPT}seq\r\n\u001b]133;C\u0007${lines.join("\r\n")}\r\n\u001b]133;D;0\u0007${PROMPT}`,
    );
    const rect = controller.terminal
      .element!.querySelector(".xterm-screen")!
      .getBoundingClientRect();
    // The block's command line, at the top of the history.
    const top = () => {
      controller.terminal.scrollToTop();
      return controller.blockAtPoint(rect.left + 5, rect.top + controller.cellSize().height / 2);
    };
    expect(top()).toMatchObject({ rows: lines.length + 1, hasOutput: true });
    // `clear` where the terminal description has no E3: the history stays.
    await show(`clear\r\n\u001b]133;C\u0007\u001b[H\u001b[2J`);
    expect(top()).toBeUndefined();
    // A long command that clears the screen before it ends: no block spans the clear.
    await show(
      `${PROMPT}watch\r\n\u001b]133;C\u0007${lines.join("\r\n")}\u001b[H\u001b[2Jafter\r\n\u001b]133;D;0\u0007${PROMPT}`,
    );
    const buffer = controller.terminal.buffer.active;
    const row = Array.from({ length: buffer.length }, (_, y) => y).findLast((y) =>
      buffer.getLine(y)?.translateToString(true).endsWith("$ watch"),
    );
    expect(row).toBeDefined();
    controller.terminal.scrollToLine(row!);
    expect(
      controller.blockAtPoint(rect.left + 5, rect.top + controller.cellSize().height / 2),
    ).toBeUndefined();
  });

  it("takes an erase from the top-left corner for a clear, and keeps a command that redraws below it", async () => {
    const { show, controller } = await pane();
    const rect = controller.terminal
      .element!.querySelector(".xterm-screen")!
      .getBoundingClientRect();
    const buffer = controller.terminal.buffer.active;
    const blockOf = (command: string) => {
      const row = Array.from({ length: buffer.length }, (_, y) => y).findLast((y) =>
        buffer.getLine(y)?.translateToString(true).endsWith(`$ ${command}`),
      );
      expect(row).toBeDefined();
      controller.terminal.scrollToLine(row!);
      const { height } = controller.cellSize();
      return controller.blockAtPoint(
        rect.left + 5,
        rect.top + (row! - buffer.viewportY + 0.5) * height,
      );
    };
    // Node's console.clear(), the cursor home then ED 0, once the command
    // line is in the history.
    const lines = Array.from({ length: controller.terminal.rows + 2 }, (_, i) => `line ${i}`);
    await show(
      `${PROMPT}node\r\n\u001b]133;C\u0007${lines.join("\r\n")}\u001b[1;1H\u001b[Jafter\r\n\u001b]133;D;0\u0007${PROMPT}`,
    );
    expect(blockOf("node")).toBeUndefined();
    // A progress display that goes back up over its own lines and erases from there.
    await show(
      `pull\r\n\u001b]133;C\u0007a 10%\r\nb 10%\r\n\u001b[2A\r\u001b[Ja done\r\nb done\r\n\u001b]133;D;0\u0007${PROMPT}`,
    );
    expect(blockOf("pull")).toMatchObject({ rows: 3, hasOutput: true });
  });
});

/** A prompt as the scripts mark it, its folder reported between its start and its input's. */
function prompt(dir: string): string {
  return `\u001b]133;A\u0007\u001b]7;file://db.example${dir}\u0007$ \u001b]133;B\u0007`;
}
