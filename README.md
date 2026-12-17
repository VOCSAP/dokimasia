# dokimasia

Command-line tool that makes isolated gates, mutation batteries, affected-test selection and CI reads deterministic and cheap in context for coding agents. Work in progress.

## Several gates at once

One gate runs per repository, all its worktrees and projects together, whatever the state directory. Across repositories, a state directory admits one gate at a time unless its `config.toml` (in `DOKIMASIA_HOME`, else `%LOCALAPPDATA%\dokimasia`) says otherwise:

```toml
[gate]
max_parallel = 2
```

A refused gate exits 5 and says why: `gate busy [repository]` while a gate of the same repository runs, `gate busy [capacity]` when every place is taken, `gate busy [admission]` when another gate is being admitted at that instant, `gate busy [work]` when a running gate works in the `--work` folder or in the folder the scratch provider returned, `gate busy [output]` when it holds the `--json` destination, `gate busy [older-build]` when a build that runs one gate at a time holds the state directory, `gate busy [budget]` and `gate busy [oom]` under a memory budget (below). A refused folder or file is neither written nor removed. With `--json`, a refusal carries the code in `admission.reason_code`, and `gate status` of a running gate names its repository in `admission.repository`. `--wait <seconds>` retries for that long. A build without this rule only excludes the other gates of its own state directory.

The work folder and `--json` reservations hold between the gates of one state directory. Every other command (`mutate`, `ci`, `gate status`, ...) and the report of a failed command writes its `--json` file only where no running gate holds it, and writes nothing, saying why on stderr, when it cannot tell.

`max_parallel` above 1 needs Windows, where a place is tied to its process; elsewhere it is refused, `dokimasia doctor` fails its `gate places` check, and one gate runs per state directory. That last limit rests on a lock held on the file `gate.lock` of the state directory: off Windows, if a process renames or removes it while a gate runs, a gate of another repository can be admitted, though two gates of the same repository still exclude each other. On Windows the held file cannot be renamed or removed. The guarantees above hold for one `DOKIMASIA_HOME` only: two state directories do not see each other's work folders or `--json` files. They also assume a scratch provider that gives every gate a new folder of its own, never one it handed out before. A gate with no provider creates `work-<run id>` under its work root and holds that path from its admission, so no other gate adopts the root or the folder before it exists. A folder the provider handed out that has been replaced by another one at the same path before the gate claims it is left alone. Writing a `--json` file reserved by a running gate, or inside the state directory, is refused.

Gates of different repositories still share the machine: a test that needs a fixed port or a shared cache can fail while another gate runs.

## Memory budget

On Windows every gate measures the committed memory of its whole process tree (the peak as the job counts it, not resident memory) and the CPU it used. It keeps, per project and plan, the peak of the last complete run, under `<DOKIMASIA_HOME>/resources/gate`. Nothing is refused by default. A budget in the user `config.toml` turns those figures into admission:

```toml
[gate]
max_parallel = 2
memory_budget_percent = 60
```

`memory_budget_percent` is a whole number from 1 to 100, a share of the physical memory. A gate is admitted when the memory reserved by the running gates of the state directory plus the memory expected of it fits the budget (an exact fit passes), and the memory expected of it alone fits the physical memory available now. The expected memory is the peak of the last complete run of the same plan. A plan never measured reserves the highest peak of its project, with a warning, and a project never measured skips both checks, with a warning. A running gate counts for the larger of its reservation and the peak it has published, and is never stopped for passing it. This is a heuristic about committed memory, not a guarantee against running out of memory: what a gate takes after its admission, other programs and other state directories are not counted.

A refused gate exits 5. `gate busy [budget]` means the reservations and the gate together exceed the budget. `gate busy [oom]` means the gate exceeds the physical memory available, and its reason names the budget too when both fail. With `--json` the figures compared are in `admission.memory`, next to `admission.reason_code`. `--wait <seconds>` retries until running gates end, except when the gate alone exceeds the budget: no gate ending can help, so it is refused at once. A gate that waits for memory says so once on stderr, `dokimasia: waiting: budget|oom|telemetry: <reason>`. A refused gate creates no run files.

A budget needs Windows and a usable measure. A gate under a budget exits 3 when a running gate has no usable sample (missing, older than 5 seconds, or from a counter that failed once commands ran), when physical memory or a memory profile cannot be read, and off Windows. With `--wait <seconds>`, a sample that is only too old is waited for: the gate is retried until a newer one arrives or the delay ends, and exits 3 then. A gate that was never measured before is not a failure.

