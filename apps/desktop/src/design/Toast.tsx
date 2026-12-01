// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type ReactNode,
  createContext,
  use,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import { Button, IconButton } from "./Button.tsx";
import { cx } from "./cx.ts";
import { CheckCircle, Close, Info, WarningCircle } from "./icons.tsx";

export type ToastKind = "info" | "ok" | "error";

export interface ToastOptions {
  kind?: ToastKind;
  /** One action, such as Undo or Retry. */
  action?: { label: string; run: () => void };
  /** Milliseconds before it goes away. An error stays until dismissed unless this is set. */
  duration?: number;
}

interface Item extends ToastOptions {
  id: number;
  message: string;
}

export const TOAST_MS = 5000;
const MAX_VISIBLE = 4;

const ToastContext = createContext<(message: string, options?: ToastOptions) => void>(() => {});

/** Shows a toast: `const toast = useToast(); toast("Copied host name")`. */
export function useToast() {
  return use(ToastContext);
}

function ToastItem({ item, dismiss }: { item: Item; dismiss: () => void }) {
  const kind = item.kind ?? "info";
  useEffect(() => {
    const ms = item.duration ?? (kind === "error" ? undefined : TOAST_MS);
    if (ms === undefined) return undefined;
    const timer = setTimeout(dismiss, ms);
    return () => clearTimeout(timer);
  }, [item.duration, kind, dismiss]);
  const icon = kind === "ok" ? <CheckCircle /> : kind === "error" ? <WarningCircle /> : <Info />;
  return (
    <div
      className={cx("tm-toast", `tm-toast-${kind}`)}
      role={kind === "error" ? "alert" : "status"}
    >
      {icon}
      <span className="tm-toast-text">{item.message}</span>
      {item.action ? (
        <Button
          size="sm"
          onClick={() => {
            item.action?.run();
            dismiss();
          }}
        >
          {item.action.label}
        </Button>
      ) : null}
      <IconButton label="Dismiss" icon={<Close />} size="sm" onClick={dismiss} />
    </div>
  );
}

/** Holds the toast list and draws it in a corner. Mount once near the root. */
export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<Item[]>([]);
  const next = useRef(0);
  const push = useCallback((message: string, options: ToastOptions = {}) => {
    next.current += 1;
    const item: Item = { ...options, id: next.current, message };
    setItems((all) => [...all, item].slice(-MAX_VISIBLE));
  }, []);
  const value = useMemo(() => push, [push]);
  return (
    <ToastContext value={value}>
      {children}
      <section className="tm-toasts" aria-label="Notifications">
        {items.map((item) => (
          <ToastItem
            key={item.id}
            item={item}
            dismiss={() => setItems((all) => all.filter((x) => x.id !== item.id))}
          />
        ))}
      </section>
    </ToastContext>
  );
}
