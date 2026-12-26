#!/bin/sh
# Install whisperer, one native program (macOS).
#
#   curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/scripts/install.sh | sh
#
# Steps, all visible below:
#   1. download the newest release for this Mac and verify its checksum
#      (with git if the repository can't be read anonymously)
#   2. put it in ~/.local/bin/whisperer (WHISPERER_BIN_DIR to change)
#   3. remove an older whisperer installed with uv; your settings, data and API key stay
#   4. put that folder on your PATH if it isn't there
#
# WHISPERER_VERSION=vX.Y.Z picks a release. WHISPERER_REPO=git+URL[@tag] or a local
# folder builds from source with cargo instead.
set -eu

SLUG=silverbaum/whisperer
WEB="https://github.com/$SLUG"
SSH="ssh://git@github.com/$SLUG.git"
API="https://api.github.com/repos/$SLUG"

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf 'error: %s\n' "$*" >&2; }
die() { warn "$*"; exit 1; }

# A field of a JSON file ("0.tag_name", "assets.1.name"); fails when there is none.
# plutil comes with macOS and reads JSON.
field() { plutil -extract "$1" raw -o - "$2" 2>/dev/null; }

# Download URL $1 to file $2 and set STATUS to the HTTP status.
fetch() {
    STATUS="$(curl -sSL --proto '=https' --max-time 600 -A whisperer -o "$2" -w '%{http_code}' "$1")" ||
        die "could not reach GitHub"
}

# git, which knows the user's SSH key or password for GitHub, or else has gh's if that is logged in.
# Without a terminal (and when the user hasn't configured an SSH command), ask ssh not to prompt so
# it fails instead of hanging.
with_git() {
    if [ -z "${GIT_SSH_COMMAND:-}" ] && [ -z "${GIT_SSH:-}" ] &&
        [ -z "$(git config --get core.sshCommand 2>/dev/null || true)" ] &&
        ! (exec </dev/tty) 2>/dev/null; then
        GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -o BatchMode=yes" \
            git -c "credential.https://github.com.helper=!gh auth git-credential" "$@"
    else
        GIT_TERMINAL_PROMPT=0 \
            git -c "credential.https://github.com.helper=!gh auth git-credential" "$@"
    fi
}

# Find out how git can read the repository: sets REMOTE, and lists its tags in file $1.
find_remote() {
    for REMOTE in "$WEB" "$SSH"; do
        ! with_git ls-remote --tags --refs "$REMOTE" >"$1" 2>"$TMP/why" || return 0
    done
    cat "$TMP/why" >&2
    die "could not read $WEB. While it is private, git needs an SSH key of a GitHub account with access to it, or run \`gh auth login\`. Nothing was changed."
}

# The newest published vX.Y.Z in the release list $1 (nothing if there is none).
newest_release() {
    i=0
    while plutil -type "$i" "$1" >/dev/null 2>&1; do
        tag="$(field "$i.tag_name" "$1" || true)" # a draft may have none
        if [ -n "$tag" ] && [ "$(field "$i.draft" "$1")" != true ] && [ "$(field "$i.prerelease" "$1")" != true ]; then
            printf '%s\n' "$tag"
        fi
        i=$((i + 1))
    done | newest_tag
}

newest_tag() {
    sed -n 's/^v\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$/\1/p' |
        sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1 | sed 's/^/v/'
}

has_asset() {
    i=0
    while name="$(field "assets.$i.name" "$2")"; do
        [ "$name" != "$1" ] || return 0
        i=$((i + 1))
    done
    return 1
}

# Download the release program into $TMP/whisperer.
download_release() {
    arch="$(uname -m)"
    # A terminal running under Rosetta says x86_64 on Apple silicon.
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" != 1 ] || arch=arm64
    case "$arch" in
        arm64 | aarch64) arch=aarch64 ;;
        x86_64) ;;
        *) die "there is no whisperer build for $arch" ;;
    esac
    asset="whisperer-$arch-apple-darwin.tar.gz"

    REMOTE=
    fetch "$API/releases?per_page=30" "$TMP/releases.json"
    case "$STATUS" in
        200) newest="$(newest_release "$TMP/releases.json")" ;;
        401 | 403 | 404 | 429) # private, or GitHub's rate limit is used up
            find_remote "$TMP/tags"
            newest="$(sed 's|.*refs/tags/||' "$TMP/tags" | newest_tag)"
            ;;
        *) die "GitHub answered HTTP $STATUS for $API" ;;
    esac
    tag="${WHISPERER_VERSION:-$newest}"
    [ -n "$tag" ] || die "there is no release to install at $WEB"
    [ "$(printf '%s\n' "$tag" | newest_tag)" = "$tag" ] || die "$tag is not a release tag (vX.Y.Z)"
    no_build="release $tag has no build for this Mac ($asset). Build it from source: WHISPERER_REPO=git+${REMOTE:-$WEB}@$tag sh install.sh"

    say "Downloading whisperer $tag"
    if [ -n "$REMOTE" ]; then
        # A release tag has the programs of the release in dist/.
        with_git init --quiet --template= "$TMP/git"
        with_git -C "$TMP/git" fetch --quiet --depth 1 "$REMOTE" "refs/tags/$tag" || die "could not download $tag"
        for name in "$asset" "$asset.sha256"; do
            with_git -C "$TMP/git" show "FETCH_HEAD:dist/$name" >"$TMP/$name" 2>/dev/null || die "$no_build"
        done
    else
        fetch "$API/releases/tags/$tag" "$TMP/release.json"
        [ "$STATUS" != 404 ] || die "there is no release $tag"
        [ "$STATUS" = 200 ] || die "GitHub answered HTTP $STATUS for release $tag"
        has_asset "$asset" "$TMP/release.json" && has_asset "$asset.sha256" "$TMP/release.json" || die "$no_build"
        for name in "$asset" "$asset.sha256"; do
            fetch "$WEB/releases/download/$tag/$name" "$TMP/$name"
            [ "$STATUS" = 200 ] || die "could not download $name: HTTP $STATUS"
        done
    fi

    expected="$(awk '{ print tolower($1); exit }' "$TMP/$asset.sha256")"
    actual="$(shasum -a 256 "$TMP/$asset" | awk '{ print $1 }')"
    [ -n "$expected" ] && [ "$actual" = "$expected" ] ||
        die "the checksum of $asset does not match; nothing was changed"
    /usr/bin/tar -xzf "$TMP/$asset" -C "$TMP" whisperer || die "could not unpack $asset"
    EXPECTED_VERSION="whisperer ${tag#v}"
}

