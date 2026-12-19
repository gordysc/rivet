#!/usr/bin/env bash
# Builds the Linux desktop packages in target/package/: a tarball, a .deb and an AppImage.
#
# Uses dpkg-deb when present and falls back to ar + tar on non-Debian systems. Downloads a pinned
# appimagetool binary with a verified SHA-256 checksum when appimagetool is not on PATH.
set -euo pipefail

os=$(uname -s)
if [ "$os" != "Linux" ]; then
  echo "Build the Linux packages on Linux. This computer runs $os." >&2
  exit 1
fi

machine=$(uname -m)
case "$machine" in
  x86_64)
    arch=x86_64
    deb_arch=amd64
    # AppImage/appimagetool 1.9.1 bundles mksquashfs and the Type-2 runtime, so AppImage builds
    # work without FUSE or root privileges.
    appimagetool_sha256=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
    ;;
  aarch64)
    arch=aarch64
    deb_arch=arm64
    appimagetool_sha256=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158
    ;;
  *)
    echo "Linux packaging supports x86_64 and aarch64. This computer is $machine." >&2
    exit 1
    ;;
esac

appimagetool_version=1.9.1
cd "$(git rev-parse --show-toplevel)"

version=${RIVET_VERSION:-$(awk -F'"' '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = /{print $2; exit}' Cargo.toml)}
version=${version#v}
if [ -z "$version" ]; then
  echo "Could not read the version from Cargo.toml." >&2
  exit 1
fi

target=${CARGO_TARGET_DIR:-target}
out_dir=$(mkdir -p "$target/package" && cd "$target/package" && pwd)
tools_dir=$(mkdir -p "$target/package-tools" && cd "$target/package-tools" && pwd)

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

desktop=packaging/linux/dev.rivet.Rivet.desktop

# install_icons ROOT: puts every size of the app icon in ROOT/icons/hicolor, where desktops look.
install_icons() {
  local size
  for size in 16 24 32 48 64 128 256 512; do
    install -Dm644 "packaging/icons/$size.png" "$1/icons/hicolor/${size}x${size}/apps/dev.rivet.Rivet.png"
  done
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# 1. Tarball
tar_name="rivet-${version}-linux-${arch}"
tar_root="$work/$tar_name"
install -Dm755 "$bin" "$tar_root/bin/rivet"
install -Dm644 "$desktop" "$tar_root/share/applications/dev.rivet.Rivet.desktop"
install_icons "$tar_root/share"
install -Dm644 LICENSE "$tar_root/LICENSE"
install -Dm644 THIRD_PARTY_NOTICES.md "$tar_root/THIRD_PARTY_NOTICES.md"
install -Dm644 README.md "$tar_root/README.md"

tar_out="$out_dir/${tar_name}.tar.gz"
tar --sort=name --owner=0 --group=0 --numeric-owner -C "$work" -czf "$tar_out" "$tar_name"

# 2. Debian package (.deb)
deb_root="$work/deb"
install -Dm755 "$bin" "$deb_root/usr/bin/rivet"
install -Dm644 "$desktop" "$deb_root/usr/share/applications/dev.rivet.Rivet.desktop"
install_icons "$deb_root/usr/share"
install -dm755 "$deb_root/usr/share/doc/rivet" "$deb_root/DEBIAN"
{
  cat LICENSE
  printf '\n---\n\n'
  cat THIRD_PARTY_NOTICES.md
} > "$deb_root/usr/share/doc/rivet/copyright"
chmod 0644 "$deb_root/usr/share/doc/rivet/copyright"

installed_size=$(du -sk "$deb_root/usr" | awk '{print $1}')
cat > "$deb_root/DEBIAN/control" <<CONTROL
Package: rivet
Version: ${version}
Section: net
Priority: optional
Architecture: ${deb_arch}
Maintainer: Rivet Contributors <https://github.com/gordysc/rivet>
Homepage: https://github.com/gordysc/rivet
Installed-Size: ${installed_size}
Depends: libc6, libgcc-s1, libxkbcommon0, libwayland-client0
Description: Team chat your company runs itself
 Rivet is a native desktop chat app for companies that run their own server.
CONTROL
chmod 0644 "$deb_root/DEBIAN/control"

(
  cd "$deb_root"
  find usr -type f | LC_ALL=C sort | xargs md5sum > DEBIAN/md5sums
)
chmod 0644 "$deb_root/DEBIAN/md5sums"

deb_out="$out_dir/rivet_${version}_${deb_arch}.deb"
if command -v dpkg-deb >/dev/null 2>&1; then
  dpkg-deb --root-owner-group --build "$deb_root" "$deb_out" >/dev/null
else
  # Assemble a standard version-2.0 .deb archive with ar and tar when dpkg-deb is absent.
  deb_tmp="$work/deb-ar"
  mkdir -p "$deb_tmp"
  printf '2.0\n' > "$deb_tmp/debian-binary"
  tar --sort=name --owner=0 --group=0 --numeric-owner -C "$deb_root/DEBIAN" -czf "$deb_tmp/control.tar.gz" .
  tar --sort=name --owner=0 --group=0 --numeric-owner -C "$deb_root" --exclude=./DEBIAN -cJf "$deb_tmp/data.tar.xz" .
  rm -f "$deb_out"
  (cd "$deb_tmp" && ar rcsD "$deb_out" debian-binary control.tar.gz data.tar.xz)
fi

# 3. AppImage
appdir="$work/Rivet.AppDir"
install -Dm755 "$bin" "$appdir/usr/bin/rivet"
install -Dm644 "$desktop" "$appdir/usr/share/applications/dev.rivet.Rivet.desktop"
install_icons "$appdir/usr/share"
install -Dm644 LICENSE "$appdir/usr/share/doc/rivet/LICENSE"
install -Dm644 THIRD_PARTY_NOTICES.md "$appdir/usr/share/doc/rivet/THIRD_PARTY_NOTICES.md"
install -Dm644 "$desktop" "$appdir/dev.rivet.Rivet.desktop"
install -Dm644 packaging/icons/256.png "$appdir/dev.rivet.Rivet.png"
ln -s dev.rivet.Rivet.png "$appdir/.DirIcon"

cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/usr/bin/rivet" "$@"
APPRUN
chmod 0755 "$appdir/AppRun"

if command -v appimagetool >/dev/null 2>&1; then
  appimagetool_bin=$(command -v appimagetool)
else
  appimagetool_bin="$tools_dir/appimagetool-${appimagetool_version}-${arch}.AppImage"
  if [ ! -f "$appimagetool_bin" ]; then
    url="https://github.com/AppImage/appimagetool/releases/download/${appimagetool_version}/appimagetool-${arch}.AppImage"
    tmp_tool="$work/appimagetool.download"
    curl -fsSL --proto '=https' --tlsv1.2 "$url" -o "$tmp_tool"
    printf '%s  %s\n' "$appimagetool_sha256" "$tmp_tool" | sha256sum -c - >/dev/null
    chmod 0755 "$tmp_tool"
    mv "$tmp_tool" "$appimagetool_bin"
  else
    printf '%s  %s\n' "$appimagetool_sha256" "$appimagetool_bin" | sha256sum -c - >/dev/null
  fi
fi

appimage_out="$out_dir/Rivet-${version}-${arch}.AppImage"
ARCH="$arch" APPIMAGE_EXTRACT_AND_RUN=1 "$appimagetool_bin" --no-appstream "$appdir" "$appimage_out" >/dev/null
chmod 0755 "$appimage_out"

printf '%s\n' "$tar_out" "$deb_out" "$appimage_out"
