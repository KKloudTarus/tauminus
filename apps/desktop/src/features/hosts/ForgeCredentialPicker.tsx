// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState, useSyncExternalStore } from "react";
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

/** The value of the project choice that uses this device's default. */
const DEVICE_DEFAULT = "";

/** The record's option, or a disabled one when the list cannot show it. */
function recordOptions(
  records: readonly IdentityView[],
  value: string,
  unlocked: boolean,
): SelectOption[] {
  const options: SelectOption[] = records.map((record) => ({
    value: record.id,
    label: record.name,
  }));
  if (value && !records.some((record) => record.id === value)) {
    options.push({
      value,
      label: unlocked ? "Vault record not found" : "Vault record, vault locked",
      disabled: true,
    });
  }
  return options;
}

/**
 * Which vault record an issue reader signs in with (spec 29-R1): the
 * project's own, or this device's default, or the CLI's own sign-in. Lists
 * records by name; the backend reads the token and the view never sees it.
 */
export function ForgeCredentialPicker({
  service,
  project,
  device,
  identities,
  unlocked,
  chooseProject,
  chooseDevice,
  unlock,
  disabled = false,
}: {
  service: ForgeService;
  /** The project's own record id, `null` for this device's default, `undefined` while it loads. */
  project: string | null | undefined;
  /** This device's default record id, or "" for the CLI's own sign-in. */
  device: string;
  identities: readonly IdentityView[];
  unlocked: boolean;
  chooseProject: (record: string | null) => Promise<void>;
  chooseDevice: (record: string) => Promise<void>;
  unlock: () => void;
  disabled?: boolean;
}) {
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();
  const { name } = SERVICES[service];
  const records = identities.filter((identity) => identity.hasPassword);
  const deviceName = device
    ? (records.find((record) => record.id === device)?.name ?? "a vault record")
    : `the signed-in ${name} CLI`;
  const projectOptions: SelectOption[] = [
    { value: DEVICE_DEFAULT, label: "Use the default for this device" },
    ...recordOptions(records, project ?? "", unlocked),
  ];
  const deviceOptions: SelectOption[] = [
    { value: "", label: `Signed-in ${name} CLI` },
    ...recordOptions(records, device, unlocked),
  ];
  async function save(job: () => Promise<void>) {
    setSaving(true);
    setError(undefined);
    try {
      await job();
    } catch (cause) {
      setError(messageOf(cause));
    } finally {
      setSaving(false);
    }
  }
  const effective = project ?? device;
  return (
    <div>
      <Field
        label={`${name} sign-in for this project`}
        hint={`The default for this device is ${deviceName}. The token stays in the backend.`}
        error={error}
      >
        {(control) => (
          <Select
            {...control}
            value={project === undefined ? undefined : (project ?? DEVICE_DEFAULT)}
            options={projectOptions}
            disabled={disabled || saving || project === undefined}
            onChange={(record) => {
              const next = record === DEVICE_DEFAULT ? null : record;
              if (next !== project) void save(() => chooseProject(next));
            }}
          />
        )}
      </Field>
      <Field label={`${name} default for this device`}>
        {(control) => (
          <Select
            {...control}
            value={device}
            options={deviceOptions}
            disabled={disabled || saving}
            onChange={(record) => {
              if (record !== device) void save(() => chooseDevice(record));
            }}
          />
        )}
      </Field>
      {effective && !unlocked && (
        <Button type="button" onClick={unlock}>
          Unlock the vault
        </Button>
      )}
    </div>
  );
}

/** The picker wired to the vault store, the project's choice and this device's settings. */
export function ShellForgeCredentialPicker({
  shell,
  service,
  project,
  disabled,
  onRecord,
}: {
  shell: Workbench;
  service: ForgeService;
  /** The project's id. */
  project: string;
  disabled?: boolean;
  /**
   * Told the record the issue reader signs in with: the project's own, else this device's
   * default ("" for the CLI's own sign-in), `undefined` while the project's choice loads.
   */
  onRecord?: (record: string | undefined) => void;
}) {
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const views = useSyncExternalStore(shell.settings.subscribeApp, shell.settings.getViews);
  const [own, setOwn] = useState<{ project: string; record: string | null }>();
  const [error, setError] = useState<string>();
  const { setting } = SERVICES[service];
  const chosen = valueOf(views, setting);
  const device = typeof chosen === "string" ? chosen : "";
  const projectRecord = own?.project === project ? own.record : undefined;
  const effective = projectRecord === undefined ? undefined : (projectRecord ?? device);
  useEffect(() => {
    onRecord?.(effective);
  }, [onRecord, effective]);
  useEffect(() => {
    let live = true;
    shell.vault.projectForgeCredential(project, service).then(
      (view) => {
        if (live) setOwn({ project, record: view.credentialRecord });
      },
      (cause: unknown) => {
        if (live) setError(messageOf(cause));
      },
    );
    return () => {
      live = false;
    };
  }, [shell.vault, project, service]);
  return (
    <>
      <ForgeCredentialPicker
        service={service}
        project={projectRecord}
        device={device}
        identities={vault.identities}
        unlocked={vault.status?.unlocked === true}
        disabled={disabled === true || !shell.settings.available}
        unlock={() => shell.hostActions.unlockVaultThen(() => undefined)}
        chooseProject={async (record) => {
          const view = await shell.vault.setProjectForgeCredential(project, service, record);
          setOwn({ project, record: view.credentialRecord });
        }}
        chooseDevice={async (record) => {
          const client = shell.settings.client;
          if (!client) throw new Error("Settings are unavailable.");
          shell.settings.take(await client.set(setting, record));
        }}
      />
      {error && <p role="alert">{error}</p>}
    </>
  );
}