# Build $WHISPERER_REPO with cargo into $TMP/whisperer.
build_from_source() {
    if command -v cargo >/dev/null 2>&1; then
        cargo=cargo
    elif [ -x "$HOME/.cargo/bin/cargo" ]; then
        cargo="$HOME/.cargo/bin/cargo"
    else
        die "cargo not found: install Rust from https://rustup.rs, or unset WHISPERER_REPO to download a release"
    fi
    case "$WHISPERER_REPO" in
        git+*)
            url="${WHISPERER_REPO#git+}"
            tag="${WHISPERER_VERSION:-}"
            case "${url##*@}" in
                "$url" | */* | *:*) ;; # no @tag (the @ of git@host is followed by a path)
                *) tag="${url##*@}" url="${url%@*}" ;;
            esac
            if [ -z "$tag" ]; then
                with_git ls-remote --tags --refs "$url" >"$TMP/tags" 2>"$TMP/why" || {
                    cat "$TMP/why" >&2
                    die "could not read $url"
                }
                tag="$(sed 's|.*refs/tags/||' "$TMP/tags" | newest_tag)"
            fi
            set -- --git "$url" ${tag:+--tag "$tag"}
            ;;
        *)
            [ -d "$WHISPERER_REPO" ] || die "WHISPERER_REPO must be git+URL[@tag] or a local folder"
            set -- --path "$WHISPERER_REPO"
            ;;
    esac
    say "Building whisperer from $WHISPERER_REPO (this takes a few minutes)"
    # git's own transport knows the user's SSH keys and credentials.
    # The temporary folder is on PATH only so that cargo doesn't advise adding it.
    CARGO_NET_GIT_FETCH_WITH_CLI="${CARGO_NET_GIT_FETCH_WITH_CLI:-true}" \
        PATH="$PATH:$TMP/root/bin" "$cargo" install --locked "$@" --root "$TMP/root" || die "cargo install failed"
    mv "$TMP/root/bin/whisperer" "$TMP/whisperer"
    EXPECTED_VERSION=
}

is_uv_link() {
    [ -L "$1" ] || return 1
    case "$(readlink "$1")" in
        */uv/tools/whisperer/*) return 0 ;;
        *) return 1 ;;
    esac
}

# Remove a whisperer installed with `uv tool install`, if there is one.
remove_uv_tool() {
    if command -v uv >/dev/null 2>&1; then
        uv=uv
    elif [ -x "$HOME/.local/bin/uv" ]; then
        uv="$HOME/.local/bin/uv"
    else
        uv=
    fi
    listed=
    if [ -n "$uv" ] && "$uv" tool list 2>/dev/null | grep -q '^whisperer '; then
        listed=1
    fi
    [ -n "$listed" ] || is_uv_link "$HOME/.local/bin/whisperer" || is_uv_link "$DEST" || return 0
    # A Python version loads parts of itself while it runs, so taking them away could cost
    # a dictation or a meeting. It holds these files open for as long as it runs or records.
    cache="${XDG_CACHE_HOME:-$HOME/.cache}/whisperer"
    for lock in run.lock meeting.lock; do
        [ ! -e "$cache/$lock" ] || [ -z "$(/usr/sbin/lsof -t -- "$cache/$lock" 2>/dev/null)" ] ||
            die "the old whisperer is running: quit it (and stop any meeting recording), then try again; nothing was changed"
    done
    if [ -n "$listed" ]; then
        say "Removing the old whisperer installed with uv (settings, data and API key stay)"
        "$uv" tool uninstall whisperer || die "uv tool uninstall whisperer failed; the old version was kept"
    else
        say "uv no longer has whisperer; removing its old link"
        for link in "$HOME/.local/bin/whisperer" "$DEST"; do
            ! is_uv_link "$link" || rm -f "$link"
        done
    fi
}

# Claude was told to start the MCP server from inside uv's folder, which is gone now.
register_mcp() {
    for entry in "claude:$HOME/.claude.json" \
        "desktop:$HOME/Library/Application Support/Claude/claude_desktop_config.json"; do
        target="${entry%%:*}"
        grep -q '"command"[[:space:]]*:[[:space:]]*"[^"]*uv/tools/whisperer' "${entry#*:}" 2>/dev/null || continue
        say "Updating the whisperer MCP server registration ($target)"
        if ! "$DEST" mcp install "$target"; then
            warn "that failed; run it yourself: $DEST mcp install $target"
            FAILED=1
        fi
    done
}

add_to_path() {
    case ":$PATH:" in
        *":$BIN_DIR:"*) return 0 ;;
    esac
    quoted="$(printf '%s' "$BIN_DIR" | sed 's/[\\"$`]/\\&/g')"
    line="export PATH=\"$quoted:\$PATH\""
    case "${SHELL:-/bin/zsh}" in
        */zsh) rc="${ZDOTDIR:-$HOME}/.zshenv" ;;
        */bash)
            # bash reads only the first of these, so a new one would hide the user's own.
            for rc in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile" "$HOME/.bash_profile"; do
                [ ! -e "$rc" ] || break
            done
            ;;
        */fish)
            rc="$HOME/.config/fish/conf.d/whisperer.fish"
            # In fish a backslash before a backtick would stay in the path.
            line="fish_add_path \"$(printf '%s' "$BIN_DIR" | sed 's/[\\"$]/\\&/g')\""
            ;;
        *) rc="$HOME/.profile" ;;
    esac
    ! grep -qxF "$line" "$rc" 2>/dev/null || return 0
    # A last line without a newline must not run into ours.
    if [ -s "$rc" ] && [ -n "$(tail -c 1 "$rc")" ]; then
        line="
