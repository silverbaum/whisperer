#!/bin/sh
# Tests for install.sh and uv_package.py: a temporary HOME, and fake curl, uv, git and cargo first on PATH.
# Nothing real is installed, asked or removed.
#
#   sh scripts/test-install.sh
set -eu

install="$(cd "$(dirname "$0")" && pwd)/install.sh"
root="$(mktemp -d "${TMPDIR:-/tmp}/whisperer-test.XXXXXX")"
trap 'rm -rf "$root"' EXIT
root="$(cd "$root" && pwd)" # TMPDIR ends in a slash
fakes="$root/fakes"
served="$root/served"
log="$root/log"
mkdir -p "$fakes" "$served/build"

case "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" in
    1) asset=whisperer-aarch64-apple-darwin.tar.gz ;;
    *) asset=whisperer-x86_64-apple-darwin.tar.gz ;;
esac

# The "program": says its version and records what else it is asked.
cat >"$served/build/whisperer" <<EOF
#!/bin/sh
[ "\$1" != --version ] || { echo "whisperer 1.2.0"; exit 0; }
echo "whisperer \$*" >>"$log"
EOF
chmod 755 "$served/build/whisperer"
/usr/bin/tar -czf "$served/$asset" -C "$served/build" whisperer
(cd "$served" && shasum -a 256 "$asset" >"$asset.sha256")
cp "$served/$asset.sha256" "$root/good.sha256"
cat >"$served/list.json" <<EOF
[{"tag_name": "v9.0.0", "draft": true, "body": null}, {"tag_name": "v1.10.0-rc1"},
 {"tag_name": "v1.2.0", "draft": false, "prerelease": false}, {"tag_name": "v1.1.9"},
 {"tag_name": "v3.0.0", "prerelease": true}]
EOF
cat >"$served/release.json" <<EOF
{"assets": [{"name": "$asset", "label": null}, {"name": "$asset.sha256"}]}
EOF

fake() {
    { echo '#!/bin/sh'; cat; } >"$fakes/$1"
    chmod 755 "$fakes/$1"
}
fake curl <<EOF
while [ \$# -gt 1 ]; do
    [ "\$1" != -o ] || out="\$2"
    shift
done
echo "curl \$1" >>"$log"
[ -z "\${PRIVATE:-}" ] || { printf 404; exit 0; }
case "\$1" in
    *per_page*) cp "$served/list.json" "\$out" ;;
    */releases/tags/v1.2.0) cp "$served/release.json" "\$out" ;;
    */releases/download/v1.2.0/*) cp "$served/\${1##*/}" "\$out" ;;
    *) printf 404; exit 0 ;;
