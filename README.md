# dokimasia

Command-line tool that makes isolated gates, mutation batteries, affected-test selection and CI reads deterministic and cheap in context for coding agents. Work in progress.

## Development

The Rust toolchain is pinned in `rust-toolchain.toml` (1.100.1, with clippy and rustfmt); rustup installs it on the first `cargo` call.

The tests create directories under the temp directory and never delete them. Point `TEMP`, `TMP` and `TMPDIR` at a disposable directory before running them, then delete that directory:

```sh
TEMP=/path/to/disposable TMP=/path/to/disposable TMPDIR=/path/to/disposable cargo test
```
