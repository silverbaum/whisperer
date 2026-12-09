#!/bin/sh
# Make a release: bump the version, commit, tag vX.Y.Z and push both.
# `whisperer update` installs the newest vX.Y.Z tag, so pushing the tag is
# what ships it; pushing main alone ships nothing.
#
#   scripts/release.sh patch|minor|major|X.Y.Z
#
# Run it from a clean main. It runs the tests, opens the release notes (the
# commit subjects since the last tag) in your git editor, and asks before
# pushing anything. Nothing is changed until you save non-empty notes.
set -eu

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

bump="${1:-}"
case "$bump" in
    patch | minor | major) ;;
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) die "usage: scripts/release.sh patch|minor|major|X.Y.Z" ;;
esac

cd "$(git rev-parse --show-toplevel)"
[ "$(git branch --show-current)" = main ] || die "release from main"
[ -z "$(git status --porcelain)" ] || die "commit your changes first"
git fetch --quiet --tags origin main
git merge-base --is-ancestor origin/main HEAD || die "main is behind origin/main: pull first"

case "$bump" in
    patch | minor | major) version="$(uv version --bump "$bump" --dry-run --short)" ;;
    *) version="$(uv version "$bump" --dry-run --short)" ;;
esac
tag="v$version"
git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null && die "$tag already exists"

prev="$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)"
subjects="$(git log --no-merges --invert-grep --grep='^Release [0-9]' --format='%s' ${prev:+"$prev"..}HEAD)"
[ -n "$subjects" ] || die "nothing new since $prev"

say "Running the tests"
uv run pytest -q

# Release notes: one line per commit, in your editor. Housekeeping commits
# (chore:, build:, ci:, docs:, test:, style:, README/AGENTS.md) start out
# commented; lines starting with # are dropped.
notes_file="$(mktemp "${TMPDIR:-/tmp}/whisperer-release.XXXXXX")"
trap 'rm -f "$notes_file"' EXIT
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

uv version --quiet "$version"
git commit --quiet -m "Release $version" pyproject.toml uv.lock
git tag --annotate "$tag" -m "whisperer $version" -m "$notes"

say "$tag${prev:+ (since $prev)}:"
printf '%s\n\n' "$notes"
printf 'Push main and %s to origin? [y/N] ' "$tag"
read -r answer
case "$answer" in
    y | Y)
        git push --atomic origin main "$tag"
        say "Released $tag. Installs pick it up with: whisperer update"
        ;;
    *)
        say "Not pushed. To push later:  git push --atomic origin main $tag"
        say "To undo instead:  git tag -d $tag && git reset --hard HEAD~1"
        ;;
esac
