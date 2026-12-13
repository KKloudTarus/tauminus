// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ClassRatios, LayoutClass, LayoutClient, TabRatios } from "@/ipc/layout.ts";
import type { PaneTreeSpec, SavedTabSpec } from "@/ipc/workspaces.ts";
import { type LayoutNode, type Template, fromTemplate, paneIds } from "./layout.ts";
import type { Tab } from "./workspace.ts";

type Split = Extract<LayoutNode, { kind: "split" }>;
type SavedSplit = Extract<PaneTreeSpec, { kind: "split" }>;
/** A named copy can omit extra windows of the same session. Keep the live
 * split and the child indices that survived until both classes have loaded. */
export type NamedSplits = Map<Split, { tree: SavedSplit; indices: number[] }>;
type KeyedSplit = { node: Split; key: string };
const classes = ["desktop", "phone"] as const;

export type WindowKey = (pane: string) => string | undefined;

// Rebuilding a moved or stacked split assigns fresh split IDs. Its existing
// terminal panes still identify an intervening resize on the same device.
function editKey(device: LayoutClass, node: Split): string {
  return JSON.stringify([device, paneIds(node).toSorted((a, b) => a.localeCompare(b))]);
}

type Resize = { split: Split; sizes: number[] };

// Reattachment can regroup children or just reorder them. Follow whole
// children by pane ID and fall back to saved shares if one spans two groups.
function resizedShares(edit: Resize | undefined, node: Split): number[] | undefined {
  if (!edit || !valid(edit.sizes, edit.split)) return undefined;
  const groups = node.children.map((child) => new Set(paneIds(child)));
  const shares = groups.map(() => 0);
  for (const [i, child] of edit.split.children.entries()) {
    const panes = paneIds(child);
    const index = groups.findIndex((group) => panes.every((id) => group.has(id)));
    if (index < 0) return undefined;
    shares[index] = shares[index]! + edit.sizes[i]!;
  }
  return valid(shares, node) ? shares : undefined;
}

