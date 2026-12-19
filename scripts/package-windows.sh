#!/usr/bin/env bash
# Entry point for `make package/windows`. Refuses to run on non-Windows systems and delegates to
# scripts/package-windows.ps1 when run from a Windows shell (Git Bash, MSYS2 or Cygwin).
set -euo pipefail

os=$(uname -s)
case "$os" in
  MINGW*|MSYS*|CYGWIN*) ;;
  *)
    echo "Build the Windows package on Windows. This computer runs $os." >&2
    exit 1
    ;;
esac

cd "$(git rev-parse --show-toplevel)"

if command -v pwsh >/dev/null 2>&1; then
  exec pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/package-windows.ps1
elif command -v powershell.exe >/dev/null 2>&1; then
  exec powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/package-windows.ps1
else
  echo "Install PowerShell to run scripts/package-windows.ps1." >&2
  exit 1
fi
