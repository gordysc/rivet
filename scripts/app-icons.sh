#!/usr/bin/env bash
# Draws the app icon's sizes in packaging/icons/ from docs/assets/logo-flat.png.
#
# Run it after the logo changes, then commit the result. It needs ImageMagick 7. The packages use
# the committed files, so a computer that builds them does not need ImageMagick.
set -euo pipefail

if ! command -v magick >/dev/null 2>&1; then
  echo "Install ImageMagick 7, then run this script again." >&2
  exit 1
fi

cd "$(git rev-parse --show-toplevel)"
logo=docs/assets/logo-flat.png
out=packaging/icons
mkdir -p "$out"

# The logo has the margin that macOS wants around an icon: 100 of 1024 pixels on each side. Linux
# and Windows show icons edge to edge, so this keeps only a small margin around the tile.
for size in 16 24 32 48 64 128 256 512; do
  magick "$logo" -gravity center -crop 860x860+0+0 +repage -filter Lanczos -resize "${size}x${size}" \
    -strip "PNG32:$out/$size.png"
done

# Windows keeps every size in one file. It scales the 256 pixel image for anything larger.
magick "$out"/{16,24,32,48,64,128,256}.png "$out/rivet.ico"
