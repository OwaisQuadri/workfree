# workfree

`wf` makes git worktrees as copy-on-write clones on APFS. A new worktree is a copy of the checkout that you run `wf new` in. The copy includes uncommitted changes, untracked files and ignored build folders such as `target/` or `node_modules/`. Thus a build in the new worktree starts warm. The clone uses almost no disk space until the files change.

[![Check](https://github.com/OwaisQuadri/workfree/actions/workflows/check.yml/badge.svg)](https://github.com/OwaisQuadri/workfree/actions/workflows/check.yml)

## Requirements

- macOS. On an APFS disk, `wf` makes clones. On a different disk, `wf` makes full copies and shows a warning.
- git 2.44 or newer.
- A Rust toolchain to build `wf`. If `cargo` is missing, `install.sh` installs Rust with rustup.

## Install

From a clone:

```zsh
git clone https://github.com/OwaisQuadri/workfree.git
cd workfree
./install.sh
```

From the web:

```zsh
curl -fsSL https://raw.githubusercontent.com/OwaisQuadri/workfree/rust-rewrite/install.sh | sh
```

The script builds a release binary and puts it in `~/.local/bin`. Set `WF_INSTALL_DIR` to use a different folder. If the folder is not on your `PATH`, the script shows the line to add.

## Shell integration

A program cannot change the directory of your shell. `wf init` prints a zsh function that does this. To enable it, add this line to `~/.zshrc`:

```zsh
eval "$(wf init)"
```

With the function, `wf open`, `wf new --open` and `wf close` change the directory of your shell. Without it, these commands only print the path.

## Commands

```text
Usage: wf [OPTIONS] <COMMAND>

Commands:
  status  How much storage is actively being saved by CoW and how much has been reclaimed over all time
  list    List the worktrees and their size(s)
  new     Create a new copy-on-write worktree
  close   Create an automated checkpoint in git, remove the worktree, and return to the main checkout
  open    cd into an existing worktree checkout
  init    Print the shell integration that lets `wf open`, `wf new --open`, and `wf close` change directory
  help    Print this message or the help of the given subcommand(s)

Options:
  -d, --debug    print debug information like runtime and peak memory usage
  -h, --help     Print help
  -V, --version  Print version
```

The examples below come from a test repository at `/tmp/wfdemo/app`.

### wf new

```console
$ wf new feature/login
/private/tmp/wfdemo/app.worktrees/feature-login
$ wf new
/private/tmp/wfdemo/app.worktrees/732f38
```

- The worktree goes in `<repo>.worktrees/` next to the main checkout. A `/` in the branch name becomes `-` in the folder name.
- Without a name, `wf` makes the branch `wf/<id>`, with a random 6-digit hexadecimal ID.
- If the branch exists, `wf` checks it out. Untracked and ignored files still come from the current checkout.
- `-o`, `--open`: go to the new worktree. This needs the shell integration.
- Paths in your home folder show as `~/...`.

### wf open

```console
$ wf open feature/login
/private/tmp/wfdemo/app.worktrees/feature-login
```

Give the branch name or the folder name. With the shell integration, your shell goes to that worktree.

### wf list

```console
$ wf list
3 worktrees · 157 MB allocated · 105 MB saved by copy-on-write

   BRANCH         PATH                                             ALLOCATED  PRIVATE           SAVED
*C main           /private/tmp/wfdemo/app                            52.6 MB   176 kB               —
   wf/732f38      /private/tmp/wfdemo/app.worktrees/732f38           52.4 MB  4.10 kB  52.4 MB (100%)
   feature/login  /private/tmp/wfdemo/app.worktrees/feature-login    52.4 MB  4.10 kB  52.4 MB (100%)
```

- `*` marks the main checkout. `C` marks the worktree that holds the current directory.
- PRIVATE is the disk space that only this worktree uses. SAVED is the space that the clone shares.
- An xcslot build slot shows as `xcslot`.
- `-p`, `--path <PATH>`: list the worktrees of the repository at PATH.

`wf` keeps the measurements in `~/Library/Caches/workfree/`, so the next `wf list` is faster.

### wf status

```console
$ wf status
2 worktrees · 105 MB allocated · 105 MB saved by copy-on-write (100%)
no worktrees closed yet
```

After `wf close`:

```console
$ wf status
0 worktrees · 0 B allocated · 0 B saved by copy-on-write (0%)
2 worktrees closed · 4.10 kB reclaimed (tracked since 2026-12-12)
```

- `-a`, `--all`: show one line for each repository that `wf` knows, then the totals.
- `wf` records closed worktrees in `~/Library/Application Support/workfree/`.

### wf close

```console
$ wf close feature/login
wf: closed feature/login (checkpoint e825589) · 0 B reclaimed
$ wf close --offload wf/732f38
wf: closed wf/732f38 · 4.10 kB reclaimed
wf: kept branch wf/732f38: no upstream and no origin remote
```

Without a name, `wf close` closes the worktree that holds the current directory. Then the shell integration takes you back to the main checkout. See [Close](#close) for the details.

## .wf-ignore

`.wf-ignore` tells `wf new` which paths not to copy. It uses the `.gitignore` format. Paths are relative to the checkout. `wf new` reads the file from the checkout that it copies.

Some build files contain the absolute path of the main checkout. A copy of these files points back at the main checkout. List such paths in `.wf-ignore`.

If the checkout has no `.wf-ignore`, `wf new` writes one. It writes only the sections that apply to the project:

| Section | When | Paths |
| --- | --- | --- |
| Python | `pyproject.toml`, `setup.py`, `uv.lock` or `requirements*.txt` at the top | `.venv/`, `venv/` |
| direnv | `.envrc` at the top | `.direnv/` |
| CMake | `CMakeLists.txt` at the top | `CMakeCache.txt`, `CMakeFiles/` |
| Flutter | a tracked `pubspec.yaml` in any folder | `**/ios/Flutter/Generated.xcconfig`, `**/ios/Flutter/flutter_export_environment.sh` |
| Bazel | `MODULE.bazel` or `WORKSPACE` at the top | `/bazel-*` |
| Rust | `Cargo.toml` at the top, and tracked `.rs` code that uses `env!("CARGO_BIN_EXE_…")` or `env!("CARGO_MANIFEST_DIR")` | `/target/` |

If no section applies, `wf new` writes no file. It never changes a file that exists. An example for a Python project with direnv:

```console
$ wf new py
wf: wrote .wf-ignore (edit or delete it)
/private/tmp/wfdemo/app.worktrees/py
$ cat .wf-ignore
# wf: paths not copied into new worktrees. Edit freely; an empty file copies everything.
# If you delete this file, the next wf new writes it again.

# Python: the venv's scripts point at the main checkout
.venv/
venv/

# direnv: the cached environment points at the main checkout
.direnv/
```

## Close

`wf close` keeps your work, then removes the worktree:

1. It commits all tracked and untracked changes as a checkpoint commit on the worktree branch. The message is `wf: checkpoint`. Git hooks do not run. Ignored files are not in the checkpoint.
2. A worktree can contain other git repositories, for example submodules. For each one, `wf` makes a checkpoint and puts it on the branch `wf/checkpoint/<name>`. That branch is in the repository at the same path in the main checkout. `<name>` is the worktree branch name.
3. It removes the worktree folder and its git records.
4. It prints the space that the close gave back.

`wf close` refuses when it cannot keep the work safely. Examples are a detached HEAD with changes, a merge or rebase in progress, or a nested repository with no matching repository in the main checkout. The error tells you what to do.

`wf close` never closes the main checkout, a locked worktree or an xcslot build slot.

### --force

`-f`, `--force` deletes the worktree without a checkpoint. You lose uncommitted work. When `wf close` refuses and `--force` can help, `wf` shows this warning:

```text
wf: --force skips the checkpoint: uncommitted work is deleted.
```

To hide the warning, set `wf.forceWarning` to false:

```zsh
git config wf.forceWarning false
```

### --offload

`-o`, `--offload` pushes the branch to its remote after the close, then deletes the local branch. Use it when the work is done or pushed for review.

- The remote is the push remote of the branch, or `origin`.
- If the remote already has the commits, `wf` does not push again.
- `wf` never pushes the default branch.
- `wf` keeps the local branch and tells you why when it cannot offload. For example, there is no remote, the branch is checked out in a different worktree, or the push fails.
- Talks to the remote stop after 30 seconds.

## Pi package

This repository is also a [Pi](https://pi.dev) package:

```zsh
pi install git:github.com/OwaisQuadri/workfree
```

- The `wf` tool lets the agent run `wf new`, `wf open` and `wf close`. It returns the absolute path of the worktree and a `cd` line for bash commands.
- The tool asks you to approve each close with `force`. It does not close the worktree that the Pi session runs in.
- The extension stops bash commands that run `wf new`, `wf open` or `wf close`. The agent uses `wf list` and `wf status` in bash.
- The `wf` skill tells the agent when to make a worktree and how to work in it.
- The package uses its own build of `wf` in `target/release`. It builds it with `cargo build --release --locked`. If that build is missing, the tool replies with the command to run.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).
