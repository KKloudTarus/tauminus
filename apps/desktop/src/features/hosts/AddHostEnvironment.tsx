// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host, steps 3 to 5 (spec 4.4, 4.5), after a try signed in and saved
// the host: Preflight reads the host through the shared inventory, Choose
// environment picks the default shell and the session runtime, and Ready
// sums up what a terminal will meet. Nothing is installed but from its
// button, through the install dialog of ADR 0043, and an install counts only
// once a new check finds it.

import { type ReactNode, useEffect, useRef, useState } from "react";

import type { Workbench } from "@/app/workbench.ts";
import { Button } from "@/design/Button.tsx";
import { Radio, RadioGroup } from "@/design/Controls.tsx";
import {
  AgentMark,
  ArrowLeft,
  CheckCircle,
  Layers,
  Minus,
  Server,
  TerminalMark,
  Warning,
  WarningCircle,
} from "@/design/icons.tsx";
import { Select } from "@/design/Select.tsx";
import { InstallDialog } from "@/features/settings-dialog/InstallDialog.tsx";
import type { InstallRuntime, InventoryView, PromptHandler } from "@/ipc/index.ts";

import {
  type Fact,
  type PreflightFacts,
  type RuntimeChoice,
  addedMessage,
  agentsSummary,
  canBeReady,
  described,
  firstRuntime,
  firstShell,
  homeProjectName,
  hostProject,
  installedNow,
  installs,
  readPreflight,
  runtimeOptions,
  runtimeSummary,
  shellToSave,
  terminalRuntime,
} from "./add-host-environment.ts";
import { messageOf } from "./hosts-store.ts";
import "./add-host.css";

type EnvironmentStep = "preflight" | "environment" | "ready";

interface InstallIntent {
  runtime: InstallRuntime;
  operation: "install" | "update";
  handledPlan?: string;
}

/** The host the try saved. */
export interface AddedHost {
  id: string;
  label: string;
  /** `user@host:port` as it signed in. */
  target: string;
  /** SSH questions when opening the saved host, cancelled when this wizard try ends. */
  onPrompt: PromptHandler;
}

interface Options {
  shell: Workbench;
  /** `undefined` until a try signed in and saved the host: the steps wait. */
  host: AddedHost | undefined;
  /** Back from Preflight: to Connection, every entry kept. */
  onBack: () => void;
  /** The host is open in a terminal; the dialog may close. */
  onDone: () => void;
}

interface EnvironmentView {
  step: EnvironmentStep;
  body: ReactNode;
  footer: ReactNode;
  back: () => void;
  backBlocked: string | undefined;
  /** The step on screen stopped at a failure. */
  failed: boolean;
}

const RUNTIME_NAME: Record<InstallRuntime, string> = { tmux: "tmux", "herdr-core": "Herdr Core" };
const isInstall = (runtime: RuntimeChoice | undefined): runtime is InstallRuntime =>
  runtime === "tmux" || runtime === "herdr-core";
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/**
 * Steps 3 to 5 for `host`. Preflight runs once as they open and again only
 * on Retry or after an install; each run has a number, and one that is no
 * longer the latest, or ends after the dialog closed, changes nothing.
 */
