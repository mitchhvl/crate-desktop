# Reddit Post Draft

Title:
I built Crate, a native desktop music downloader and queue tool for DJs

Post:
Hey everyone. I built Crate, a small native desktop app for DJs and collectors who want a faster way to queue downloads while preparing sets, testing tracks, or organizing folders.

The biggest fix in the new release is Spotify playlist handling. Earlier builds could effectively stop around the first 100 tracks because the app was relying on metadata paths that only exposed the first batch. Crate now pages through Spotify playlist and album metadata, so larger playlists can be processed properly.

I also added a folder scan before Spotify playlist downloads. If you already downloaded part of a playlist, Crate checks the target folder first, marks existing tracks as `exists`, and only downloads the new songs into that same folder. That should make it much easier to keep a growing playlist folder updated without creating duplicates.

Main features:
- Queue downloads from YouTube, YouTube Music, Spotify links/playlists, SoundCloud, and Bandcamp.
- Download as MP3, M4A, FLAC, OPUS, or WAV.
- Per-platform concurrency controls.
- DJ-set scanning with Shazam-style recognition, then queue selected tracks.
- Local desktop app with bundled frontend assets; no hosted account or cloud service.
- Dark/light UI with a more native desktop feel.

GitHub:
https://github.com/mitchhvl/crate-desktop

Release:
https://github.com/mitchhvl/crate-desktop/releases

Notes:
- This is still early software, so feedback and bug reports are very welcome.
- Please use it responsibly and respect artists, labels, platform terms, and local laws.

Good places to post:
- r/DJs
- r/Beatmatch
- r/DJSetups
- r/selfhosted, if framed as a local-first desktop tool
- r/Python, if framed around the FastAPI/pywebview/PyInstaller build

Suggested first comment:
Happy to answer technical questions too. The app is Python/FastAPI on the backend, Alpine/Tailwind-style static frontend, and pywebview for the desktop shell.
