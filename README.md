# workfree

`wf` keeps git worktrees from filling your disk, for you and for your agents.

A new worktree is a copy-on-write clone of your checkout, so it uses almost no disk until files change. In a test repository, `wf new` copied a 464 MB `target/` in 0.4 seconds, and the copy used 4 kB of new disk. The clone also has your built `target/` or `node_modules/`, so builds start warm. A new branch starts clean: `wf new` removes the copies of your uncommitted changes and untracked files from the new worktree and lists them. Your checkout keeps them. To keep the copies, use `wf new <branch> --keep-changes`.

`wf close` saves the uncommitted work as a checkpoint commit and deletes the worktree. If you turn on auto-close, `wf` also deletes worktrees that have had no change for 3 days and have no uncommitted work. `wf close` shows what it removed, and `wf status` shows the disk that the clones save and the disk that closes gave back. Agents use the same commands: the [Pi package](#pi-package) gives them a `wf` tool to make, open and close worktrees.

Requires macOS with APFS, git 2.44 or newer, and Rust 1.91 or newer to build (the install script gets Rust if it is missing).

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

`wf list` shows the disk each worktree uses and what copy-on-write saves:

```text
1 worktree · 4.10 kB on disk · 464 MB saved by copy-on-write (100%)

   BRANCH  PATH                       ON DISK          SAVED
*  main    ~/code/app                  465 MB              —
 C feat    ~/code/app.worktrees/feat  4.10 kB  464 MB (100%)
```

ON DISK counts blocks that a worktree shares with the main checkout once, on the main checkout, so the ON DISK of a worktree is what deleting it frees. Blocks that worktrees share only with each other count in no ON DISK, so the total is a lower bound; closing one of them moves those blocks into the other's ON DISK.

`wf close` commits your changes as `wf: checkpoint` on the branch, removes the worktree and takes you back to the main checkout. It shows the size that it removed and the disk that it freed. For a clone, the freed disk is small, because most blocks are copy-on-write shares with other checkouts.

- `wf open feat` goes to an existing worktree.
- `wf new feat --from origin/main` starts the new branch at `origin/main` instead of the current checkout.
- `wf status` shows the disk that copy-on-write saves now and the disk that closed worktrees gave back.
- `wf close --force` deletes the worktree without a checkpoint. You lose uncommitted work.
- `wf close --offload` pushes the branch to its remote, then deletes the local branch.
- `.wf-ignore` lists paths that `wf new` does not copy, in `.gitignore` format.

`wf new` puts worktrees in `<repo>.worktrees/` next to the main checkout. To use another folder for one repository, set `wf.worktreeDir`. A relative path starts at the main checkout. If the folder is in the main checkout, add it to `.gitignore`.

```zsh
git config wf.worktreeDir .claude/worktrees
```

Auto-close is off by default. To turn it on for one repository, set `wf.autoClose` to `true` (3 days) or to a duration:

```zsh
git config wf.autoClose 12h
```

When auto-close is on and you run a `wf` command, wf also closes the worktrees in the worktree folder that nothing has changed for the limit. Auto-close never commits your work: it skips a worktree with uncommitted changes or untracked files, and your next `wf` command reports it. Commit that work, or close the worktree with `wf close`. This check runs after the command. It checks the repository of the current folder and each repository where you ran `wf` before. It checks each repository at most once an hour and uses the limit of that repository. wf skips a worktree that a running process uses, such as a shell or dev server. That process has its current folder, a file open for writing, or an open folder in the worktree. It also skips a worktree with submodules; close that one with `wf close`. Your next `wf` command shows what closed and what it skipped:

```text
wf: auto-closed feat · 1.21 GB removed, 12.3 MB of disk freed (1.20 GB was shared with other checkouts by copy-on-write) · idle 4 days
wf: auto-close skipped fix: ~/code/app.worktrees/fix has uncommitted changes; auto-close never commits them. Commit them, or close it with wf close
```

To turn it off again:

```zsh
git config wf.autoClose false
```

For all options, run `wf --help` or `wf <command> --help`.

## Pi package

This repository is also a [Pi](https://pi.dev) package. It gives the agent a `wf` tool and a skill for work in worktrees. A single `subagent` run or a `tasks` call with `worktree: true` runs in a new wf checkout instead of a plain git worktree. The wf checkout copies your uncommitted work (it runs `wf new --keep-changes`); the git worktree of pi-subagents starts from a clean checkout. `options.chain` launches, the `subagent_workflow` tool and calls with `options.baseRef` or `options.machine` keep the behavior of pi-subagents. So does a `tasks` call where every item sets its own `cwd`: pi-subagents may refuse it or make its own git worktrees.

```zsh
pi install git:github.com/OwaisQuadri/workfree
```

The package builds its own `wf` for the agent. It does not install or update the `wf` in your terminal. To update that `wf`, run the install script again.

## Other coding agents

If you use another coding agent, such as Claude Code, Codex or Cursor, paste this into its chat once:

```text
Set up workfree for yourself: install `wf` from https://github.com/OwaisQuadri/workfree if it is missing,
then add the "Rules for agents" from its README to your user-level instructions file. Tell me what you changed.
```

### Rules for agents

- For a task that needs its own checkout, run `command wf new <branch> --open`. It prints the absolute path of the new worktree. `command` skips the wf shell hook, which changes the folder and prints nothing.
- Do not rely on a `cd` from an earlier command. Start each command with `cd '<path>' &&`, and give file tools paths under `<path>`.
- To get the path of an existing worktree, run `command wf open <name>`.
- Run `wf list` to see the worktrees and `wf status` to see the disk they save.
- When the task is done, run `wf close <name>` from the main checkout. It commits uncommitted work as a checkpoint commit, then deletes the folder.
- Use `--offload` (pushes the branch, then deletes it locally) only when the user asks.
- You can use `--force` (deletes uncommitted work) on any worktree without a question, when you can give a reason. In your report, give each worktree that you closed and the reason.
- Never delete a worktree folder by hand.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).