esac
printf 200
EOF
fake uv <<EOF
echo "uv \$*" >>"$log"
case "\$2" in
    list) case "\$(readlink "\$HOME/.local/bin/whisperer")" in */uv/tools/*) echo "whisperer v0.5.0" ;; esac ;;
    uninstall) rm "\$HOME/.local/bin/whisperer" ;;
esac
EOF
fake git <<EOF
echo "git \$*" >>"$log"
case "\$*" in
    *"ls-remote "*https://github.com/silverbaum/*) echo "fatal: no login" >&2; exit 128 ;;
    *"ls-remote "*ssh://git@github.com/silverbaum/*)
        [ -z "\${DENIED:-}" ] || { echo "Permission denied (publickey)." >&2; exit 128; }
        printf '1\trefs/tags/v1.2.0\n2\trefs/tags/v1.1.9\n3\trefs/tags/v2.0.0-rc1\n' ;;
    *ls-remote*) printf '1\trefs/tags/v0.9.1\n2\trefs/tags/v0.10.0\n3\trefs/tags/v1.0.0-rc1\n' ;;
    *" show FETCH_HEAD:dist/"*) all="\$*"; cat "$served/\${all##*:dist/}" ;;
esac
EOF
fake cargo <<EOF
echo "cargo \$*" >>"$log"
while [ \$# -gt 1 ]; do
    [ "\$1" != --root ] || dir="\$2"
    shift
done
mkdir -p "\$dir/bin" && cp "$served/build/whisperer" "\$dir/bin/"
EOF

fail() {
    echo "FAIL: $*" >&2
    cat "$root/out" "$log" >&2
    exit 1
}
fresh() {
    home="$root/home.$1"
    bin="$home/.local/bin"
    dest="$bin/whisperer"
    mkdir -p "$home"
    : >"$log"
}
# run [VAR=value…]: install.sh, piped in as with `curl … | sh`.
run() {
    env -i HOME="$home" PATH="$fakes:/usr/bin:/bin:/usr/sbin" SHELL=/bin/zsh TMPDIR="$root" "$@" \
        sh <"$install" >"$root/out" 2>&1
}
logged() { grep -q -- "$1" "$log" || fail "not run: $1"; }
installed() {
    [ -f "$dest" ] && [ ! -L "$dest" ] && [ "$("$dest" --version)" = "whisperer 1.2.0" ] || fail "not installed"
    [ "$(ls -A "$bin")" = whisperer ] || fail "left something in $bin"
}

fresh new
run || fail "fresh install"
installed
logged "releases/download/v1.2.0/$asset"
! grep -q '^git \|mcp\|uninstall' "$log" || fail "fresh install did too much"
run || fail "second install"
[ "$(grep -c '.local/bin' "$home/.zshenv")" = 1 ] || fail "PATH line not added exactly once"
(HOME="$home" && PATH=/bin && . "$home/.zshenv" && [ "$PATH" = "$bin:/bin" ]) || fail "bad PATH line"

fresh mismatch
mkdir -p "$bin" && echo old >"$dest"
echo "0000  $asset" >"$served/$asset.sha256"
! run || fail "checksum mismatch accepted"
grep -q "checksum" "$root/out" || fail "no checksum message"
[ "$(cat "$dest")" = old ] && [ "$(ls -A "$bin")" = whisperer ] || fail "old file touched"
[ ! -e "$home/.zshenv" ] || fail "PATH changed after a failure"
cp "$root/good.sha256" "$served/$asset.sha256"

fresh private
run PRIVATE=1 || fail "private repository"
installed
logged "fetch --quiet --depth 1 ssh://git@github.com/silverbaum/whisperer.git refs/tags/v1.2.0$"

fresh private-without-access
mkdir -p "$bin" && echo old >"$dest"
! run PRIVATE=1 DENIED=1 || fail "private repository without access"
grep -q "Permission denied" "$root/out" && grep -q "SSH key" "$root/out" || fail "no advice"
[ "$(cat "$dest")" = old ] && [ "$(ls -A "$bin")" = whisperer ] || fail "old file touched"

fresh symlink
mkdir -p "$bin" "$home/elsewhere" && echo old >"$home/elsewhere/whisperer"
ln -s ../../elsewhere/whisperer "$dest"
run || fail "symlinked destination"
[ -L "$dest" ] && [ "$("$home/elsewhere/whisperer" --version)" = "whisperer 1.2.0" ] || fail "symlink replaced"

fresh uv
tool="$home/.local/share/uv/tools/whisperer/bin"
desktop="$home/Library/Application Support/Claude"
mkdir -p "$bin" "$tool" "$desktop" && echo old >"$tool/whisperer"
ln -s "$tool/whisperer" "$dest"
echo "{\"mcpServers\": {\"whisperer\": {\"command\": \"$tool/whisperer\"}}}" >"$home/.claude.json"
cp "$home/.claude.json" "$desktop/claude_desktop_config.json"
mkdir -p "$home/.cache/whisperer"
exec 9>"$home/.cache/whisperer/meeting.lock"
! run || fail "removed a version that is running"
grep -q "the old whisperer is running" "$root/out" && ! grep -q uninstall "$log" || fail "no advice to quit"
exec 9>&-
: >"$log"
run || fail "migration from uv"
installed
[ "$(cat "$tool/whisperer")" = old ] || fail "wrote through uv's link"
logged "^uv tool uninstall whisperer"
logged "^whisperer mcp install claude"
logged "^whisperer mcp install desktop"
[ "$(grep -n "download/v1.2.0" "$log" | head -n 1 | cut -d: -f1)" -lt "$(grep -n uninstall "$log" | cut -d: -f1)" ] ||
    fail "uninstalled before downloading"

fresh uv-failed-download
mkdir -p "$bin" "$home/.local/share/uv/tools/whisperer/bin"
ln -s "$home/.local/share/uv/tools/whisperer/bin/whisperer" "$dest"
! run WHISPERER_VERSION=v7.7.7 || fail "missing release accepted"
[ -L "$dest" ] && ! grep -q uninstall "$log" || fail "old version removed although nothing was downloaded"

# What `whisperer update` of a Python version makes uv build, while the old version is still there.
source="$root/source"
mkdir -p "$source/dist"
printf '[package]\nname = "whisperer"\nversion = "1.2.0"\n' >"$source/Cargo.toml"
build() {
    (cd "$source" && PYTHONPATH="$(dirname "$install")" /usr/bin/python3 -Bc \
        'import sys, uv_package; print(uv_package.build_wheel(sys.argv[1]))' "$root") >"$root/out" 2>&1
}
! build || fail "built a package without a program"
grep -q "there is no whisperer 1.2.0 for" "$root/out" || fail "no reason"
cp "$served/$asset" "$source/dist/"
build || fail "uv package"
rm -rf "$root/wheel" && mkdir "$root/wheel"
unzip -q "$root/whisperer-1.2.0-py3-none-any.whl" -d "$root/wheel" || fail "bad wheel"
cmp -s "$root/wheel/whisperer-1.2.0.data/scripts/whisperer" "$served/build/whisperer" || fail "not the program"
sed -i '' 's/1.2.0/1.3.0/' "$source/Cargo.toml"
! build || fail "packaged a program of another version"
grep -q "does not run on this Mac (whisperer 1.2.0)" "$root/out" || fail "no reason"

fresh source
run WHISPERER_REPO=git+ssh://git@github.com/x/whisperer.git || fail "build from git"
installed
logged "^cargo install --locked --git ssh://git@github.com/x/whisperer.git --tag v0.10.0 "
run WHISPERER_REPO=git+ssh://git@github.com/x/whisperer.git@v0.2.0 || fail "build a tag"
logged "^cargo install --locked --git ssh://git@github.com/x/whisperer.git --tag v0.2.0 "
run WHISPERER_REPO="$served" || fail "build a folder"
logged "^cargo install --locked --path $served "
! grep -q '^curl' "$log" || fail "source build downloaded a release"

echo "install.sh and uv_package.py: all tests passed"
