// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type CommandError, commands } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type DiffNoteSideSpec = "old" | "new";

export interface DiffNoteVersionSpec {
  id: string;
  revision: number;
}

export interface PreparedDiffNotesView {
  payload: string;
  notes: DiffNoteVersionSpec[];
}

export interface DiffNoteView {
  id: string;
  projectId: string;
  path: string;
  side: DiffNoteSideSpec;
  startLine: number;
  endLine: number;
  quoted: string;
  body: string;
  createdMs: number;
  revision: number;
}

export interface SaveDiffNoteSpec {
  id: string | null;
  projectId: string;
  path: string;
  side: DiffNoteSideSpec;
  startLine: number;
  endLine: number;
  quoted: string;
  body: string;
}

export const MAX_DIFF_NOTES_PER_PROJECT = 200;
export const MAX_DIFF_NOTE_BYTES = 4 * 1024;

const UTF8 = new TextEncoder();

function compareText(a: string, b: string): number {
  if (a === b) return 0;
  const left = Array.from(a);
  const right = Array.from(b);
  const len = Math.min(left.length, right.length);
  for (let i = 0; i < len; i += 1) {
    const diff = (left[i]!.codePointAt(0) ?? 0) - (right[i]!.codePointAt(0) ?? 0);
    if (diff !== 0) return diff;
  }
  return left.length - right.length;
}

function sideRank(side: DiffNoteSideSpec): number {
  return side === "old" ? 0 : 1;
}

export function compareDiffNotes(a: DiffNoteView, b: DiffNoteView): number {
  return (
    compareText(a.path, b.path) ||
    a.startLine - b.startLine ||
    a.endLine - b.endLine ||
    sideRank(a.side) - sideRank(b.side) ||
    a.createdMs - b.createdMs ||
    compareText(a.id, b.id)
  );
}

export function diffNoteByteLength(
  note: Pick<SaveDiffNoteSpec, "path" | "quoted" | "body">,
): number {
  return (
    UTF8.encode(note.path).length + UTF8.encode(note.quoted).length + UTF8.encode(note.body).length
  );
}

export function sanitizeDiffNoteText(text: string): string {
  // Keep line breaks and tab indentation while stripping terminal controls (including ESC and CSI).
  return text
    .replaceAll("\r\n", "\n")
    .replaceAll("\r", "\n")
    .replaceAll(/[^\P{Cc}\n\t]/gu, "");
}

export function isValidDiffNotePath(path: string): boolean {
  return path.trim().length > 0 && !/\p{Cc}/u.test(path);
}

export function isBlankDiffNoteBody(body: string): boolean {
  return sanitizeDiffNoteText(body).trim().length === 0;
}

function splitRustLines(text: string): string[] {
  if (text.length === 0) return [];
  const trimmed = text.endsWith("\n") ? text.slice(0, -1) : text;
  return trimmed.split("\n");
}

export function formatDiffNotes(notes: readonly DiffNoteView[]): string | null {
  if (notes.length === 0) return null;
  const ordered = [...notes].toSorted(compareDiffNotes);
  const sections: string[] = [];
  for (const note of ordered) {
    const cleanPath = note.path.replaceAll(/\p{Cc}/gu, "");
    if (cleanPath.trim().length === 0) continue;
    const body = sanitizeDiffNoteText(note.body).replace(/\n+$/u, "");
    if (body.trim().length === 0) continue;
    let block = `${cleanPath}:L${String(note.startLine)}`;
    if (note.endLine !== note.startLine) {
      block += `-L${String(note.endLine)}`;
    }
    if (note.side === "old") {
      block += " (old)";
    }
    for (const line of splitRustLines(sanitizeDiffNoteText(note.quoted))) {
      block += `\n> ${line}`;
    }
    block += `\n${body}`;
    sections.push(block);
  }
  if (sections.length === 0) return null;
  const payload = sections.join("\n\n").replace(/[\r\n]+$/u, "");
  return payload.length > 0 ? payload : null;
}

export interface DiffNotesClient {
  list(projectId: string): Promise<DiffNoteView[]>;
  save(note: SaveDiffNoteSpec): Promise<DiffNoteView>;
  delete(projectId: string, id: string): Promise<boolean>;
  clear(projectId: string): Promise<number>;
  format(projectId: string): Promise<string | null>;
  prepareSend(projectId: string): Promise<PreparedDiffNotesView | null>;
  consume(projectId: string, notes: readonly DiffNoteVersionSpec[]): Promise<number>;
}

type Result<T> = Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>;

async function unwrap<T>(result: Result<T>): Promise<T> {
  const outcome = await result;
  if (outcome.status === "error") throw new SessionCommandError(outcome.error);
  return outcome.data;
}

export const tauriDiffNotes: DiffNotesClient = {
  list: (projectId) => unwrap(commands.gitDiffNotesList(projectId)),
  save: (note) => unwrap(commands.gitDiffNotesSave(note)),
  delete: (projectId, id) => unwrap(commands.gitDiffNotesDelete(projectId, id)),
  clear: (projectId) => unwrap(commands.gitDiffNotesClear(projectId)),
  format: (projectId) => unwrap(commands.gitDiffNotesFormat(projectId)),
  prepareSend: (projectId) => unwrap(commands.gitDiffNotesPrepareSend(projectId)),
  consume: (projectId, notes) => unwrap(commands.gitDiffNotesConsume(projectId, [...notes])),
};