$line"
    fi
    if mkdir -p "$(dirname "$rc")" && printf '%s\n' "$line" >>"$rc"; then
        say "Added $BIN_DIR to your PATH in $rc"
    else
        warn "could not write $rc; add $BIN_DIR to your PATH yourself"
        FAILED=1
    fi
}

main() {
    [ "$(uname -s)" = "Darwin" ] || die "whisperer currently supports macOS only"

    BIN_DIR="${WHISPERER_BIN_DIR:-$HOME/.local/bin}"
    mkdir -p "$BIN_DIR" || die "cannot create $BIN_DIR"
    BIN_DIR="$(cd "$BIN_DIR" && pwd)"
    DEST="$BIN_DIR/whisperer"

    # Follow a symlink of the user's so it keeps pointing at the program; uv's own goes away.
    file="$DEST"
    hops=0
    while [ -L "$file" ] && ! is_uv_link "$file"; do
        [ "$hops" -lt 40 ] || die "too many levels of symbolic links: $DEST"
        hops=$((hops + 1))
        link="$(readlink "$file")"
        case "$link" in
            /*) file="$link" ;;
            *) file="$(dirname "$file")/$link" ;;
        esac
    done
    [ ! -d "$file" ] || die "$file is a folder"

    # Work beside the destination, so the final rename is atomic.
    dir="$(dirname "$file")"
    TMP="$(mktemp -d "$dir/.whisperer-install.XXXXXX" 2>/dev/null)" || die "the folder $dir is not writable"
    trap 'rm -rf "$TMP"' EXIT
    trap 'exit 130' HUP INT TERM

    if [ -n "${WHISPERER_REPO:-}" ]; then
        build_from_source
    else
        download_release
    fi

    new="$TMP/whisperer"
    [ -f "$new" ] && [ ! -L "$new" ] || die "the download does not contain the whisperer program"
    chmod 755 "$new"
    said="$("$new" --version)" || die "the new whisperer does not run; nothing was changed"
    [ -z "$EXPECTED_VERSION" ] || [ "$said" = "$EXPECTED_VERSION" ] ||
        die "the download says '$said', expected '$EXPECTED_VERSION'; nothing was changed"

    trap '' HUP INT TERM # from here to the new program being in place there may be none
    remove_uv_tool
    mv -f "$new" "$file" || die "could not put $said in $file"
    # uv removes its bin path even if the user has since made it a link of their own.
    [ -e "$DEST" ] || ln -s "$file" "$DEST"
    trap 'exit 130' HUP INT TERM
    say "Installed $said to $DEST"

    FAILED=0
    register_mcp
    add_to_path

    echo
    say "Done. Open a new terminal window and run: whisperer"
    echo "    First launch walks you through the API key, microphone and macOS permissions."
    echo "    Later updates: whisperer update"
    [ "$FAILED" = 0 ] || die "whisperer is installed, but not every step worked (see above)"
}

# Everything is in functions so that a half-downloaded script does nothing; stdin is the
# script itself under `curl … | sh`, so nothing may read it.
main </dev/null
