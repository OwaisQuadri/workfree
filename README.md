# workfree

`wf` keeps git worktrees from filling your disk, for you and for your agents.

A new worktree is a copy-on-write clone of your checkout, so it uses almost no disk until files change. In a test repository, `wf new` copied a 464 MB `target/` in 0.4 seconds, and the copy used 4 kB of new disk. The clone also has your uncommitted changes and your built `target/` or `node_modules/`, so builds start warm.

Worktrees that nobody uses get closed. When you run `wf` and a worktree has had no change for 3 days, `wf` saves the uncommitted work as a checkpoint commit and deletes the worktree. `wf close` does the same at once, and `wf status` shows the disk that the clones save and the disk that closes gave back. Agents use the same commands: the [Pi package](#pi-package) gives them a `wf` tool to make, open and close worktrees.

Requires macOS with APFS, git 2.44 or newer, and Rust to build (the install script gets Rust if it is missing).

## Install

```zsh
curl -fsSL https://raw.githubusercontent.com/OwaisQuadri/workfree/main/install.sh | sh
```

The script puts `wf` in `~/.local/bin`. If that folder is not on your `PATH`, the script shows the lines to add, the `PATH` line first and then the shell hook line. To use another folder, put `WF_INSTALL_DIR=<folder>` before `sh` or `./install.sh`. To build another branch or tag, put `WF_REF=<ref>` before `sh`, for example `curl -fsSL https://raw.githubusercontent.com/OwaisQuadri/workfree/main/install.sh | WF_REF=<ref> sh`. From a clone, `./install.sh` builds that checkout and ignores `WF_REF`.

When the folder is on your `PATH`, the script also adds the shell hook for your login shell (zsh, bash or fish), so that `wf open`, `wf new --open` and `wf close` can change the folder of your shell. After the install, open a new terminal. To set up another shell or to add the hook by hand, see `wf init --help`.

## Use

```zsh
wf new feat --open
# edit, build, test
wf list
wf close
```

`wf list` shows what each worktree shares with the main checkout:

```text
2 worktrees · 929 MB allocated · 464 MB saved by copy-on-write

   BRANCH  PATH                       ALLOCATED  PRIVATE          SAVED
*  main    ~/code/app                    465 MB   217 kB              —
 C feat    ~/code/app.worktrees/feat     464 MB  4.10 kB  464 MB (100%)
```

`wf close` commits your changes as `wf: checkpoint` on the branch, removes the worktree and takes you back to the main checkout.

- `wf open feat` goes to an existing worktree.
- `wf status` shows the disk that copy-on-write saves now and the disk that closed worktrees gave back.
- `wf close --force` deletes the worktree without a checkpoint. You lose uncommitted work.
- `wf close --offload` pushes the branch to its remote, then deletes the local branch.
- `.wf-ignore` lists paths that `wf new` does not copy, in `.gitignore` format.

When you run a `wf` command, wf also closes worktrees in `<repo>.worktrees/` that nothing has changed for 3 days. It makes a checkpoint, the same as `wf close`. This check runs after the command. It checks the repository of the current folder and each repository where you ran `wf` before. It checks each repository at most once an hour and uses the limit of that repository. wf skips a worktree that a running process uses, such as a shell or dev server. That process has its current folder, a file open for writing, or an open folder in the worktree. It also skips a worktree with submodules; close that one with `wf close`. Your next `wf` command shows what closed:

```text
wf: auto-closed feat (checkpoint 9b52eec) · 1.20 GB reclaimed · idle 4 days
```

Change the limit, or turn it off, for one repository:

```zsh
git config wf.autoClose 12h
```

```zsh
git config wf.autoClose false
```

For all options, run `wf --help` or `wf <command> --help`.

## Pi package

This repository is also a [Pi](https://pi.dev) package. It gives the agent a `wf` tool and a skill for work in worktrees.

```zsh
pi install git:github.com/OwaisQuadri/workfree
```

## Other coding agents

If you use another coding agent, such as Claude Code, Codex or Cursor, paste this prompt into its chat once. The agent installs wf and adds rules for wf to its own instructions.

```text
Set up wf (workfree) for yourself. wf makes git worktrees as copy-on-write clones.
1. If `command -v wf` finds nothing, install wf: curl -fsSL https://raw.githubusercontent.com/OwaisQuadri/workfree/main/install.sh | sh
2. Add the rules below to the instructions file that you read, such as AGENTS.md, CLAUDE.md or .cursor/rules. Use the file for this project or the global file. If you are not sure which, ask me.
   - When a task needs a separate checkout, run `command wf new <branch> --open`. It prints the absolute path of the new worktree. `command` skips the wf shell hook, which changes the folder and does not print the path.
   - Each shell command runs in a new process. Prefix each command with `cd '<path>' &&`, and give file tools paths under <path>.
   - To get the path of an existing worktree, run `command wf open <name>`.
   - Run `wf list` to see the worktrees and `wf status` to see the disk they save.
   - When the task is done, run `wf close <name>`. It commits uncommitted work as a checkpoint commit, then deletes the worktree folder.
   - Use `--offload` (pushes the branch) or `--force` (deletes uncommitted work) only when the user asks.
   - Never delete a worktree folder by hand.
3. Tell me what you installed and which file you changed.
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).
