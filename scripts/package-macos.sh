#!/usr/bin/env bash
# Builds the macOS app bundle and disk image (.app inside a .dmg) in target/package/.
#
# Run this script on macOS. It uses built-in macOS tools (sips, iconutil, hdiutil) and creates an
# unsigned bundle.
set -euo pipefail

os=$(uname -s)
if [ "$os" != "Darwin" ]; then
  echo "Build the macOS package on macOS. This computer runs $os." >&2
  exit 1
fi

arch=$(uname -m)
cd "$(git rev-parse --show-toplevel)"

version=${RIVET_VERSION:-$(awk -F'"' '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = /{print $2; exit}' Cargo.toml)}
version=${version#v}
if [ -z "$version" ]; then
  echo "Could not read the version from Cargo.toml." >&2
  exit 1
fi

target=${CARGO_TARGET_DIR:-target}
out_dir=$(mkdir -p "$target/package" && cd "$target/package" && pwd)

cargo_args=(build --release --locked -p rivet)
if [ -n "${RIVET_PACKAGE_FEATURES:-}" ]; then
  cargo_args+=(--features "$RIVET_PACKAGE_FEATURES")
fi
cargo "${cargo_args[@]}"

bin=$target/release/rivet
if [ ! -x "$bin" ]; then
  echo "Expected the built binary at $bin." >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

app_dir="$work/dmg/Rivet.app"
mkdir -p "$app_dir/Contents/MacOS" "$app_dir/Contents/Resources"
cp "$bin" "$app_dir/Contents/MacOS/rivet"
chmod 0755 "$app_dir/Contents/MacOS/rivet"
sed "s/__VERSION__/${version}/g" packaging/macos/Info.plist.in > "$app_dir/Contents/Info.plist"
cp LICENSE "$app_dir/Contents/Resources/LICENSE"
cp THIRD_PARTY_NOTICES.md "$app_dir/Contents/Resources/THIRD_PARTY_NOTICES.md"

# Render packaging/icon.svg to a 1024x1024 PNG, then build Rivet.icns with sips and iconutil.
icon_png="$work/icon-1024.png"
if command -v rsvg-convert >/dev/null 2>&1; then
  rsvg-convert -w 1024 -h 1024 packaging/icon.svg -o "$icon_png"
elif command -v magick >/dev/null 2>&1; then
  magick -background none -density 384 packaging/icon.svg -resize 1024x1024 "$icon_png"
elif command -v qlmanage >/dev/null 2>&1; then
  qlmanage -t -s 1024 -o "$work" packaging/icon.svg >/dev/null 2>&1
  mv "$work/icon.svg.png" "$icon_png"
fi

if [ -f "$icon_png" ]; then
  iconset="$work/Rivet.iconset"
  mkdir -p "$iconset"
  for size in 16 32 128 256 512; do
    double=$((size * 2))
    sips -z "$size" "$size" "$icon_png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$double" "$double" "$icon_png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
  done
  iconutil -c icns "$iconset" -o "$app_dir/Contents/Resources/Rivet.icns"
fi

ln -s /Applications "$work/dmg/Applications"

dmg_out="$out_dir/Rivet-${version}-macos-${arch}.dmg"
rm -f "$dmg_out"
hdiutil create -volname "Rivet" -srcfolder "$work/dmg" -ov -format UDZO "$dmg_out" >/dev/null

echo "$dmg_out"
