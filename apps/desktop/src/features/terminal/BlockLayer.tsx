// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type RefObject, useEffect, useRef, useState } from "react";

import { Check, Copy, ScrollMark } from "@/design/icons.tsx";

import type { BlockView, TerminalController } from "./controller.ts";
import "./blocks.css";

/**
 * Hovering a finished command shows it as one block: a quiet tint over its
 * rows and, at the right of its first row, its folder, run time and status
 * with Copy command and Copy output. A block chosen by a jump between
 * commands shows the same way until the pointer moves over another. When a
 * block's command line has scrolled above the view while its output still
 * fills it, a header at the top keeps the command in sight; a click scrolls
 * back to it. The rows stay the terminal's own; only the shell's marks
 * (OSC 133) say where a block starts and ends.
 */
export function BlockLayer({
  controller,
  area,
}: {
  controller: TerminalController;
  /** The element the pointer moves over; the layer is placed inside it. */
  area: RefObject<HTMLDivElement | null>;
}) {
  const [shown, setShown] = useState<Shown>({});
  const [copied, setCopied] = useState<{ id: number; part: "command" | "output" }>();
  const [said, setSaid] = useState("");
  const pointer = useRef<{ x: number; y: number } | undefined>(undefined);

  useEffect(() => {
    const root = area.current;
    if (!root) return undefined;
    const update = () => {
      const at = pointer.current;
      const screen = controller.terminal.element?.querySelector(".xterm-screen");
      let next: Shown = {};
      if (screen) {
        const block = (at && controller.blockAtPoint(at.x, at.y)) || controller.chosenBlock;
        const sticky = controller.stickyBlock();
        next = {
          ...(block ? { block } : {}),
          ...(sticky ? { sticky } : {}),
          top: screen.getBoundingClientRect().top - root.getBoundingClientRect().top,
          cell: controller.cellSize().height,
        };
      }
      // The same view keeps the same state: the controller notifies often.
      setShown((last) => (same(last, next) ? last : next));
    };
    const move = (event: PointerEvent) => {
      pointer.current = { x: event.clientX, y: event.clientY };
      update();
    };
    const leave = () => {
      pointer.current = undefined;
      update();
    };
    root.addEventListener("pointermove", move);
    root.addEventListener("pointerleave", leave);
    const scrolled = controller.terminal.onScroll(update);
    const written = controller.terminal.onWriteParsed(update);
    const chosen = controller.onChosen(update);
    return () => {
      root.removeEventListener("pointermove", move);
      root.removeEventListener("pointerleave", leave);
      scrolled.dispose();
      written.dispose();
      chosen();
    };
  }, [area, controller]);

  // The tick goes back to the copy icon, as a copy button's does elsewhere.
  useEffect(() => {
    if (!copied) return undefined;
    const timer = setTimeout(() => setCopied(undefined), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  const { block, sticky, top = 0, cell = 0 } = shown;
  const copy = (id: number, part: "command" | "output") => {
    void controller.copyBlock(id, part).then((ok) => {
      setCopied(ok ? { id, part } : undefined);
      setSaid(ok ? `Copied ${part}` : "Could not copy to the clipboard");
    });
  };
  const first = block ? Math.max(0, block.firstRow) : 0;
  const last = block ? Math.min(controller.terminal.rows - 1, block.firstRow + block.rows - 1) : -1;
  const done = block && copied?.id === block.id ? copied.part : undefined;
  return (
    <>
      {/* Says what a click copied; not a status landmark, so a pane per tab adds none. */}
      <span className="sr-only" aria-live="polite">
        {said}
      </span>
      {block && last >= first && (
        <div
          aria-hidden
          className="tm-block-tint"
          style={{ top: top + first * cell, height: (last - first + 1) * cell }}
        />
      )}
      {block && block.firstRow >= 0 && block.firstRow < controller.terminal.rows && (
        <div
          role="toolbar"
          className="tm-block-bar"
          aria-label={label(block)}
          style={{ top: top + block.firstRow * cell }}
        >
          <Head block={block} />
          <button
            type="button"
            aria-label="Copy command"
            title="Copy command"
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => copy(block.id, "command")}
          >
            {done === "command" ? <Check aria-hidden /> : <Copy aria-hidden />}
          </button>
          {block.hasOutput && (
            <button
              type="button"
              aria-label="Copy output"
              title="Copy output"
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => copy(block.id, "output")}
            >
              {done === "output" ? <Check aria-hidden /> : <ScrollMark aria-hidden />}
            </button>
          )}
        </div>
      )}
      {sticky && (
        <button
          type="button"
          className="tm-block-sticky"
          aria-label={`Scroll to ${sticky.command}`}
          title="Scroll to the command"
          style={{
            top,
            height: cell,
            fontFamily: controller.terminal.options.fontFamily,
            fontSize: controller.terminal.options.fontSize,
          }}
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => controller.showBlock(sticky.block.id)}
        >
          <span className="tm-block-sticky-command">{sticky.command}</span>
          <Head block={sticky.block} />
        </button>
      )}
    </>
  );
}

interface Shown {
  readonly block?: BlockView;
  readonly sticky?: { block: BlockView; command: string };
  readonly top?: number;
  readonly cell?: number;
}

function same(a: Shown, b: Shown): boolean {
  return (
    // A hidden pane measures NaN, which is never `===` itself.
    Object.is(a.top, b.top) &&
    Object.is(a.cell, b.cell) &&
    sameBlock(a.block, b.block) &&
    sameBlock(a.sticky?.block, b.sticky?.block) &&
    a.sticky?.command === b.sticky?.command
  );
}

function sameBlock(a: BlockView | undefined, b: BlockView | undefined): boolean {
  if (!a || !b) return a === b;
  return (
    a.id === b.id &&
    a.firstRow === b.firstRow &&
    a.rows === b.rows &&
    a.exit === b.exit &&
    a.hasOutput === b.hasOutput
  );
}

function label(block: BlockView): string {
  return `Command${block.place ? ` in ${block.place}` : ""}${block.time ? `, ran in ${block.time}` : ""}`;
}

/** The block's folder, run time and a failed exit. */
function Head({ block }: { block: BlockView }) {
  return (
    <span className="tm-block-head">
      {block.place}
      {block.time && <span> ({block.time})</span>}
      {block.exit !== undefined && block.exit !== 0 && (
        <span className="tm-block-failed"> exit {block.exit}</span>
      )}
    </span>
  );
}
