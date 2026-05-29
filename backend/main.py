from __future__ import annotations

import asyncio
import logging
import os
import secrets
from collections import deque
from contextlib import asynccontextmanager
from datetime import datetime
from pathlib import Path
from typing import Any, Callable, Deque, Dict, List, Optional
from urllib.parse import urlparse

from fastapi import FastAPI, HTTPException, Request, WebSocket, WebSocketDisconnect, status
from fastapi.responses import FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from platformdirs import user_data_dir, user_downloads_dir
from pydantic import BaseModel, ValidationError

from .cookies import CookieStore
from .downloaders import detect_platform
from .models import (
    AudioFormat,
    CookieAddRequest,
    DownloadRequest,
    Platform,
    ScanQueueRequest,
    ScanRequest,
    SearchResult,
    Settings,
)
from .queue_mgr import QueueManager
from .secure_io import ensure_private_dir, write_private_text
from .shazam_scan import ShazamScanManager


VERSION = "0.1.2"

log = logging.getLogger("crate")
logging.basicConfig(level=logging.INFO, format="%(levelname)s [%(name)s] %(message)s")


class LogRingBuffer(logging.Handler):
    """In-memory rolling log buffer that also broadcasts new lines over WebSocket."""

    def __init__(self, capacity: int = 500) -> None:
        super().__init__()
        self.buffer: Deque[Dict[str, Any]] = deque(maxlen=capacity)
        self._broadcaster: Optional[Callable[[Dict[str, Any]], Any]] = None
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self.setFormatter(logging.Formatter("%(asctime)s %(levelname)s [%(name)s] %(message)s", datefmt="%H:%M:%S"))

    def attach(self, broadcaster: Callable[[Dict[str, Any]], Any], loop: asyncio.AbstractEventLoop) -> None:
        self._broadcaster = broadcaster
        self._loop = loop

    def emit(self, record: logging.LogRecord) -> None:
        try:
            entry = {
                "ts": datetime.utcnow().isoformat() + "Z",
                "level": record.levelname,
                "name": record.name,
                "message": self.format(record),
            }
            self.buffer.append(entry)
            if self._broadcaster and self._loop and self._loop.is_running():
                try:
                    asyncio.run_coroutine_threadsafe(
                        self._broadcaster({"type": "log", "entry": entry}),
                        self._loop,
                    )
                except Exception:
                    pass
        except Exception:
            pass

    def tail(self, n: int = 200) -> List[Dict[str, Any]]:
        return list(self.buffer)[-n:]


LOG_RING = LogRingBuffer()
logging.getLogger().addHandler(LOG_RING)


APP_DATA = Path(user_data_dir("Crate", "Crate"))
ensure_private_dir(APP_DATA)
SETTINGS_PATH = APP_DATA / "settings.json"
DEFAULT_DOWNLOAD_DIR = Path(user_downloads_dir()) / "Crate"


def load_settings() -> Settings:
    if SETTINGS_PATH.exists():
        try:
            return Settings.model_validate_json(SETTINGS_PATH.read_text())
        except (ValidationError, ValueError) as exc:
            log.warning("settings.json invalid (%s) — falling back to defaults", exc)
    DEFAULT_DOWNLOAD_DIR.mkdir(parents=True, exist_ok=True)
    return Settings(download_dir=str(DEFAULT_DOWNLOAD_DIR))


def save_settings(s: Settings) -> None:
    write_private_text(SETTINGS_PATH, s.model_dump_json(indent=2))


class ConnectionManager:
    def __init__(self) -> None:
        self.active: List[WebSocket] = []
        self._lock = asyncio.Lock()

    async def connect(self, ws: WebSocket) -> None:
        await ws.accept()
        async with self._lock:
            self.active.append(ws)

    async def disconnect(self, ws: WebSocket) -> None:
        async with self._lock:
            if ws in self.active:
                self.active.remove(ws)

    async def broadcast(self, msg: Dict[str, Any]) -> None:
        async with self._lock:
            sockets = list(self.active)
        dead: List[WebSocket] = []
        for ws in sockets:
            try:
                await ws.send_json(msg)
            except Exception:
                dead.append(ws)
        if dead:
            async with self._lock:
                for ws in dead:
                    if ws in self.active:
                        self.active.remove(ws)


