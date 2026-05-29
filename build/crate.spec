# PyInstaller spec for Crate. Run via build/build.sh (Mac/Linux) or build/build_windows.bat.
import shutil
import sys
from pathlib import Path
from PyInstaller.utils.hooks import collect_all, collect_submodules

ROOT = Path(SPECPATH).resolve().parent
VERSION = "0.1.2"

datas = []
binaries = []
hiddenimports = []

# Bundle every package whose data files / extractors / submodules PyInstaller
# regularly misses. collect_all is forgiving: missing packages just skip cleanly.
for pkg in [
    "yt_dlp", "spotdl", "shazamio", "shazamio_core", "ytmusicapi",
    "spotipy", "mutagen", "pykakasi", "syncedlyrics",
    "bandcamp_api", "soundcloud", "soundcloud_v2",
    "pydub", "audioop_lts", "datastar_py", "rapidfuzz",
    "pytube", "rich", "fastapi", "uvicorn", "starlette",
    "platformdirs", "httpx", "websockets",
]:
    try:
        d, b, h = collect_all(pkg)
        datas += d
        binaries += b
        hiddenimports += h
    except Exception as exc:
        print(f"[spec] skipping {pkg}: {exc}")

# Bundle ffmpeg/ffprobe when available on the build machine. Downloads, format
# conversion, cover embedding, and Shazam scanning all depend on these binaries.
for exe_name in ["ffmpeg", "ffprobe"]:
    exe_path = shutil.which(exe_name)
    if exe_path:
        binaries.append((exe_path, "."))
    else:
        print(f"[spec] warning: {exe_name} not found on PATH; release will require system {exe_name}")

# Static assets the app loads at runtime.
datas += [
    (str(ROOT / "frontend"), "frontend"),
    (str(ROOT / "app" / "icon.png"), "app"),
]

# Pick the best icon format per platform
if sys.platform == "darwin":
    _icon = str(ROOT / "app" / "icon.icns")
elif sys.platform.startswith("win"):
    _icon = str(ROOT / "app" / "icon.ico") if (ROOT / "app" / "icon.ico").exists() else str(ROOT / "app" / "icon.png")
else:
    _icon = str(ROOT / "app" / "icon.png")

# Uvicorn protocol modules are loaded by string and easy to miss.
hiddenimports += [
    "uvicorn.logging",
    "uvicorn.loops", "uvicorn.loops.auto", "uvicorn.loops.asyncio", "uvicorn.loops.uvloop",
    "uvicorn.protocols",
    "uvicorn.protocols.http", "uvicorn.protocols.http.auto",
    "uvicorn.protocols.http.h11_impl", "uvicorn.protocols.http.httptools_impl",
    "uvicorn.protocols.websockets", "uvicorn.protocols.websockets.auto",
    "uvicorn.protocols.websockets.websockets_impl", "uvicorn.protocols.websockets.wsproto_impl",
    "uvicorn.lifespan", "uvicorn.lifespan.on", "uvicorn.lifespan.off",
    "backend", "backend.main", "backend.models", "backend.cookies",
    "backend.downloaders", "backend.queue_mgr", "backend.secure_io", "backend.shazam_scan",
]

a = Analysis(
    [str(ROOT / "app" / "__main__.py")],
    pathex=[str(ROOT)],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    runtime_hooks=[str(ROOT / "build" / "runtime_hook.py")],
    excludes=[],
    noarchive=False,
)

pyz = PYZ(a.pure, a.zipped_data)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name="Crate",
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    console=False,
    disable_windowed_traceback=False,
    icon=_icon,
)

coll = COLLECT(
    exe,
    a.binaries,
    a.zipfiles,
    a.datas,
    strip=False,
    upx=False,
    upx_exclude=[],
    name="Crate",
)

if sys.platform == "darwin":
    app = BUNDLE(
        coll,
        name="Crate.app",
        icon=_icon,
        bundle_identifier="nl.crate.app",
        info_plist={
            "CFBundleName": "Crate",
            "CFBundleDisplayName": "Crate",
            "CFBundleShortVersionString": VERSION,
            "CFBundleVersion": VERSION,
            "NSHighResolutionCapable": True,
            "LSUIElement": False,
        },
    )
