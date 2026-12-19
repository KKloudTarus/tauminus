// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ComponentProps } from "react";
import { FieldControl } from "@/design/Field.tsx";
import { Monitor, Server, TerminalMark } from "@/design/icons.tsx";
import { Select } from "@/design/Select.tsx";

/** The empty host ID denotes this computer. Options and eligibility belong to each tool. */
export function HostSelect({
  context,
  ...props
}: ComponentProps<typeof Select> & { context: "target" | "endpoint" }) {
  const Local = context === "target" ? Monitor : TerminalMark;
  return (
    <FieldControl icon={props.value ? <Server /> : <Local />}>
      <Select {...props} />
    </FieldControl>
  );
}
