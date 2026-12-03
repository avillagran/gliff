#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

fail() { printf 'package-windows: %s\n' "$*" >&2; exit 1; }

[[ $# -le 2 ]] || fail "usage: $0 [binary-path] [out-dir]"
[[ ${MSYSTEM:-} == UCRT64 && -n ${MSYSTEM_PREFIX:-} ]] || fail 'run this in MSYS2 UCRT64'

binary=${1:-target/release/gliff.exe}
out_dir=${2:-dist}
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
prefix=$(cd -- "$MSYSTEM_PREFIX" && pwd -P)
export PATH="$prefix/bin:/usr/bin:$PATH"

[[ -f "$binary" ]] || fail "binary not found: $binary"
for tool in ntldd pkg-config cygpath glib-compile-schemas gdk-pixbuf-query-loaders zip; do
    command -v "$tool" >/dev/null || fail "missing tool: $tool"
done

module_dir=$(pkg-config --variable=gdk_pixbuf_moduledir gdk-pixbuf-2.0)
[[ -n "$module_dir" ]] || fail 'GdkPixbuf loader directory is missing from pkg-config'
module_dir=$(cygpath -u "$module_dir")
loaders=("$module_dir"/*.dll)
svg_loaders=("$module_dir"/*pixbufloader[-_]svg.dll)
(( ${#loaders[@]} && ${#svg_loaders[@]} )) || fail "missing GdkPixbuf SVG loader in $module_dir"
loader_path="lib/gdk-pixbuf-2.0/$(basename -- "$(dirname -- "$module_dir")")/loaders"

mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
stage=$(mktemp -d "$out_dir/.gliff-windows.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
name=gliff-windows-x86_64
bundle="$stage/$name"
mkdir -p -- "$bundle/$loader_path" "$bundle/share/glib-2.0/schemas" "$bundle/share/icons"
install -m 755 -- "$binary" "$bundle/gliff.exe"
install -m 644 -- "$repo_dir/pkgbuild/gliff.ico" "$bundle/gliff.ico"
cp -L -- "${loaders[@]}" "$bundle/$loader_path/"

# These are loaded or spawned at runtime and are absent from gliff.exe's imports.
roots=("$bundle/gliff.exe" "${loaders[@]}")
for helper in gdbus.exe gspawn-win64-helper.exe gspawn-win64-helper-console.exe; do
    if [[ -f "$prefix/bin/$helper" ]]; then
        cp -L -- "$prefix/bin/$helper" "$bundle/"
        roots+=("$prefix/bin/$helper")
    fi
done

ntldd -R -D "$prefix/bin" "${roots[@]}" > "$stage/imports"
awk '/=> / && / \(0x[[:xdigit:]]+\)[[:space:]]*$/ {
    sub(/^.*=> /, "")
    sub(/ \(0x[[:xdigit:]]+\)[[:space:]]*$/, "")
    print
}' "$stage/imports" | sort -u > "$stage/dll-paths"

while IFS= read -r dll; do
    dll=$(cygpath -u "$dll")
    dll_dir=${dll%/*}
    if [[ ${dll_dir,,} == "${prefix,,}/bin" && ${dll,,} == *.dll ]]; then
        cp -L -- "$dll" "$bundle/"
    fi
done < "$stage/dll-paths"

schemas="$prefix/share/glib-2.0/schemas"
if [[ -s "$schemas/gschemas.compiled" ]]; then
    cp -L -- "$schemas/gschemas.compiled" "$bundle/share/glib-2.0/schemas/"
else
    glib-compile-schemas --strict --targetdir="$bundle/share/glib-2.0/schemas" "$schemas"
fi

cp -RL -- "$prefix/share/icons/Adwaita" "$prefix/share/icons/hicolor" "$bundle/share/icons/"
install -Dm644 -- "$repo_dir/pkgbuild/gliff.svg" "$bundle/share/icons/hicolor/scalable/apps/gliff.svg"
if command -v gtk4-update-icon-cache >/dev/null; then
    gtk4-update-icon-cache --force "$bundle/share/icons/hicolor"
fi

# GdkPixbuf on UCRT64 resolves relative module names from the package root.
# Replace just the module path lines, preserving the encoded loader signatures.
gdk-pixbuf-query-loaders "${loaders[@]}" > "$stage/loaders.cache"
cache="$bundle/${loader_path%/loaders}/loaders.cache"
awk -v dir="$loader_path" '
    /^".*\.dll"[[:space:]]*$/ { sub(/^.*[/\\]/, "\"" dir "/") }
    !/^# LoaderDir/ { sub(/\r$/, ""); print }
' "$stage/loaders.cache" > "$cache"

if [[ $(grep -Fc "\"$loader_path/" "$cache") != "${#loaders[@]}" ]]; then
    fail 'GdkPixbuf did not register every bundled loader'
fi

dlls=("$bundle"/*.dll)
if [[ ! -x "$bundle/gliff.exe" || ! -s "$bundle/gliff.ico" || ! -s "$bundle/share/glib-2.0/schemas/gschemas.compiled" ]] ||
    (( ${#dlls[@]} == 0 )); then
    fail 'bundle is missing the executable, icon, schemas, or DLLs'
fi

# Use only Windows system paths so the smoke test cannot pick up UCRT64 DLLs.
system_root=$(cygpath -u "${SYSTEMROOT:-C:\Windows}")
PATH="$system_root/System32:$system_root" "$bundle/gliff.exe" --help

(cd -- "$stage" && zip -qr "$name.zip" "$name")
rm -rf -- "${out_dir:?}/$name"
mv -- "$bundle" "$out_dir/$name"
mv -f -- "$stage/$name.zip" "$out_dir/$name.zip"
printf 'Packaged %s\n' "$out_dir/$name.zip"