// The host supplies the windows again (ADR 0044). Match their verified keys
// independent of display order. Other panes stay in saved reading order.
async function projectionOf(tab: Tab, windowKey: WindowKey) {
  const panes = paneIds(tab.root).map((id) => ({ id, key: windowKey(id) ?? "" }));
  panes.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  const ids = panes.map(({ id }) => id);
  const shape = (node: LayoutNode): unknown =>
    node.kind === "pane" ? ids.indexOf(node.id) : [node.direction, ...node.children.map(shape)];
  const layout = JSON.stringify([ids.indexOf(tab.focused), shape(tab.root)]);
  const encoded = new TextEncoder().encode(JSON.stringify(panes.map(({ key }) => key)));
  const digest = await crypto.subtle.digest("SHA-256", encoded);
  const hash = Array.from(new Uint8Array(digest), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
  return { ids, hash, layout };
}

// A saved arrangement may only permute the panes already attached. It
// cannot create panes, repeat one, or discard an unrelated local pane.
function arranged(
  layout: string,
  ids: string[],
  makeId: () => string,
): { root: LayoutNode; focused: string } | undefined {
  if (layout.length > 256) return undefined;
  let data: unknown;
  try {
    data = JSON.parse(layout);
  } catch {
    return undefined;
  }
  if (!Array.isArray(data) || data.length !== 2 || !Number.isInteger(data[0])) return undefined;
  const focused = ids[data[0]];
  const used = new Set<string>();
  const visit = (value: unknown): Template<string> | undefined => {
    if (typeof value === "number") {
      const id = ids[value];
      if (!id || used.has(id)) return undefined;
      used.add(id);
      return { kind: "pane", spec: id };
    }
    if (!Array.isArray(value) || value.length < 3) return undefined;
    const [direction, ...rest] = value;
    if (direction !== "row" && direction !== "column") return undefined;
    const children: Template<string>[] = [];
    for (const item of rest) {
      const child = visit(item);
      if (!child || (child.kind === "split" && child.direction === direction)) return undefined;
      children.push(child);
    }
    return { kind: "split", direction, children, sizes: children.map(() => 1) };
  };
  const template = visit(data[1]);
  if (!template || !focused || used.size !== ids.length) return undefined;
  const root = fromTemplate(template, (id) => id, makeId);
  return root ? { root, focused } : undefined;
}

function leafCount(tree: PaneTreeSpec): number {
  return tree.kind === "pane" ? 1 : tree.children.reduce((n, child) => n + leafCount(child), 0);
}

// Paths locate a split after hydration (runtime node IDs are remapped). Its
// subtree signature prevents an obsolete override from changing a different shape.
function splits(root: LayoutNode): Map<string, KeyedSplit> {
  const found = new Map<string, KeyedSplit>();
  const visit = (node: LayoutNode, path: string): string => {
    if (node.kind === "pane") return "p";
    const children = node.children.map((child, i) => visit(child, `${path}.${i}`));
    const shape = `${node.direction}(${children.join(",")})`;
    found.set(node.id, { node, key: `${path}:${shape}` });
    return shape;
  };
  visit(root, "root");
  return found;
}

function valid(sizes: (number | null)[] | undefined, node: Split | SavedSplit): sizes is number[] {
  return (
    Array.isArray(sizes) &&
    sizes.length === node.children.length &&
    sizes.every((n): n is number => n !== null && Number.isFinite(n) && n > 0 && n <= 100) &&
    Math.abs(sizes.reduce((sum, n) => sum + n, 0) - 100) < 0.001
  );
}

// Both stored overrides and a resize made while waiting for a host follow
// the surviving split. A new window takes half of its session's own share.
function keptSizes(
  previous: Split,
  current: Split,
  sizes: (number | null)[] | undefined,
  expandedPane?: string,
): number[] | undefined {
  if (!valid(sizes, previous)) return undefined;
  if (expandedPane && current.children.length === previous.children.length + 1) {
    const i = previous.children.findIndex((child) => child.id === expandedPane);
    if (i >= 0) {
      const half = sizes[i]! / 2;
      return sizes.toSpliced(i, 1, half, half);
    }
  }
  if (current.children.length !== previous.children.length) return undefined;
  return previous.children.every((child, i) =>
    paneIds(child).some((pane) => paneIds(current.children[i]!).includes(pane)),
  )
    ? sizes
    : undefined;
}

// Dropping a duplicate window can leave adjacent rows or columns. Apply the
// class shares before openTemplate folds them into one split, using its exact
// normalization and the same resulting paths for the ratio records.
function namedSizes(tree: PaneTreeSpec, device?: LayoutClass): TabRatios {
  const template = (node: PaneTreeSpec): Template<null> => {
    if (node.kind === "pane") return { kind: "pane", spec: null };
    const sizes = device && (device === "desktop" ? node.desktopSizes : node.phoneSizes);
    return {
      kind: "split",
      direction: node.direction,
      sizes: valid(sizes, node) ? sizes : node.sizes.map((size) => size ?? 1),
      children: node.children.map(template),
    };
  };
  let id = 0;
  const next = () => String(id++);
  const root = fromTemplate(template(tree), next, next);
  const ratios: TabRatios = {};
  if (root) {
    for (const { node, key } of splits(root).values()) ratios[key] = [...node.sizes];
  }
  return ratios;
}

interface ClassState {
  tabs: ClassRatios;
  loaded?: Promise<ClassRatios>;
  queued: Promise<void>;
  pending?: ((tabs: ClassRatios) => void)[];
}

interface PendingLayout {
  sizes: TabRatios;
  edited: Map<string, Resize>;
  selectedPane?: string;
  opening?: Set<string>;
  releaseFocus?: () => void;
}

export class PaneRatios {
  device: LayoutClass = "desktop";
  readonly #classes = new Map<LayoutClass, ClassState>();
  readonly #waiting = new Map<string, PendingLayout>();
  readonly #client: LayoutClient;
  readonly #changed: () => void;
  readonly #failed: (message: string) => void;
  constructor(client: LayoutClient, changed: () => void, failed: (message: string) => void) {
    this.#client = client;
    this.#changed = changed;
    this.#failed = failed;
  }

  #state(device: LayoutClass): ClassState {
    const known = this.#classes.get(device);
    if (known) return known;
    const state: ClassState = { tabs: {}, queued: Promise.resolve(), pending: [] };
    this.#classes.set(device, state);
    void this.#load(device, state).catch((error: unknown) => this.#failed(String(error)));
    return state;
  }

  #load(device: LayoutClass, state: ClassState): Promise<ClassRatios> {
    if (state.loaded) return state.loaded;
    state.loaded = this.#client
      .paneRatios(device)
      .then((stored) => {
        state.tabs = { ...stored };
        for (const apply of state.pending ?? []) apply(state.tabs);
        delete state.pending;
        if (this.device === device) this.#changed();
        return stored;
      })
      .catch((error: unknown) => {
        // Keep the pending edits: the next write retries the read before merging.
        delete state.loaded;
        throw error;
      });
    return state.loaded;
  }

  select(device: LayoutClass): void {
    this.device = device;
    this.#changed();
  }

  project(tab: Tab): Tab {
    if (tab.root.kind === "pane") return tab;
    const ratios = this.#state(this.device).tabs[tab.id];
    if (!ratios) return tab;
    const keys = splits(tab.root);
    const visit = (node: LayoutNode): LayoutNode => {
      if (node.kind === "pane") return node;
      const key = keys.get(node.id);
      const sizes = key && ratios[key.key];
      return {
        ...node,
        sizes: valid(sizes, node) ? sizes : node.sizes,
        children: node.children.map(visit),
      };
    };
    return { ...tab, root: visit(tab.root) };
  }

  #edit(device: LayoutClass, tab: string, edit: (before: TabRatios) => TabRatios): Promise<void> {
    const state = this.#state(device);
    const apply = (tabs: ClassRatios) => {
      tabs[tab] = edit(tabs[tab] ?? {});
    };
    apply(state.tabs);
    state.pending?.push(apply);
    const save = state.queued.then(async () => {
      // An edit may arrive during the initial read. If that read failed,
      // retry once for this save before touching the persisted tab.
      await state.loaded?.catch(() => {});
      await this.#load(device, state);
      await this.#client.savePaneRatios(device, tab, state.tabs[tab] ?? {});
    });
    state.queued = save.catch((error: unknown) => this.#failed(String(error)));
    return save;
  }

  drain(): Promise<unknown> {
    return Promise.all([...this.#classes.values()].map((state) => state.queued));
  }

  /** Freeze both classes at Save, before the backend assigns the copy fresh tab IDs. */
  async captureNamed(
    tabs: readonly Tab[],
    saved: NamedSplits,
    copies: readonly SavedTabSpec[],
    windowKey: WindowKey,
  ): Promise<void> {
    const expanded = new Map<
      string,
      { copy: SavedTabSpec; projection: ReturnType<typeof projectionOf>; ratios: TabRatios }
    >();
    for (const [i, tab] of tabs.entries()) {
      const copy = copies[i];
      if (!copy) continue;
      // A tab may still be unopened or waiting for another session. Its
      // provisional panes cannot describe the full window set or its focus.
      // The next attach still verifies the keys before applying this copy.
      const waiting = this.#waiting.get(tab.id);
      if (waiting && !waiting.selectedPane && !waiting.edited.size) {
        copy.windowRatios = structuredClone(waiting.sizes);
      } else if (paneIds(tab.root).length > leafCount(copy.tree)) {
        expanded.set(tab.id, { copy, projection: projectionOf(tab, windowKey), ratios: {} });
      }
    }
    if (!saved.size && !expanded.size) return;
    await Promise.all(
      classes.map(async (device) => {
        const state = this.#state(device);
        // A class may still be loading. Replay only edits made before Save
        // over the original read, even if the live layout changes meanwhile.
        const pending = state.pending?.slice();
        const captured = pending ? { ...(await this.#load(device, state)) } : state.tabs;
        for (const apply of pending ?? []) apply(captured);
        const field = device === "desktop" ? "desktopSizes" : "phoneSizes";
        for (const tab of tabs) {
          const ratios = captured[tab.id];
          const projection = expanded.get(tab.id);
          if (!ratios && !projection) continue;
          let index = 0;
          for (const { node, key } of splits(tab.root).values()) {
            const kept = saved.get(node);
            const sizes = ratios?.[key];
            if (projection) {
              projection.ratios[`${device}:${index++}`] = [
                ...(valid(sizes, node) ? sizes : node.sizes),
              ];
            }
            if (!kept || !valid(sizes, node)) continue;
            const shares = kept.indices.map((i) => sizes[i]!);
            const sum = shares.reduce((a, b) => a + b, 0);
            kept.tree[field] =
              shares.length === sizes.length ? shares : shares.map((size) => (size * 100) / sum);
          }
        }
      }),
    );
    await Promise.all(
      [...expanded.values()].map(async ({ copy, projection, ratios }) => {
        const { hash, layout } = await projection;
        copy.windowRatios = Object.fromEntries(
          Object.entries(ratios).map(([key, sizes]) => [`${hash}:${layout}:${key}`, sizes]),
        );
      }),
    );
  }

  /** Seed the newly opened tab IDs before their first projection. */
  restoreNamed(tabs: readonly SavedTabSpec[]): void {
    this.cancelRestores();
    for (const tab of tabs) {
      if (tab.windowRatios && Object.keys(tab.windowRatios).length)
        this.#waiting.set(tab.id, { sizes: tab.windowRatios, edited: new Map() });
      if (tab.tree.kind === "pane") continue;
      const shared = namedSizes(tab.tree);
      for (const device of classes) {
        const ratios = namedSizes(tab.tree, device);
        for (const [key, sizes] of Object.entries(ratios)) {
          if (sizes.every((size, i) => size === shared[key]?.[i])) delete ratios[key];
        }
        if (Object.keys(ratios).length) {
          void this.#edit(device, tab.id, () => ratios).catch(() => {});
        }
      }
    }
  }

  /** A choice since Open wins even if the user returns to the initial pane. */
  noteFocus(tabId: string, paneId: string): void {
    const waiting = this.#waiting.get(tabId);
    if (!waiting) return;
    waiting.selectedPane = paneId;
    waiting.releaseFocus?.();
  }

  #finish(tabId: string): void {
    this.#waiting.get(tabId)?.releaseFocus?.();
    this.#waiting.delete(tabId);
  }

  cancelRestores(): void {
    for (const id of this.#waiting.keys()) this.#finish(id);
  }

  /** An open that failed before attachment supplies no window list. Keep the
   * fallback focus even if that session is retried after typing starts. */
  settled(paneId: string): void {
    for (const [id, waiting] of this.#waiting) {
      if (waiting.opening?.has(paneId)) this.#finish(id);
    }
  }

  /** Only a newly attached session can consume its pending window sizes. */
  async attached(
    tab: Tab,
    paneId: string,
    windowKey: WindowKey,
    opening: (id: string) => boolean,
    current: () => boolean,
    makeId: () => string,
    apply: (root: LayoutNode, focused: string) => void,
  ): Promise<void> {
    const waiting = this.#waiting.get(tab.id);
    if (!waiting) return;
    // The saved focus indexes the sorted keys of the entire tab. Until
    // every session has reported, only the focused placeholder must wait.
    // Count each primary once. A PTY can still be starting when the next
    // attachment reports, and secondary windows already have keys.
    waiting.opening ??= new Set(paneIds(tab.root).filter((id) => opening(id) && !windowKey(id)));
    waiting.opening.delete(paneId);
    if (waiting.opening.size) {
      if (tab.focused === paneId && !waiting.selectedPane) {
        await new Promise<void>((resolve) => {
          waiting.releaseFocus = resolve;
        });
      }
      return;
    }
    const {
      hash,
      ids,
      layout: live,
    } = await projectionOf(tab, windowKey).catch((error: unknown) => {
      if (this.#waiting.get(tab.id) === waiting) this.#finish(tab.id);
      throw error;
    });
    if (this.#waiting.get(tab.id) !== waiting) return;
    this.#finish(tab.id);
    if (!current()) return;
    const saved = Object.keys(waiting.sizes)
      .find((key) => key.startsWith(`${hash}:`))
      ?.split(":")[1];
    if (!saved) return;
    const restored = saved === live ? tab : arranged(saved, ids, makeId);
    if (!restored) return;
    // A focus-only difference must not replace split IDs or a resize made
    // while the digest was being checked.
    const sameTree = saved.slice(saved.indexOf(",")) === live.slice(live.indexOf(","));
    const root = sameTree ? tab.root : restored.root;
    if (restored !== tab) apply(root, waiting.selectedPane ?? restored.focused);
    const layout = [...splits(root).values()];
    for (const device of classes) {
      const ratios: TabRatios = {};
      for (const [i, { key, node }] of layout.entries()) {
        const sizes =
          resizedShares(waiting.edited.get(editKey(device, node)), node) ??
          waiting.sizes[`${hash}:${saved}:${device}:${i}`];
        if (valid(sizes, node)) ratios[key] = [...sizes];
      }
      if (Object.keys(ratios).length) {
        void this.#edit(device, tab.id, (before) => ({ ...before, ...ratios })).catch(() => {});
      }
    }
    this.#changed();
  }

  reconcile(before: Tab, after: Tab | undefined, expandedPane?: string): void {
    if (before.root !== after?.root && !expandedPane) this.#finish(before.id);
    if (before.root.kind === "pane" || before.root === after?.root) return;
    const oldSplits = splits(before.root);
    const newSplits = after ? splits(after.root) : new Map<string, KeyedSplit>();
    const waiting = this.#waiting.get(before.id);
    for (const device of classes) {
      if (waiting) {
        for (const [id, previous] of oldSplits) {
          const key = editKey(device, previous.node);
          const edit = waiting.edited.get(key);
          if (!edit) continue;
          waiting.edited.delete(key);
          const split = newSplits.get(id)?.node;
          if (!split) continue;
          const sizes = keptSizes(previous.node, split, edit.sizes, expandedPane);
          if (sizes) waiting.edited.set(editKey(device, split), { split, sizes });
        }
      }
      void this.#edit(device, before.id, (records) => {
        const kept: TabRatios = {};
        for (const [id, previous] of oldSplits) {
          const current = newSplits.get(id);
          if (!current) continue;
          const sizes = keptSizes(previous.node, current.node, records[previous.key], expandedPane);
          if (sizes) kept[current.key] = sizes;
        }
        return kept;
      }).catch(() => {});
    }
  }

  set(tab: Tab, overrides: Map<string, readonly number[]>): Promise<void> {
    const waiting = this.#waiting.get(tab.id);
    const known = splits(tab.root);
    if (waiting) {
      for (const [id, sizes] of overrides) {
        const split = known.get(id);
        if (split)
          waiting.edited.set(editKey(this.device, split.node), {
            split: split.node,
            sizes: [...sizes],
          });
      }
    }
    const save = this.#edit(this.device, tab.id, (before) => {
      const records: TabRatios = {};
      for (const [id, { key, node }] of known) {
        const newSize = overrides.get(id);
        if (newSize) records[key] = [...newSize];
        else if (valid(before[key], node)) records[key] = before[key];
      }
      return records;
    });
    this.#changed();
    return save;
  }
}
