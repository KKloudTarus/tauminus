// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type ChangeStateView,
  type DiffLineView,
  type FileDiffView,
  type GitBranchView,
  type GitEntryView,
  type GitStatusView,
  type HunkView,
  type LineKindView,
  commands,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type {
  ChangeStateView,
  DiffLineView,
  FileDiffView,
  GitBranchView,
  GitEntryView,
  GitStatusView,
  HunkView,
  LineKindView,
};

/** Longest commit message accepted, in bytes. */
export const MAX_COMMIT_MESSAGE_BYTES = 64 * 1024;
/** Quiet time after the last change before the Changes list refreshes. */
export const GIT_REFRESH_DEBOUNCE_MS = 500;

/**
 * The Git changes of a project, read with `git` on the project's host. A
 * change returns nothing: read the status again. A failed command throws a
 * `SessionCommandError`: `unsupported` for a folder outside a repository,
 * `not_allowed` when Git refused (its own reason in the message, at most
 * 4 KiB), and a message that starts with `message:` or `path:` names the
 * field it belongs to.
 */
export interface GitClient {
  /** The branch and the changed files. Only reads. */
  status(project: string): Promise<GitStatusView>;
  /** One file against HEAD; an untracked file shows as new. Only reads. */
  diff(project: string, path: string, untracked: boolean): Promise<FileDiffView>;
  /** Stages the files as they are in the working tree, deletions included. */
  stage(project: string, paths: string[]): Promise<void>;
  /** Takes the files out of the index; the working tree is kept. */
  unstage(project: string, paths: string[]): Promise<void>;
  /** Refused with nothing staged or no message. The repository's hooks run. */
  commit(project: string, message: string): Promise<void>;
}

type Result<T> = Promise<
  | { status: "ok"; data: T }
  | { status: "error"; error: { code: SessionCommandError["code"]; message: string } }
>;

async function unwrap<T>(result: Result<T>): Promise<T> {
  const outcome = await result;
  if (outcome.status === "error") throw new SessionCommandError(outcome.error);
  return outcome.data;
}

export const tauriGit: GitClient = {
  status: (project) => unwrap(commands.gitStatus(project)),
  diff: (project, path, untracked) => unwrap(commands.gitDiff(project, path, untracked)),
  stage: async (project, paths) => {
    await unwrap(commands.gitStage(project, paths));
  },
  unstage: async (project, paths) => {
    await unwrap(commands.gitUnstage(project, paths));
  },
  commit: async (project, message) => {
    await unwrap(commands.gitCommit(project, message));
  },
};
