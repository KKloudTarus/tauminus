// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState, useSyncExternalStore } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { Button } from "@/design/Button.tsx";
import { Field } from "@/design/Field.tsx";
import { Select, type SelectOption } from "@/design/Select.tsx";
import type { IdentityView } from "@/ipc/vault.ts";
import { valueOf } from "@/features/settings-dialog/appearance.ts";
import { messageOf } from "./hosts-store.ts";

export type ForgeService = "github" | "linear";

const SERVICES: Record<ForgeService, { name: string; setting: string }> = {
  github: { name: "GitHub", setting: "forge.githubCredential" },
  linear: { name: "Linear", setting: "forge.linearCredential" },
};

/**
 * Which vault record an issue reader signs in with (spec 29-R1). Lists
 * records by name; the backend reads the token and the view never sees it.
 * The empty choice keeps the CLI's own sign-in.
 */
export function ForgeCredentialPicker({
  service,
  value,
  identities,
  unlocked,
  choose,
  unlock,
  disabled = false,
}: {
  service: ForgeService;
  /** The chosen record's id, or "" for the CLI's own sign-in. */
  value: string;
  identities: readonly IdentityView[];
  unlocked: boolean;
  choose: (record: string) => Promise<void>;
  unlock: () => void;
  disabled?: boolean;
}) {
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();
  const { name } = SERVICES[service];
  const records = identities.filter((identity) => identity.hasPassword);
  const options: SelectOption[] = [
    { value: "", label: `Signed-in ${name} CLI` },
    ...records.map((record) => ({ value: record.id, label: record.name })),
  ];
  if (value && !records.some((record) => record.id === value)) {
    options.push({
      value,
      label: unlocked ? "Vault record not found" : "Vault record, vault locked",
      disabled: true,
    });
  }
  async function pick(record: string) {
    if (record === value) return;
    setSaving(true);
    setError(undefined);
    try {
      await choose(record);
    } catch (cause) {
      setError(messageOf(cause));
    } finally {
      setSaving(false);
    }
  }
  return (
    <div>
      <Field
        label={`${name} sign-in`}
        hint={`Issues are read with the chosen vault record's password as the ${name} token. The token stays in the backend.`}
        error={error}
      >
        {(control) => (
          <Select
            {...control}
            value={value}
            options={options}
            disabled={disabled || saving}
            onChange={(record) => void pick(record)}
          />
        )}
      </Field>
      {value && !unlocked && (
        <Button type="button" onClick={unlock}>
          Unlock the vault
        </Button>
      )}
    </div>
  );
}

/** The picker wired to the vault store and this device's settings. */
export function ShellForgeCredentialPicker({
  shell,
  service,
  disabled,
}: {
  shell: Workbench;
  service: ForgeService;
  disabled?: boolean;
}) {
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const views = useSyncExternalStore(shell.settings.subscribeApp, shell.settings.getViews);
  const { setting } = SERVICES[service];
  const chosen = valueOf(views, setting);
  return (
    <ForgeCredentialPicker
      service={service}
      value={typeof chosen === "string" ? chosen : ""}
      identities={vault.identities}
      unlocked={vault.status?.unlocked === true}
      disabled={disabled === true || !shell.settings.available}
      unlock={() => shell.hostActions.unlockVaultThen(() => undefined)}
      choose={async (record) => {
        const client = shell.settings.client;
        if (!client) throw new Error("Settings are unavailable.");
        shell.settings.take(await client.set(setting, record));
      }}
    />
  );
}
