#!/bin/sh
# Install whisperer as a uv tool (macOS).
#
#   curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/scripts/install.sh | sh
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

# Install the newest release tag (vX.Y.Z) when the source is a git URL that has one.
SPEC="$REPO"
case "$REPO" in
    git+*@v[0-9]*) ;;  # a release was asked for explicitly
    git+*)
        TAG="$(GIT_TERMINAL_PROMPT=0 git ls-remote --tags --refs "${REPO#git+}" 2>/dev/null \
            | sed -n 's|.*refs/tags/\(v[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$|\1|p' \
            | sort -t. -k1.2,1n -k2,2n -k3,3n | tail -n 1 || true)"
        [ -n "$TAG" ] && SPEC="$REPO@$TAG"
        ;;
esac

say "Installing whisperer from $SPEC"
"$UV" tool install --force "$SPEC"

say "Adding uv's tool directory to your PATH"
"$UV" tool update-shell >/dev/null 2>&1 || true

echo
say "Done. Open a new terminal window and run: whisperer"
echo "    First launch walks you through the API key, microphone and macOS permissions."
echo "    Later updates: whisperer update"
