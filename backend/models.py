from __future__ import annotations

from datetime import datetime
from enum import Enum
from typing import List, Optional
from uuid import uuid4

from pydantic import BaseModel, Field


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
    FAILED = "failed"
    CANCELLED = "cancelled"


class AudioFormat(str, Enum):
    MP3 = "mp3"
    FLAC = "flac"
    M4A = "m4a"
    OPUS = "opus"
    WAV = "wav"


class DownloadRequest(BaseModel):
    url: str
    fmt: AudioFormat = AudioFormat.MP3
    bitrate: int = 320
    subfolder: Optional[str] = None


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
    label: str = ""
    content: str


class Settings(BaseModel):
    download_dir: str
    yt_concurrent: int = 3
    spotify_concurrent: int = 2
    soundcloud_concurrent: int = 2
    sleep_min: float = 0.0
    sleep_max: float = 2.0
    fragment_downloads: int = 4
    embed_cover: bool = True
    spotify_client_id: str = ""
    spotify_client_secret: str = ""
    show_logs: bool = False
    account_prompt_dismissed: bool = False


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
    url: str
    chunk_seconds: int = 60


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
    bitrate: int = 320
    subfolder: Optional[str] = None
    prefer: str = "spotify"
