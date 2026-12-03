#!/usr/bin/env bash
set -euo pipefail

fail() { printf 'install-macos: %s\n' "$*" >&2; exit 1; }

[[ $(uname -s) == Darwin ]] || fail 'run this installer on macOS'

repo=${GLIFF_REPO:-avillagran/gliff}
arch=$(uname -m)
archive="Gliff-macos-${arch}.tar.gz"
url=${GLIFF_DOWNLOAD_URL:-"https://github.com/${repo}/releases/latest/download/${archive}"}

if [[ -n ${GLIFF_INSTALL_DIR:-} ]]; then
    app_dir=$GLIFF_INSTALL_DIR
elif [[ -w /Applications ]]; then
    app_dir=/Applications
else
    app_dir="$HOME/Applications"
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/gliff-install.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

printf 'Downloading %s...\n' "$url"
curl -fL --retry 3 "$url" -o "$stage/$archive"
tar -xzf "$stage/$archive" -C "$stage"
[[ -d "$stage/Gliff.app" ]] || fail "archive did not contain Gliff.app"

mkdir -p -- "$app_dir"
dest="$app_dir/Gliff.app"
rm -rf -- "$dest"
mv -- "$stage/Gliff.app" "$dest"

if command -v xattr >/dev/null 2>&1; then
    xattr -dr com.apple.quarantine "$dest" 2>/dev/null || true
fi

printf 'Installed %s\n' "$dest"
if [[ -z ${GLIFF_NO_LAUNCH:-} ]]; then
    open "$dest"
fi
