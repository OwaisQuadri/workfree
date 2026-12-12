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
    *":$INSTALL_DIR:"*) say "Done. Run '$BIN --help' to get started." ;;
    *)
        say "Done, but $INSTALL_DIR is not on your PATH. Add this to your shell config:"
        printf '\n    export PATH="%s:$PATH"\n\n' "$INSTALL_DIR"
        ;;
esac

HOOK='eval "$(wf init)"'
RC="${ZDOTDIR:-$HOME}/.zshrc"
if [ "$(basename "${SHELL:-}")" = zsh ]; then
    if ! grep -qxF "$HOOK" "$RC" 2>/dev/null; then
        NEWLINE=""
        if [ -s "$RC" ] && [ -n "$(tail -c 1 "$RC")" ]; then
            NEWLINE="
"
        fi
        if { printf '%s%s\n' "$NEWLINE" "$HOOK" >> "$RC"; } 2>/dev/null; then
            say "Added the wf shell hook to $RC. Open a new terminal to use it."
        else
            say "Could not write $RC. Add this line to it by hand: $HOOK"
        fi
    fi
else
    say "wf open, wf new --open and wf close change folders only in zsh. To use them, add this line to ~/.zshrc: $HOOK"
fi
