# dokimasia

Command-line tool that makes isolated gates, mutation batteries, affected-test selection and CI reads deterministic and cheap in context for coding agents. Work in progress.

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

Test results are read from the `bun test` summary; no other runner is supported. `bun` reports a parse error as `error: Unexpected ...` rather than `SyntaxError`: the last pattern catches every source that fails to load.

The mirror is a clone kept between batteries. Its `reuse_dirs` are reused only while their content is unchanged; anything else a test run leaves behind is moved out before the next one. A mirror left by an interrupted or failed battery is handed to the scratch provider and built again. Without a provider it stays on disk and is reported.

`dokimasia mirror drop` frees the disk space of the project's mirror: it hands the recorded mirror to the scratch provider and forgets it. It exits 5 while a battery holds the mirror. When the folder cannot be removed it exits 3 and keeps the record, so the path is not lost. Without a provider it prints the folder to remove yourself; when the provider fails it also prints the remove command, and no later battery reuses that mirror. Once the folder is gone, run `mirror drop` again to erase the record. Only the mirror recorded now is concerned: mirrors reported left by earlier batteries, and those of other worktrees, are not.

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
