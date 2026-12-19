#!/usr/bin/env bash
# Builds the Linux desktop packages and verifies what's in them.
#
# Intended for CI on Linux.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

make package/linux

target=${CARGO_TARGET_DIR:-target}
pkg_dir=$(cd "$target/package" && pwd)
ls -lh "$pkg_dir"

tarball=$(find "$pkg_dir" -maxdepth 1 -name 'rivet-*-linux-*.tar.gz' | head -n 1)
deb=$(find "$pkg_dir" -maxdepth 1 -name 'rivet_*_*.deb' | head -n 1)
appimage=$(find "$pkg_dir" -maxdepth 1 -name 'Rivet-*-*.AppImage' | head -n 1)

for file in "$tarball" "$deb" "$appimage"; do
  if [ -z "$file" ] || [ ! -s "$file" ]; then
    echo "Expected package file is missing or empty." >&2
    exit 1
  fi
done

tar_list=$(tar -tzf "$tarball")
for expected in bin/rivet share/applications/dev.rivet.Rivet.desktop share/icons/hicolor/scalable/apps/dev.rivet.Rivet.svg LICENSE THIRD_PARTY_NOTICES.md; do
  grep -q "/${expected}$" <<< "$tar_list" || { echo "Tarball is missing ${expected}." >&2; exit 1; }
done
mkdir -p "$work/tar"
tar -xzf "$tarball" -C "$work/tar"
test -x "$work"/tar/rivet-*/bin/rivet

dpkg-deb --info "$deb"
deb_list=$(dpkg-deb --contents "$deb")
for expected in ./usr/bin/rivet ./usr/share/applications/dev.rivet.Rivet.desktop ./usr/share/icons/hicolor/scalable/apps/dev.rivet.Rivet.svg ./usr/share/doc/rivet/copyright; do
  grep -qF "$expected" <<< "$deb_list" || { echo "Debian package is missing ${expected}." >&2; exit 1; }
done
mkdir -p "$work/deb"
dpkg-deb -x "$deb" "$work/deb"
test -x "$work/deb/usr/bin/rivet"

mkdir -p "$work/appimage"
(
  cd "$work/appimage"
  "$appimage" --appimage-extract >/dev/null
)
test -x "$work/appimage/squashfs-root/AppRun"
test -x "$work/appimage/squashfs-root/usr/bin/rivet"
test -f "$work/appimage/squashfs-root/dev.rivet.Rivet.desktop"
test -f "$work/appimage/squashfs-root/dev.rivet.Rivet.svg"

# Non-Linux package scripts must fail cleanly on Linux.
if scripts/package-macos.sh >/dev/null 2>&1; then
  echo "package-macos.sh unexpectedly succeeded on Linux." >&2
  exit 1
fi
if scripts/package-windows.sh >/dev/null 2>&1; then
  echo "package-windows.sh unexpectedly succeeded on Linux." >&2
  exit 1
fi

echo "The Linux packages passed every check."
