// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ErrorCode } from "./bindings.ts";
import {
  compareDiffNotes,
  diffNoteByteLength,
  type DiffNotesClient,
  type DiffNoteVersionSpec,
  type DiffNoteView,
  formatDiffNotes,
  isBlankDiffNoteBody,
  isValidDiffNotePath,
  MAX_DIFF_NOTE_BYTES,
  MAX_DIFF_NOTES_PER_PROJECT,
  type PreparedDiffNotesView,
  type SaveDiffNoteSpec,
} from "./diff-notes.ts";
import { SessionCommandError } from "./sessions.ts";

export { compareDiffNotes, diffNoteByteLength, formatDiffNotes };

const UTF8 = new TextEncoder();
const MAX_ID_BYTES = 256;

function failure(code: ErrorCode, message: string): SessionCommandError {
  return new SessionCommandError({ code, message });
}

function checkIdentifier(what: string, value: string): void {
  if (value.length === 0 || value.includes("\0")) {
    throw failure("invalid_argument", `${what} is empty or contains NUL`);
  }
  if (UTF8.encode(value).length > MAX_ID_BYTES) {
    throw failure("limit_reached", `${what} exceeds ${String(MAX_ID_BYTES)} bytes`);
  }
}

function validateSpec(note: SaveDiffNoteSpec, resolvedId: string): void {
  checkIdentifier("project id", note.projectId);
  checkIdentifier("diff note id", resolvedId);
  if (diffNoteByteLength(note) > MAX_DIFF_NOTE_BYTES) {
    throw failure("limit_reached", `the note exceeds ${String(MAX_DIFF_NOTE_BYTES)} bytes`);
  }
  if (!isValidDiffNotePath(note.path)) {
    throw failure("invalid_argument", "the path is blank or contains control characters");
  }
  if (
    !Number.isInteger(note.startLine) ||
    !Number.isInteger(note.endLine) ||
    note.startLine < 1 ||
    note.endLine < note.startLine
  ) {
    throw failure("invalid_argument", "the line range is invalid");
  }
  if (note.quoted.includes("\0") || note.body.includes("\0")) {
    throw failure("invalid_argument", "the note contains NUL");
  }
  if (isBlankDiffNoteBody(note.body)) {
    throw failure("invalid_argument", "the note body is blank");
  }
}

export function fakeDiffNotes(): DiffNotesClient {
  const byProject = new Map<string, Map<string, DiffNoteView>>();
  let nextSerial = 1;
  let clockMs = 1_700_000_000_000;

  const projectMap = (projectId: string): Map<string, DiffNoteView> => {
    let notes = byProject.get(projectId);
    if (!notes) {
      notes = new Map();
      byProject.set(projectId, notes);
    }
    return notes;
  };

  return {
    list(projectId) {
      checkIdentifier("project id", projectId);
      const notes = byProject.get(projectId);
      if (!notes) return Promise.resolve([]);
      return Promise.resolve([...notes.values()].toSorted(compareDiffNotes));
    },

    save(spec) {
      const id = spec.id ?? `note-${String(nextSerial++)}`;
      validateSpec(spec, id);
      const notes = projectMap(spec.projectId);
      const existing = notes.get(id);
      if (!existing && notes.size >= MAX_DIFF_NOTES_PER_PROJECT) {
        throw failure(
          "limit_reached",
          `at most ${String(MAX_DIFF_NOTES_PER_PROJECT)} diff notes can be kept per project`,
        );
      }
      const saved: DiffNoteView = {
        id,
        projectId: spec.projectId,
        path: spec.path,
        side: spec.side,
        startLine: spec.startLine,
        endLine: spec.endLine,
        quoted: spec.quoted,
        body: spec.body,
        createdMs: existing ? existing.createdMs : (clockMs += 1),
        revision: existing ? existing.revision + 1 : 1,
      };
      notes.set(id, saved);
      return Promise.resolve({ ...saved });
    },

    delete(projectId, id) {
      checkIdentifier("project id", projectId);
      checkIdentifier("diff note id", id);
      const notes = byProject.get(projectId);
      return Promise.resolve(notes ? notes.delete(id) : false);
    },

    clear(projectId) {
      checkIdentifier("project id", projectId);
      const notes = byProject.get(projectId);
      if (!notes) return Promise.resolve(0);
      const count = notes.size;
      notes.clear();
      return Promise.resolve(count);
    },

    format(projectId) {
      checkIdentifier("project id", projectId);
      const notes = byProject.get(projectId);
      if (!notes || notes.size === 0) return Promise.resolve(null);
      return Promise.resolve(formatDiffNotes([...notes.values()]));
    },

    prepareSend(projectId): Promise<PreparedDiffNotesView | null> {
      checkIdentifier("project id", projectId);
      const notes = byProject.get(projectId);
      if (!notes || notes.size === 0) return Promise.resolve(null);
      const ordered = [...notes.values()].toSorted(compareDiffNotes);
      const payload = formatDiffNotes(ordered);
      if (!payload) return Promise.resolve(null);
      return Promise.resolve({
        payload,
        notes: ordered.map((note) => ({ id: note.id, revision: note.revision })),
      });
    },

    consume(projectId, expected: readonly DiffNoteVersionSpec[]): Promise<number> {
      checkIdentifier("project id", projectId);
      for (const entry of expected) {
        checkIdentifier("diff note id", entry.id);
      }
      const notes = byProject.get(projectId);
      if (!notes || notes.size === 0 || expected.length === 0) return Promise.resolve(0);
      let deleted = 0;
      for (const entry of expected) {
        const current = notes.get(entry.id);
        if (current && current.revision === entry.revision) {
          notes.delete(entry.id);
          deleted += 1;
        }
      }
      return Promise.resolve(deleted);
    },
  };
}

let shared: DiffNotesClient | undefined;

export function sharedFakeDiffNotes(): DiffNotesClient {
  shared ??= fakeDiffNotes();
  return shared;
}
