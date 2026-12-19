// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ComponentProps } from "react";
import { FieldControl } from "@/design/Field.tsx";
import { Server, TerminalMark } from "@/design/icons.tsx";
import { Select } from "@/design/Select.tsx";

/** The empty host ID denotes this computer. Options and eligibility belong to each tool. */
export function HostSelect(props: ComponentProps<typeof Select>) {
  return (
    <FieldControl icon={props.value ? <Server /> : <TerminalMark />}>
      <Select {...props} />
    </FieldControl>
  );
}