export function useEnvironmentSteps({
  shell,
  host,
  onBack,
  onDone,
}: Options): EnvironmentView | undefined {
  const preflight = shell.preflight;
  const [step, setStep] = useState<EnvironmentStep>("preflight");
  const [inventory, setInventory] = useState<InventoryView>();
  const [runtime, setRuntime] = useState<RuntimeChoice>();
  const [chosenShell, setChosenShell] = useState<string>();
  const [installed, setInstalled] = useState<Fact>();
  const [confirmed, setConfirmed] = useState<{
    shell: string;
    launch: "plain" | "tmux";
    summary: string;
  }>();
  const [failure, setFailure] = useState<string>();
  const [openError, setOpenError] = useState<string>();
  const [busy, setBusy] = useState<string>();
  const [installing, setInstalling] = useState<InstallIntent>();
  // Hiding the install dialog keeps the current choice. Choosing again supersedes it.
  const installIntent = useRef<InstallIntent>(undefined);
  // A completed install can precede the first usable server check.
  const completedInstall = useRef<{ host: AddedHost; runtime: InstallRuntime }>(undefined);
  const facts = inventory ? readPreflight(inventory) : undefined;

  const runs = useRef(0);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  /** Runs preflight; the facts, or `undefined` when it could not run or is stale. */
  const check = async (): Promise<{ view: InventoryView; facts: PreflightFacts } | undefined> => {
    if (!preflight || !host) return undefined;
    const mine = ++runs.current;
    setBusy(`Running preflight on ${host.label}…`);
    setFailure(undefined);
    // An install counts only while the latest check finds it.
    setInstalled(undefined);
    try {
      const view = await preflight.run(host.id);
      if (mine !== runs.current || !alive.current) return undefined;
      setInventory(view);
      return { view, facts: readPreflight(view) };
    } catch (error) {
      if (mine !== runs.current || !alive.current) return undefined;
      setStep("preflight");
      setFailure(`Preflight could not run: ${messageOf(error)}`);
      return undefined;
    } finally {
      if (mine === runs.current && alive.current) setBusy(undefined);
    }
  };

  /** Preflight, then Choose environment when every check passed (4.4-R8). */
  const runPreflight = async () => {
    const done = await check();
    if (!done) return;
    if (done.facts.failed.length > 0) {
      setStep("preflight");
      setFailure(`${plural(done.facts.failed.length, "preflight check")} failed`);
      return;
    }
    // A retry keeps what the user chose, while the check still finds it.
    setChosenShell((now) => firstShell(done.facts, now ?? done.view.defaultShell));
    const completed = completedInstall.current;
    if (completed && completed.host === host) {
      const verified = installedNow(done.facts, completed.runtime);
      setInstalled(verified);
      if (
        !done.facts.runtimesUnchecked &&
        !done.facts.runtimes.some((fact) => installs(fact, completed.runtime))
      ) {
        completedInstall.current = undefined;
      }
    }
    setRuntime((now) => {
      if (now === "reuse") return firstRuntime(done.facts);
      // Installed already, so there is nothing to install: it is reused.
      if (isInstall(now) && installedNow(done.facts, now)) return "reuse";
      if (now === "tmux" && done.facts.tmuxCheckReason) return firstRuntime(done.facts);
      return now ?? firstRuntime(done.facts);
    });
    setStep("environment");
  };

  /** Stores the shell when it changed, then shows Ready. */
  const finish = async (
    view: InventoryView,
    shellPath: string,
    choice: RuntimeChoice,
    verified?: Fact,
  ) => {
    if (!host) return;
    setFailure(undefined);
    const checked = readPreflight(view);
    const launch = terminalRuntime(checked, choice, verified);
    const toSave = shellToSave(view, shellPath, launch);
    if (toSave !== undefined && preflight) {
      setBusy(`Saving the default shell of ${host.label}…`);
      try {
        const saved = await preflight.setDefaultShell(host.id, toSave);
        if (!alive.current) return;
        setInventory(saved);
      } catch (error) {
        if (!alive.current) return;
        setFailure(`The default shell was not saved: ${messageOf(error)}`);
        return;
      } finally {
        if (alive.current) setBusy(undefined);
      }
    }
    setConfirmed({
      shell: shellPath,
      launch,
      summary: runtimeSummary(checked, choice, verified),
    });
    setStep("ready");
  };

  /** After an install ended: a failed one says why; a successful one counts once a new check finds it. */
  const recheck = async (intent: InstallIntent) => {
    const current = () => alive.current && installIntent.current === intent;
    if (!host || !shell.installs || !current()) return;
    const wanted = intent.runtime;
    const name = RUNTIME_NAME[wanted];
    let status;
    try {
      status = await shell.installs.status(host.id);
    } catch (error) {
      if (current())
        setFailure(`The result of the ${name} install could not be read: ${messageOf(error)}`);
      return;
    }
    if (!current() || status.phase !== "ended" || !status.outcome) return;
    const planId = status.plan?.id;
    if (planId !== undefined) {
      if (intent.handledPlan === planId) return;
      intent.handledPlan = planId;
    }
    if (status.outcome.kind !== "succeeded") {
      setFailure(`The install of ${name} did not finish: ${status.outcome.message}`);
      return;
    }
    completedInstall.current = { host, runtime: wanted };
    const done = await check();
    if (!done || !current()) return;
    if (done.facts.failed.length > 0) {
      setStep("preflight");
      setFailure(`${plural(done.facts.failed.length, "preflight check")} failed`);
      return;
    }
    const found = installedNow(done.facts, wanted);
    if (!found) {
      if (wanted === "tmux" && (done.facts.tmuxCheckReason || done.facts.tmuxUpdateReason)) {
        setRuntime(firstRuntime(done.facts));
        setFailure(done.facts.tmuxCheckReason ?? done.facts.tmuxUpdateReason);
        return;
      }
      setFailure(
        `${name} was not found when ${host.label} was checked again. Retry the install, choose another runtime, or continue without persistence.`,
      );
      return;
    }
    setInstalled(found);
    // Installed now, so it is reused; Ready says it was installed and re-checked.
    setRuntime("reuse");
    const shellPath = firstShell(done.facts, chosenShell ?? done.view.defaultShell);
    setChosenShell(shellPath);
    if (shellPath !== undefined) await finish(done.view, shellPath, "reuse", found);
  };

  const open = async () => {
    if (!host || !confirmed) return;
    setOpenError(undefined);
    setBusy(`Opening ${host.label}…`);
    try {
      let project = hostProject(shell.projects.getSnapshot().projects, host.id);
      if (!project) {
        // Preflight released its connection. Browsing and adding a remote folder need a live one.
        await shell.projects.connect(host.id, host.onPrompt);
        if (!alive.current) return;
        const home = await shell.projects.browse(host.id, null);
        if (!alive.current) return;
        project = (
          await shell.projects.add({
            host: host.id,
            path: home.path,
            name: homeProjectName(host.label),
          })
        ).added;
      }
      if (!alive.current) return;
      const opened = shell.tabs.newTerminalIn(project, undefined, confirmed.launch);
      if (!opened.ok) {
        setOpenError(opened.reason);
        return;
      }
      shell.toast(addedMessage(host.label, confirmed.shell));
      onDone();
    } catch (error) {
      if (alive.current) setOpenError(`Could not open ${host.label}: ${messageOf(error)}`);
    } finally {
      if (alive.current) setBusy(undefined);
    }
  };

  // Preflight runs as the steps open for a host: again after Back and a new try.
  const startedFor = useRef<AddedHost>(undefined);
  useEffect(() => {
    if (!host || startedFor.current === host) return;
    startedFor.current = host;
    void runPreflight();
  });

  /** Back to Connection: what the steps found goes, and a run under way changes nothing. */
  const leave = () => {
    installIntent.current = undefined;
    completedInstall.current = undefined;
    runs.current += 1;
    setConfirmed(undefined);
    setStep("preflight");
    setInventory(undefined);
    setInstalled(undefined);
    setFailure(undefined);
    setOpenError(undefined);
    setBusy(undefined);
    onBack();
  };

  if (!host) return undefined;
  const state = {
    accepted: true,
    ...(facts && { facts }),
    ...(runtime && { runtime }),
    ...(chosenShell && { shell: chosenShell }),
    ...(installed && { installed }),
    ...(failure !== undefined && { failure }),
  };
  const ready = canBeReady(state);

  const back = () => {
    if (step === "preflight") leave();
    else if (step === "environment") {
      installIntent.current = undefined;
      setFailure(undefined);
      setStep("preflight");
    } else {
      setOpenError(undefined);
      setStep("environment");
    }
  };
  let body: ReactNode;
  let footer: ReactNode;
  if (step === "preflight") {
    body = (
      <>
        {failure && <Failure title={failure} />}
        {busy ? (
          <p className="m-0 text-sm text-muted">{busy}</p>
        ) : facts ? (
          <PreflightList host={host} facts={facts} />
        ) : preflight ? null : (
          <p className="text-sm text-muted">Preflight is not available in this build.</p>
        )}
      </>
    );
    // Back from Choose environment on a clean check goes on without probing the host again.
    const clean =
      busy === undefined &&
      failure === undefined &&
      facts !== undefined &&
      facts.failed.length === 0;
    footer = (
      <>
        <Button
          disabled={busy !== undefined}
          reason="Preflight is running"
          variant="ghost"
          icon={<ArrowLeft />}
          className="tm-step-back"
          onClick={back}
        >
          Back
        </Button>
        <Button
          variant={clean ? "secondary" : "primary"}
          {...(!clean && { "data-autofocus": true })}
          busy={busy !== undefined}
          disabled={busy !== undefined || !preflight}
          reason={preflight ? "Preflight is running" : "Preflight is not available in this build"}
          onClick={() => void runPreflight()}
        >
          Retry preflight
        </Button>
        {clean && (
          <Button variant="primary" data-autofocus onClick={() => setStep("environment")}>
            Continue
          </Button>
        )}
      </>
    );
  } else if (step === "environment" && facts && inventory) {
    const options = runtimeOptions(facts, shell.installs !== undefined);
    const choice = options.find((o) => o.value === runtime);
    const wantsInstall = isInstall(runtime) && !installs(installed, runtime);
    body = (
      <>
        <PreflightList
          host={host}
          facts={facts}
          extra={[
            {
              icon: <TerminalMark />,
              term: "Default shell",
              value: (
                <Select
                  aria-label="Default shell"
                  value={chosenShell}
                  disabled={busy !== undefined}
                  placeholder="Choose a shell"
                  options={facts.shells.map((s) => ({
                    value: s.path,
                    label: `${described(s)} (${s.path})`,
                  }))}
                  onChange={(path) => {
                    installIntent.current = undefined;
                    setChosenShell(path);
                    setFailure(undefined);
                  }}
                />
              ),
            },
            {
              icon: <Layers />,
              term: "Session runtime",
              tone: "choice",
              value: (
                <>
                  <RadioGroup label="Session runtime" className="grid gap-2">
                    {options.map((option) => (
                      <Radio
                        key={option.value}
                        name="add-host-runtime"
                        value={option.value}
                        checked={runtime === option.value}
                        disabled={busy !== undefined || option.unavailable !== undefined}
                        {...(option.unavailable !== undefined && { reason: option.unavailable })}
                        onChange={() => {
                          installIntent.current = undefined;
                          if (option.value !== "reuse") completedInstall.current = undefined;
                          setInstalled(undefined);
                          setRuntime(option.value);
                          setFailure(undefined);
                        }}
                        label={
                          <span className="grid gap-0.5">
                            <span>{option.label}</span>
                            <span className="text-xs text-muted">{option.detail}</span>
                          </span>
                        }
                      />
                    ))}
                  </RadioGroup>
                  {choice && (
                    <p className="mt-2 mb-0" data-testid="runtime-survives">
                      {choice.survives}
                    </p>
                  )}
                </>
              ),
            },
          ]}
        />
        {busy && <p className="mt-3 mb-0 text-sm text-muted">{busy}</p>}
        {failure && (
          <div className="mt-3">
            <Failure title={failure} />
          </div>
        )}
      </>
    );
    const blocked =
      busy !== undefined
        ? busy
        : chosenShell === undefined
          ? "Choose a default shell"
          : runtime === undefined
            ? "Choose a session runtime"
            : choice?.unavailable;
    footer = (
      <>
        <Button
          disabled={busy !== undefined}
          reason={busy ?? ""}
          variant="ghost"
          icon={<ArrowLeft />}
          className="tm-step-back"
          onClick={back}
        >
          Back
        </Button>
        {(facts.tmuxCheckReason || facts.tmuxUpdateReason) && (
          <Button
            disabled={busy !== undefined}
            onClick={() => {
              installIntent.current = undefined;
              void runPreflight();
            }}
          >
            Retry preflight
          </Button>
        )}
        {wantsInstall ? (
          <Button
            variant="primary"
            data-autofocus
            disabled={blocked !== undefined}
            {...(blocked !== undefined && { reason: blocked })}
            busy={busy !== undefined}
            onClick={() => {
              setFailure(undefined);
              const intent: InstallIntent = {
                runtime,
                operation: runtime === "tmux" && facts.tmuxUpdateReason ? "update" : "install",
              };
              completedInstall.current = undefined;
              installIntent.current = intent;
              setInstalling(intent);
            }}
          >
            {failure && runtime !== "herdr-core" ? "Retry install" : choice?.label}
          </Button>
        ) : (
          <Button
            variant="primary"
            data-autofocus
            disabled={blocked !== undefined}
            {...(blocked !== undefined && { reason: blocked })}
            busy={busy !== undefined}
            onClick={() => {
              installIntent.current = undefined;
              if (chosenShell !== undefined && runtime)
                void finish(inventory, chosenShell, runtime, installed);
            }}
          >
            {preflight &&
            chosenShell !== undefined &&
            runtime &&
            shellToSave(inventory, chosenShell, terminalRuntime(facts, runtime, installed)) !==
              undefined
              ? "Save and review"
              : "Review"}
          </Button>
        )}
      </>
    );
  } else {
    body =
      ready && facts && confirmed ? (
        <>
          <FactRows
            rows={[
              {
                icon: <Server />,
                term: "Target",
                value: <span className="font-mono">{host.target}</span>,
              },
              {
                icon: <TerminalMark />,
                term: "Default shell",
                value: <span className="font-mono">{confirmed.shell}</span>,
              },
              { icon: <Layers />, term: "Runtime", value: confirmed.summary },
              { icon: <AgentMark />, term: "Agents", value: agentsSummary(facts) },
            ]}
          />
          {busy && <p className="m-0 text-sm text-muted">{busy}</p>}
          {openError && <Failure title={openError} />}
        </>
      ) : (
        <Failure title="Not ready: a check failed. Go back to fix it." />
      );
    footer = (
      <>
        <Button
          disabled={busy !== undefined}
          reason={busy ?? ""}
          variant="ghost"
          icon={<ArrowLeft />}
          className="tm-step-back"
          onClick={back}
        >
          Back
        </Button>
        <Button
          variant="primary"
          data-autofocus
          disabled={!ready || busy !== undefined}
          reason={busy ?? "A check failed"}
          busy={busy !== undefined}
          onClick={() => void open()}
        >
          {`Open ${host.label}`}
        </Button>
      </>
    );
  }

  return {
    step,
    back,
    backBlocked: busy,
    // The install dialog stays over every step until it is closed, so its
    // result shows even once a re-check moved the steps on to Ready.
    body: (
      <>
        {body}
        {/* Mounted before its text changes, so each busy line is read out. */}
        <output className="sr-only">{busy ?? ""}</output>
        {installing && shell.installs && (
          <InstallDialog
            key={`${host.id}:${installing.runtime}`}
            client={shell.installs}
            host={host.id}
            label={host.label}
            runtime={installing.runtime}
            operation={installing.operation}
            onClose={() => setInstalling(undefined)}
            onEnded={() => void recheck(installing)}
          />
        )}
      </>
    ),
    footer,
    failed: (step !== "ready" && failure !== undefined) || (step === "ready" && !ready),
  };
}

