from __future__ import annotations

import logging
import math
import socket
import sys
import threading
import time
from pathlib import Path
from typing import Optional
from urllib.parse import urlparse

import httpx
import uvicorn
import webview
from PIL import Image, ImageDraw, ImageFilter, ImageFont

from backend.main import app, state


log = logging.getLogger("crate.app")
logging.basicConfig(level=logging.INFO, format="[%(name)s] %(message)s")


HERE = Path(__file__).resolve().parent
ICON_PATH = HERE / "icon.png"
ICON_ICO_PATH = HERE / "icon.ico"
ICON_ICNS_PATH = HERE / "icon.icns"


def find_free_port() -> int:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def _lerp(a: int, b: int, t: float) -> int:
    return int(a + (b - a) * t)


def _rounded_mask(size: int, radius: int) -> Image.Image:
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, size, size), radius=radius, fill=255)
    return mask


def _draw_crate_icon(size: int = 1024) -> Image.Image:
    scale = size / 1024
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))

    shadow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    shadow_d = ImageDraw.Draw(shadow)
    shadow_d.rounded_rectangle(
        (52 * scale, 64 * scale, 972 * scale, 984 * scale),
        radius=int(214 * scale),
        fill=(0, 0, 0, 86),
    )
    img.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(int(22 * scale))))

    base = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    pix = base.load()
    for y in range(size):
        for x in range(size):
            nx = x / max(1, size - 1)
            ny = y / max(1, size - 1)
            blue = max(0.0, 1.0 - math.hypot(nx - 0.24, ny - 0.18) * 1.38)
            cool = max(0.0, 1.0 - math.hypot(nx - 0.72, ny - 0.14) * 1.75)
            depth = min(1.0, ny * 0.78 + nx * 0.24)
            r = _lerp(9, 24, depth) + int(24 * blue)
            g = _lerp(13, 28, depth) + int(64 * blue) + int(18 * cool)
            b = _lerp(21, 34, depth) + int(158 * blue) + int(36 * cool)
            pix[x, y] = (min(r, 255), min(g, 255), min(b, 255), 255)
    base.putalpha(_rounded_mask(size, int(216 * scale)))
    img.alpha_composite(base)

    d = ImageDraw.Draw(img)
    d.rounded_rectangle(
        (18 * scale, 18 * scale, 1006 * scale, 1006 * scale),
        radius=int(228 * scale),
        outline=(255, 255, 255, 58),
        width=max(2, int(4 * scale)),
    )
    d.arc(
        (290 * scale, 278 * scale, 734 * scale, 722 * scale),
        start=35,
        end=330,
        fill=(248, 252, 255, 244),
        width=max(12, int(56 * scale)),
    )
    d.arc(
        (334 * scale, 322 * scale, 690 * scale, 678 * scale),
        start=36,
        end=329,
        fill=(82, 151, 255, 82),
        width=max(4, int(16 * scale)),
    )
    d.ellipse(
        (474 * scale, 464 * scale, 550 * scale, 540 * scale),
        fill=(248, 252, 255, 245),
    )
    d.ellipse(
        (494 * scale, 484 * scale, 530 * scale, 520 * scale),
        fill=(47, 140, 255, 255),
    )
    d.rounded_rectangle(
        (252 * scale, 190 * scale, 772 * scale, 236 * scale),
        radius=int(23 * scale),
        fill=(255, 255, 255, 36),
    )
    return img


def _write_icns(source: Image.Image) -> None:
    import shutil
    import subprocess
    import tempfile

    if shutil.which("iconutil") is None:
        return
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "Crate.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            source.resize((size, size), Image.Resampling.LANCZOS).save(iconset / f"icon_{size}x{size}.png")
            source.resize((size * 2, size * 2), Image.Resampling.LANCZOS).save(iconset / f"icon_{size}x{size}@2x.png")
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(ICON_ICNS_PATH)], check=False)


