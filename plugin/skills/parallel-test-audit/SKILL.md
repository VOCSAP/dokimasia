---
name: parallel-test-audit
description: "Use before running tests in parallel or splitting a suite: before enabling --parallel or more test threads, sharding the suite across jobs, or running test or gate steps at the same time, and when asked 'can these tests run in parallel' or 'is it safe to shard the test suite'. FR: les tests supportent-ils le parallèle, peut-on paralléliser la suite, découper la suite."
---

# Parallel test audit

Read the test code of a repository and say, target by target, whether it survives the parallel mode the user wants. A static read finds shared resources; it cannot prove that tests do not interfere, so every report ends with a measurement that would confirm it.

## 1. Name the parallel unit first

Whether a hazard matters depends on what runs at the same time. Find the runner (manifest, CI workflow, test script) and the mode requested, then read the matching row.

| runner and mode | runs at the same time | shared between concurrent tests |
|---|---|---|
| `bun test` (default) | nothing: files one after the other, tests in order | one process and one global object for the whole suite |
| `bun test --parallel[=N]` | test files, in worker processes; with one worker (`--parallel=1`, or a suite of one file) the files run in the main process | filesystem, ports, databases, containers. `--parallel` implies `--isolate`: `globalThis`, `process.env` and `process.cwd()` are restored between files, unless `--no-isolate` |
| `bun test --concurrent`, `test.concurrent` | async tests of one file, on one thread | everything in the file, module state included; order inside the file is lost |
| `bun test --shard=i/n` | slices of the file list, on other jobs | whatever the jobs share (same host: all of the above) |
| `cargo test` (default, or `-- --test-threads=N` for N threads) | libtest binaries: tests of ONE binary run as threads of one process; binaries (unit tests, each `tests/*.rs`, then doctests) one after the other. Rustdoc doctests: each doctest runs in its own process (even when the 2024 edition merges their compilation) | libtest binaries: everything, process state included: env vars, current dir, statics; this is already live today. Doctests: external resources stay shared (filesystem, ports, databases) |
| `cargo nextest run` | every test in its own process | filesystem, ports, databases. A `static Mutex` or `#[serial]` that serializes tests stops working: it is per process |
| several commands at once (gate steps, CI jobs on one runner, two suites on one checkout) | whole commands | the checkout, build dir (`target/`, `node_modules/.cache`), ports, databases, containers |
| other runners | read their docs for the unit: thread, process or machine | thread: all hazards. Process on one host: all but in-process state. Machine: external services only |

For the gate steps of a repository with a `dokimasia.toml`, the concurrent sets are its waves: the consecutive `[gate].steps` that name the same `parallel_group`. Audit each wave on its own, since two waves never run at the same time. For each member, list what it writes and what it reads, then compare the members two by two. The gate separates only `TEMP`, `TMP` and `TMPDIR`, one folder per member, unless the `env` of a step sets them: report two members given the same folder. The members share the rest, the clone included: build and cache folders, generated files, snapshots, ports, databases, containers, the home directory. A build lock shared by two members does not break them, but can cancel the time the group was meant to save.

## 2. Search every hazard class

List every test target first (each test file, each Rust test binary, each command). Then search the whole test tree plus its helpers, setup and fixture files (`tests/common`, preload scripts, `conftest.py`, shared config modules) and the production code the tests start (a server with a default port). Follow a constant to its definition: a port exported by a helper and imported by two files is one shared port.

