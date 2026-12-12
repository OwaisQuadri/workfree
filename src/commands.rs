use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version = "0.0.1")]
#[command(name = "Workfree")]
#[command(about = "Automatic worktree storage optimizations.", long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// print debug information like runtime and peak memory usage
    #[arg(short, long, global = true)]
    pub debug: bool
}

#[derive(Subcommand)]
pub enum Command {
    /// How much storage is actively being saved by CoW and how much has been reclaimed over all
    /// time.
    Status {
        #[arg(short = 'a', long = "all", help = "cover every repository instead of the current one")]
        is_all: bool
    },
    /// List the worktrees and their size(s)
    List {
        /// specify a path to a working directory to resolve all worktrees in the repository
        #[arg(short, long)]
        path: Option<String>
    },
    /// Create a new copy-on-write worktree
    New {
        /// Branch name for the new worktree (default: generated short hex ID)
        name: Option<String>,
        /// Open the new Worktree
        #[arg(short = 'o', long = "open")]
        is_opening: bool
    },
    #[command(about = "Create an automated checkpoint in git, remove the worktree, and return to the main checkout")]
    Close {
        #[arg(help = "branch or folder name of the worktree to close (default: the worktree containing the current directory)")]
        id: Option<String>,
        #[arg(short = 'f', long = "force", help = "discard uncommitted changes instead of committing a checkpoint. Set `git config wf.forceWarning false` to hide the warning that --force deletes uncommitted work.")]
        is_forced: bool,
        #[arg(short = 'o', long = "offload", help = "push the branch to its remote, then delete it locally. Never pushes the default branch.")]
        is_offloading: bool
    },
    /// cd into an existing worktree checkout
    Open {
        /// The ID of the target worktree
        id: String
    },
    #[command(about = "Print the shell integration that lets `wf open`, `wf new --open`, and `wf close` change directory")]
    Init,
    #[command(hide = true)]
    AutoClose {
        #[arg(required = true)]
        repos: Vec<std::path::PathBuf>
    },
}