class State:
    def __init__(self) -> None:
        self.settings = load_settings()
        self.cookies = CookieStore(APP_DATA)
        self.ws = ConnectionManager()

        async def _broadcast(msg: Dict[str, Any]) -> None:
            await self.ws.broadcast(msg)

        self.queue = QueueManager(lambda: self.settings, self.cookies, _broadcast)
        self.scans = ShazamScanManager(APP_DATA, self.cookies, _broadcast)
        self._port: Optional[int] = None
        self._cookie_task: Optional[asyncio.Task] = None

    def set_port(self, port: int) -> None:
        self._port = port

    @property
    def port(self) -> Optional[int]:
        return self._port


state = State()


@asynccontextmanager
async def lifespan(app: FastAPI):
    loop = asyncio.get_running_loop()
    state.queue.attach_loop(loop)
    state.cookies.revalidate()
    LOG_RING.attach(state.ws.broadcast, loop)

    async def cookie_loop():
        while True:
            try:
                await asyncio.sleep(6 * 3600)
                state.cookies.revalidate()
                await state.ws.broadcast({"type": "cookies_revalidated"})
            except asyncio.CancelledError:
                return
            except Exception as exc:
                log.warning("cookie loop error: %s", exc)

    state._cookie_task = asyncio.create_task(cookie_loop())
    log.info("Crate backend %s ready (data dir: %s)", VERSION, APP_DATA)
    try:
        yield
    finally:
        if state._cookie_task:
            state._cookie_task.cancel()


app = FastAPI(title="Crate", version=VERSION, lifespan=lifespan)

SECURITY_HEADERS = {
    "Content-Security-Policy": (
        "default-src 'self'; "
        "script-src 'self' 'unsafe-inline' 'unsafe-eval'; "
        "style-src 'self' 'unsafe-inline'; "
        "img-src 'self' https: data: blob:; "
        "connect-src 'self' http://127.0.0.1:* http://localhost:* ws://127.0.0.1:* ws://localhost:*; "
        "font-src 'self' data:; "
        "object-src 'none'; "
        "base-uri 'none'; "
        "frame-ancestors 'none'; "
        "form-action 'none'"
    ),
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "Permissions-Policy": "camera=(), microphone=(), geolocation=()",
}


def _with_security_headers(response):
    for header, value in SECURITY_HEADERS.items():
        response.headers.setdefault(header, value)
    return response


def _is_loopback_host(value: Optional[str]) -> bool:
    if not value:
        return False
    try:
        host = urlparse(f"//{value.rsplit('@', 1)[-1]}").hostname or ""
    except Exception:
        host = ""
    host = host.lower()
    return host in {"127.0.0.1", "localhost", "::1"}


def _is_loopback_origin(value: Optional[str]) -> bool:
    if not value:
        return True
    try:
        parsed = urlparse(value)
    except Exception:
        return False
    return parsed.scheme in {"http", "https"} and _is_loopback_host(parsed.netloc)


@app.middleware("http")
async def local_origin_mw(request: Request, call_next: Callable):
    if not _is_loopback_host(request.headers.get("host")):
        return _with_security_headers(JSONResponse({"detail": "invalid host"}, status_code=403))
    origin = request.headers.get("origin")
    if not _is_loopback_origin(origin):
        return _with_security_headers(JSONResponse({"detail": "invalid origin"}, status_code=403))
    if request.method == "OPTIONS":
        response = JSONResponse({"ok": True})
        response.headers["Access-Control-Allow-Methods"] = "GET,POST,PUT,DELETE,OPTIONS"
        response.headers["Access-Control-Allow-Headers"] = "Content-Type,Authorization"
    else:
        response = await call_next(request)
    if origin:
        response.headers["Access-Control-Allow-Origin"] = origin
        response.headers["Vary"] = "Origin"
    return _with_security_headers(response)


@app.middleware("http")
async def basic_auth_mw(request: Request, call_next: Callable):
    if request.url.path == "/api/health":
        return await call_next(request)
    user = os.environ.get("CRATE_USER")
    password = os.environ.get("CRATE_PASSWORD")
    if user and password:
        header = request.headers.get("Authorization", "")
        if not header.startswith("Basic "):
            return _with_security_headers(
                JSONResponse({"detail": "auth required"}, status_code=401, headers={"WWW-Authenticate": "Basic"})
            )
        import base64
        try:
            decoded = base64.b64decode(header.split(" ", 1)[1].strip()).decode("utf-8")
            sent_user, sent_pwd = decoded.split(":", 1)
        except Exception:
            return _with_security_headers(JSONResponse({"detail": "auth invalid"}, status_code=401))
        if not (secrets.compare_digest(sent_user, user) and secrets.compare_digest(sent_pwd, password)):
            return _with_security_headers(JSONResponse({"detail": "auth failed"}, status_code=401))
    return _with_security_headers(await call_next(request))


