// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ComponentPropsWithRef, type ReactNode, useEffect, useId, useRef } from "react";

import { cx } from "./cx.ts";

export interface SwitchProps {
  checked: boolean;
  onChange: (checked: boolean) => void;
  /** Visible text beside the switch. Without it, pass aria-label. */
  label?: ReactNode;
  "aria-label"?: string;
  disabled?: boolean;
  /** Why the switch cannot change. It stays focusable and shows this in its tooltip. */
  reason?: string;
  id?: string;
  className?: string;
}

/** An on/off setting that applies at once. A button with role="switch"; Space and Enter toggle. */
export function Switch({
  checked,
  onChange,
  label,
  "aria-label": ariaLabel,
  disabled = false,
  reason,
  id,
  className,
}: SwitchProps) {
  const labelId = useId();
  const control = (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      aria-labelledby={label && !ariaLabel ? labelId : undefined}
      aria-disabled={disabled || undefined}
      data-reason={disabled ? reason : undefined}
      className={cx("tm-switch", checked && "tm-on", !label && className)}
      onClick={() => {
        if (!disabled) onChange(!checked);
      }}
    >
      <span />
    </button>
  );
  if (!label) return control;
  return (
    <label className={cx("tm-switch-row", className)}>
      {control}
      <span id={labelId} className="tm-switch-label">
        {label}
      </span>
    </label>
  );
}

export interface CheckboxProps extends Omit<ComponentPropsWithRef<"input">, "type"> {
  label: ReactNode;
  /** Neither checked nor unchecked: a parent of mixed children. */
  indeterminate?: boolean;
}

export function Checkbox({ label, indeterminate = false, className, ...rest }: CheckboxProps) {
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (input.current) input.current.indeterminate = indeterminate;
  }, [indeterminate]);
  return (
    <label className={cx("tm-choice", className)}>
      <input {...rest} ref={input} type="checkbox" className="tm-checkbox" />
      <span>{label}</span>
    </label>
  );
}

export interface RadioProps extends Omit<ComponentPropsWithRef<"input">, "type"> {
  label: ReactNode;
}

export function Radio({ label, className, ...rest }: RadioProps) {
  return (
    <label className={cx("tm-choice", className)}>
      <input {...rest} type="radio" className="tm-radio" />
      <span>{label}</span>
    </label>
  );
}

/** Radios that share a name form one group the arrow keys move through. */
export function RadioGroup({
  label,
  children,
  className,
}: {
  label: string;
  children: ReactNode;
  className?: string;
}) {
  return (
    <div role="radiogroup" aria-label={label} className={cx("tm-radio-group", className)}>
      {children}
    </div>
  );
}
