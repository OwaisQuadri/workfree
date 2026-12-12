# Contributing

## Build

You need macOS, git 2.44 or newer, a Rust toolchain and, for the Pi package, Bun.

```zsh
cargo build
bun install --frozen-lockfile
```

## Checks

CI runs these checks on macOS. Run them before you send a change:

```zsh
RUSTFLAGS=-Dwarnings cargo build --locked
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
bun test pi
bun run typecheck
```

Warnings are errors. If you keep a lint, suppress it at the site and give the reason.

## Tests

- `src/lib.rs`: unit tests in its `tests` module.
- `tests/`: integration tests that run the `wf` binary, one file for each feature, for example `tests/offload.rs` and `tests/wf_ignore.rs`.
- `pi/extension.test.ts`: tests for the Pi extension. One test builds `wf` and makes and closes a worktree.

Each test makes its own temporary repository. A test must never use an existing checkout.

Add a test for a bug, a regression or a rule on the main path. Give the test a name that tells which failure it prevents.

## Code style

- Do not add comments or documentation comments. Use clear names. This also applies to scripts. The only exception is a `// SAFETY:` comment before an `unsafe` block, which tells why the block is safe.
- Start a Boolean name with `is`.
- In new program code, do not force an operation that can fail, such as `unwrap()` or `expect()`.
- Use typed error enums with `thiserror`. Do not use `anyhow`.
- Use a widely used crate for a problem that a crate solves, such as `clap` for arguments.
- Remove or reuse code before you add code. Do not add layers or options that no current need requires.

## Benchmark

`bench/bench.zsh` compares `wf new` with `git worktree add` and with `git worktree add` plus `cp -R`. It also times `wf list`. It needs `wf` from this clone first on your `PATH`:

```zsh
PATH="$PWD/target/release:$PATH" bench/bench.zsh
```

Options: `--runs N` (default 5), `--files N` (default 20000), `--target-mb N` (default 1024) and `--keep`. The script builds the release binary and makes a test repository in a temporary folder. It stops if the disk would have less than 10 GB free. With `--keep`, it does not delete the temporary folder.
