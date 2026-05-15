# Reddit Post Draft

Title:
I built Crate, a native desktop music downloader/queue tool for DJs

Post:
Hey everyone. I built Crate, a small native desktop app for DJs and collectors who need a fast queue-based way to grab tracks for prep, testing, and set building.

What it does:
- Downloads from YouTube, YouTube Music, Spotify links/playlists, SoundCloud, and Bandcamp.
- Handles queues with per-platform concurrency.
- Supports MP3, M4A, FLAC, OPUS, and WAV output.
- Can scan long DJ sets with Shazam-style recognition and queue detected tracks.
- Runs locally as a desktop app, not as a hosted service.

Recent work:
- Fixed Spotify playlist downloads by avoiding fragile authenticated YouTube Music paths.
- Added release builds for macOS, Windows, and Linux.
- Added local security hardening around cookies, settings, and localhost access.

GitHub:
https://github.com/mitchhvl/crate-desktop

Notes:
- This is early software, so feedback and bug reports are useful.
- Please use it responsibly and respect artists, labels, platform terms, and local laws.

Good places to post:
- r/DJs
- r/Beatmatch
- r/DJSetups
- r/selfhosted, if you frame it as a local-first desktop tool
- r/Python, if you focus on the technical build

Avoid spammy wording. Lead with what problem it solved for you, mention that it is early, and ask for feedback rather than upvotes.
