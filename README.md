# TinyTune

TinyTune is a small desktop music player for Windows and Linux, written in Rust. Search YouTube music, listen to live radio, and keep playlists on your computer.

## Features

- Search for songs and play audio from YouTube.
- Choose streaming playback for faster starts or capped downloads (40 MB maximum) for seekable tracks in Settings.
- Streamed songs use a bounded buffer and show progress, but cannot be scrubbed.
- Browse similar tracks and automatically continue with recommendations.
- Search live radio stations by name, genre, or country.
- Get YouTube search suggestions as you type.
- Add search results directly to any playlist and build a play queue.
- Seek through downloaded tracks with the playback progress bar.
- Use keyboard shortcuts: Space to play/pause, Left/Right to change tracks, and Up/Down to adjust volume.
- Create, edit, and save playlists locally.
- Use a dark desktop interface for songs and radio in one app.
- Resize the window and side panels; the queue panel hides automatically on narrower windows.
- Play audio only; TinyTune does not download video.

## Advantages

- **Songs and radio together:** switch between YouTube music and live stations without changing apps.
- **Your playlists stay local:** playlists are saved in `tinytune_playlists.json` in your home folder.
- **No video playback overhead:** song playback requests audio-only formats.
- **A separate sign-in profile:** the optional Log in button opens Firefox with a TinyTune-specific profile rather than using your everyday Firefox profile. Log out removes that profile.
- **Native desktop app:** TinyTune is built with Rust and runs on Windows and Linux.

## Requirements

- [yt-dlp](https://github.com/yt-dlp/yt-dlp) and [Deno](https://deno.com/) for YouTube search and playback.
- FFmpeg (`ffmpeg` for streaming mode and `ffplay` for live radio; capped-download playback does not need `ffmpeg`).
- Firefox is optional and only needed if you use the in-app Log in button.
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
