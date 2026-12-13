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

## Development

The Rust toolchain is pinned in `rust-toolchain.toml` (1.100.1, with clippy and rustfmt); rustup installs it on the first `cargo` call.

The tests create directories under the temp directory and never delete them. Point `TEMP`, `TMP` and `TMPDIR` at a disposable directory before running them, then delete that directory:

```sh
TEMP=/path/to/disposable TMP=/path/to/disposable TMPDIR=/path/to/disposable cargo test
```
