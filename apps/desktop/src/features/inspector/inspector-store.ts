// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Folder traversal is deliberately sequential: verify each parent before its child.
/* oxlint-disable no-await-in-loop */

import type { InspectorClient, Change } from "@/ipc/inspector.ts";
import type { ProjectView } from "@/ipc/projects.ts";
import { SessionCommandError } from "@/ipc/sessions.ts";
import { type Folder, type TreeIndex, createTreeIndex, sorted } from "./tree.ts";

export interface TreeSnapshot {
  readonly index: TreeIndex;
  readonly folders: ReadonlyMap<string, Folder>;
  readonly open: ReadonlySet<string>;
  readonly changes: readonly Change[];
  readonly git: "unknown" | "loading" | "ready" | "unavailable";
  readonly gitReason: string;
  readonly notice: string;
  readonly branch: string | null;
  readonly skipped: number;
}

/** One project/root generation. No I/O in the constructor; the visible pane calls load. */
export class ProjectTree {
  readonly project: ProjectView;
  readonly client: InspectorClient;
  readonly #listeners = new Set<() => void>();
  readonly #pending = new Map<string, { revision: number; task: Promise<boolean> }>();
  #branches: Promise<readonly string[]> | undefined;
  #branchesApplied = false;
  #active = true;
  #activation = 0;
  #writes: Promise<void> = Promise.resolve();
  #revision = 0;
  #intent = 0;
  readonly #desired = new Map<string, boolean>();
  #refresh: Promise<void> | undefined;
  #disposed = false;
  #gitRevision = 0;
  #state: TreeSnapshot = {
    index: createTreeIndex(new Map(), []),
    folders: new Map(),
    open: new Set(),
    changes: [],
    git: "unknown",
    gitReason: "Refresh to check Git for this folder.",
    notice: "",
    branch: null,
    skipped: 0,
  };
  readonly context: string;
  constructor(project: ProjectView, client: InspectorClient, context = "") {
    this.project = project;
    this.client = client;
    this.context = context;
  }
  subscribe = (fn: () => void) => {
    this.#listeners.add(fn);
    return () => this.#listeners.delete(fn);
  };
  getSnapshot = (): TreeSnapshot => this.#state;
  #set(next: Partial<TreeSnapshot>) {
    this.#state = { ...this.#state, ...next };
    if (next.folders || next.changes)
      this.#state = {
        ...this.#state,
        index: createTreeIndex(this.#state.folders, this.#state.changes, this.#state.index),
      };
    for (const fn of this.#listeners) fn();
  }
  dispose(): void {
    this.#disposed = true;
    this.#revision++;
    this.#intent++;
  }
  deactivate(): void {
    this.#active = false;
    this.#activation++;
    this.#revision++;
  }
  /** Visible but not on Files: stops automatic listing; explicit user actions still run. */
  suspend(): void {
    this.#active = true;
    this.#activation++;
  }
  async load(): Promise<void> {
    this.#active = true;
    const activation = ++this.#activation;
    const intent = this.#intent;
    const current = () => !this.#disposed && this.#active && activation === this.#activation;
    this.#branches ??= this.client
      .branches(this.project.id, this.project.path, this.context)
      .catch(() => {
        if (current()) this.#set({ notice: "The saved open folders could not be read." });
        return [];
      });
    const paths = await this.#branches;
    if (!current()) return;
    if (!this.#branchesApplied) {
      this.#branchesApplied = true;
      if (intent === this.#intent) this.#set({ open: new Set(paths) });
    }
    if (!current()) return;
    await this.list("", this.project.host !== null, activation);
    await this.#restore(activation, intent);
  }
  /** Lists saved open folders whose parents are listed; stops on any cancellation. */
  async #restore(activation: number, intent: number): Promise<void> {
    const current = () => !this.#disposed && this.#active && activation === this.#activation;
    for (const path of [...this.#state.open].toSorted(
      (a, b) => a.split("/").length - b.split("/").length,
    )) {
      if (!current() || intent !== this.#intent) return;
      const parent = path.slice(0, Math.max(0, path.lastIndexOf("/")));
      if (
        path &&
        (!parent || this.#state.open.has(parent)) &&
        this.#state.folders.get(parent)?.state === "ready" &&
        this.#state.folders
          .get(parent)
          ?.entries.some(
            (e) => e.kind === "dir" && e.rawName === path.slice(path.lastIndexOf("/") + 1),
          )
      )
        await this.list(path, false, activation);
    }
  }
  /** Force-lists a folder; on success resumes restoring saved open folders beneath it. */
  async relist(path: string): Promise<boolean> {
    const activation = this.#activation;
    const intent = this.#intent;
    const ok = await this.list(path, true);
    if (ok) await this.#restore(activation, intent);
    return ok;
  }
  list(path: string, force = false, activation?: number): Promise<boolean> {
    if (
      this.#disposed ||
      !this.#active ||
      (activation !== undefined && (!this.#active || activation !== this.#activation))
    )
      return Promise.resolve(false);
    const pending = this.#pending.get(path);
    if (pending) {
      if (pending.revision !== this.#revision)
        return pending.task.then(() => this.list(path, force, activation));
      return force ? pending.task.then(() => this.list(path, true, activation)) : pending.task;
    }
    if (!force && this.#state.folders.get(path)?.state === "ready") return Promise.resolve(true);
    const prior = this.#state.folders.get(path);
    const loadingFolders = new Map(this.#state.folders);
    loadingFolders.set(path, { entries: prior?.entries ?? [], state: "loading" });
    this.#set({ folders: loadingFolders });
    const revision = this.#revision;
    const task = this.client
      .list(this.project.id, path)
      .then((listing) => {
        if (revision !== this.#revision) return false;
        const folders = new Map(this.#state.folders);
        folders.set(path, {
          entries: sorted(listing.entries).slice(0, 5000),
          state: "ready",
          more: Math.max(0, listing.entries.length - 5000),
        });
        this.#set({ folders });
        return true;
      })
      .catch((error: unknown) => {
        if (revision !== this.#revision) return false;
        const folders = new Map(this.#state.folders);
        this.#gitRevision++;
        const offline = error instanceof SessionCommandError && error.code === "connect_failed";
        folders.set(path, {
          entries: offline ? (prior?.entries ?? []) : [],
          state: "failed",
          error: error instanceof Error ? error.message : "The folder could not be listed.",
          offline,
        });
        const open = new Set(this.#state.open);
        if (!offline) open.delete(path);
        this.#set({
          folders,
          open,
          git: "unavailable",
          gitReason: offline
            ? "Offline. Git badges show the last known status."
            : "The folder cannot be read. Git badges show the last known status.",
        });
        return false;
      })
      .finally(() => {
        if (this.#pending.get(path)?.task === task) this.#pending.delete(path);
      });
    this.#pending.set(path, { revision, task });
    return task;
  }
  async toggle(path: string): Promise<void> {
    const intent = this.#intent;
    const want = !(this.#desired.get(path) ?? this.#state.open.has(path));
    this.#desired.set(path, want);
    if (!want && !this.#state.open.has(path)) return;
    if (this.#state.open.has(path)) {
      const open = new Set(this.#state.open);
      open.delete(path);
      this.#set({ open });
      this.#save();
      return;
    }
    const listed = await this.list(path);
    if (!listed) this.#desired.delete(path);
    if (listed && intent === this.#intent && this.#desired.get(path) && !this.#disposed) {
      const open = new Set(this.#state.open);
      open.add(path);
      this.#set({ open });
      this.#save();
    }
  }
  collapse(): void {
    this.#branchesApplied = true;
    this.#intent++;
    this.#desired.clear();
    this.#set({ open: new Set() });
    this.#save();
  }
  #save(): void {
    const paths = [...this.#state.open];
    this.#writes = this.#writes
      .catch(() => {})
      .then(() =>
        this.#disposed
          ? undefined
          : this.client.saveBranches(this.project.id, paths, this.project.path, this.context),
      )
      .catch(() => this.#set({ notice: "The open folders could not be saved." }));
  }
  refresh(): Promise<void> {
    this.#refresh ??= this.#doRefresh().finally(() => {
      this.#refresh = undefined;
    });
    return this.#refresh;
  }
  async #doRefresh(): Promise<void> {
    const activation = this.#activation;
    this.#intent++;
    this.#desired.clear();
    const open = [...this.#state.open].toSorted(
      (a, b) => a.split("/").length - b.split("/").length,
    );
    const ok = await this.list("", true);
    if (!ok) return;
    const reachable = new Set([""]);
    for (const path of open) {
      if (!this.#active || activation !== this.#activation) return;
      const parent = path.slice(0, Math.max(0, path.lastIndexOf("/")));
      if (
        reachable.has(parent) &&
        this.#state.folders
          .get(parent)
          ?.entries.some(
            (e) => e.kind === "dir" && e.rawName === path.slice(path.lastIndexOf("/") + 1),
          )
      ) {
        if (await this.list(path, true)) reachable.add(path);
      } else {
        const folders = new Map(this.#state.folders);
        folders.delete(path);
        const next = new Set(this.#state.open);
        next.delete(path);
        this.#set({ folders, open: next });
      }
    }
    if (this.#active && activation === this.#activation) await this.git();
  }
  async git(): Promise<void> {
    if (this.#state.git === "loading" || this.#disposed || !this.#active) return;
    const revision = ++this.#gitRevision;
    this.#set({ git: "loading" });
    try {
      const result = await this.client.status(this.project.id);
      if (!this.#disposed && revision === this.#gitRevision)
        this.#set({
          changes: result.changes,
          branch: result.branch,
          skipped: result.skipped,
          git: "ready",
          gitReason: "",
        });
    } catch (error) {
      if (!this.#disposed && revision === this.#gitRevision)
        this.#set({
          git: "unavailable",
          gitReason: error instanceof Error ? error.message : "Git is unavailable for this folder.",
        });
    }
  }
  #checkRelative(path: string): void {
    if (
      !path ||
      path.startsWith("/") ||
      path.includes("\\") ||
      path.split("/").some((p) => !p || p === ".." || p === ".")
    )
      throw new Error("Enter a project-relative path.");
  }
  /** Opens every ancestor of `path`; false if cancelled by a newer intent or a listing failed. */
  async #openParents(path: string, intent: number): Promise<boolean> {
    let parent = "";
    for (const part of path.split("/").slice(0, -1)) {
      await this.list(parent);
      parent = parent ? `${parent}/${part}` : part;
      if (!(await this.list(parent)) || intent !== this.#intent || this.#disposed) return false;
      const open = new Set(this.#state.open);
      open.add(parent);
      this.#set({ open });
    }
    this.#save();
    return true;
  }
  async reveal(path: string): Promise<boolean> {
    this.#checkRelative(path);
    return this.#openParents(path, this.#intent);
  }
  /** Opens a directory and its ancestors; never closes one, and yields to Collapse all/refresh. */
  async openDirectory(path: string): Promise<boolean> {
    this.#checkRelative(path);
    const intent = this.#intent;
    if (!(await this.#openParents(path, intent))) return false;
    const listed = await this.list(path);
    if (!listed || intent !== this.#intent || this.#disposed) return false;
    if (!this.#state.open.has(path)) {
      const open = new Set(this.#state.open);
      open.add(path);
      this.#set({ open });
      this.#save();
    }
    return true;
  }
}
export class InspectorStore {
  readonly #trees = new Map<string, ProjectTree>();
  readonly client: InspectorClient;
  constructor(client: InspectorClient) {
    this.client = client;
  }
  tree(project: ProjectView, context = ""): ProjectTree {
    const key = JSON.stringify([project.id, project.host, project.path, context]);
    for (const [prior, tree] of this.#trees)
      if (tree.project.id === project.id && prior !== key) {
        tree.dispose();
        this.#trees.delete(prior);
      }
    let tree = this.#trees.get(key);
    if (!tree) {
      tree = new ProjectTree(project, this.client, context);
      this.#trees.set(key, tree);
    }
    return tree;
  }
}
