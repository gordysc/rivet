#!/usr/bin/env bash
# Draws many of the app's scenes side by side in one PNG, to compare them at a glance:
# scripts/app-sheet.sh light 860x520 thread direct
#
# Without scene names it draws all of them. `make app/sheet` builds the app first.
set -euo pipefail

theme=${1:?Say which theme to draw, dark or light.}
size=${2:?Say how large each scene is, such as 1280x800.}
shift 2
cd "$(git rev-parse --show-toplevel)"

command -v magick >/dev/null || {
  echo "This needs ImageMagick 7, which has the \`magick\` command. Install it, then try again." >&2
  exit 1
}

target=${CARGO_TARGET_DIR:-target}
app=$target/debug/rivet
if [ $# -eq 0 ]; then
  # The names have no spaces, so the shell can split them into arguments.
  # shellcheck disable=SC2046
  set -- $("$app" --list-scenes)
fi

mkdir -p "$target/snaps"
files=()
for scene in "$@"; do files+=("$target/snaps/$scene-$theme-$size.png"); done

# Four at a time: each one starts the whole app. xargs fails if one of them does.
printf '%s\n' "$@" | xargs -P 4 -I '{}' \
  "$app" --snap "$target/snaps/{}-$theme-$size.png" --scene '{}' --theme "$theme" --size "$size" >/dev/null

sheet=$target/snaps/sheet-$theme-$size.png
magick montage "${files[@]}" -resize 1200x -tile 2x -geometry +8+8 "$sheet"
echo "$sheet"
