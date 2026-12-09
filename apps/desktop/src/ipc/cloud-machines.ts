// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type CloudMachineAsk,
  type CloudMachineScope,
  type CloudMachineSshView,
  type CloudMachineView,
  type CommandError,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type { CloudMachineAsk, CloudMachineScope, CloudMachineSshView, CloudMachineView };

export interface CloudMachinesClient {
  scopes(): Promise<CloudMachineScope[]>;
  list(scope: CloudMachineScope): Promise<CloudMachineView[]>;
  create(ask: CloudMachineAsk): Promise<CloudMachineView>;
  terminate(machine: CloudMachineView): Promise<void>;
  ssh(machine: CloudMachineView): Promise<CloudMachineSshView>;
}

async function unwrap<T>(
  pending: Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>,
): Promise<T> {
  const result = await pending;
  if (result.status === "error") throw new SessionCommandError(result.error);
  return result.data;
}

export const tauriCloudMachines: CloudMachinesClient = {
  scopes: () => unwrap(commands.cloudMachineScopes()),
  list: (scope) => unwrap(commands.cloudMachineList(scope)),
  create: (ask) => unwrap(commands.cloudMachineCreate(ask)),
  terminate: async (machine) => {
    await unwrap(commands.cloudMachineTerminate(machine));
  },
  ssh: (machine) => unwrap(commands.cloudMachineSsh(machine)),
};
