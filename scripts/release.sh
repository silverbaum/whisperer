#!/bin/sh
# Make a release: bump the version, commit, tag vX.Y.Z and push both.
# `whisperer update` installs the newest vX.Y.Z tag, so pushing the tag is
# what ships it; pushing main alone ships nothing.
#
#   scripts/release.sh patch|minor|major|X.Y.Z
#
# Run it from a clean main. It runs the tests, shows the release notes (the
# commit subjects since the last tag) and asks before pushing anything.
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

prev="$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)"
notes="$(git log --no-merges --format='- %s' ${prev:+"$prev"..}HEAD)"
[ -n "$notes" ] || die "nothing new since $prev"

say "Running the tests"
uv run pytest -q

case "$bump" in
    patch | minor | major) uv version --quiet --bump "$bump" ;;
    *) uv version --quiet "$bump" ;;
esac
version="$(uv version --short)"
tag="v$version"
git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null && die "$tag already exists"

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