def ensure_icon() -> Path:
    if ICON_PATH.exists() and ICON_ICO_PATH.exists() and (ICON_ICNS_PATH.exists() or sys.platform != "darwin"):
        return ICON_PATH

    img = _draw_crate_icon(1024)
    img.save(ICON_PATH)
    img.save(
        ICON_ICO_PATH,
        sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    if sys.platform == "darwin" or not ICON_ICNS_PATH.exists():
        _write_icns(img)
    log.info("Generated platform icons at %s", HERE)
    return ICON_PATH


class Api:
    def pick_folder(self) -> Optional[str]:
        try:
            wins = webview.windows
            if not wins:
                return None
            res = wins[0].create_file_dialog(webview.FOLDER_DIALOG, allow_multiple=False)
            if res and len(res) > 0:
                return res[0]
        except Exception as exc:
            log.warning("pick_folder failed: %s", exc)
        return None

    def open_path(self, path: str) -> bool:
        try:
            import subprocess
            if sys.platform == "darwin":
                subprocess.run(["open", path], check=False)
            elif sys.platform.startswith("win"):
                import os
                os.startfile(path)  # type: ignore[attr-defined]
            else:
                subprocess.run(["xdg-open", path], check=False)
            return True
        except Exception as exc:
            log.warning("open_path failed: %s", exc)
            return False

    def reveal_in_folder(self, path: str) -> bool:
        """Open the parent folder in the OS file manager, with the file selected if possible."""
        try:
            import subprocess
            from pathlib import Path as _P
            p = _P(path)
            if not p.exists():
                # Fall back to opening the parent if the file is gone
                p = p.parent
            if sys.platform == "darwin":
                # -R reveals the file in Finder
                subprocess.run(["open", "-R", str(p)], check=False)
            elif sys.platform.startswith("win"):
                subprocess.run(["explorer", "/select,", str(p)], check=False)
            else:
                # Most Linux file managers don't have a portable "reveal" — open the folder
                target = str(p if p.is_dir() else p.parent)
                subprocess.run(["xdg-open", target], check=False)
            return True
        except Exception as exc:
            log.warning("reveal_in_folder failed: %s", exc)
            return False

    def open_url(self, url: str) -> bool:
        """Open a URL in the user's default browser."""
        if not isinstance(url, str) or not url.strip():
            return False
        url = url.strip()
        if any(ord(ch) < 32 or ord(ch) == 127 or ch.isspace() for ch in url):
            log.warning("refused to open suspicious URL: %s", url)
            return False
        parsed = urlparse(url)
        # Only allow http(s) and spotify: URIs.
        if parsed.scheme in {"http", "https"}:
            if not parsed.netloc:
                log.warning("refused to open suspicious URL: %s", url)
                return False
        elif not url.startswith("spotify:"):
            log.warning("refused to open suspicious URL: %s", url)
            return False
        try:
            import webbrowser
            return webbrowser.open(url, new=2, autoraise=True)
        except Exception as exc:
            log.warning("open_url failed: %s", exc)
            return False


def start_backend(port: int) -> uvicorn.Server:
    state.set_port(port)
    cfg = uvicorn.Config(app, host="127.0.0.1", port=port, log_level="info", access_log=False)
    server = uvicorn.Server(cfg)
    threading.Thread(target=server.run, daemon=True, name="uvicorn").start()
    return server


def wait_for_backend(port: int, timeout: float = 15.0) -> bool:
    deadline = time.time() + timeout
    url = f"http://127.0.0.1:{port}/api/health"
    while time.time() < deadline:
        try:
            r = httpx.get(url, timeout=1.0)
            if r.status_code == 200:
                return True
        except Exception:
            pass
        time.sleep(0.2)
    return False


def start_tray(window):
    # pystray's Cocoa backend (`_darwin`) calls `NSApp.run()` from a worker thread,
    # which conflicts with pywebview's main-thread NSApplication on macOS — the result
    # is a hang (dock icon bouncing, no window). Until we move to rumps or a native
    # NSStatusItem implementation, skip the tray on macOS. Linux/Windows are fine.
    if sys.platform == "darwin":
        log.info("Tray disabled on macOS (pystray/pywebview NSApp conflict). Quit with Cmd+Q.")
        return None
    try:
        import pystray
    except Exception as exc:
        log.warning("pystray import failed: %s — running without tray", exc)
        return None
    try:
        icon_img = Image.open(ensure_icon())
    except Exception as exc:
        log.warning("could not open icon: %s", exc)
        return None

    def on_open(icon, item):
        try:
            window.show()
            try:
                window.restore()
            except Exception:
                pass
        except Exception as exc:
            log.warning("window.show failed: %s", exc)

    def on_quit(icon, item):
        try:
            icon.stop()
        except Exception:
            pass
        try:
            window.destroy()
        except Exception:
            pass

    menu = pystray.Menu(
        pystray.MenuItem("Open Crate", on_open, default=True),
        pystray.MenuItem("Quit", on_quit),
    )
    icon = pystray.Icon("crate", icon_img, "Crate", menu)
    threading.Thread(target=icon.run, daemon=True, name="tray").start()
    return icon


def main() -> None:
    ensure_icon()
    port = find_free_port()
    print(f"[Crate] Starting backend on port {port}…")
    start_backend(port)
    if not wait_for_backend(port):
        print("[Crate] Backend did not become healthy in time — exiting.", file=sys.stderr)
        sys.exit(1)
    print("[Crate] Backend ready.")

    api = Api()
    url = f"http://127.0.0.1:{port}/"
    window = webview.create_window(
        "Crate",
        url=url,
        js_api=api,
        width=1400,
        height=900,
        min_size=(900, 600),
        background_color="#0a0a0b",
        text_select=True,
    )

    tray_icon = start_tray(window)

    print("[Crate] Opening window…")
    try:
        webview.start()
    finally:
        if tray_icon is not None:
            try:
                tray_icon.stop()
            except Exception:
                pass


if __name__ == "__main__":
    main()
