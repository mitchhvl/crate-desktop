from __future__ import annotations

from datetime import datetime
from enum import Enum
from typing import List, Optional
from uuid import uuid4
from urllib.parse import urlparse

from pydantic import BaseModel, Field, field_validator, model_validator


MAX_URL_LENGTH = 4096


def _clean_external_url(value: str, *, allow_spotify_uri: bool) -> str:
    url = value.strip()
    if not url:
        raise ValueError("url is empty")
    if len(url) > MAX_URL_LENGTH:
        raise ValueError("url is too long")
    if any(ord(ch) < 32 or ord(ch) == 127 or ch.isspace() for ch in url):
        raise ValueError("url contains unsafe characters")
    if allow_spotify_uri and url.startswith("spotify:"):
        return url
    parsed = urlparse(url)
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        raise ValueError("url must be http(s)" + (" or spotify:" if allow_spotify_uri else ""))
    return url


class Platform(str, Enum):
    YOUTUBE = "youtube"
    YOUTUBE_MUSIC = "youtube_music"
    SPOTIFY = "spotify"
    SOUNDCLOUD = "soundcloud"
    BANDCAMP = "bandcamp"
    UNKNOWN = "unknown"


class JobStatus(str, Enum):
    QUEUED = "queued"
    FETCHING = "fetching metadata"
    DOWNLOADING = "downloading"
    CONVERTING = "converting"
    COMPLETED = "completed"
    SKIPPED = "skipped"
    FAILED = "failed"
    CANCELLED = "cancelled"


class AudioFormat(str, Enum):
    MP3 = "mp3"
    FLAC = "flac"
    M4A = "m4a"
    OPUS = "opus"
    WAV = "wav"


class DownloadRequest(BaseModel):
    url: str = Field(max_length=MAX_URL_LENGTH)
    fmt: AudioFormat = AudioFormat.MP3
    bitrate: int = Field(default=320, ge=32, le=1411)
    subfolder: Optional[str] = Field(default=None, max_length=200)

    @field_validator("url")
    @classmethod
    def validate_url(cls, value: str) -> str:
        return _clean_external_url(value, allow_spotify_uri=True)


class PlaylistChild(BaseModel):
    """A single track inside a playlist/album/set download."""
    index: int
    title: Optional[str] = None
    artist: Optional[str] = None
    status: JobStatus = JobStatus.QUEUED
    progress: float = 0.0
    file: Optional[str] = None
    error: Optional[str] = None


class DownloadJob(BaseModel):
    id: str = Field(default_factory=lambda: uuid4().hex)
    url: str
    platform: Platform = Platform.UNKNOWN
    fmt: AudioFormat = AudioFormat.MP3
    bitrate: int = 320
    subfolder: Optional[str] = None
    status: JobStatus = JobStatus.QUEUED
    progress: float = 0.0
    speed: Optional[str] = None
    eta: Optional[str] = None
    title: Optional[str] = None
    artist: Optional[str] = None
    error: Optional[str] = None
    error_log: Optional[str] = None
    created_at: datetime = Field(default_factory=datetime.utcnow)
    started_at: Optional[datetime] = None
    finished_at: Optional[datetime] = None
    playlist_title: Optional[str] = None
    playlist_index: Optional[int] = None
    playlist_total: Optional[int] = None
    current_track_title: Optional[str] = None
    files: List[str] = Field(default_factory=list)
    children: List[PlaylistChild] = Field(default_factory=list)
    actual_codec: Optional[str] = None
    actual_bitrate_kbps: Optional[int] = None
    sample_rate: Optional[int] = None
    used_cookie: bool = False
    source_url: Optional[str] = None  # original web URL for "open in browser"
    thumbnail_url: Optional[str] = None
    retry_count: int = 0

    def public(self) -> dict:
        d = self.model_dump(mode="json")
        return d


class CookieEntry(BaseModel):
    id: str = Field(default_factory=lambda: uuid4().hex)
    label: str = ""
    platform: Platform = Platform.UNKNOWN
    filename: str
    domains: List[str] = Field(default_factory=list)
    expires_at: Optional[datetime] = None
    valid: bool = True
    created_at: datetime = Field(default_factory=datetime.utcnow)
    last_checked: Optional[datetime] = None
    error: Optional[str] = None


class CookieAddRequest(BaseModel):
    label: str = Field(default="", max_length=120)
    content: str = Field(max_length=5_000_000)


class Settings(BaseModel):
    download_dir: str = Field(min_length=1, max_length=4096)
    yt_concurrent: int = Field(default=3, ge=1, le=8)
    spotify_concurrent: int = Field(default=2, ge=1, le=8)
    soundcloud_concurrent: int = Field(default=2, ge=1, le=8)
    sleep_min: float = Field(default=0.0, ge=0.0, le=60.0)
    sleep_max: float = Field(default=2.0, ge=0.0, le=60.0)
    fragment_downloads: int = Field(default=4, ge=1, le=16)
    embed_cover: bool = True
    spotify_client_id: str = Field(default="", max_length=128)
    spotify_client_secret: str = Field(default="", max_length=128)
    show_logs: bool = False
    account_prompt_dismissed: bool = False

    @model_validator(mode="after")
    def validate_sleep_window(self) -> "Settings":
        if self.sleep_max < self.sleep_min:
            raise ValueError("sleep_max must be greater than or equal to sleep_min")
        return self


class TrackEntry(BaseModel):
    index: int
    artist: str
    title: str
    start_time: float
    end_time: float
    chunk_indices: List[int] = Field(default_factory=list)
    thumbnail_url: Optional[str] = None
    search_url: Optional[str] = None  # ready-made YouTube search URL


class SearchResult(BaseModel):
    title: str
    uploader: Optional[str] = None
    duration: Optional[float] = None
    url: str
    thumbnail: Optional[str] = None
    view_count: Optional[int] = None
    platform: Platform = Platform.YOUTUBE


class ScanStatus(str, Enum):
    QUEUED = "queued"
    DOWNLOADING = "downloading"
    PROBING = "probing"
    SCANNING = "scanning"
    COMPLETED = "completed"
    FAILED = "failed"
    CANCELLED = "cancelled"


class ScanRequest(BaseModel):
    url: str = Field(max_length=MAX_URL_LENGTH)
    chunk_seconds: int = Field(default=60, ge=15, le=180)

    @field_validator("url")
    @classmethod
    def validate_url(cls, value: str) -> str:
        return _clean_external_url(value, allow_spotify_uri=False)


class ScanJob(BaseModel):
    id: str = Field(default_factory=lambda: uuid4().hex)
    url: str
    chunk_seconds: int = 60
    status: ScanStatus = ScanStatus.QUEUED
    progress: float = 0.0
    chunks_total: int = 0
    chunks_done: int = 0
    duration: float = 0.0
    set_title: Optional[str] = None
    tracks: List[TrackEntry] = Field(default_factory=list)
    error: Optional[str] = None
    created_at: datetime = Field(default_factory=datetime.utcnow)
    finished_at: Optional[datetime] = None


class ScanQueueRequest(BaseModel):
    scan_id: str
    track_indices: List[int]
    fmt: AudioFormat = AudioFormat.MP3
    bitrate: int = Field(default=320, ge=32, le=1411)
    subfolder: Optional[str] = Field(default=None, max_length=200)
    prefer: str = "spotify"