function Failure({ title }: { title: string }) {
  return (
    <div
      role="alert"
      className="mb-3 flex gap-2 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm"
    >
      <Warning className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
      <p className="m-0 min-w-0 break-words">{title}</p>
    </div>
  );
}

/**
 * What preflight found, one row per kind. A check that could not run on this
 * host names why, and a failed check names its reason.
 */
function PreflightList({
  facts,
  extra = NO_ROWS,
}: {
  host: AddedHost;
  facts: PreflightFacts;
  /** Rows to add after the facts, such as the default shell's picker. */
  extra?: readonly FactRow[];
}) {
  const shells = facts.shells
    .map((s) => (s.name === facts.login?.name ? `${s.name} (login)` : s.name))
    .join(", ");
  const rows: FactRow[] = [];
  if (facts.os)
    rows.push({ icon: <CheckCircle className="text-ok" />, term: "System", value: facts.os });
  if (facts.shells.length > 0)
    rows.push({ icon: <CheckCircle className="text-ok" />, term: "Shells", value: shells });
  if (facts.agents.length > 0)
    rows.push({
      icon: <CheckCircle className="text-ok" />,
      term: "Agent CLIs",
      value: facts.agents.map((a) => `${a.name}${a.version ? ` ${a.version}` : ""}`).join(", "),
    });
  if (facts.runtimes.length > 0)
    rows.push({
      icon: <CheckCircle className="text-ok" />,
      term: "Runtimes",
      value: facts.runtimes.map(described).join(", "),
    });
  // An unchecked runtime is listed below as unsupported or failed, never as absent.
  else if (!facts.runtimesUnchecked)
    rows.push({
      icon: <Minus />,
      term: "Runtimes",
      value: "No tmux or Herdr Core installed",
      tone: "muted",
    });
  for (const u of facts.unsupported)
    rows.push({
      id: `unsupported:${u.check}`,
      icon: <Minus />,
      term: u.check,
      value: `Not supported here: ${u.reason}`,
      tone: "muted",
    });
  for (const f of facts.failed)
    rows.push({
      id: `failed:${f.check}`,
      icon: <WarningCircle className="text-danger" />,
      term: f.check,
      value: `Check failed: ${f.reason}`,
      tone: "danger",
    });
  rows.push(...extra);
  return <FactRows label="Preflight results" rows={rows} />;
}

const NO_ROWS: readonly FactRow[] = [];

interface FactRow {
  /** Unique among the rows; the term when omitted. */
  id?: string;
  icon: ReactNode;
  term: string;
  value: ReactNode;
  /** `muted` for a check that could not run here, `choice` for a row of options. */
  tone?: "danger" | "muted" | "choice";
}

/** Facts as quiet rows: a mark, a name and its value, without rules between them. */
function FactRows({ rows, label }: { rows: readonly FactRow[]; label?: string }) {
  return (
    <dl className="add-host-facts" {...(label && { "aria-label": label })}>
      {rows.map((row) => (
        <div key={row.id ?? row.term} data-tone={row.tone}>
          <dt>
            <span aria-hidden="true">{row.icon}</span>
            {row.term}
          </dt>
          <dd>{row.value}</dd>
        </div>
      ))}
    </dl>
  );
}