@app.get("/api/health")
async def health() -> Dict[str, Any]:
    return {"ok": True, "version": VERSION}


@app.get("/api/config")
async def config() -> Dict[str, Any]:
    port = state.port
    return {
        "port": port,
        "ws_url": f"ws://127.0.0.1:{port}/ws" if port else None,
        "version": VERSION,
        "platform_detect_url": "/api/platform-detect",
    }


@app.get("/api/platform-detect")
async def platform_detect(url: str) -> Dict[str, str]:
    return {"platform": detect_platform(url).value}


@app.get("/api/settings")
async def get_settings() -> Settings:
    return state.settings


@app.put("/api/settings")
async def update_settings(payload: Settings) -> Settings:
    state.settings = payload
    save_settings(payload)
    state.queue.reconfigure(payload)
    return state.settings


@app.get("/api/cookies")
async def list_cookies():
    state.cookies.revalidate()
    return [e.model_dump(mode="json") for e in state.cookies.list()]


@app.post("/api/cookies")
async def add_cookie(payload: CookieAddRequest):
    try:
        entry = state.cookies.add(payload.label, payload.content)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc))
    return entry.model_dump(mode="json")


@app.put("/api/cookies/{cid}")
async def rename_cookie(cid: str, body: Dict[str, str]):
    label = body.get("label", "")
    entry = state.cookies.update_label(cid, label)
    if not entry:
        raise HTTPException(status_code=404, detail="cookie not found")
    return entry.model_dump(mode="json")


@app.delete("/api/cookies/{cid}")
async def delete_cookie(cid: str):
    if not state.cookies.remove(cid):
        raise HTTPException(status_code=404, detail="cookie not found")
    return {"ok": True}


@app.get("/api/cookies/active")
async def cookies_active():
    return {
        "youtube": state.cookies.has_active(Platform.YOUTUBE) or state.cookies.has_active(Platform.YOUTUBE_MUSIC),
        "spotify": state.cookies.has_active(Platform.SPOTIFY),
        "soundcloud": state.cookies.has_active(Platform.SOUNDCLOUD),
    }


@app.get("/api/jobs")
async def list_jobs():
    return [j.public() for j in state.queue.list()]


@app.post("/api/jobs", status_code=status.HTTP_201_CREATED)
async def create_job(payload: DownloadRequest):
    if not payload.url.strip():
        raise HTTPException(status_code=400, detail="url is empty")
    job = await state.queue.enqueue(payload.url.strip(), payload.fmt, payload.bitrate, payload.subfolder)
    return job.public()


@app.delete("/api/jobs/{job_id}")
async def cancel_job(job_id: str):
    if not state.queue.cancel(job_id):
        raise HTTPException(status_code=404, detail="job not found")
    return {"ok": True}


@app.post("/api/jobs/clear-finished")
async def clear_finished():
    return {"removed": state.queue.clear_finished()}


@app.post("/api/jobs/{job_id}/retry")
async def retry_job(job_id: str):
    job = await state.queue.retry(job_id)
    if not job:
        raise HTTPException(status_code=404, detail="job not found or not retryable")
    return job.public()


