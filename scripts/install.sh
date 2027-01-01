#!/bin/sh
# Modular Agent one-command installer for macOS / Linux.
#
# Clones the repository and builds the desktop app or the `ma` CLI from
# source using the bundled modules. With no options, choose the app
# interactively. Without a terminal the desktop app is built. Assumes the
# Tauri prerequisites (git, Rust, Node.js, the platform toolchain) are
# installed: https://v2.tauri.app/start/prerequisites/
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/modular-agent/modular-agent/main/scripts/install.sh | sh
#
# Options (any option skips the prompt):
#   --cli        Install the `ma` command-line runner instead of the desktop app
#   --minimal    Skip the prompt (bundled modules are already the default)
#   --dir <dir>  Clone destination (default: ./modular-agent)
#   --help, -h   Show this help

set -eu

REPO_URL="https://github.com/modular-agent/modular-agent.git"
DOCS_URL="https://modular-agent.github.io/docs/getting-started"
OS=$(uname -s 2>/dev/null || echo unknown)

TARGET=desktop
DIR=modular-agent
WIZARD=1

info() { printf '\033[1;34m==>\033[0m %s\n' "$1"; }
die() {
    printf '\033[1;31merror:\033[0m %s\n' "$1" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: install.sh [options]

Run without options to be asked what to build. Any option skips the prompt.

  --cli        Install the `ma` command-line runner instead of the desktop app
  --minimal    Skip the prompt (bundled modules are already the default)
  --dir <dir>  Clone destination (default: ./modular-agent)
  --help, -h   Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
    --cli)
        TARGET=cli
        WIZARD=0
        ;;
    --minimal)
        WIZARD=0
        ;;
    --dir)
        [ $# -ge 2 ] || die "--dir requires an argument"
        DIR=$2
        WIZARD=0
        shift
        ;;
    --help | -h)
        usage
        exit 0
        ;;
    *) die "unknown option: $1 (try --help)" ;;
    esac
    shift
done

# --- What to build -----------------------------------------------------------

# `[ -r /dev/tty ]` is not enough: without a controlling terminal (CI, an
# agent's shell, `ssh host 'curl ... | sh'`) the node exists and passes the
# permission test, but opening it fails with ENXIO ("Device not configured").
# Probe by really opening it, in a subshell so a failed redirection cannot
# end this `set -e` script.
has_tty() {
    (exec </dev/tty >/dev/tty) 2>/dev/null
}

if [ "$WIZARD" = 1 ] && ! has_tty; then
    info "No terminal to ask on; building the desktop app with bundled modules (pass --cli for the CLI)"
    WIZARD=0
fi

if [ "$WIZARD" = 1 ]; then
    {
        printf 'Modular Agent is built from source. A first desktop build typically takes\n'
        printf '20-40 minutes and ~10 GB of disk; the CLI build is the fastest.\n\n'
        printf 'Build the desktop app or the ma CLI? [desktop/cli] (desktop): '
    } >/dev/tty
    read -r ans </dev/tty || ans=
    case "$ans" in c* | C*) TARGET=cli ;; esac
fi

# --- Clone -------------------------------------------------------------------

if [ -d "$DIR/.git" ]; then
    # Both app manifests participate in Cargo workspace resolution.
    if git -C "$DIR" grep -q -F 'custom_modules/' -- apps/cli/Cargo.toml apps/desktop/src-tauri/Cargo.toml; then
        die "External modules are incompatible with this version. Keep this clone and retry with --dir modular-agent-clean."
    fi
    info "Updating existing clone at $DIR"
    git -C "$DIR" pull --ff-only
else
    info "Cloning $REPO_URL into $DIR"
    git clone "$REPO_URL" "$DIR"
fi

# --- Build -------------------------------------------------------------------

if [ "$TARGET" = cli ]; then
    info "Building and installing the ma CLI (typically 10-20 minutes on a first build)"
    cargo install --path "$DIR/apps/cli" --locked
    info "Done. The ma binary is on your PATH (via ~/.cargo/bin)."
else
    info "Building the desktop app (typically 20-40 minutes and ~10 GB of disk on a first build)"
    (cd "$DIR/apps/desktop" && npm install && npm run tauri build)
    # The bundle targets come from apps/desktop/src-tauri/tauri.conf.json
    # (deb, nsis, dmg). There is no "app" target, so on macOS the .app is
    # removed once the .dmg is made: the .dmg is the only bundle left.
    info "Done. Launch the executable, or use the installer to install it:"
    printf '  Executable: %s/target/release/modular-agent-desktop\n' "$DIR"
    case "$OS" in
    Darwin) printf '  Installer:  %s/target/release/bundle/dmg/*.dmg\n' "$DIR" ;;
    *) printf '  Installer:  %s/target/release/bundle/deb/*.deb\n' "$DIR" ;;
    esac
fi

printf '\nNext: build your first patch: %s/first-patch/\n' "$DOCS_URL"
