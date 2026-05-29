# Crate

Native cross-platform DJ music downloader. Downloads from YouTube, YouTube Music, Spotify, SoundCloud and Bandcamp, with Shazam-based DJ-set tracklist scanning.

## Status

- [x] Phase 1 — backend scaffold (FastAPI, queue, cookies, Shazam scan, models)
- [x] Phase 2 — frontend (single-file HTML + Alpine + Tailwind)
- [x] Phase 3 — native shell (pywebview + pystray, dynamic port)
- [x] Phase 4 — packaging (PyInstaller spec for .app / .exe / Linux bundle)

## Quickstart

```bash
./install.sh                                  # one-shot venv + deps
.venv/bin/python -m app                       # native app (window + tray)
# OR for headless dev with auto-reload:
.venv/bin/python -m uvicorn backend.main:app --host 127.0.0.1 --port 8765 --reload
```

## Phase 3 — running as native app

```bash
.venv/bin/python -m app
```

Expected output:
```
[crate.app] Generated icon at .../app/icon.png   # only on first launch
[Crate] Starting backend on port 54321…
[Crate] Backend ready.
[Crate] Opening window…
```

A native window opens (WKWebView on macOS) loading the Crate UI from `http://127.0.0.1:<port>/`. A tray icon appears in the macOS menu bar with **Open Crate** and **Quit** items. Closing the window does *not* kill the backend; only **Quit** from the tray (or Cmd-Q in the dock) does.

The Settings panel's *Browse…* button now opens a native macOS folder picker (via `window.pywebview.api.pick_folder`).

## Releases

Tagged versions are built by GitHub Actions and published as GitHub Release assets:

- `Crate-macOS-arm64.zip`
- `Crate-windows-x64.zip`
- `Crate-linux-x64.tar.gz`

Create a release by pushing a version tag:

```bash
git tag v0.1.2
git push origin v0.1.2
```

The release workflow bundles `ffmpeg` and `ffprobe` when they are available on the build runner.

## Phase 4 — packaging

```bash
./build/build.sh           # macOS / Linux
build\build_windows.bat    # Windows
```

Outputs:
- macOS → `dist/Crate.app` (double-clickable, identifier `nl.crate.app`)
- Linux → `dist/Crate/Crate` (run directly; bundle into AppImage with a separate tool if desired)
- Windows → `dist/Crate/Crate.exe`

`build.sh` regenerates the platform icon assets if missing, then runs `pyinstaller build/crate.spec`. The spec uses `collect_all` for `yt_dlp`, `spotdl`, `shazamio`, `ytmusicapi`, `spotipy`, `mutagen`, `pydub`, etc., so all extractor modules and metadata files travel with the bundle.

If `ffmpeg` and `ffprobe` are available on `PATH` during packaging, they are bundled into the app and made available at runtime through `build/runtime_hook.py`.

> **Linux note**: pywebview needs `python3-gi` and `gir1.2-webkit2-4.1` from the system package manager:
> `sudo apt-get install python3-gi gir1.2-webkit2-4.1`

## Phase 1 — testing the backend

### Setup
```bash
cd /Users/mitt/git_projects/crate-desktop
./install.sh
```

The script creates `.venv/`, installs `backend/requirements.txt`, and then installs `spotdl` with `--no-deps`. The two-step install is necessary because spotdl pins very old versions of FastAPI, uvicorn, and websockets in its `pyproject.toml` — but only for its optional web-UI / play-mode features that we don't use. Running `--no-deps` lets us keep modern FastAPI, modern uvicorn, etc. without giving up spotdl's actual download pipeline.

A few transitive notes that are baked into `backend/requirements.txt`:
- **`audioop-lts`** — Python 3.13 dropped `audioop` from the stdlib; `pydub` (a transitive dep of `shazamio`) needs it. Auto-installed only on 3.13+.
- **`jinja2`** — pulled in explicitly because spotdl's import chain touches `fastapi.templating.Jinja2Templates`.
- **`bandcamp-api`** — spotdl's `pyproject.toml` claims `>=1.0.1`, but only `0.2.x` exists on PyPI. We pin to what actually exists.

After `./install.sh` completes you'll see `✓ all core modules import` and the next-step command.

### Run

Run from the **project root** (not from inside `backend/`), so the `backend` package imports correctly:
```bash
.venv/bin/python -m uvicorn backend.main:app --host 127.0.0.1 --port 8765 --reload
```

Expected output:
```
INFO:     Started server process [12345]
INFO:     Waiting for application startup.
INFO [crate] Crate backend 0.1.2 ready (data dir: /Users/mitt/Library/Application Support/Crate)
INFO:     Application startup complete.
INFO:     Uvicorn running on http://127.0.0.1:8765
```

### Smoke tests

In another terminal:
```bash
curl http://127.0.0.1:8765/api/health
# → {"ok":true,"version":"0.1.2"}

curl http://127.0.0.1:8765/api/settings
# → {"download_dir":"/Users/mitt/Downloads/Crate","yt_concurrent":3,...}

curl "http://127.0.0.1:8765/api/platform-detect?url=https://open.spotify.com/track/abc"
# → {"platform":"spotify"}

curl http://127.0.0.1:8765/api/jobs
# → []

curl http://127.0.0.1:8765/api/cookies
# → []
```

### Storage paths (macOS)

| Data | Path |
|------|------|
| Settings | `~/Library/Application Support/Crate/settings.json` |
| Cookies index | `~/Library/Application Support/Crate/cookies_index.json` |
| Cookie files | `~/Library/Application Support/Crate/cookies/<id>.txt` |
| Scan workspace | `~/Library/Application Support/Crate/scans/` (auto-cleaned) |
| Downloads | `~/Downloads/Crate/` (default) |

### Endpoints

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/health` | Liveness probe |
| GET | `/api/config` | Frontend bootstrap (port, ws_url) |
| GET | `/api/platform-detect?url=…` | Detect platform from URL |
| GET / PUT | `/api/settings` | Read / write settings |
| GET / POST | `/api/cookies` | List / add cookie |
| PUT / DELETE | `/api/cookies/{id}` | Rename / delete cookie |
| GET | `/api/cookies/active` | Per-platform active cookie flags |
| GET / POST | `/api/jobs` | List / create download job |
| DELETE | `/api/jobs/{id}` | Cancel job |
| POST | `/api/jobs/clear-finished` | Drop completed/failed/cancelled |
| GET / POST | `/api/scan` | List / start Shazam scan |
| GET / DELETE | `/api/scan/{id}` | Read / cancel scan |
| POST | `/api/scan/{id}/queue` | Send selected tracks to queue |
| WS | `/ws` | Live updates |

## Project layout
```
crate-desktop/
├── install.sh             # One-shot venv + dep install
├── backend/
│   ├── __init__.py
│   ├── models.py          # Pydantic models
│   ├── cookies.py         # Cookie store (Netscape parsing, expiry tracking)
│   ├── downloaders.py     # yt-dlp + spotdl + platform detection
│   ├── queue_mgr.py       # Per-platform semaphore queue
│   ├── shazam_scan.py     # Audio download → ffmpeg chunks → shazamio
│   ├── main.py            # FastAPI app + WebSocket
│   └── requirements.txt
├── frontend/              # (Phase 2)
├── app/                   # (Phase 3 — pywebview entrypoint + tray)
└── build/                 # (Phase 4 — PyInstaller spec)
```
