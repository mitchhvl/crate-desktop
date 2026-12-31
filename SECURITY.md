# Security

## Reporting a vulnerability

Please report it privately through [GitHub Security Advisories](https://github.com/mitchhvl/crate-desktop/security/advisories/new), not in a public issue. Only the latest release gets security fixes.

If you share a log, use the *Copy* button of the Logs tab. Crate removes the parts of web addresses that contain your IP address or access tokens, but have a look at it yourself before you post it.

## How Crate protects you

**Accounts.** The tokens of TIDAL and Spotify, the Spotify client secret and all cookies are encrypted with XChaCha20-Poly1305. The key is in the macOS keychain, Windows Credential Manager or the keyring of your Linux desktop, so a copied folder or a backup is useless by itself. Without a keyring, the key is in a file that only your user account can read. Secrets go into the engine and never come back out to the interface.

**Signing in to TIDAL and Spotify** uses OAuth 2.1 with PKCE, in your own browser. Crate never sees your password. For the way back it listens on one port of this computer only, for as long as the sign-in takes, and accepts nothing but the answer to its own question. It asks for no more rights than it needs, and at TIDAL for no more than you switched on.

**Signing in to YouTube, SoundCloud, Deezer and Bandcamp**, which have no such thing for apps like Crate, happens in a window with the site's own page. That window is separate from your browser: it starts empty and forgets everything when it closes. The page in it cannot use any of Crate's commands. Crate does not look at what you type; it checks whether the site has signed you in, keeps the cookies of that one site, and closes the window. For YouTube those are the cookies of youtube.com, not of the rest of your Google account. When it starts, and at most once an hour while it uses your account, Crate asks the site whether your sign-in still works, so that it can tell you when it does not. *Sign out* removes the cookies from your computer. To make them useless everywhere, sign out on the site itself as well.

Crate does not take cookies from your own browser. That would take the key to everything your browser keeps safe, passwords included, and no program should ask for it.

**Your playlists.** Crate can make playlists and add tracks to them; it has no means to remove any. When you copy one playlist, nothing changes at any service until you have seen what is going to be added. When you sync all of them, you first choose which ones. Crate then adds the tracks it is certain about, and asks you about the others. It never syncs by itself. SoundCloud only takes complete lists, so there Crate leaves alone what it did not make itself.

**No local web server.** The interface talks to the engine over Tauri's internal channel. It may only use the commands on a fixed list, it cannot load scripts from elsewhere, and it cannot navigate away from the app. (Tauri's `freezePrototype` is off, as it breaks the sign-in pages of some sites; the interface does the same for itself in `ui/theme.js`.)

**Input from outside.** Links are checked before anything is done with them. Names of tracks, playlists and folders are cleaned, so that they cannot end up outside your download folder or pass for a program. ffmpeg may only read local audio and pictures, not addresses or playlists hidden inside a file.

**Helper programs.** yt-dlp, ffmpeg and Deno run without a shell, with a minimal environment and in their own process group, so nothing stays behind when you cancel or quit. On macOS and Linux, Crate refuses to run a program that anyone on the computer could replace. When Crate installs one for you, it downloads it over HTTPS from the makers' releases on GitHub and checks the SHA-256 before unpacking.

**Building.** The code contains no `unsafe` of its own. Library versions are locked, and checked every week for known vulnerabilities. The actions that build a release are pinned to exact commits, and only the last step, which runs none of the code, may write to the repository.

## What Crate remembers

Besides your settings and accounts, Crate keeps these files in its data folder. They stay on your computer, are not encrypted, and can only be read by your own user account.

| File | What is in it | Goes away |
|---|---|---|
| `playlists.json` | which playlists belong together | per playlist or service, under *Playlists* |
| `collection/` | the names of your playlists and the tracks in them, to search in and to see what has changed | when you sign out of that service |
| `matches.jsonl` | which track at one service is the same as at another | when no playlists are kept the same any more |
| `history.jsonl` | what was downloaded, and where it was saved | with *Forget*, in the settings |

## What it cannot do

- Protect you from malware that already runs under your own account. That can use the keychain and read the memory of programs, just like you can.
- Vouch for yt-dlp, ffmpeg and Deno. The checksum shows that you got the file its makers published, not that the makers did nothing wrong. For yt-dlp and Deno it comes from GitHub, together with the file; for ffmpeg it is part of Crate's code.
- Hide what you do. The sites you download from see your IP address, and your account if you signed in. To find a track, Crate sends its artist and title to the source you chose, to Deezer (for the label, genre and year; you can switch that off in the settings), and, for a copy, to the service you copy to. Recognising a mix sends audio fingerprints, not the audio itself, to Shazam. BPM and key are measured on your own computer.
- Decide what the services think of it. Signing in through a window and reading or filling playlists the way a web page does is not something YouTube, SoundCloud and Deezer offer to apps, and they may refuse it or act against an account that does. Crate keeps a modest pace and stops when a service asks for it.

## Checking a download

Every release has a `SHA256SUMS` file, and a proof that GitHub built the files from the code in this repository. With the [GitHub command line tool](https://cli.github.com) you can check that proof, for example:

```bash
gh attestation verify Crate_0.4.0_aarch64.dmg --repo mitchhvl/crate-desktop
```
