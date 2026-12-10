// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { commands } from "./bindings.ts";
import type {
  CommandError,
  GitCommitView,
  GitDiffScopeSpec,
  GitDiffView,
  GitPushView,
  GitRefreshTriggerSpec,
  GitStatusView,
} from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";

export type {
  GitCommitView,
  GitDiffContentView,
  GitDiffHunkView,
  GitDiffScopeSpec,
  GitDiffView,
  GitFileStateSpec,
  GitPushView,
  GitRefreshTriggerSpec,
  GitStatusEntryView,
  GitStatusView,
} from "./bindings.ts";

export interface GitClient {
  status(
    projectId: string,
    trigger: GitRefreshTriggerSpec,
    withCounts?: boolean,
  ): Promise<GitStatusView>;
  diff(projectId: string, path: string, scope?: GitDiffScopeSpec): Promise<GitDiffView>;
  stage(projectId: string, paths: readonly string[]): Promise<void>;
  unstage(projectId: string, paths: readonly string[]): Promise<void>;
  /** With `amend`, the commit replaces the last one, which must not be pushed yet. */
  commit(projectId: string, message: string, amend?: boolean): Promise<GitCommitView>;
  /** Pushes the branch to its upstream; never forced. */
  push(projectId: string): Promise<GitPushView>;
  /** Returns tracked files to HEAD; their local changes are lost. */
  rollback(projectId: string, paths: readonly string[]): Promise<void>;
  /** The last commit's message, for an amend to start from; null before the first commit. */
  headMessage(projectId: string): Promise<string | null>;
  /**
   * Which of `paths` (repository-relative; the entries of one folder, at
   * most 2,000) Git ignores, for the Files tree to dim. Tracked files are
   * never reported.
   */
  ignored(projectId: string, paths: readonly string[]): Promise<string[]>;
}

type Result<T> = Promise<{ status: "ok"; data: T } | { status: "error"; error: CommandError }>;

async function unwrap<T>(result: Result<T>): Promise<T> {
  const outcome = await result;
  if (outcome.status === "error") throw new SessionCommandError(outcome.error);
  return outcome.data;
}

export const tauriGit: GitClient = {
  status: (projectId, trigger, withCounts = false) =>
    unwrap(commands.gitStatus(projectId, trigger, withCounts)),
  diff: (projectId, path, scope) => unwrap(commands.gitDiff(projectId, path, scope ?? null)),
  stage: (projectId, paths) => unwrap(commands.gitStage(projectId, [...paths])).then(() => {}),
  unstage: (projectId, paths) => unwrap(commands.gitUnstage(projectId, [...paths])).then(() => {}),
  commit: (projectId, message, amend = false) =>
    unwrap(commands.gitCommit(projectId, message, amend)),
  push: (projectId) => unwrap(commands.gitPush(projectId)),
  rollback: (projectId, paths) =>
    unwrap(commands.gitRollback(projectId, [...paths])).then(() => {}),
  headMessage: (projectId) => unwrap(commands.gitHeadMessage(projectId)),
  ignored: (projectId, paths) => unwrap(commands.gitIgnored(projectId, [...paths])),
};
