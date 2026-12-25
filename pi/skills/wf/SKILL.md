---
name: wf
description: Use when a task needs a separate git checkout, such as parallel work on another branch, a risky experiment, or a review of a branch without changes to the current checkout, or when the user mentions wf, workfree, or worktrees. Skip work on one branch in the current checkout.
---

# wf

`wf` makes git worktrees as APFS copy-on-write clones. A new checkout uses almost no disk space and keeps build products.

## When to create a worktree
- The user asks for parallel work, or for work on another branch while the current checkout has changes.
- The work is an experiment that you may discard.
Otherwise, work in the current checkout.

## Use
- Create: wf tool, action `new`, `name` = branch name. Omit `name` to get a generated `wf/<id>` branch. The name of an existing branch checks out that branch. A new branch starts clean, without the uncommitted work of the current checkout.
- For a new branch, run `git fetch` in the repository first. Then pass the base that you want as `from`, such as `origin/main`. Without `from`, the branch starts at the commit of the current checkout, which can be old. wf refuses `from` for an existing branch.
- Open an existing worktree again: action `open`, `name` = branch or folder name.
- To see all worktrees and their sizes, run `wf list` in bash. To see the space saved, run `wf status` in bash.

## Work inside it
Pi does not change directory. Use the absolute path that the wf tool returns:
- read, edit and write: give paths under it.
- bash: prefix each command with the exact `cd … &&` line that the tool returns. The tool quotes the path for the shell.
To run a whole session in that checkout, the user starts Pi in it.

## Subagents
A single `subagent` run or a `tasks` call with `worktree: true` runs in a wf checkout. Before the call runs, the extension sets `worktree` to `false`, makes a checkout with a branch named after the `label` (or the agent name) plus a short random suffix, and sets the call's `cwd` to the matching folder of that checkout. A call from `packages/foo` of the repository runs in `packages/foo` of the checkout.
- Single runs and each item of `tasks` get their own checkout, from the repository of the call's `cwd` or the session directory. A task item that has its own `cwd` keeps it.
- The checkout copies the uncommitted work of the repository. The git worktree of pi-subagents starts from a clean checkout.
- `options.chain` launches and the `subagent_workflow` tool keep the git worktrees of pi-subagents. A call with `options.baseRef` or `options.machine` also keeps the behavior of pi-subagents, and pi-subagents refuses `worktree` with `options.machine`.
- A `tasks` call where every item sets its own `cwd` keeps the behavior of pi-subagents: it may refuse the call or make its own git worktrees.
- The checkout stays until you close it with `close`, or until auto-close removes it. Auto-close is on only when the user sets it, and it does not remove uncommitted work. There is no automatic diff handoff: the child commits on its branch.
- If wf cannot make the checkout, the call is blocked. Create one with action `new`, then pass its path as `cwd` and set `worktree` to `false`.

## Close
- Action `close`, with `name`. wf commits uncommitted work as a checkpoint commit, then removes the checkout.
- `offload: true` also pushes the branch to its remote, so the work becomes visible there. Then it deletes the local branch.
- Set `offload` when you finished the work or pushed it for review, and you do not need the local copy. A close without `offload` keeps the branch locally.
- `force` deletes uncommitted work. You can close any worktree with `force` without a question. Use `force` only when you can give a reason, for example: the work is in a commit, or the work is not necessary.
- In your report, give each worktree that you closed and the reason.
- The tool refuses to close the worktree that this session runs in.
