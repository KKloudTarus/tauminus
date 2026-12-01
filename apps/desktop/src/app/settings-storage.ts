// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  LEGACY_KEYS,
  type LegacyReportView,
  type SettingValue,
  type SettingView,
  type SettingsClient,
  settingFromSpec,
  settingToSpec,
} from "@/ipc/index.ts";

/** What the old code stored under a legacy key for `value`. */
function encode(value: SettingValue): string {
  if (typeof value === "boolean") return value ? "1" : "0";
  return String(value);
}

/** Reads the text of a legacy key as the setting's type; `undefined` when it does not fit. */
function decode(kind: SettingView["kind"], raw: string): SettingValue | undefined {
  if (kind.type === "bool") {
    if (raw === "1") return true;
    return raw === "0" ? false : undefined;
  }
  if (kind.type === "int") {
    const n = Number(raw);
    return raw.trim() !== "" && Number.isInteger(n) ? n : undefined;
  }
  if (kind.type === "choice") return kind.options.includes(raw) ? raw : undefined;
  return raw;
}

/**
 * Moves the old webview keys into the settings store, once. The backend
 * answers with the keys whose value it committed and read back; only those
 * are deleted here. A key that changed after the import stays and is
 * reported, never overwritten.
 */
export async function migrateLegacyKeys(
  storage: Pick<Storage, "getItem" | "removeItem">,
  client: SettingsClient,
): Promise<LegacyReportView> {
  const entries = Object.keys(LEGACY_KEYS).flatMap((key) => {
    const value = storage.getItem(key);
    return value === null ? [] : [{ key, value }];
  });
  if (entries.length === 0) return { delete: [], kept: [] };
  const report = await client.importLegacy(entries);
  for (const key of report.delete) storage.removeItem(key);
  for (const kept of report.kept) console.warn(`kept ${kept.key}: ${kept.why}`);
  return report;
}

/**
 * A `Storage` for the code that still reads and writes the old keys. The
 * keys in `LEGACY_KEYS` are served from the settings store (a read is a map
 * lookup, a write goes to the backend); every other key goes to `base`.
 * A setting that still holds its default reads as absent, so the caller's own
 * default applies as before.
 */
export class SettingsStorage implements Storage {
  [name: string]: any;
  readonly #base: Storage | undefined;
  readonly #client: SettingsClient;
  readonly #views = new Map<string, SettingView>();

  constructor(base: Storage | undefined, client: SettingsClient, views: readonly SettingView[]) {
    this.#base = base;
    this.#client = client;
    const byId = new Map(views.map((v) => [v.id, v]));
    for (const [key, id] of Object.entries(LEGACY_KEYS)) {
      const view = byId.get(id);
      if (view) this.#views.set(key, view);
    }
  }

  get length(): number {
    return this.#base?.length ?? 0;
  }

  key(index: number): string | null {
    return this.#base?.key(index) ?? null;
  }

  getItem(key: string): string | null {
    const view = this.#views.get(key);
    if (!view) return this.#base?.getItem(key) ?? null;
    return view.source === "default" ? null : encode(settingFromSpec(view.value));
  }

  setItem(key: string, value: string): void {
    const view = this.#views.get(key);
    if (!view) {
      this.#base?.setItem(key, value);
      return;
    }
    const parsed = decode(view.kind, value);
    if (parsed === undefined) {
      console.warn(`ignoring a value ${key} does not accept`);
      return;
    }
    this.#write(key, view, parsed);
  }

  removeItem(key: string): void {
    const view = this.#views.get(key);
    if (!view) {
      this.#base?.removeItem(key);
      return;
    }
    this.#write(key, view, settingFromSpec(view.default), "default");
  }

  clear(): void {
    this.#base?.clear();
  }

  #write(key: string, view: SettingView, value: SettingValue, source?: "default"): void {
    const spec = settingToSpec(value);
    // Readers see the new value at once; the backend confirms or fails behind it.
    this.#views.set(key, {
      ...view,
      value: spec,
      source: source ?? (view.device ? "device" : "app"),
    });
    this.#client.set(view.id, value).catch((error: unknown) => {
      console.warn(`could not save ${view.id}`, error);
      this.#views.set(key, view);
    });
  }
}

/**
 * The storage the app reads its old keys from. The old keys are imported
 * and deleted first. When the settings store is unavailable the browser's
 * own storage is used as before, and nothing is deleted.
 */
export async function openSettingsStorage(
  base: Storage | undefined,
  client: SettingsClient,
): Promise<Storage | undefined> {
  try {
    if (base) await migrateLegacyKeys(base, client);
    return new SettingsStorage(base, client, await client.list());
  } catch (error) {
    console.warn("settings unavailable; using the browser's storage", error);
    return base;
  }
}
