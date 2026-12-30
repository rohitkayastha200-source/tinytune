# tinytune

A small Rust music player for Windows and Linux: YouTube audio through yt-dlp, live radio through FFmpeg, playlists and autoplay.

Needs yt-dlp, Deno and FFmpeg installed.

    cargo install --path .

Unofficial. Using yt-dlp with YouTube goes against YouTube's terms of service.

## Features

### YouTube Music & Search
- **Direct YouTube Music API** with automatic `yt-dlp` fallback if the web API is unavailable
- **Smart relevance ranking** that prioritizes exact song/artist matches and demotes karaoke, instrumental, covers, remixes, live, slowed, reverb, sped up, nightcore, lofi, mashups, 8D, tribute, and acoustic versions unless explicitly searched
- **Deduplication** across results using normalized song + artist keys
- **Search suggestions** with 250 ms debounce
- **Infinite scrolling** ("Show more results") using continuation tokens
- **Artist & Album metadata** parsed directly from YouTube Music responses
- **Album expansion**: detects when a searched song belongs to an album and lets you expand the full tracklist inline, with artwork and track count
- **Related content**: automatically loads YouTube's Mix recommendations for the current track, filtered to avoid duplicates already in results/album

### Playback & Caching
- **Native AAC/M4A streaming**: downloads the best `m4a`/`mp4` audio stream and remuxes with FFmpeg (`-c copy`) so files are seekable and correctly measured without re-encoding
- **Preloading**: next 2 tracks are fetched in the background while the current song plays
- **Disk cache** (`~/tinytune-cache`):
  - 500 MB limit
  - LRU-style eviction based on file modification time
  - Automatic cleanup of unfinished downloads and legacy cache formats at startup
  - "Clear the song cache" button in the top bar
- **Playback queue** with 2-track history retention
- **Seek bar** with live position/duration and drag/click seeking
- **Autoplay similar tracks** toggle (YouTube Mix); when disabled, playback continues down the list you picked from
- **Shuffle**:
  - Shuffle upcoming tracks while preserving history
  - Optional **"All"** mode to shuffle the entire playlist when playing from a playlist
  - Restores original order when shuffle is turned off
- **Volume control** (slider + keyboard + global shortcuts)

### Live Radio
- **Radio Browser API** integration searching across multiple servers (`de1`, `de2`, `fi1`, `all`) by station name, tag, then country
- **FFmpeg-based live decoding** (`s16le`, stereo, 44.1 kHz PCM) through the same Rodio output pipeline, allowing live volume control and support for MP3, AAC, Ogg, and HLS streams
- Live stations display a `LIVE` badge and can't be paused (stopped/reconnected instead)

### Playlists & Library
- **Create, view, and delete playlists**, saved to `~/tinytune_playlists.json`
- **Add tracks** from anywhere via the `+` menu
- **Sort playlists** by Song name, Artist, or Album
- **Shuffle play** any playlist
- Corrupted playlist files are safely renamed to `.bak` rather than overwritten

### Export
- **Save MP3 to Downloads**: downloads highest-quality audio, embeds metadata (title/artist/album/channel), embeds thumbnail as JPG, and handles filename collisions (`(2)`, `(3)`, ...)

### Interface & Controls
- **egui dark UI** with:
  - Top search bar with live suggestions and error/status display
  - Left sidebar: Discover / Up next / Playlists
  - Right sidebar: Now playing + Up next queue (auto-collapses to album art on narrow windows)
  - Bottom player bar: album art, track info, shuffle, scope toggle, prev/play/next, add-to-playlist, volume, autoplay toggle, download, queue view, and seek bar
  - Responsive layout (compact mode under 850 px)
  - Window centers itself on first launch
  - Custom drawn app icon

### Keyboard & Global Shortcuts
- **In-window:** `Space` (play/pause), `←` (previous), `→` (next), `↑` / `↓` (volume ±5%)
- **System-wide (global hotkeys):**
  - Media keys: Play/Pause, Previous, Next
  - `Ctrl+Alt+Space` (play/pause), `Ctrl+Alt+←/→` (prev/next), `Ctrl+Alt+↑/↓` (volume)
- Gracefully ignores shortcuts already taken by other applications

### Logging & Diagnostics
- Event/error logging to `~/tinytune.log` with automatic 1 MB rotation (never logs search terms)
- Background search, suggestion, related, and download jobs run off the UI thread and deliver results via channels
- Failed downloads/decodes are cleaned up automatically