| hazard | look for | parallel-safe form |
|---|---|---|
| fixed network port | `listen(`, `Bun.serve({ port`, `TcpListener::bind("127.0.0.1:8080")`, `localhost:<digits>`, port constants | port 0 (the OS assigns a free port) and read the bound port back. A port derived from `BUN_TEST_WORKER_ID` is distinct only inside ONE `bun test --parallel` invocation with no concurrent tests in a file: every invocation numbers its workers from 1, so for several commands or shards at once on one host use port 0 or a prefix unique per run |
| fixed path outside a per-test temp dir | writes to a literal or relative path, `/tmp/<fixed name>`, `env::temp_dir().join("<fixed>")`, the home or config dir | `mkdtemp`, `tempfile::tempdir()`, a name with pid and counter |
| fixtures written into the repo | writes under the checkout (relative to cwd, `__dirname`, `CARGO_MANIFEST_DIR`), snapshot or golden updates | write under a temp dir; read fixtures, never write them |
| Docker resources with fixed names | `docker run --name`, `container_name:`, fixed compose project, named volumes, image tags built by tests | names suffixed with a run id; compose `-p <unique>` |
| process environment changed | `process.env.X =`, `delete process.env`, `env::set_var`, `env::remove_var` | pass env to the child (`Command::env`, `Bun.spawn({ env })`); never mutate the process env |
| global process state | module-level mutable variables, `globalThis`, `mock.module`, spies on shared objects, `static` + `Mutex`/`OnceLock` holding test config, global logger init, `process.exit`, signal handlers | state created inside the test; mocks restored in `afterEach` |
| shared database or sqlite file | a fixed db file path, fixed database or schema name, one shared server | `:memory:`, one file per test in its temp dir, a name per worker |
| locks | lock files at fixed paths, `flock`, named mutexes, advisory DB locks, `#[serial]`, `static LOCK: Mutex<()>` | a lock in a per-test dir; a serial group the runner understands |
| clock and real time | `sleep`, tight `elapsed() <` or timeout assertions, `Date.now()` or nanos used as a unique id, global fake timers (`setSystemTime`) | poll a condition with a generous bound; ids from a counter |
| current directory changed | `process.chdir`, `env::set_current_dir`, relative paths that depend on cwd | absolute paths; `Command::current_dir`, `Bun.spawn({ cwd })` |
| order assumed | a test reading what an earlier test wrote (file, variable, row), state shared through `beforeAll` and mutated by tests | each test builds its own input |

In a Rust binary with several threads, treat `env::set_var` and `env::remove_var` as unsound on every OS but Windows, even when no test reads that variable and whatever a `// SAFETY` comment says, because any thread reading the environment (a child spawn, a DNS lookup) races with them; pass the variable to the child with `Command::env` instead.

## 3. Give each target a verdict

- **blocking**: under the requested mode, this target and another one that can run at the same time use the same exclusive resource (port, writable path, database, container name), or it changes process state that concurrent tests in the same process read. Parallel runs break without a code change.
- **isolate**: the hazard stays inside this target or a named group, or it is timing that may fail under load. Safe if the target or group runs alone or serially (its own step, `test.serial`, one thread for that binary, a nextest test group).
- **parallelizable**: no hazard found by this read. Write it that way; never write "safe".
- **unknown**: the read cannot follow what the target uses (an opaque script, a dependency's own runner, a path or port computed at run time). It is not a candidate for a `parallel_group` until it is read or measured.

For a wave, `blocking` and `isolate` both mean the member leaves the group or changes before it joins, and only `parallelizable` members are candidates.

One row per target, the clean ones included, so the reader sees what was covered.

## 4. Report

Write these five sections, in this order, every time:

1. **Scope**: runner and version if known, mode requested, parallel unit from section 1, targets read and targets not read.
2. **Verdicts**: a table `target | verdict | hazard | evidence`, evidence as `file:line` plus the code fragment.
3. **Recommendations**: the smallest change per blocking or isolate row, one line each, citing the row.
4. **Confirmation measure**: commands for the detected runner, to be run by the user or with their go-ahead (it runs the suite three times or more):
   - a sequential baseline: `bun test`, or `cargo test -- --test-threads=1`;
   - two runs in the requested mode: `bun test --parallel` twice, or `cargo test` twice (or `cargo nextest run` twice), with `--shard=i/n` jobs started together on one host when sharding is the plan;
   - for a `parallel_group`: one `dokimasia gate --keep` without it and at least two with it, comparing the per-test outcomes in the step logs of the kept work directories, since a gate where a group ran attributes no failure;
   - a comparison of the per-test outcomes, not only the totals: a junit report (`bun test --reporter=junit --reporter-outfile=<file>`, `cargo nextest run` with a junit profile), or the `test <name> ... ok|FAILED` lines of libtest.
   A test whose outcome differs between runs is interference or flakiness. Equal outcomes raise confidence; they do not prove absence. When a test writes into the checkout or uses a shared external service, run the measure in a disposable clone, not in the user's checkout.
5. **Not verified**: what this read could not settle, named: paths, ports or names computed at run time; code outside the repo (dependencies, compose services, CI images); timing under load; targets not opened. Never leave it empty: a static read always leaves something.
