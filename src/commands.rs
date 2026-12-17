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
    pub debug: bool,
    #[arg(long = "history-wait-ms", global = true, hide = true, default_value_t = 300)]
    pub history_wait_ms: u64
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
        is_opening: bool,
        #[arg(long = "from", value_name = "REF", help = "start the new branch at this commit, branch or tag, for example origin/main (default: the current checkout)")]
        from: Option<String>,
        #[arg(long = "keep-changes", help = "keep the copies of uncommitted changes and untracked files in a new branch (default: the new branch starts clean)")]
        is_keeping_changes: bool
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
    #[command(
        about = "Print or install the shell hook that lets `wf open`, `wf new --open`, and `wf close` change directory",
        long_about = "Print the shell hook that lets `wf open`, `wf new --open`, and `wf close` change the directory of your shell.\n\nWith --install, add the hook to the startup file of the shell. To add it by hand, put this line at the end of that file:\n  zsh, $ZDOTDIR/.zshrc (or ~/.zshrc if ZDOTDIR is not set): eval \"$(wf init zsh)\"\n  bash, ~/.bash_profile: eval \"$(wf init bash)\"\n  fish, $XDG_CONFIG_HOME/fish/config.fish (or ~/.config/fish/config.fish if XDG_CONFIG_HOME is not set): wf init fish | source\n\nFor bash, if ~/.bash_profile does not exist yet, first add this line, so bash keeps reading ~/.profile: [ -f ~/.profile ] && . ~/.profile (if you have ~/.bash_login, use the same line with ~/.bash_login instead)."
    )]
    Init {
        #[arg(help = "shell to print or install the hook for (default: the shell in $SHELL)")]
        shell: Option<crate::shell_hook::Shell>,
        #[arg(long = "install", help = "add the hook to the startup file of the shell")]
        is_installing: bool
    },
    #[command(hide = true)]
    AutoClose {
        #[arg(required = true)]
        repos: Vec<std::path::PathBuf>
    },
    #[command(hide = true)]
    RefreshCache {
        #[arg(required = true)]
        paths: Vec<std::path::PathBuf>
    },
}
