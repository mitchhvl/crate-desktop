#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VENV="${VENV:-.venv}"
PIP="$VENV/bin/pip"
PY="$VENV/bin/python"

if [ ! -d "$VENV" ]; then
    echo "✗ No virtualenv found at $VENV — run ./install.sh first." >&2
    exit 1
fi

if ! "$PY" -c "import PyInstaller" 2>/dev/null; then
    echo "▶ Installing PyInstaller…"
    "$PIP" install pyinstaller
fi

# Make sure the icon exists before PyInstaller tries to bundle it.
"$PY" -c "from app.__main__ import ensure_icon; ensure_icon()"

echo "▶ Cleaning old build/dist artifacts…"
rm -rf build/build dist

echo "▶ Running PyInstaller…"
"$VENV/bin/pyinstaller" build/crate.spec --clean --distpath dist --workpath build/build

echo
echo "✓ Build complete."
if [ -d "dist/Crate.app" ]; then
    echo "  → dist/Crate.app  (open it: open dist/Crate.app)"
fi
if [ -d "dist/Crate" ]; then
    echo "  → dist/Crate/Crate  (raw bundle)"
fi
