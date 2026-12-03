#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

fail() { printf 'package-macos: %s\n' "$*" >&2; exit 1; }

[[ $# -le 2 ]] || fail "usage: $0 [binary-path] [out-dir]"
[[ $(uname -s) == Darwin ]] || fail 'run this on macOS'

binary=${1:-target/release/gliff}
out_dir=${2:-dist}
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
[[ -f "$binary" ]] || fail "binary not found: $binary"
prefix=$(brew --prefix)
export PATH="$prefix/bin:$PATH"
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig:$prefix/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

for tool in pkg-config dylibbundler codesign otool install_name_tool glib-compile-schemas gdk-pixbuf-query-loaders; do
    command -v "$tool" >/dev/null || fail "missing tool: $tool"
done

version=$(awk '
    /^\[workspace\.package\]$/ { package = 1; next }
    /^\[/ { package = 0 }
    package && /^version[[:space:]]*=/ { split($0, value, "\""); print value[2]; exit }
' "$repo_dir/Cargo.toml")
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'expected a numeric workspace version in Cargo.toml'

module_dir=$(pkg-config --variable=gdk_pixbuf_moduledir gdk-pixbuf-2.0)
[[ -n "$module_dir" ]] || fail 'GdkPixbuf loader directory is missing from pkg-config'
loaders=("$module_dir"/*.so)
for loader in "$module_dir"/*.dylib; do
    # Homebrew can expose the same loader under both extensions.
    if [[ ! "$loader" -ef "${loader%.dylib}.so" ]]; then
        loaders+=("$loader")
    fi
done
svg_loaders=("$module_dir"/*pixbufloader[-_]svg.so "$module_dir"/*pixbufloader[-_]svg.dylib)
(( ${#loaders[@]} && ${#svg_loaders[@]} )) || fail "missing GdkPixbuf SVG loader in $module_dir"
loader_path="lib/gdk-pixbuf-2.0/$(basename -- "$(dirname -- "$module_dir")")/loaders"

mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
stage=$(mktemp -d "$out_dir/.gliff-macos.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
app="$stage/Gliff.app"
macos="$app/Contents/MacOS"
resources="$app/Contents/Resources"
frameworks="$app/Contents/Frameworks"
mkdir -p -- "$macos" "$resources/$loader_path" "$resources/share/glib-2.0/schemas" "$resources/share/icons"
install -m 755 -- "$binary" "$macos/gliff-bin"
cp -L -- "${loaders[@]}" "$resources/$loader_path/"

# Bundle the executable and all runtime-loaded modules in one dependency pass.
fix_files=(-x "$macos/gliff-bin")
for loader in "${loaders[@]}"; do
    fix_files+=(-x "$resources/$loader_path/${loader##*/}")
done
dylibbundler -od -b "${fix_files[@]}" -d "$frameworks" \
    -p '@executable_path/../Frameworks/' -s "$prefix/lib"
for loader in "$resources/$loader_path"/*; do
    if [[ -n $(otool -D "$loader" | sed -n '2p') ]]; then
        chmod u+w -- "$loader"
        install_name_tool -id "@loader_path/${loader##*/}" "$loader"
    fi
    # Resources are sealed as data when signing the app.
    codesign --force --sign - "$loader"
    codesign --verify --strict "$loader"
done

schemas="$prefix/share/glib-2.0/schemas"
if [[ -s "$schemas/gschemas.compiled" ]]; then
    cp -L -- "$schemas/gschemas.compiled" "$resources/share/glib-2.0/schemas/"
else
    glib-compile-schemas --strict --targetdir="$resources/share/glib-2.0/schemas" "$schemas"
fi
[[ -s "$resources/share/glib-2.0/schemas/gschemas.compiled" ]] || fail 'bundle is missing compiled schemas'

cp -RL -- "$prefix/share/icons/Adwaita" "$prefix/share/icons/hicolor" "$resources/share/icons/"
icon="$repo_dir/pkgbuild/gliff.svg"
icon_dir="$resources/share/icons/hicolor/scalable/apps"
mkdir -p -- "$icon_dir"
install -m 644 -- "$icon" "$icon_dir/gliff.svg"
if command -v gtk4-update-icon-cache >/dev/null; then
    gtk4-update-icon-cache --force "$resources/share/icons/hicolor"
fi

icon_entry=
if command -v rsvg-convert >/dev/null && command -v iconutil >/dev/null; then
    iconset="$stage/gliff.iconset"
    mkdir -- "$iconset"
    iconset_complete=true
    for size in 16 32 128 256 512; do
        if ! rsvg-convert -w "$size" -h "$size" -o "$iconset/icon_${size}x${size}.png" "$icon" ||
            ! rsvg-convert -w "$((size * 2))" -h "$((size * 2))" \
                -o "$iconset/icon_${size}x${size}@2x.png" "$icon"; then
            iconset_complete=false
            break
        fi
    done
    if "$iconset_complete" && iconutil -c icns -o "$stage/gliff.icns" "$iconset"; then
        mv -- "$stage/gliff.icns" "$resources/"
        icon_entry='<key>CFBundleIconFile</key><string>gliff.icns</string>'
    fi
fi
if [[ -z "$icon_entry" ]]; then
    install -m 644 -- "$icon" "$resources/gliff.svg"
fi

# Query the original loaders. Their bundled copies resolve dylibs relative to gliff-bin.
gdk-pixbuf-query-loaders "${loaders[@]}" > "$stage/loaders.cache"
cache="${loader_path%/loaders}/loaders.cache"
awk -v dir="$loader_path" '
    /^".*\.(so|dylib)"[[:space:]]*$/ { sub(/^.*\//, "\"" dir "/") }
    !/^# LoaderDir/ { print }
' "$stage/loaders.cache" > "$resources/$cache"
if [[ $(grep -Fc "\"$loader_path/" "$resources/$cache") != "${#loaders[@]}" ]]; then
    fail 'GdkPixbuf did not register every bundled loader'
fi

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Gliff</string>
    <key>CFBundleIdentifier</key><string>com.omacom.gliff</string>
    <key>CFBundleExecutable</key><string>gliff</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>NSHighResolutionCapable</key><true/>
    $icon_entry
</dict>
</plist>
EOF

cat > "$macos/gliff" <<EOF
#!/bin/sh
set -eu
DIR=\$(CDPATH= cd -P -- "\$(dirname -- "\$0")" && pwd)
RESOURCES="\$DIR/../Resources"
export XDG_DATA_DIRS="\$RESOURCES/share"
export GSETTINGS_SCHEMA_DIR="\$RESOURCES/share/glib-2.0/schemas"
export GTK_DATA_PREFIX="\$RESOURCES"
export GTK_EXE_PREFIX="\$RESOURCES"
export GDK_PIXBUF_MODULE_FILE="\$RESOURCES/$cache"
# Homebrew builds GdkPixbuf with relocation disabled. Resolve the cache's
# relative module paths from Resources so they work after moving the app.
cd -- "\$RESOURCES"
exec "\$DIR/gliff-bin" "\$@"
EOF
chmod +x "$macos/gliff"

for file in "$macos/gliff-bin" "$frameworks"/*.dylib "$resources/$loader_path"/*; do
    if ! otool -L "$file" | awk '
        /^[[:space:]]+\// && $1 !~ /^\/(usr\/lib|System\/Library)\// {
            print "Unbundled dylib:" $0; failed = 1
        }
        END { exit failed }
    '; then
        fail "unexpected absolute dylib path in $file"
    fi
done

plutil -lint "$app/Contents/Info.plist"
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"
for file in "$frameworks"/*.dylib "$macos/gliff-bin"; do
    codesign --verify --strict "$file"
done
env -u DYLD_LIBRARY_PATH -u DYLD_FALLBACK_LIBRARY_PATH -u DYLD_FRAMEWORK_PATH \
    PATH=/usr/bin:/bin:/usr/sbin:/sbin "$macos/gliff" --help

archive="Gliff-macos-$(uname -m).tar.gz"
tar -czf "$stage/$archive" -C "$stage" Gliff.app
rm -rf -- "${out_dir:?}/Gliff.app"
mv -- "$app" "$out_dir/Gliff.app"
mv -f -- "$stage/$archive" "$out_dir/$archive"
printf 'Packaged %s\n' "$out_dir/$archive"
