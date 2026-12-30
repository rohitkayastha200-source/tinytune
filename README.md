# TinyTune

TinyTune is a small desktop music player for Windows and Linux, written in Rust. Search YouTube music, listen to live radio, and keep playlists on your computer.

## Features

- Search YouTube Music and play audio from YouTube.
- Downloads and remuxes audio as M4A before playback.
- Keeps up to two previous tracks and preloads the next two queued tracks.
- Persists playback audio in a 500 MiB disk cache, evicting least-recently-played files when full.
- Download the current song as a highest-quality MP3 with artist metadata and embedded cover art.
- Search songs with the music service's relevance order; explicit song searches show one matching album, while the empty-query popular view stays unchanged.
- Browse recommendations based on the currently playing song and automatically continue with recommendations.
- Search live radio stations by name, genre, or country.
- Get YouTube search suggestions as you type.
- Add search results directly to any playlist and build a play queue.
- Seek through downloaded songs with the playback progress bar.
- Use keyboard shortcuts: Space to play/pause, Left/Right to change tracks, and Up/Down to adjust volume.
- Create, edit, and save playlists locally.
- Shuffle-play a playlist without changing its saved order.
- Use a softened dark desktop interface for songs and radio in one app.
- Resize the window, side panels, and bottom player bar; the queue panel hides automatically on narrower windows.
- Play audio only; TinyTune does not download video.

## Advantages

- **Songs and radio together:** switch between YouTube music and live stations without changing apps.
- **Your playlists stay local:** playlists are saved in `tinytune_playlists.json` in your home folder.
- **Playback cache persists:** cached M4A audio is stored in `tinytune-cache` in your home folder.
- **No video playback overhead:** song playback requests audio-only formats.
- **Native desktop app:** TinyTune is built with Rust and runs on Windows and Linux.

## Requirements

- [yt-dlp](https://github.com/yt-dlp/yt-dlp) and [Deno](https://deno.com/) for YouTube search and playback.
- FFmpeg (`ffmpeg` for audio remuxing and live radio).
- Rust and Cargo to build from source.

## Build and run

From the project folder:

```sh
cargo install --path .
tinytune
```

Alternatively, run it directly with `cargo run --release`.

## Note

TinyTune is unofficial. Using yt-dlp with YouTube may go against YouTube's terms of service. Please follow the terms and laws that apply to you.
