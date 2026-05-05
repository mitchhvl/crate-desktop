from __future__ import annotations

import asyncio
import json
import logging
import re
import shutil
import subprocess
import tempfile
from datetime import datetime
from pathlib import Path
from typing import Any, Awaitable, Callable, Dict, List, Optional

from .cookies import CookieStore
from .models import Platform, ScanJob, ScanStatus, TrackEntry


log = logging.getLogger("crate.shazam")


Broadcaster = Callable[[Dict[str, Any]], Awaitable[None]]


def _norm(s: Optional[str]) -> str:
    if not s:
        return ""
    return re.sub(r"\s+", " ", s).strip().lower()


class ShazamScanManager:
    def __init__(self, app_data: Path, cookies: CookieStore, broadcast: Broadcaster) -> None:
        self.app_data = app_data
        self.cookies = cookies
        self.broadcast = broadcast
        self.jobs: Dict[str, ScanJob] = {}
        self._cancels: Dict[str, asyncio.Event] = {}
        self._tasks: Dict[str, asyncio.Task] = {}
        self.work_root = app_data / "scans"
        self.work_root.mkdir(parents=True, exist_ok=True)

    def list(self) -> List[ScanJob]:
        return sorted(self.jobs.values(), key=lambda j: j.created_at, reverse=True)

    def get(self, scan_id: str) -> Optional[ScanJob]:
        return self.jobs.get(scan_id)

    def cancel(self, scan_id: str) -> bool:
        ev = self._cancels.get(scan_id)
        if not ev:
            return False
        ev.set()
        return True

    async def start(self, url: str, chunk_seconds: int) -> ScanJob:
        chunk_seconds = max(15, min(180, int(chunk_seconds)))
        job = ScanJob(url=url, chunk_seconds=chunk_seconds)
        self.jobs[job.id] = job
        self._cancels[job.id] = asyncio.Event()
        await self._emit(job)
        task = asyncio.create_task(self._run(job.id))
        self._tasks[job.id] = task
        return job

    async def _emit(self, job: ScanJob) -> None:
        try:
            await self.broadcast({"type": "scan_update", "scan": job.model_dump(mode="json")})
        except Exception as exc:
            log.warning("broadcast failed: %s", exc)

    async def _run(self, scan_id: str) -> None:
        job = self.jobs[scan_id]
        cancel = self._cancels[scan_id]
        work_dir = Path(tempfile.mkdtemp(prefix=f"crate-scan-{scan_id[:8]}-", dir=str(self.work_root)))
        audio_path: Optional[Path] = None

        try:
            job.status = ScanStatus.DOWNLOADING
            await self._emit(job)
            audio_path, set_title = await self._download_audio(job, work_dir, cancel)
            if cancel.is_set():
                job.status = ScanStatus.CANCELLED
                await self._emit(job)
                return
            job.set_title = set_title
            await self._emit(job)

            job.status = ScanStatus.PROBING
            await self._emit(job)
            duration = await self._probe_duration(audio_path)
            job.duration = duration
            chunks_total = max(1, int(duration // job.chunk_seconds) + (1 if duration % job.chunk_seconds else 0))
            job.chunks_total = chunks_total
            await self._emit(job)

            job.status = ScanStatus.SCANNING
            await self._emit(job)
            await self._scan_chunks(job, audio_path, work_dir, cancel)

            if cancel.is_set():
                job.status = ScanStatus.CANCELLED
            else:
                job.status = ScanStatus.COMPLETED
                job.progress = 100.0
        except Exception as exc:
            log.exception("scan %s failed", scan_id)
            job.status = ScanStatus.FAILED
            job.error = str(exc)
        finally:
            job.finished_at = datetime.utcnow()
            await self._emit(job)
            shutil.rmtree(work_dir, ignore_errors=True)

    async def _download_audio(self, job: ScanJob, work_dir: Path, cancel: asyncio.Event) -> tuple[Path, Optional[str]]:
        from yt_dlp import YoutubeDL

        out_tmpl = str(work_dir / "audio.%(ext)s")
        cookie = self.cookies.file_for(Platform.YOUTUBE_MUSIC) or self.cookies.file_for(Platform.YOUTUBE) \
            or self.cookies.file_for(Platform.SOUNDCLOUD)

        opts: Dict = {
            "format": "bestaudio/best",
            "outtmpl": out_tmpl,
            "quiet": True,
            "no_warnings": True,
            "noplaylist": True,
            "logger": _SilentLogger(),
        }
        if cookie:
            opts["cookiefile"] = str(cookie)

        info_holder: Dict[str, Any] = {}

        def run() -> None:
            with YoutubeDL(opts) as ydl:
                info = ydl.extract_info(job.url, download=True)
                info_holder["info"] = info

        await asyncio.to_thread(run)
        info = info_holder.get("info") or {}
        files = list(work_dir.glob("audio.*"))
        if not files:
            raise RuntimeError("yt-dlp produced no audio file")
        title = info.get("title") if isinstance(info, dict) else None
        return files[0], title

    async def _probe_duration(self, audio: Path) -> float:
        proc = await asyncio.create_subprocess_exec(
            "ffprobe",
            "-v", "error",
            "-show_entries", "format=duration",
            "-of", "json",
            str(audio),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        stdout, stderr = await proc.communicate()
        if proc.returncode != 0:
            raise RuntimeError(f"ffprobe failed: {stderr.decode().strip()}")
        data = json.loads(stdout.decode() or "{}")
        try:
            return float(data["format"]["duration"])
        except Exception:
            raise RuntimeError("ffprobe returned no duration")

    async def _make_chunk(self, audio: Path, start: float, length: float, out_path: Path) -> bool:
        proc = await asyncio.create_subprocess_exec(
            "ffmpeg",
            "-hide_banner",
            "-loglevel", "error",
            "-y",
            "-ss", f"{start:.2f}",
            "-t", f"{length:.2f}",
            "-i", str(audio),
            "-ac", "1",
            "-ar", "16000",
            "-c:a", "aac",
            "-b:a", "64k",
            str(out_path),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        await proc.communicate()
        return proc.returncode == 0 and out_path.exists() and out_path.stat().st_size > 0

    async def _scan_chunks(self, job: ScanJob, audio: Path, work_dir: Path, cancel: asyncio.Event) -> None:
        from shazamio import Shazam

        shazam = Shazam()
        chunk_seconds = job.chunk_seconds
        total = job.chunks_total
        last_track_key: Optional[str] = None

        for idx in range(total):
            if cancel.is_set():
                return
            start = idx * chunk_seconds
            length = min(chunk_seconds, max(1.0, job.duration - start))
            chunk_path = work_dir / f"chunk_{idx:04d}.m4a"
            ok = await self._make_chunk(audio, start, length, chunk_path)
            if not ok:
                job.chunks_done = idx + 1
                job.progress = (job.chunks_done / total) * 100.0
                await self._emit(job)
                continue

            recognized = None
            try:
                result = await shazam.recognize(str(chunk_path))
                track = (result or {}).get("track") or {}
                title = track.get("title")
                artist = track.get("subtitle") or ""
                if title:
                    recognized = (artist, title)
            except Exception as exc:
                log.warning("shazam recognize failed for chunk %s: %s", idx, exc)
            finally:
                try:
                    chunk_path.unlink(missing_ok=True)
                except Exception:
                    pass

            if recognized:
                artist, title = recognized
                key = f"{_norm(artist)}|{_norm(title)}"
                if key == last_track_key and job.tracks:
                    job.tracks[-1].end_time = start + length
                    job.tracks[-1].chunk_indices.append(idx)
                else:
                    # Pull a thumbnail (from shazam's track payload) and prebuild a search URL
                    thumb = None
                    try:
                        images = (track or {}).get("images") or {}
                        thumb = images.get("coverart") or images.get("background")
                    except Exception:
                        thumb = None
                    from urllib.parse import quote_plus
                    search_url = f"https://www.youtube.com/results?search_query={quote_plus(f'{artist} {title}')}"
                    entry = TrackEntry(
                        index=len(job.tracks),
                        artist=artist,
                        title=title,
                        start_time=start,
                        end_time=start + length,
                        chunk_indices=[idx],
                        thumbnail_url=thumb,
                        search_url=search_url,
                    )
                    job.tracks.append(entry)
                    last_track_key = key
            else:
                last_track_key = None

            job.chunks_done = idx + 1
            job.progress = (job.chunks_done / total) * 100.0
            await self._emit(job)


class _SilentLogger:
    def debug(self, msg):
        pass

    def warning(self, msg):
        pass

    def error(self, msg):
        log.error("yt-dlp: %s", msg)
