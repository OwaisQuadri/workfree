#!/bin/sh
set -eu

REPO_URL="https://github.com/OwaisQuadri/workfree.git"
REF="${WF_REF:-main}"
INSTALL_DIR="${WF_INSTALL_DIR:-$HOME/.local/bin}"
BIN="wf"

say() { printf '\033[1m==>\033[0m %s\n' "$1"; }
die() { printf '\033[31merror:\033[0m %s\n' "$1" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || die "unsupported OS: $(uname -s). wf runs only on macOS, because it uses APFS clones."

# 1. Make sure cargo is available, offer rustup if not.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    PATH="$HOME/.cargo/bin:$PATH"
fi
if ! command -v cargo >/dev/null 2>&1; then
    say "Rust (cargo) not found. Installing it with rustup..."
    command -v curl >/dev/null 2>&1 || die "curl is required to install Rust"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    PATH="$HOME/.cargo/bin:$PATH"
fi

# 2. Find the source: use this directory if it's the repo, otherwise clone it.
SCRIPT_DIR=""
case "$0" in
    */*) SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)" ;;
esac

if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ]; then
    SRC="$SCRIPT_DIR"
else
    command -v git >/dev/null 2>&1 || die "git is required"
    TMP="$(mktemp -d)"
    trap 'rm -rf "$TMP"' EXIT
    say "Cloning $REPO_URL ($REF)..."
    git clone --quiet --depth 1 --branch "$REF" "$REPO_URL" "$TMP/workfree"
    SRC="$TMP/workfree"
fi

# 3. Build and install.
say "Building release binary..."
cargo build --release --locked --manifest-path "$SRC/Cargo.toml"

mkdir -p "$INSTALL_DIR"
install -m 755 "$SRC/target/release/$BIN" "$INSTALL_DIR/$BIN"
say "Installed $BIN to $INSTALL_DIR/$BIN"

# 4. PATH hint.
case ":$PATH:" in
    *":$INSTALL_DIR:"*)
        say "Done. Run '$BIN --help' to get started."
        "$INSTALL_DIR/wf" init --install || say "Run 'wf init --help' to set up the shell hook by hand."
        ;;
    *)
        PATH_LINE="export PATH=\"$INSTALL_DIR:\$PATH\""
        LOGIN_SHELL="${SHELL:-}"
        case "${LOGIN_SHELL##*/}" in
            zsh)
                if [ -n "${ZDOTDIR:-}" ]; then
                    STARTUP_FILE="$ZDOTDIR/.zshrc"
                else
                    STARTUP_FILE='~/.zshrc'
                fi
                HOOK_LINE='eval "$(wf init zsh)"'
                ;;
            bash)
                STARTUP_FILE='~/.bash_profile'
                HOOK_LINE='eval "$(wf init bash)"'
                ;;
            fish)
                if [ -n "${XDG_CONFIG_HOME:-}" ]; then
                    STARTUP_FILE="$XDG_CONFIG_HOME/fish/config.fish"
                else
                    STARTUP_FILE='~/.config/fish/config.fish'
                fi
                PATH_LINE="fish_add_path \"$INSTALL_DIR\""
                HOOK_LINE='wf init fish | source'
                ;;
            *) HOOK_LINE="" ;;
        esac
        if [ -n "$HOOK_LINE" ]; then
            say "Done, but $INSTALL_DIR is not on your PATH. Add these two lines to the end of $STARTUP_FILE, in this order:"
            printf '\n    %s\n    %s\n\n' "$PATH_LINE" "$HOOK_LINE"
            if [ "${LOGIN_SHELL##*/}" = bash ]; then
                say "If ~/.bash_profile does not exist yet, first add this line, so bash keeps reading ~/.profile:"
                printf '\n    %s\n\n' '[ -f ~/.profile ] && . ~/.profile'
                say "If you have ~/.bash_login, use the same line with ~/.bash_login instead."
            fi
        else
            say "Done, but $INSTALL_DIR is not on your PATH. Add this line to your shell startup file:"
            printf '\n    %s\n\n' "$PATH_LINE"
            say "Then run 'wf init --help' to set up the shell hook."
        fi
        ;;
esac
