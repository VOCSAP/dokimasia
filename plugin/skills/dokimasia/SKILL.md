---
name: dokimasia
description: "Use in a repo with a dokimasia.toml before running the full test suite, testing in a clone, editing source by hand to check that a test fails, or waiting for CI after git push: the `dokimasia` CLI does it. FR: suite complète, mutant à la main, tests touchés, état de la CI."
---

# dokimasia

`dokimasia` replaces hand-made verification (cloning the repo to run the suite, editing a source file to plant a mutant, polling CI) with one command whose summary fits in 20 lines. Use it instead of those manual steps whenever the repository is configured for it.

## 1. Precondition

1. Look for `dokimasia.toml` in the working directory or any parent. If there is none, do not use this skill: run the project's own commands as usual, and do not create a `dokimasia.toml` unless the user asks for one. Without it every project command exits 2 with `no dokimasia.toml in <dir> or any parent`.
2. Find the binary: `dokimasia --version`, else `"${CLAUDE_PLUGIN_ROOT}/bin/dokimasia" --version` (the plugin's bundled copy). Use whichever answers, in every command below.
3. If neither answers, propose this install to the user and wait for their go-ahead, because it changes the machine:
   `cargo install --git <repo-url> --tag <tag> --locked`
4. `dokimasia doctor` checks the toolchain, the CLI version against the config, and `gh`.

## 2. Lot: freeze, then check

A lot is a named set of files whose md5 and size are recorded.

- Before handing files to another worker, or before a gate on uncommitted work: `dokimasia lot freeze <name> <file>...` or `dokimasia lot freeze <name> --from-diff` (files changed against HEAD plus untracked ones).
- Before committing them: `dokimasia lot check <name>`. Exit 4 means drift; the summary lists each changed, missing or reappeared file. Stop and find out who changed it; do not commit over it.

## 3. Gate: instead of running the full suite yourself

Run one command as a background shell command and wait for its completion notice:

- uncommitted work: `dokimasia gate --manifest <lot>` (after `lot freeze`), or `dokimasia gate --files <file>...`
- committed work only: `dokimasia gate --no-lot`

The gate runs the configured steps in a disposable clone, never in your checkout. The first line is `dokimasia gate: run <run_id> started, verdict <path>`. The summary has one `PASS`/`FAIL`/`TIMEOUT` line per step and ends with `total <time>  exit <N>  cleanup <state>`, then `verdict  <path>`. Open a log only for a step the summary marks `FAIL` or `TIMEOUT`: its path is in `result.logs` of the verdict JSON. A step whose command never started has no log: its summary line gives the cause. If the output is lost, `dokimasia gate status <run_id>` prints the summary again. On a run still alive it exits 5 and shows the finished steps, each running one with its elapsed time (several when steps share a `parallel_group`, with `... N more running` for those the lines cannot hold) and, under `timeout_min`, the budget left. Exit 5 of `gate` itself means it was not admitted, and the reason starts with `gate busy [<code>]`: `repository` (a gate of this repository runs, in any worktree), `capacity` (every place is taken), `admission` (another gate is being admitted at that instant), `older-build` (a build that runs one gate at a time holds the state directory), `work` (a running gate works in that folder), `output` (it holds that `--json` file), `budget` or `oom` (a memory budget of the user config is exceeded: see below). `work` and `output` only see the gates of the same state directory. For `repository`, `capacity`, `admission`, `older-build`, `budget` and `oom` add `--wait <seconds>` rather than starting your own clone; for `work` and `output` pass another folder or file, or wait for the named run.

With a memory budget (`[gate] memory_budget_percent` in the user config, Windows only), a gate is admitted when the committed memory reserved by the running gates plus its expected peak fits the budget and its expected peak fits the physical memory available. `budget` means the running gates leave too little, `oom` means the machine has too little free; with `--json`, `admission.memory` holds the figures compared. A gate that alone exceeds the budget is refused at once: `--wait` cannot help, so do not retry it, and do not raise the budget without the user. Under `--wait`, a gate that waits for memory writes `dokimasia: waiting: ...` once on stderr: it is not an error, let it run. Exit 3 instead of 5 means the memory of a running gate or of the machine cannot be read, which is an environment problem, not a busy one. `dokimasia gate status` without a run id lists the running gates with their reservations and peaks; `dokimasia doctor` says whether a gate of this project would be refused now. The figures are a heuristic on committed memory, not a promise against running out of memory.

## 4. Mutants: never edit the checkout

1. Write a battery file outside the checkout: a JSON array of `{ "id", "file", "anchor", "replacement" }`, where `anchor` matches exactly once in `file`.
2. `dokimasia mutate --mutants <battery.json> --test ./tests/<name>.test.ts`
   One mutant inline: `dokimasia mutate --mutant 'src/parser.ts:limit = 10=>limit = 11' --test ./tests/parser.test.ts` (`--sep <s>` when the code contains `=>`).
3. Mutants apply to HEAD on the persistent mirror. To mutate uncommitted code, add `--files <file>...` or `--manifest <lot>`. Each `--test` must match `[mutate].test_arg_pattern`.
4. Read the table `id  status  applied  line`. `killed` is the only proof the test catches the change; `killed-weak` means the code stopped loading; `SURVIVED` means the test misses it; `error` means the mutant could not be judged. Exit 0 all killed, 1 a survivor or a weak kill, 4 an error.
5. When no more batteries are planned, `dokimasia mirror drop` frees the mirror's disk space. Exit 3 means the folder is still there and its record kept: remove it as printed, then run `mirror drop` again. For a mirror whose project is gone, `dokimasia mirror list` shows its id (20 lines at most: add `--json <file outside the checkout>` for all of them) and `dokimasia mirror drop --id <id>` releases it, provided its record names the project. Run it from inside a git repository, where the scratch provider then starts. If it exits 3, no remove command is printed: tell the user the folder to delete by hand, then run `mirror drop --id <id>` again to erase the record.

## 5. Affected tests: a fast pre-check

`dokimasia affected <changed-file>... --run`, or `dokimasia affected --from-lot <lot> --run`.

The first line ends with `-> <N> tests (targeted)` or `(gate)`. Read the ` gate:` lines (why the list cannot be trusted) and the ` blind spots:` line (computed imports and read paths, parse errors). On a `gate` verdict `--run` launches nothing and exits 5: run the gate. `--run` exits 3 when the runner reports 0 tests. A green targeted run does not replace the gate before a push.

## 6. CI: after every push

Right after each `git push`, run `dokimasia ci status --wait` as a background shell command. It needs a `[ci]` section (exit 2 otherwise) and an authenticated `gh`. `--timeout <min>` (default 60) is accepted only with `--wait`; `--sha <rev>` reads another commit. Exit 5 after the timeout means runs are still in progress; exit 6 means no run exists for the commit, or every one was skipped or neutral (`only skipped runs`). Each workflow is read from the latest run of the commit that was neither skipped nor neutral; one that has none counts as without a run and is marked `no-run-for-head`.

## 7. Exit codes and summaries

| exit | meaning |
|---|---|
| 0 | green |
| 1 | red: failing test or step, surviving mutant |
| 2 | usage or invalid config, unknown lot |
| 3 | environment: toolchain, version pin, gh, unreadable memory telemetry under a budget |
| 4 | integrity: lot drift, non-conforming restore |
| 5 | busy: gate not admitted (places, memory budget) or lock held, gates running for `gate status`, CI still running, affected on a gate verdict |
| 6 | nothing to read: no CI run, or only skipped ones |
| 130 | interrupted, children killed |

Every command prints at most 20 lines; read them before opening anything else. `ci status` and `affected` end with `exit <N>   verdict <path>`; `gate` and `mutate` end with the `total` line and `verdict  <path>`. `--json <file>` writes the full result; that file must be outside the checkout.

`cleanup left <dir>` on the `total` line of `gate` or `mutate`, or `work dir left <dir>` from `affected --run`, means the run's work directory is still on disk (`cleanup.status` is `left` in the verdict JSON); it does not change the exit code. `cleanup.reason` says why, and `cleanup.operator_command`, present when a scratch provider is configured, is the command that removes it. Tell the user the path and that command; do not delete the directory yourself.

## 8. What it does not guarantee

- The project's commands (installs, gate steps, tests) run as configured, with your rights and no sandbox. The clone protects your checkout, not the machine.
- `affected` is a heuristic: it falls back to a `gate` verdict when it cannot trust its list, and paths computed at run time stay invisible to it.
- The plugin's hooks are advisory and fail open: they never allow or deny a command, and print nothing when they fail. A missing reminder proves nothing.
