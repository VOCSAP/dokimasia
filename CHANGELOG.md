# Changelog

All notable changes to Dokimasia are documented in this file.

## 0.3.0 - 2026-12-17

### Added

- `[gate] memory_budget_percent` in the user config: a gate is admitted only when the committed memory reserved by the running gates plus its own expected peak fits that share of the physical memory, and its expected peak fits the memory available. Windows only.
- Every gate learns the committed memory peak and CPU of its process tree per project and plan, and reports them in `resources` of its verdict and of `gate status <run_id>`.
- `gate busy [budget]` and `gate busy [oom]` refusals with the figures compared in `admission.memory`. A gate that alone exceeds the budget is refused at once, even with `--wait`. A measure that cannot be read exits 3.
- `dokimasia gate status` without a run id lists the running gates, their reservations and peaks, with the `phase` each one is in. `dokimasia doctor` reports the same in `gate_admission`, and the new `gate-status` schema describes the first.
- With `--wait`, a gate under a budget waits for a running gate whose last sample is too old instead of exiting 3 at once.
- A gate that waits for memory says so once on stderr, `dokimasia: waiting: budget|oom|telemetry: <reason>`.
- Where memory is not counted, `resources` says so with `availability` `unsupported`.

### Changed

- The admission protocol is now 2. A build of an earlier protocol and this one refuse each other's running places, so upgrade once the running gates have ended.
- A sample of a gate that panicked or did not finish stays on disk and is learned as a partial run by a later admission.
- A `ci-replay-json` step whose document has no step fails with `no substeps` instead of passing.
- `ci status` reads each workflow from the latest run of the commit that was neither skipped nor neutral, so a skipped run no longer hides a failed one. A workflow without such a run counts as without a run, which `--wait` polls for within the grace period. When every run of the commit was skipped or neutral it exits 6 with `only skipped runs` instead of 0.

### Fixed

- `mutate` exits 3 before writing anything when the `mirrors` folder of the state directory is a symbolic link or a junction, as `mirror drop` does; `mirror list` and `doctor` still read it and warn.
- `mirror drop --id` releases the mirror of a gone project: the remove command starts in the caller's directory when that is inside a git repository. When the mirror still cannot be removed, the output names the folder to delete by hand and the drop to run again.
- A command whose own timeout elapsed while it was still suspended ends as timed out without running.
- A command that never started leaves no log: gates, `doctor` toolchain probes and mirror installs no longer list an empty one, and a log the system refuses to remove is named.

## 0.2.0 - 2026-12-16

### Added

- `parallel_group` on gate steps: consecutive steps of one group run at the same time, on Windows. Each member of a group gets its own temporary directory, and the gate still takes one place.
- `gate status` lists every step running at once, and `progress.current_steps` carries them in its JSON.
- A run where a group ran attributes no test failure: nothing is rerun on the lot or on the base, each failure stays `unknown`, and the step results and exit code are unchanged.

### Changed

- `[gate] max_parallel` above 1 is no longer experimental: the warning on stderr and in `dokimasia doctor` is gone. It holds on Windows, for one `DOKIMASIA_HOME`, with a scratch provider that gives every gate a new folder of its own.
- A gate without a scratch provider creates `work-<run id>` under its work root and reserves that path when it is admitted, so another gate cannot adopt the root or the folder before it exists.
- A work folder is claimed only if its path still names the folder the provider handed out: the gate keeps that folder open until the claim, so its identifier cannot be taken by a replacement.
- Off Windows, `dokimasia doctor` fails its `gate places` check when `max_parallel` is above 1, since the gate refuses it.
- A gate removes its admission entry under the admission transaction, and a work claim that cannot be written leaves the gate holding what it held before.

## 0.1.1

### Added

- Experimental parallel gate admission through `[gate] max_parallel`, with one running gate per repository.
- Bounded red-test observations in gate reports.
- Per-mutant memory caps and whole-run memory and CPU measurement.
- A repository self-gate through `dokimasia gate`.

### Changed

- `--json` outputs are published through the admission transaction and are refused inside `DOKIMASIA_HOME` with exit code 2.
- Scratch-provider commands start in the project root, so relative arguments resolve from the checked project.
- Gate admission refuses a process whose creation time cannot be read.
- A provider folder is left in place when its reservation cannot be claimed.

## 0.1.0

### Added

- First public release with a Windows x64 Claude Code plugin archive and marketplace manifest.
