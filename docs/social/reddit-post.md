# Reddit Post Draft

Title:
I rewrote Crate, my desktop music downloader for DJs, in Rust: BPM, key, AIFF, and playlists that stay the same on every service

Post:
Hey everyone. Crate is a small, free and open source desktop app for DJs and collectors who want a faster way to collect tracks while preparing sets, testing tracks, or organizing folders. You paste a link or search, and get files with cover art, BPM and key in the format you want.

The new version is a complete rewrite in Rust. On my Mac a playlist of 13 tracks went from 62 to 14 seconds, and the app itself went from 219 MB to 16 MB (it now uses yt-dlp and ffmpeg from your system, or installs them for you).

BPM and key are measured from the audio itself, in about a tenth of a second per track, and written into the file together with label, genre, year and remixer.

It also works with TIDAL and Deezer now, next to Spotify: queue your playlists, albums and liked tracks, or keep all your playlists the same on several services. To be clear, the audio does not come from TIDAL, Spotify or Deezer, because they do not allow that. Crate reads the track list and finds the same recordings on YouTube Music, YouTube or SoundCloud, whichever you choose. If there is no good match it says so.

Main features:
- Queue links from YouTube, YouTube Music, SoundCloud, Bandcamp, Spotify, TIDAL and Deezer: tracks, albums and playlists.
- Search YouTube Music, YouTube, SoundCloud and Deezer, and Spotify and TIDAL with your own keys.
- Save as MP3, M4A, FLAC, OPUS, WAV or AIFF, with BPM and key.
- Copy one or all of your playlists between Spotify, TIDAL, Deezer, YouTube Music and SoundCloud. After that, a sync only looks at what has changed.
- Search in your own playlists.
- Skips tracks you already have, also after you moved or renamed them, so you can run a growing playlist again and only get what is new.
- Saves a playlist file with every list, for rekordbox and other DJ software.
- Paste a mix, get a tracklist with timestamps, and queue the tracks you like.
- Everything runs on your own computer. Accounts are stored encrypted; there is no Crate account and no cloud service.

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
- r/rust, if framed around the rewrite from Python to Rust and Tauri

Suggested first comment:
Happy to answer technical questions too. The engine is Rust, the window is Tauri with plain HTML, CSS and JavaScript, and yt-dlp and ffmpeg do the heavy lifting as separate programs.
