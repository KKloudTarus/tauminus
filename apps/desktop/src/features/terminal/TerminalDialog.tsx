// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, useEffect, useRef, useState } from "react";
import { Dialog, IconButton } from "@/design/index.ts";
import { ArrowLeft, Close } from "@/design/icons.tsx";
import { composing } from "@/design/focus.ts";
import type { Workbench } from "@/app/workbench.ts";
import type { TerminalController } from "./controller.ts";
import { TerminalView } from "./TerminalView.tsx";

export function TerminalDialog({
  shell,
  label,
  header,
  controller,
  onClose,
}: {
  shell: Workbench;
  label: string;
  header: ReactNode;
  controller: TerminalController;
  onClose: () => void;
}) {
  const bar = useRef<HTMLDivElement>(null);
  const [compact, setCompact] = useState(false);
  useEffect(() => {
    controller.setUnseen(false);
    controller.focus();
  }, [controller]);
  return (
    <Dialog
      bare
      onCompactChange={setCompact}
      size="lg"
      className="tm-terminal-dialog"
      label={label}
      onClose={onClose}
    >
      <div
        role="presentation"
        className="flex h-full flex-col"
        onKeyDownCapture={(event) => {
          if (composing(event.nativeEvent)) return;
          const action = shell.keymap.match(event.nativeEvent);
          if (action === "tab.close") onClose();
          else if (event.key === "F6") {
            if (bar.current?.contains(document.activeElement)) controller.focus();
            else bar.current?.querySelector("button")?.focus();
          } else if (action === "terminal.paste") {
            if (!controller.inputLocked) shell.terminalTools.pasteClipboard(controller);
          } else if (action === "terminal.copy" && controller.terminal.hasSelection()) {
            shell.terminalTools.copyText(controller.terminal.getSelection());
          } else return;
          event.preventDefault();
          event.stopPropagation();
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape" && !bar.current?.contains(document.activeElement))
            event.stopPropagation();
        }}
      >
        <div ref={bar} className="flex h-10 shrink-0 items-center gap-2 border-b border-line px-2">
          {compact && <IconButton icon={<ArrowLeft />} label="Back" onClick={onClose} />}
          {header}
          {!compact && <IconButton icon={<Close />} label="Close" onClick={onClose} />}
        </div>
        <TerminalView controller={controller} className="min-h-0 flex-1 bg-terminal" />
      </div>
    </Dialog>
  );
}
