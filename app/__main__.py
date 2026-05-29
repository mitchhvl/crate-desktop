from __future__ import annotations

import logging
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
from PIL import Image, ImageDraw, ImageFont

from backend.main import app, state


log = logging.getLogger("crate.app")
logging.basicConfig(level=logging.INFO, format="[%(name)s] %(message)s")


HERE = Path(__file__).resolve().parent
ICON_PATH = HERE / "icon.png"


def find_free_port() -> int:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def ensure_icon() -> Path:
    if ICON_PATH.exists():
        return ICON_PATH
    size = 512
    img = Image.new("RGBA", (size, size), (10, 10, 11, 255))
    d = ImageDraw.Draw(img)
    cx = cy = size // 2
    for r in range(220, 0, -2):
        t = r / 220
        col = (
            int(255 - (255 - 255) * t),
            int(107 + (77 - 107) * (1 - t)),
            int(53 + (109 - 53) * (1 - t)),
            255,
        )
        d.ellipse([(cx - r, cy - r), (cx + r, cy + r)], fill=col)
    try:
        font = ImageFont.truetype("/System/Library/Fonts/Helvetica.ttc", 320)
    except Exception:
        try:
            font = ImageFont.truetype("/System/Library/Fonts/Supplemental/Arial Bold.ttf", 320)
        except Exception:
            font = ImageFont.load_default()
    bbox = d.textbbox((0, 0), "C", font=font)
    tw = bbox[2] - bbox[0]
    th = bbox[3] - bbox[1]
    d.text((cx - tw // 2 - bbox[0], cy - th // 2 - bbox[1] - 10), "C", font=font, fill=(20, 16, 14, 255))
    img.save(ICON_PATH)
    log.info("Generated icon at %s", ICON_PATH)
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
