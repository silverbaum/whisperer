#!/bin/sh
# Install whisperer as a uv tool (macOS).
#
#   curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/install.sh | sh
#
# Steps, all visible below:
#   1. install uv (Astral's official installer) if it isn't already on the machine
#   2. uv tool install git+<repo>   (uv fetches a suitable Python by itself)
#   3. uv tool update-shell         (puts ~/.local/bin on your PATH)
#
# Override the source with WHISPERER_REPO=git+https://... or a local path.
set -eu

REPO="${WHISPERER_REPO:-git+https://github.com/silverbaum/whisperer}"

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Darwin" ] || die "whisperer currently supports macOS only"

if command -v uv >/dev/null 2>&1; then
    UV="$(command -v uv)"
elif [ -x "$HOME/.local/bin/uv" ]; then
    UV="$HOME/.local/bin/uv"
else
    say "Installing uv (https://docs.astral.sh/uv)"
    curl -LsSf https://astral.sh/uv/install.sh | sh
    UV="$HOME/.local/bin/uv"
    [ -x "$UV" ] || die "uv installation failed"
fi

say "Installing whisperer from $REPO"
"$UV" tool install --force "$REPO"

say "Adding uv's tool directory to your PATH"
"$UV" tool update-shell >/dev/null 2>&1 || true

echo
say "Done. Open a new terminal window and run: whisperer"
echo "    First launch walks you through the API key, microphone and macOS permissions."
echo "    Later updates: whisperer update"
