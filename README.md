# ytdlpopus

A standalone Windows GUI downloader for YouTube / YouTube Music audio that keeps
the **original Opus stream** — nothing is ever re-encoded.

## What it does
- Paste a video, playlist or album URL, pick a folder, download.
- Audio is taken as native Opus (webm) and only remuxed into `.opus` (stream copy).
- Album art (front cover) is embedded as a base64 `METADATA_BLOCK_PICTURE`.
- Failed tracks are logged; one click retries them. Existing files are skipped.

## Standalone — nothing to install
The first time it runs, the program fetches the tools it needs (yt-dlp, ffmpeg,
Node.js) into `%LOCALAPPDATA%\ytdlpopus\tools` and caches them. No Python, no
venv, no console window — just the GUI. Put the executable anywhere and run it.

## Build from source
```
cargo build --release
```
A prebuilt Windows executable is attached to the [releases](../../releases) page.

## Command line (optional)
The same binary works headless: `ytdlpopus.exe <url>`, `ytdlpopus.exe -f list.txt`,
`ytdlpopus.exe --retry`.