`dokimasia gate status` without a run id lists the running gates of the state directory: reservation, peak, age of the last sample (`STALE` after 5 seconds), reserved total, budget and available memory. It exits 0 when none run, 5 when some do, 3 when the places cannot be read, and removes nothing. With `--json`, each gate also names in `phase` what it is doing, when its run state says so. `dokimasia doctor` reports the same totals in `gate_admission`, and warns when a gate of the current project would be refused now. `gate status <run_id>` and the verdict carry `resources`: peak, CPU, the reservation and how far the peak went over it, with `measurement_complete` (the final figures were read) and `workload_complete` (the whole plan ran) apart. Off Windows, `resources` is there with `availability` `unsupported` and no figure. `dokimasia schema gate-status` prints the schema of the first.

## Steps run at the same time

Gate steps run one after the other. On Windows, consecutive steps that name the same `parallel_group` run at the same time:

```toml
[gate]
steps = [
  { name = "generate", argv = ["node", "scripts/generate.mjs"] },
  { name = "rust tests", argv = ["cargo", "test", "--locked"], parallel_group = "checks", env = { CARGO_TARGET_DIR = "{work}/rust-target" } },
  { name = "web tests", argv = ["bun", "test"], parallel_group = "checks" },
  { name = "package", argv = ["node", "scripts/validate-package.mjs"] },
]
```

The step after a group starts once every member has ended.

- A blank group name, one holding a control character, and one that comes back after other steps are refused. A group of one step is an ordinary step. Installs take no group. Two members that publish a report cannot name the same document. Off Windows, a group of several steps is refused with exit code 2.
- A red step, or one whose program does not start, does not stop the others. `timeout_min` stays one budget for the whole gate: when it ends, every running member is stopped. Ctrl-C stops them all.
- A gate holds one place whatever the width of its groups. `max_parallel` counts gates, not steps: N gates with groups of W steps run up to N x W commands at once, each with its own threads and processes.
- Each member of a group gets its own `TEMP`, `TMP` and `TMPDIR` under `{work}/tmp`. An `env` entry of the step overrides them, and two members given the same folder share it.
- Everything else is shared: the clone, build and cache folders, generated files, ports, databases, containers, the home directory. The gate does not check that the members are independent. Read them with the `parallel-test-audit` skill of the plugin, then compare a few grouped runs with a sequential one.

No failure is attributed in a run where a group ran: a rerun in a clone that several commands wrote at once could blame one for what another left there. Nothing is rerun, on the lot or on the base, for any step of the run, the sequential ones included. Each reported failure stays `unknown` and `not-checked`, `baseline.reasons` says why, and `rerun_on_base` does nothing. Step results and the exit code are unchanged.

`gate status` lists the running steps, as many as its 20 lines hold, then counts the others. `--json` lists them all in `progress.current_steps`.

## Failed tests of a gate

A gate needs at least one entry in `[gate].steps`: without one, `dokimasia gate` exits 2 before anything runs, and `dokimasia doctor` says so. The other commands accept such a config.

A gate step that publishes a result document has its failing tests named and classed, instead of only a red step:

```toml
[mirror]
stamp_files = ["bun.lock", "package.json"]

[gate]
rerun_argv = ["bun", "test", "--timeout", "30000", "{files}"]
steps = [
  { name = "replay", argv = ["bun", "scripts/replay.ts", "--json", "{work}/replay.json"], report = "ci-replay-json" },
  { name = "typecheck", argv = ["npm", "run", "typecheck"], rerun_on_base = true },
]
```

With `report = "ci-replay-json"`, the path after `--json` must be under `{work}`, and the command must write there a result document with `schema_version: 1`: `verdict` (`pass`, `fail`, `interrupted`), `complete`, a tree of `steps` (`id`, `name`, `status`, `logs`, `substeps`) and `failures` (`step`, `file`, `name`, `error_lines`). The command exits 0 exactly when the verdict is `pass`. An exit code that contradicts the document makes the step fail and says so. A document whose `steps` is empty makes the step fail with `no substeps`. A document that is missing or refused leaves the step to its exit code, with a warning. A link, a path that resolves outside `{work}`, and a document over 8 MiB are refused. The logs of red leaves are copied under `runs/` up to 32 MiB per file and 128 MiB per run; a log past that stays in the work directory, which is then kept.

