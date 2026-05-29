from __future__ import annotations

import asyncio
import logging
import threading
from datetime import datetime
from pathlib import Path
from typing import Any, Awaitable, Callable, Dict, List, Optional

from .cookies import CookieStore
from .downloaders import SpotdlDownloader, YtDlpDownloader, detect_platform, sanitize_component
from .models import AudioFormat, DownloadJob, JobStatus, PlaylistChild, Platform, Settings


log = logging.getLogger("crate.queue")


Broadcaster = Callable[[Dict[str, Any]], Awaitable[None]]


class QueueManager:
    def __init__(
        self,
        settings_provider: Callable[[], Settings],
        cookies: CookieStore,
        broadcast: Broadcaster,
    ) -> None:
        self._settings = settings_provider
        self._cookies = cookies
        self._broadcast = broadcast
        self._jobs: Dict[str, DownloadJob] = {}
        self._tasks: Dict[str, asyncio.Task] = {}
        self._cancels: Dict[str, threading.Event] = {}
        self._sema_yt: Optional[asyncio.Semaphore] = None
        self._sema_spotify: Optional[asyncio.Semaphore] = None
        self._sema_soundcloud: Optional[asyncio.Semaphore] = None
        self._sema_other: Optional[asyncio.Semaphore] = None
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._sema_state: Dict[str, int] = {}

    def attach_loop(self, loop: asyncio.AbstractEventLoop) -> None:
        self._loop = loop
        s = self._settings()
        self._sema_yt = asyncio.Semaphore(max(1, s.yt_concurrent))
        self._sema_spotify = asyncio.Semaphore(max(1, s.spotify_concurrent))
        self._sema_soundcloud = asyncio.Semaphore(max(1, s.soundcloud_concurrent))
        self._sema_other = asyncio.Semaphore(2)
        self._sema_state = {
            "yt": s.yt_concurrent,
            "spotify": s.spotify_concurrent,
            "soundcloud": s.soundcloud_concurrent,
        }

    def reconfigure(self, s: Settings) -> None:
        if s.yt_concurrent != self._sema_state.get("yt"):
            self._sema_yt = asyncio.Semaphore(max(1, s.yt_concurrent))
            self._sema_state["yt"] = s.yt_concurrent
        if s.spotify_concurrent != self._sema_state.get("spotify"):
            self._sema_spotify = asyncio.Semaphore(max(1, s.spotify_concurrent))
            self._sema_state["spotify"] = s.spotify_concurrent
        if s.soundcloud_concurrent != self._sema_state.get("soundcloud"):
            self._sema_soundcloud = asyncio.Semaphore(max(1, s.soundcloud_concurrent))
            self._sema_state["soundcloud"] = s.soundcloud_concurrent

    def list(self) -> List[DownloadJob]:
        return sorted(self._jobs.values(), key=lambda j: j.created_at, reverse=True)

    def get(self, job_id: str) -> Optional[DownloadJob]:
        return self._jobs.get(job_id)

    def clear_finished(self) -> int:
        removed = 0
        for jid in list(self._jobs.keys()):
            if self._jobs[jid].status in (JobStatus.COMPLETED, JobStatus.FAILED, JobStatus.CANCELLED):
                self._jobs.pop(jid, None)
                self._cancels.pop(jid, None)
                self._tasks.pop(jid, None)
                removed += 1
        return removed

    def cancel(self, job_id: str) -> bool:
        ev = self._cancels.get(job_id)
        if not ev:
            return False
        ev.set()
        job = self._jobs.get(job_id)
        if job and job.status in (JobStatus.QUEUED, JobStatus.FETCHING, JobStatus.DOWNLOADING, JobStatus.CONVERTING):
            task = self._tasks.get(job_id)
            if task and not task.done():
                pass
        return True

    async def enqueue(self, url: str, fmt: AudioFormat, bitrate: int, subfolder: Optional[str]) -> DownloadJob:
        platform = detect_platform(url)
        job = DownloadJob(
            url=url,
            platform=platform,
            fmt=fmt,
            bitrate=bitrate,
            subfolder=sanitize_component(subfolder) if subfolder else None,
        )
        self._jobs[job.id] = job
        self._cancels[job.id] = threading.Event()
        await self._emit("job_added", job)
        task = asyncio.create_task(self._run(job.id))
        self._tasks[job.id] = task
        return job

    def _semaphore_for(self, platform: Platform) -> asyncio.Semaphore:
        if platform in (Platform.YOUTUBE, Platform.YOUTUBE_MUSIC):
            return self._sema_yt
        if platform == Platform.SPOTIFY:
            return self._sema_spotify
        if platform == Platform.SOUNDCLOUD:
            return self._sema_soundcloud
        return self._sema_other

    async def _emit(self, kind: str, job: DownloadJob) -> None:
        try:
            await self._broadcast({"type": kind, "job": job.public()})
        except Exception as exc:
            log.warning("broadcast failed: %s", exc)

    def _make_progress_cb(self, job_id: str):
        async def cb(**kwargs) -> None:
            job = self._jobs.get(job_id)
            if not job:
                return
            phase = kwargs.get("phase")
            terminal = (JobStatus.COMPLETED, JobStatus.FAILED, JobStatus.CANCELLED)
            if job.status in terminal and phase in ("downloading", "converting", "error_log", "child_failed"):
                return
            if phase == "downloading":
                if job.status != JobStatus.DOWNLOADING:
                    job.status = JobStatus.DOWNLOADING
            elif phase == "converting":
                job.status = JobStatus.CONVERTING
            elif phase == "quality":
                # Pure metadata update — don't change status
                for k in ("actual_codec", "actual_bitrate_kbps", "sample_rate"):
                    v = kwargs.get(k)
                    if v is not None:
                        setattr(job, k, v)
                # Mark a child as completed if we got one
                child_idx = kwargs.get("child_index")
                child_file = kwargs.get("child_file")
                if child_idx is not None and child_file:
                    self._mark_child(job, int(child_idx), JobStatus.COMPLETED, file=child_file)
                await self._emit("job_update", job)
                return
            elif phase == "error_log":
                if kwargs.get("error"):
                    job.error = kwargs.get("error")
                job.error_log = kwargs.get("error_log")
                await self._emit("job_update", job)
                return
            elif phase == "child_complete":
                idx = kwargs.get("playlist_index")
                if idx is not None:
                    self._upsert_child(
                        job,
                        int(idx),
                        title=kwargs.get("title"),
                        artist=kwargs.get("artist"),
                        status=JobStatus.COMPLETED,
                        progress=100.0,
                        file=kwargs.get("file"),
                    )
                    await self._emit("job_update", job)
                return
            elif phase == "child_skipped":
                idx = kwargs.get("playlist_index")
                progress = kwargs.get("progress")
                if progress is not None:
                    job.progress = float(progress)
                for k in ("playlist_title", "playlist_index", "playlist_total", "current_track_title"):
                    v = kwargs.get(k)
                    if v is not None:
                        setattr(job, k, v)
                if idx is not None:
                    self._upsert_child(
                        job,
                        int(idx),
                        title=kwargs.get("title"),
                        artist=kwargs.get("artist"),
                        status=JobStatus.SKIPPED,
                        progress=100.0,
                        file=kwargs.get("file"),
                    )
                    await self._emit("job_update", job)
                return
            elif phase == "child_failed":
                idx = kwargs.get("playlist_index")
                if idx is not None:
                    self._upsert_child(
                        job,
                        int(idx),
                        title=kwargs.get("title"),
                        artist=kwargs.get("artist"),
                        status=JobStatus.FAILED,
                        progress=100.0,
                        error=kwargs.get("error"),
                    )
                    await self._emit("job_update", job)
                return

            for k in ("progress", "speed", "eta", "title", "artist", "playlist_title",
                      "playlist_index", "playlist_total", "current_track_title",
                      "thumbnail_url", "source_url"):
                v = kwargs.get(k)
                if v is not None:
                    setattr(job, k, v)

            # Track child entries for playlists/albums
            pi = kwargs.get("playlist_index")
            pt = kwargs.get("playlist_total")
            if pi and pt and pt > 1:
                self._upsert_child(
                    job,
                    int(pi),
                    title=kwargs.get("current_track_title") or kwargs.get("title"),
                    artist=kwargs.get("artist"),
                    progress=float(kwargs.get("progress") or 0),
                    status=JobStatus.DOWNLOADING if phase == "downloading" else JobStatus.CONVERTING,
                )

            child_done = kwargs.get("child_completed")
            if isinstance(child_done, dict) and child_done.get("index"):
                self._upsert_child(
                    job,
                    int(child_done["index"]),
                    title=child_done.get("title"),
                    artist=child_done.get("artist"),
                    status=JobStatus.CONVERTING,
                    progress=99.0,
                )

            await self._emit("job_update", job)
        return cb

    def _upsert_child(
        self,
        job: DownloadJob,
        index: int,
        *,
        title: Optional[str] = None,
        artist: Optional[str] = None,
        progress: Optional[float] = None,
        status: Optional[JobStatus] = None,
        file: Optional[str] = None,
        error: Optional[str] = None,
    ) -> None:
        existing = next((c for c in job.children if c.index == index), None)
        if existing is None:
            existing = PlaylistChild(index=index)
            job.children.append(existing)
            job.children.sort(key=lambda c: c.index)
        if title:
            existing.title = title
        if artist:
            existing.artist = artist
        if progress is not None:
            existing.progress = progress
        if status is not None:
            # Don't downgrade a completed child
            if existing.status != JobStatus.COMPLETED:
                existing.status = status
        if file:
            existing.file = file
        if error:
            existing.error = error

    def _mark_child(self, job: DownloadJob, index: int, status: JobStatus, *, file: Optional[str] = None) -> None:
        self._upsert_child(job, index, status=status, progress=100.0 if status == JobStatus.COMPLETED else None, file=file)

    async def _run(self, job_id: str) -> None:
        job = self._jobs[job_id]
        cancel = self._cancels[job_id]
        loop = asyncio.get_running_loop()

        sema = self._semaphore_for(job.platform)
        async with sema:
            if cancel.is_set():
                job.status = JobStatus.CANCELLED
                job.finished_at = datetime.utcnow()
                await self._emit("job_update", job)
                return

            settings = self._settings()
            download_dir = Path(settings.download_dir)
            download_dir.mkdir(parents=True, exist_ok=True)

            job.status = JobStatus.FETCHING
            job.started_at = datetime.utcnow()
            await self._emit("job_update", job)

            cb = self._make_progress_cb(job_id)
            ydl: Optional[YtDlpDownloader] = None
            try:
                if job.platform == Platform.SPOTIFY:
                    yt_cookie = self._cookies.file_for(Platform.YOUTUBE_MUSIC) or self._cookies.file_for(Platform.YOUTUBE)
                    job.used_cookie = bool(yt_cookie)
                    dl = SpotdlDownloader(
                        download_dir=download_dir,
                        cookie_file=yt_cookie,
                        fmt=job.fmt,
                        bitrate=job.bitrate,
                        client_id=settings.spotify_client_id,
                        client_secret=settings.spotify_client_secret,
                        loop=loop,
                        progress_cb=cb,
                        cancel_event=cancel,
                    )
                    files = await dl.download(job.url, job.subfolder)
                else:
                    cookie = self._cookies.file_for(job.platform)
                    job.used_cookie = bool(cookie)
                    ydl = YtDlpDownloader(
                        download_dir=download_dir,
                        cookie_file=cookie,
                        fmt=job.fmt,
                        bitrate=job.bitrate,
                        embed_cover=settings.embed_cover,
                        fragment_downloads=settings.fragment_downloads,
                        sleep_min=settings.sleep_min,
                        sleep_max=settings.sleep_max,
                        loop=loop,
                        progress_cb=cb,
                        cancel_event=cancel,
                    )
                    files = await ydl.download(job.url, job.subfolder)

                if cancel.is_set():
                    job.status = JobStatus.CANCELLED
                else:
                    job.status = JobStatus.COMPLETED
                    job.progress = 100.0
                    job.files = files
            except Exception as exc:
                if cancel.is_set():
                    job.status = JobStatus.CANCELLED
                else:
                    log.exception("job %s failed", job.id)
                    job.status = JobStatus.FAILED
                    job.error = str(exc)
                    if ydl is not None:
                        try:
                            tail = ydl.error_log()
                            if tail:
                                job.error_log = tail
                        except Exception:
                            pass
            finally:
                job.finished_at = datetime.utcnow()
                await self._emit("job_update", job)

    async def retry(self, job_id: str) -> Optional[DownloadJob]:
        """Re-queue a failed/cancelled job by spawning a fresh task that reuses the same job entry."""
        job = self._jobs.get(job_id)
        if not job:
            return None
        if job.status not in (JobStatus.FAILED, JobStatus.CANCELLED):
            return None
        # Reset transient fields
        job.status = JobStatus.QUEUED
        job.progress = 0.0
        job.error = None
        job.error_log = None
        job.speed = None
        job.eta = None
        job.started_at = None
        job.finished_at = None
        job.children = []
        job.files = []
        job.retry_count += 1
        # Replace cancel event + task
        self._cancels[job_id] = threading.Event()
        await self._emit("job_update", job)
        task = asyncio.create_task(self._run(job_id))
        self._tasks[job_id] = task
        return job
