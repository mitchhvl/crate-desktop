#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

PYTHON_BIN="${PYTHON_BIN:-python3}"
VENV="${VENV:-.venv}"

echo "▶ Crate install — using $PYTHON_BIN, venv=$VENV"

if [ ! -d "$VENV" ]; then
    echo "▶ Creating virtualenv at $VENV…"
    "$PYTHON_BIN" -m venv "$VENV"
fi

PIP="$VENV/bin/pip"

echo "▶ Upgrading pip…"
"$PIP" install --quiet --upgrade pip

echo "▶ Installing application requirements…"
"$PIP" install -r backend/requirements.txt

echo "▶ Installing spotdl (no-deps; its FastAPI/uvicorn/pyaudio pins are only for unused features)…"
"$PIP" install --no-deps "spotdl>=4.2.0"

echo "▶ Sanity check: importing core modules…"
"$VENV/bin/python" - <<'PY'
import importlib, sys
mods = [
    "fastapi", "uvicorn", "pydantic", "platformdirs",
    "yt_dlp", "spotdl", "shazamio",
    "spotipy", "ytmusicapi", "mutagen",
]
missing = []
for m in mods:
    try:
        importlib.import_module(m)
    except Exception as exc:
        missing.append((m, exc))
if missing:
    for m, exc in missing:
        print(f"  ✗ {m}: {exc}", file=sys.stderr)
    sys.exit(1)
print("  ✓ all core modules import")
PY

echo "✓ Crate dependencies installed."
echo
echo "Next steps:"
echo "  $VENV/bin/python -m uvicorn backend.main:app --host 127.0.0.1 --port 8765 --reload"