Each failing test is rerun alone with `rerun_argv`, at the project root, then, when it fails there too, on the base in the same clone:

- red on the base: `pre-existing`;
- green on the base: `regression`;
- green alone (`passes-alone`), or anything that could not be compared: `unknown`.

How a rerun test ended is read from its own `(pass)` or `(fail)` line, never from the exit code, so two tests of one file under one name, and a name holding a line break, stay `unknown`. The class never changes the exit code of the gate, and the reruns share `timeout_min` with the steps.

The installs are not redone on the base. Nothing is compared when the lot changes a `mirror.stamp_files` entry or a toolchain `equals_file`, or when no stamp file is declared. Nothing is compared either when a step left a link over a tracked folder, or a link inside the git dir of the clone, a hard link outside `objects` included, or a `commondir` file there. `baseline.reasons` says why.

`rerun_on_base = true` on a step read by its exit code runs that step again on the base when it is red, and notes `red on base too`. It is not counted among the failures.

`comparison_valid` is true only when at least one test rerun on the base printed a result line for its failure. A step rerun alone leaves it false.

Limits:

- Ignored files built from the lot, such as build outputs, stay in the clone when it returns to the base: a comparison can run over them, and this is not detected.
- The substeps of the document are only counted in the step note, as `N substeps, k red`. The envelope does not list them.
- Failures of a command run with `--docker` are not rerun on the host.
- A clone where a step put a link over a tracked folder is not compared.
- `report = "bun-log"` is accepted and read by exit code only.

## Mutant batteries

```sh
dokimasia mutate --mutants battery.json --test ./tests/parser.test.ts
dokimasia mutate --mutant 'src/parser.ts:limit = 10=>limit = 11' --test ./tests/parser.test.ts
```

A battery file is a JSON array of `{ "id", "file", "anchor", "replacement" }`. The anchor must match exactly once in its file. The tests run once unmutated, which must be green, then once per mutant. Each mutant is `killed`, `killed-weak` (the tests failed only because the code no longer loads), `survived` or `error`. The exit code is 0 when all are killed, 1 when one survives or is killed weakly, 4 when one is an error.

The project declares how to run its tests and how to prepare the mirror they run in:

```toml
[mirror]
stamp_files = ["bun.lock", "package.json"]
reuse_dirs = ["node_modules"]
install = [{ name = "dependencies", argv = ["bun", "install", "--backend=copyfile"] }]

[mutate]
test_argv = ["bun", "test"]
test_arg_pattern = "^\\./tests/[^/]+\\.test\\.ts$"
timeout_s = 300
weak_kill_patterns = ["Cannot find module", "Export named .* not found", "SyntaxError", "Unhandled error between tests"]
```

A machine-local override belongs in `<DOKIMASIA_HOME>/config.toml`, not in the tested repository:

```toml
[mutate]
memory_cap_mib = 4096
```

On Windows, each mutant test command has a hard Job Object limit on the committed memory of its whole process tree. By default the limit is the larger of four times the baseline peak and the baseline peak plus 2 GiB, capped at half of physical RAM with a 1 GiB minimum, then raised if the uncapped baseline itself was higher. The machine-local `memory_cap_mib` replaces that default, but is also raised when necessary so it can never be below the baseline peak. A mutant whose observed job peak reaches the enforced limit is `killed` with `error: "memory-cap"` in JSON. Other exits retain their ordinary reason; the JSON still records the baseline peak and enforced mutant cap. Platforms without Windows Job Objects leave mutants uncapped and say so in the summary and warnings.

Test results are read from the `bun test` summary; no other runner is supported. `bun` reports a parse error as `error: Unexpected ...` rather than `SyntaxError`: the last pattern catches every source that fails to load.

The mirror is a clone kept between batteries. Its `reuse_dirs` are reused only while their content is unchanged; anything else a test run leaves behind is moved out before the next one. A mirror left by an interrupted or failed battery is handed to the scratch provider and built again. Without a provider it stays on disk and is reported.

A battery fails with exit 4, and the next one builds a new mirror, rather than write through what the tests or an install left there: a link over a tracked folder, a mutated file that has a second name or that the tests replaced or removed, a link inside the git dir of the mirror (a hook installed as a symbolic link included), a hard link there outside `objects`, or a `commondir` file there.

