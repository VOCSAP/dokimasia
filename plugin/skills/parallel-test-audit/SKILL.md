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
| `bun test --parallel[=N]` | test files, in worker processes | filesystem, ports, databases, containers. `--parallel` implies `--isolate`: `globalThis`, `process.env` and `process.cwd()` are restored between files, unless `--no-isolate` |
| `bun test --concurrent`, `test.concurrent` | async tests of one file, on one thread | everything in the file, module state included; order inside the file is lost |
| `bun test --shard=i/n` | slices of the file list, on other jobs | whatever the jobs share (same host: all of the above) |
| `cargo test` (libtest, default) | tests of ONE binary, as threads of one process; binaries (unit tests, each `tests/*.rs`, doctests) one after the other | everything, process state included: env vars, current dir, statics. This is already live today |
| `cargo test -- --test-threads=N` | same, N threads | same |
| `cargo nextest run` | every test in its own process | filesystem, ports, databases. A `static Mutex` or `#[serial]` that serializes tests stops working: it is per process |
| several commands at once (gate steps, CI jobs on one runner, two suites on one checkout) | whole commands | the checkout, build dir (`target/`, `node_modules/.cache`), ports, databases, containers |
| other runners | read their docs for the unit: thread, process or machine | thread: all hazards. Process on one host: all but in-process state. Machine: external services only |

## 2. Search every hazard class

List every test target first (each test file, each Rust test binary, each command). Then search the whole test tree plus its helpers, setup and fixture files (`tests/common`, preload scripts, `conftest.py`, shared config modules) and the production code the tests start (a server with a default port). Follow a constant to its definition: a port exported by a helper and imported by two files is one shared port.

| hazard | look for | parallel-safe form |
|---|---|---|
| fixed network port | `listen(`, `Bun.serve({ port`, `TcpListener::bind("127.0.0.1:8080")`, `localhost:<digits>`, port constants | port 0 and read the bound port back; a port derived from `BUN_TEST_WORKER_ID` |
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

In a Rust binary with several threads, `env::set_var` and `env::remove_var` are unsound on every OS but Windows even when no other test reads that variable: any thread that reads the environment at the same time (a child spawn, a DNS lookup) races with it. A `// SAFETY: no other test reads it` comment does not cover that.

## 3. Give each target a verdict

- **blocking**: under the requested mode, this target and another one that can run at the same time use the same exclusive resource (port, writable path, database, container name), or it changes process state that concurrent tests in the same process read. Parallel runs break without a code change.
- **isolate**: the hazard stays inside this target or a named group, or it is timing that may fail under load. Safe if the target or group runs alone or serially (its own step, `test.serial`, one thread for that binary, a nextest test group).
- **parallelizable**: no hazard found by this read. Write it that way; never write "safe".

One row per target, the clean ones included, so the reader sees what was covered.

## 4. Report

Write these five sections, in this order, every time:

1. **Scope**: runner and version if known, mode requested, parallel unit from section 1, targets read and targets not read.
2. **Verdicts**: a table `target | verdict | hazard | evidence`, evidence as `file:line` plus the code fragment.
3. **Recommendations**: the smallest change per blocking or isolate row, one line each, citing the row.
4. **Confirmation measure**: commands for the detected runner, to be run by the user or with their go-ahead (it runs the suite three times or more):
   - a sequential baseline: `bun test`, or `cargo test -- --test-threads=1`;
   - two runs in the requested mode: `bun test --parallel` twice, or `cargo test` twice (or `cargo nextest run` twice), with `--shard=i/n` jobs started together on one host when sharding is the plan;
   - a comparison of the per-test outcomes, not only the totals: a junit report (`bun test --reporter=junit --reporter-outfile=<file>`, `cargo nextest run` with a junit profile), or the `test <name> ... ok|FAILED` lines of libtest.
   A test whose outcome differs between runs is interference or flakiness. Equal outcomes raise confidence; they do not prove absence. When a test writes into the checkout or uses a shared external service, run the measure in a disposable clone, not in the user's checkout.
5. **Not verified**: what this read could not settle, named: paths, ports or names computed at run time; code outside the repo (dependencies, compose services, CI images); timing under load; targets not opened. Never leave it empty: a static read always leaves something.

## Example

User: "We want to move this crate to `cargo nextest run` and split it into two CI jobs. Is that safe?"

| target | verdict | hazard | evidence |
|---|---|---|---|
| `tests/parse.rs` | parallelizable | none found | pure functions, no I/O |
| `tests/server.rs` | blocking | fixed port, bound by every test of the file; under nextest they run as concurrent processes | `tests/server.rs:14` `TcpListener::bind("127.0.0.1:7878")` |
| `tests/cache.rs` | blocking | fixed dir in the shared temp dir, cleared by each test | `tests/cache.rs:9` `env::temp_dir().join("app-cache")`, `:11` `remove_dir_all` |
| `tests/config.rs` | isolate | process env changed while other threads run (already live under libtest) | `tests/config.rs:22` `unsafe { env::set_var("APP_MODE", "test") }` |

Under nextest `tests/config.rs` gets its own process, so its `set_var` stops racing; the port and the temp dir do not.
