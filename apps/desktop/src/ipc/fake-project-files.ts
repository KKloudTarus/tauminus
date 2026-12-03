// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type {
  CreateKindSpec,
  FsEntryView,
  FsListingView,
  FsRangeResult,
  FsReadResult,
  FsWriteOptions,
  FsWriteView,
  ProjectFilesClient,
} from "./project-files.ts";
import { SessionCommandError } from "./sessions.ts";

interface FakeNode {
  kind: "file" | "dir";
  bytes: Uint8Array;
}

const encoder = new TextEncoder();

function normalize(path: string): string {
  const parts = path.split("/").filter((p) => p.length > 0 && p !== ".");
  if (parts.includes("..")) {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: "path escapes project root",
    });
  }
  return parts.join("/");
}

function entryView(path: string, node: FakeNode): FsEntryView {
  const name = path.split("/").pop() ?? path;
  return {
    rawName: name,
    name,
    kind: node.kind,
    size: node.bytes.byteLength,
    modified: null,
    mode: node.kind === "dir" ? 0o755 : 0o644,
    uid: null,
    gid: null,
    owner: null,
    group: null,
    sizeClass: node.kind === "file" ? "editable" : null,
  };
}

/** In-memory fake for Vitest and Playwright tests. */
export class FakeProjectFilesClient implements ProjectFilesClient {
  private readonly trees = new Map<string, Map<string, FakeNode>>();

  private tree(projectId: string): Map<string, FakeNode> {
    let t = this.trees.get(projectId);
    if (!t) {
      t = new Map<string, FakeNode>([["", { kind: "dir", bytes: new Uint8Array() }]]);
      this.trees.set(projectId, t);
    }
    return t;
  }

  async list(projectId: string, path: string): Promise<FsListingView> {
    const dir = normalize(path);
    const t = this.tree(projectId);
    const prefix = dir === "" ? "" : `${dir}/`;
    const entries: FsEntryView[] = [];
    for (const [k, node] of t) {
      if (k === "" || !k.startsWith(prefix)) continue;
      const rest = k.slice(prefix.length);
      if (rest.length > 0 && !rest.includes("/")) {
        entries.push(entryView(k, node));
      }
    }
    entries.sort((a, b) => {
      if ((a.kind === "dir") !== (b.kind === "dir")) return a.kind === "dir" ? -1 : 1;
      return a.name.toLowerCase().localeCompare(b.name.toLowerCase());
    });
    return { path: dir === "" ? "/" : `/${dir}`, entries };
  }

  async stat(projectId: string, path: string): Promise<FsEntryView> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    return entryView(key, node);
  }

  async read(projectId: string, path: string, encoding?: string): Promise<FsReadResult> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    if (node.kind !== "file") {
      return { kind: "metadataOnly", entry: entryView(key, node), reason: "notRegularFile" };
    }
    return {
      kind: "text",
      entry: entryView(key, node),
      bytes: new Uint8Array(node.bytes),
      encoding: encoding ?? "UTF-8",
      bom: false,
      lineEnding: "lf",
      mixedLineEndings: false,
      sha256: "",
      byteLength: node.bytes.byteLength,
    };
  }

  async readRange(
    projectId: string,
    path: string,
    offset: number,
    length: number,
  ): Promise<FsRangeResult> {
    const key = normalize(path);
    const node = this.tree(projectId).get(key);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${path}` });
    const slice = node.bytes.slice(offset, offset + length);
    return {
      entry: entryView(key, node),
      offset,
      length: slice.byteLength,
      eof: offset + slice.byteLength >= node.bytes.byteLength,
      bytes: slice,
    };
  }

  async write(
    projectId: string,
    path: string,
    text: string,
    options?: FsWriteOptions,
  ): Promise<FsWriteView> {
    const key = normalize(path);
    const t = this.tree(projectId);
    if (t.has(key) && options?.replace === false) {
      throw new SessionCommandError({ code: "already_exists", message: `already exists: ${path}` });
    }
    const bytes = encoder.encode(text);
    const node: FakeNode = { kind: "file", bytes };
    t.set(key, node);
    return { entry: entryView(key, node), sha256: "", bytesWritten: bytes.byteLength };
  }

  async create(projectId: string, path: string, kind: CreateKindSpec): Promise<FsEntryView> {
    const key = normalize(path);
    const t = this.tree(projectId);
    if (t.has(key)) {
      throw new SessionCommandError({ code: "already_exists", message: `already exists: ${path}` });
    }
    const node: FakeNode = { kind, bytes: new Uint8Array() };
    t.set(key, node);
    return entryView(key, node);
  }

  async rename(
    projectId: string,
    from: string,
    to: string,
    replace: boolean,
  ): Promise<FsEntryView> {
    const src = normalize(from);
    const dst = normalize(to);
    const t = this.tree(projectId);
    const node = t.get(src);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${from}` });
    if (t.has(dst) && !replace) {
      throw new SessionCommandError({ code: "already_exists", message: `already exists: ${to}` });
    }
    t.delete(src);
    t.set(dst, node);
    return entryView(dst, node);
  }

  async copy(projectId: string, from: string, to: string, replace: boolean): Promise<FsEntryView> {
    const src = normalize(from);
    const dst = normalize(to);
    const t = this.tree(projectId);
    const node = t.get(src);
    if (!node) throw new SessionCommandError({ code: "not_found", message: `not found: ${from}` });
    if (t.has(dst) && !replace) {
      throw new SessionCommandError({ code: "already_exists", message: `already exists: ${to}` });
    }
    const copied: FakeNode = { kind: node.kind, bytes: new Uint8Array(node.bytes) };
    t.set(dst, copied);
    return entryView(dst, copied);
  }
}
