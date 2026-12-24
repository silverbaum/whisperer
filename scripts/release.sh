#!/bin/sh
# Make a release: bump the version, build, commit, tag vX.Y.Z, push both and publish
# a GitHub release with the programs. `whisperer update` and install.sh take the newest
# release, so publishing it is what ships it; pushing main alone ships nothing.
#
#   scripts/release.sh patch|minor|major|X.Y.Z
#
# Run it from a clean main, with `gh` logged in. It runs the tests, opens the release
# notes (the commit subjects since the last tag) in your git editor, and asks before
# pushing anything. Nothing is changed until you save non-empty notes.
#
# WHISPERER_SIGN_IDENTITY: a codesigning identity (e.g. "Developer ID Application: …").
# Without it the programs keep the linker's ad-hoc signature.
set -eu

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# The version line of the package in Cargo.toml / pyproject.toml.
set_version() {
    sed "s/^version = \"[^\"]*\"/version = \"$version\"/" "$1" >"$1.new" && mv "$1.new" "$1"
}
# The version of the whisperer entry in Cargo.lock / uv.lock.
set_locked_version() {
    awk -v version="$version" '
        ours && /^version = / { $0 = "version = \"" version "\""; ours = 0 }
        /^name = / { ours = ($0 == "name = \"whisperer\"") }
        { print }' "$1" >"$1.new" && mv "$1.new" "$1"
}

bump="${1:-}"
case "$bump" in
    patch | minor | major) ;;
    *)
        printf '%s\n' "$bump" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' ||
            die "usage: scripts/release.sh patch|minor|major|X.Y.Z"
        ;;
esac

cd "$(git rev-parse --show-toplevel)"
[ "$(git branch --show-current)" = main ] || die "release from main"
[ -z "$(git status --porcelain)" ] || die "commit your changes first"
command -v cargo >/dev/null 2>&1 || die "cargo not found"
command -v gh >/dev/null 2>&1 || die "install the GitHub CLI (gh); it publishes the release"
gh auth status --hostname github.com >/dev/null 2>&1 || die "run \`gh auth login\` first"
git fetch --quiet --tags origin main
git merge-base --is-ancestor origin/main HEAD || die "main is behind origin/main: pull first"

current="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
printf '%s\n' "$current" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' || die "no X.Y.Z version in Cargo.toml"
version="$(printf '%s\n' "$current" | awk -F. -v bump="$bump" '
    bump == "major" { print $1 + 1 ".0.0"; next }
    bump == "minor" { print $1 "." $2 + 1 ".0"; next }
    bump == "patch" { print $1 "." $2 "." $3 + 1; next }
    { print bump }')"
tag="v$version"
! git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null || die "$tag already exists"

prev="$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)"
subjects="$(git log --no-merges --invert-grep --grep='^Release [0-9]' --format='%s' ${prev:+"$prev"..}HEAD)"
[ -n "$subjects" ] || die "nothing new since $prev"

targets=aarch64-apple-darwin
if rustup target list --installed 2>/dev/null | grep -qx x86_64-apple-darwin; then
    targets="$targets x86_64-apple-darwin"
fi

say "Running the tests"
cargo test --locked

# Under target/ (ignored by git) so that the notes survive for a retry.
assets=target/release-assets
rm -rf "$assets"
mkdir -p "$assets"
notes_file="$assets/notes.md"
stage="$(mktemp -d "${TMPDIR:-/tmp}/whisperer-release.XXXXXX")"
bumped=
cleanup() {
    rm -rf "$stage"
    # The tree was clean, so this only takes back the version bump.
    [ -z "$bumped" ] || git checkout --quiet -- $bumped
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

# Release notes: one line per commit, in your editor. Housekeeping commits
# (chore:, build:, ci:, docs:, test:, style:, README/AGENTS.md) start out
# commented; lines starting with # are dropped.
{
    printf '%s\n' "$subjects" | sed -E \
        -e 's/^/- /' \
        -e 's/^- ((chore|build|ci|docs|test|style)(\([^)]*\))?:|README|AGENTS\.md)/# &/'
    printf '\n# Release notes for %s%s. Edit freely; lines starting with # are dropped.\n' \
        "$tag" "${prev:+ (changes since $prev)}"
    printf '# Save empty notes to cancel the release.\n'
} >"$notes_file"
editor="$(git var GIT_EDITOR)"
sh -c "$editor \"\$1\"" editor "$notes_file" || die "the editor failed; nothing was changed"
notes="$(git stripspace --strip-comments <"$notes_file")"
[ -n "$notes" ] || die "empty release notes: cancelled, nothing was changed"
printf '%s\n' "$notes" >"$notes_file"

bumped="Cargo.toml Cargo.lock"
set_version Cargo.toml
set_locked_version Cargo.lock
if [ -f pyproject.toml ]; then
    bumped="$bumped pyproject.toml"
    set_version pyproject.toml
    if [ -f uv.lock ]; then
        bumped="$bumped uv.lock"
        set_locked_version uv.lock
    fi
fi

files=
for target in $targets; do
    say "Building $tag for $target"
    cargo build --release --locked --target "$target" --target-dir target
    rm -rf "$stage"
    mkdir "$stage"
    cp "target/$target/release/whisperer" "$stage/whisperer"
    if [ -n "${WHISPERER_SIGN_IDENTITY:-}" ]; then
        # The hardened runtime refuses the microphone without this entitlement.
        printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' \
            '<plist version="1.0"><dict><key>com.apple.security.device.audio-input</key><true/></dict></plist>' \
            >"$stage/entitlements.plist"
        codesign --force --options runtime --entitlements "$stage/entitlements.plist" \
            --sign "$WHISPERER_SIGN_IDENTITY" "$stage/whisperer"
    fi
    # An Intel program can only be tried where Rosetta is installed.
    if [ "$target" = x86_64-apple-darwin ] && ! arch -x86_64 /usr/bin/true 2>/dev/null; then
        say "No Rosetta here: not running the $target program"
    else
        said="$("$stage/whisperer" --version)" || die "the $target program does not run"
        [ "$said" = "whisperer $version" ] || die "the $target program says '$said', expected 'whisperer $version'"
    fi
    name="whisperer-$target.tar.gz"
    COPYFILE_DISABLE=1 /usr/bin/tar --no-xattrs -czf "$assets/$name" -C "$stage" whisperer
    (cd "$assets" && shasum -a 256 "$name" >"$name.sha256")
    files="$files $assets/$name $assets/$name.sha256"
done

# --allow-empty: the first release may be the version Cargo.toml already has.
git commit --quiet --allow-empty -m "Release $version" -- $bumped
bumped=
git tag --annotate "$tag" -m "whisperer $version" -m "$notes" ||
    die "git tag failed; to undo the release commit: git reset --hard HEAD~1"

push="git push --atomic origin main $tag"
publish="gh release create $tag --verify-tag --title $tag --notes-file $notes_file$files"
say "$tag${prev:+ (since $prev)}:"
printf '%s\n\n' "$notes"
printf 'Push main and %s to origin and publish the release? [y/N] ' "$tag"
read -r answer || answer=
case "$answer" in
    y | Y) ;;
    *)
        say "Not pushed. To release later:  $push && $publish"
        say "To undo instead:  git tag -d $tag && git reset --hard HEAD~1"
        exit 0
        ;;
esac
$push || die "the push failed. To retry:  $push && $publish
To undo instead:  git tag -d $tag && git reset --hard HEAD~1"
$publish || die "$tag is pushed, but creating the release failed. To retry:
  $publish"
say "Released $tag. Installs pick it up with: whisperer update"
