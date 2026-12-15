# Changelog

All notable changes to Dokimasia are documented in this file.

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