@app.get("/api/search")
async def search(q: str, limit: int = 12) -> Dict[str, Any]:
    """yt-dlp powered search across YouTube. Returns lightweight result cards with thumbnails."""
    q = q.strip()
    if not q:
        return {"results": []}
    limit = max(1, min(int(limit), 25))

    def _do() -> List[Dict[str, Any]]:
        from yt_dlp import YoutubeDL
        opts = {
            "quiet": True,
            "no_warnings": True,
            "skip_download": True,
            "extract_flat": "in_playlist",
            "default_search": "ytsearch",
        }
        with YoutubeDL(opts) as ydl:
            info = ydl.extract_info(f"ytsearch{limit}:{q}", download=False)
        entries = (info or {}).get("entries") or []
        out: List[Dict[str, Any]] = []
        for e in entries:
            if not e:
                continue
            thumbs = e.get("thumbnails") or []
            thumb = None
            if thumbs:
                # pick a mid-resolution thumb
                thumb = thumbs[len(thumbs) // 2].get("url") or thumbs[-1].get("url")
            if not thumb:
                vid = e.get("id")
                if vid:
                    thumb = f"https://i.ytimg.com/vi/{vid}/hqdefault.jpg"
            url = e.get("url") or e.get("webpage_url") or ""
            if url and not url.startswith("http"):
                # ytsearch sometimes returns just the video id
                url = f"https://www.youtube.com/watch?v={url}"
            out.append({
                "title": e.get("title") or "(untitled)",
                "uploader": e.get("uploader") or e.get("channel"),
                "duration": e.get("duration"),
                "url": url,
                "thumbnail": thumb,
                "view_count": e.get("view_count"),
                "platform": Platform.YOUTUBE.value,
            })
        return out

    try:
        results = await asyncio.to_thread(_do)
    except Exception as exc:
        log.warning("search failed: %s", exc)
        raise HTTPException(status_code=502, detail=f"search failed: {exc}")
    return {"results": results}


@app.get("/api/logs")
async def get_logs(n: int = 200):
    return {"entries": LOG_RING.tail(n)}


@app.get("/api/scan")
async def list_scans():
    return [j.model_dump(mode="json") for j in state.scans.list()]


@app.post("/api/scan", status_code=status.HTTP_201_CREATED)
async def create_scan(payload: ScanRequest):
    if not payload.url.strip():
        raise HTTPException(status_code=400, detail="url is empty")
    job = await state.scans.start(payload.url.strip(), payload.chunk_seconds)
    return job.model_dump(mode="json")


@app.get("/api/scan/{scan_id}")
async def get_scan(scan_id: str):
    job = state.scans.get(scan_id)
    if not job:
        raise HTTPException(status_code=404, detail="scan not found")
    return job.model_dump(mode="json")


@app.delete("/api/scan/{scan_id}")
async def cancel_scan(scan_id: str):
    if not state.scans.cancel(scan_id):
        raise HTTPException(status_code=404, detail="scan not found")
    return {"ok": True}


@app.post("/api/scan/{scan_id}/queue")
async def queue_scan_tracks(scan_id: str, payload: ScanQueueRequest):
    if scan_id != payload.scan_id:
        raise HTTPException(status_code=400, detail="scan id mismatch")
    job = state.scans.get(scan_id)
    if not job:
        raise HTTPException(status_code=404, detail="scan not found")

    selected = []
    by_index = {t.index: t for t in job.tracks}
    for idx in payload.track_indices:
        t = by_index.get(idx)
        if t:
            selected.append(t)
    if not selected:
        raise HTTPException(status_code=400, detail="no valid tracks selected")

    subfolder = payload.subfolder or job.set_title or "DJ Set"
    queued = []
    for t in selected:
        query = f"{t.artist} {t.title}".strip()
        url = f"ytsearch1:{query}"
        new_job = await state.queue.enqueue(url, payload.fmt, payload.bitrate, subfolder)
        new_job.title = t.title
        new_job.artist = t.artist
        new_job.platform = Platform.YOUTUBE
        queued.append(new_job.public())

    return {"queued": queued}


@app.websocket("/ws")
async def ws_endpoint(ws: WebSocket):
    if not _is_loopback_host(ws.headers.get("host")) or not _is_loopback_origin(ws.headers.get("origin")):
        await ws.close(code=status.WS_1008_POLICY_VIOLATION)
        return
    await state.ws.connect(ws)
    try:
        await ws.send_json({"type": "hello", "version": VERSION})
        while True:
            msg = await ws.receive_text()
            if msg == "ping":
                await ws.send_text("pong")
    except WebSocketDisconnect:
        pass
    except Exception as exc:
        log.warning("ws error: %s", exc)
    finally:
        await state.ws.disconnect(ws)


FRONTEND_DIR = Path(__file__).resolve().parent.parent / "frontend"


@app.get("/")
async def root():
    index = FRONTEND_DIR / "index.html"
    if index.exists():
        return FileResponse(str(index))
    return {"ok": True, "frontend": "not built yet"}


if FRONTEND_DIR.exists():
    app.mount("/static", StaticFiles(directory=str(FRONTEND_DIR)), name="static")