`dokimasia mirror drop` frees the disk space of the project's mirror: it hands the recorded mirror to the scratch provider and forgets it. It exits 5 while a battery holds the mirror. When the folder cannot be removed it exits 3 and keeps the record, so the path is not lost. Without a provider it prints the folder to remove yourself; when the provider fails it also prints the remove command, and no later battery reuses that mirror. Once the folder is gone, run `mirror drop` again to erase the record (`mirror drop --id` for a project that is gone, see below). Only the mirror recorded now is concerned: mirrors reported left by earlier batteries, and those of other worktrees, are not.

A mirror is keyed by the path of its checkout, so deleting or moving a checkout leaves its mirror behind. `dokimasia mirror list` shows every recorded mirror, one line each: its id, its status, the project it serves and `(project gone)` when that folder no longer exists. Like every command it prints at most 20 lines: beyond that, read the whole list with `mirror list --json <file>`, the file outside the checkout. A record that does not tell its project shows as `project unknown` until a battery of that project rewrites it. `dokimasia mirror drop --id <id>` releases, from any folder, a mirror whose record names its project, under the same lock and with the same exit codes as `mirror drop`; an unknown or malformed id exits 2 and touches nothing. When the project is gone, the scratch provider starts in the directory you run the command from if it is inside a git repository. If the mirror cannot be removed then, no remove command is printed: the output names the folder to delete by hand, and running `mirror drop --id` again afterwards erases the record. A record naming no project is refused with exit 3 while its folder is there: run `mirror drop` from the project, or remove the folder by hand and run `mirror drop --id` again, which then erases the record. A mirror found inside the recorded checkout, or inside the repository you run the command from, is left alone. `dokimasia doctor` warns with the number of mirrors whose project is gone, without changing its exit code. Sizes are not listed: they would take a walk of every mirror. The records themselves live in `mirrors` under the state directory. When that folder is a symbolic link or a junction, `mutate` and `mirror drop` exit 3 without writing through it, while `mirror list` and `doctor` still read it and warn.

## Affected tests

```sh
dokimasia affected src/server.ts config/settings.json
dokimasia affected --from-lot fix --run
```

Lists the test files a change reaches: by import (`certain`, or `probable` when a link of the chain is resolved only by the `tsconfig` of another folder), because a test reads a changed file as text or names a `--symbol` (`probable`), or because a rule or `--wide` says so (`declared`). Each entry carries the chain that explains it. `--run` runs them with `run_argv`, in the checkout, under a disposable TEMP; it exits 1 when they fail or pass `timeout_s`, and 3 when the runner reports that 0 tests ran. `affected.tests` matching no file is a configuration error (exit 2).

The verdict is `gate` when the list cannot be trusted:

- `dokimasia.toml`, a `package.json` or a `tsconfig` changed, or a rule says so;
- a `tsconfig` chain (`extends` and `references`) is broken or leaves the checkout, or a `package.json` does not parse;
- a `tsconfig` outside the checkout would be read, except one sitting above a project that has its own;
- a file of the project cannot be read, disappears while being read, or leads outside the checkout;
- a file reached by a test has a parse error, or an import that does not resolve or leads to code outside the checkout;
- a test reaches a file matching `affected.exclude`;
- a changed file is gone and there is no graph of an earlier run to tell what reached it.

`--run` then launches nothing and exits 5.

```toml
[affected]
tests = ["tests/**/*.test.ts"]
helpers = ["tests/_*.ts"]
sources = ["**/*.ts", "**/*.tsx", "**/*.js", "**/*.json"]
exclude = ["**/node_modules/**", "dist/**"]
tsconfig = ["app/tsconfig.web.json"]
text_read_calls = ["readFileSync", "readFile", "Bun.file"]
wide_readers = ["tests/tree-*.test.ts"]
run_argv = ["bun", "test", "{files}"]
timeout_s = 600
rules = [
  # Lockfiles and the runtime pin reach every test.
  { when = ["bun.lock", ".bun-version", "bunfig.toml"], verdict = "gate" },
  { when = [".github/workflows/**"], add = ["tests/tree-*.test.ts"] },
]
```

Globs know `*`, `?` and `**`. Specifiers and paths built at run time cannot be followed: the result lists where they are, and the gate stays the guarantee. The import graph of the last run is kept under the state directory, outside the checkout, so that a deleted or renamed file still selects the tests that reached it.

