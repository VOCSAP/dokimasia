# Changelog

All notable changes to Dokimasia are documented in this file.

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