## Scratch provider

By default dokimasia keeps its disposable work directories under `<DOKIMASIA_HOME>/work` and leaves them on disk. A machine-local provider in `<DOKIMASIA_HOME>/config.toml` allocates and removes them instead: `create` prints the absolute path of a new empty directory, `remove` receives that path as its last argument.

```toml
[scratch]
create = ["scratch-tool", "new"]
remove = ["scratch-tool", "drop"]
```

The provider is trusted code: the machine owner configures it in this user file, never the tested repository, and it runs with your rights. dokimasia itself writes nothing in the checkout.

Both commands start in the root of the tested project, so a provider that scopes its folders by repository (it finds the repository from its working directory) works from a plain terminal as well as from an agent. When that folder does not exist, for example `mirror drop --id` of a deleted project, they start in the directory you run the command from if it is inside a git repository, which then counts as the tested project below, and in the temp directory otherwise. A relative path in the arguments is therefore resolved from the project root: use absolute paths or `{root}`. The program itself is resolved from the temp directory, over `PATH` and `PATHEXT`, and made absolute before the working directory changes. A program that resolves, links followed, inside the tested project or its repository is refused and not launched, whether it came from a `PATH` entry or from an absolute path.

Migration: a provider configured with arguments relative to the temp directory now sees them resolved from the project root. Make those arguments absolute, or put the folder under `root` and write `{root}`.

An optional `root` is a fixed absolute folder the provider allocates under. dokimasia creates the missing part of it before each `create`. It refuses a root inside the tested repository, and a root with a link or junction anywhere on its path, a parent included; nothing is created in that case. `{root}` in any `create` or `remove` argument is replaced by it; `{root}` without a `root` is a configuration error (exit 2), and so is a `root` without both commands. Without `root`, the commands run unchanged. `dokimasia doctor` prints the root and the folder the commands start in.

```toml
[scratch]
root = "C:/path/to/scratch"
create = ["moira", "mktemp", "--in", "{root}", "--format", "win"]
remove = ["moira", "rm"]
```

A `moira` provider needs the root declared on the moira side, which only its operator accepts:

```toml
[[location]]
path = "C:/path/to/scratch"
mode = "protected"
applies = "self"
```

With `moira`, the folders belong to the repository of the project. The mirror of a project that is gone may no longer be removable from that scope: `mirror drop --id` then exits 3 and names the folder. Delete it yourself and run `mirror drop --id` again, which erases the record.

## Claude Code hooks

`dokimasia hook PreToolUse` and `dokimasia hook PostToolUse` are command hooks for the `Bash` tool. They read the hook payload on stdin and may answer with `additionalContext`. They never allow or deny a command, and they exit 0 with no output on any failure.

```toml
[hooks]
push_reminder = true
redirect = [
  { match = "\\breplay\\.sh\\b", message = "Use dokimasia gate." },
]
```

`redirect` answers `PreToolUse` with the message of each rule whose regular expression matches the command. The config is searched from the working directory, or in the repository named by `git -C` for a single git command.

`push_reminder` answers `PostToolUse` after a successful `git push`, when the config has a `[ci]` section: the watched workflows, `dokimasia ci status --wait`, and the number of pushes since the last CI verdict of `HEAD` was read. The push is read from a single command or from a chain joined by `&&` only, where a command other than the push may take a message as `"$(cat <<'EOF' ... EOF)"` with a quoted delimiter. It is not counted, and nothing is printed, when the chain changes directory, sets `GIT_DIR` or `GIT_WORK_TREE`, uses another composition (pipe, `;`, `||`, `&`, subshell, any other command substitution), runs in the background, is a dry run, or is a single command that answers `Everything up-to-date`. Nothing is counted either when `ignore` covers every listed workflow. The push count is kept under the state directory; when that directory is inside the repository, neither hook writes nor answers anything.

## Development

The Rust toolchain is pinned in `rust-toolchain.toml` (1.100.1, with clippy and rustfmt); rustup installs it on the first `cargo` call.

The tests create directories under the temp directory and never delete them. Point `TEMP`, `TMP` and `TMPDIR` at a disposable directory before running them, then delete that directory:

```sh
TEMP=/path/to/disposable TMP=/path/to/disposable TMPDIR=/path/to/disposable cargo test
```

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.
