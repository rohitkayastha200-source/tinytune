#![cfg_attr(windows, windows_subsystem = "windows")]
use eframe::egui;
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink, Source};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Cursor, Read},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

fn home(name: &str) -> std::path::PathBuf {
    let h = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .unwrap_or_default();
    std::path::Path::new(&h).join(name)
}

/// Firefox profile used only by tinytune.
fn profile() -> std::path::PathBuf {
    home("tinytune-profile")
}

/// Events and errors only: never cookies or search terms.
fn log(msg: &str) {
    use std::io::Write;
    let path = home("tinytune.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::remove_file(&path);
    }
    let t = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{t} {msg}");
    }
}

fn login() -> Result<(), String> {
    std::fs::create_dir_all(profile()).map_err(|e| e.to_string())?;
    let win = r"C:\Program Files\Mozilla Firefox\firefox.exe";
    let exe = if std::path::Path::new(win).exists() {
        win
    } else {
        "firefox"
    };
    Command::new(exe)
        .arg("-no-remote")
        .arg("-profile")
        .arg(profile())
        .arg("https://www.youtube.com")
        .spawn()
        .map(|_| log("login window opened"))
        .map_err(|e| format!("Firefox: {e}"))
}

fn logout() -> Result<(), String> {
    match std::fs::remove_dir_all(profile()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("Close the login Firefox first: {e}"))
        }
        _ => {
            log("session removed");
            Ok(())
        }
    }
}

fn quiet(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}

#[derive(Clone, Serialize, Deserialize)]
struct Track {
    id: String,
    title: String,
    artist: String,
    art: String,
    url: String,
    #[serde(default)]
    duration: Option<u64>,
}

enum Msg {
    Tracks(Result<Vec<Track>, String>),
    Suggestions(u64, Result<Vec<String>, String>),
    Mix(u64, Result<Vec<Track>, String>),
    Song(u64, Result<AudioPlayback, String>),
    Art(u64, egui::ColorImage),
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PlaybackMode {
    Streaming,
    CappedDownload,
}

enum AudioPlayback {
    Streaming(StreamAudio),
    CappedDownload(Decoder<Cursor<Vec<u8>>>),
}

struct StreamAudio {
    source: PcmStream,
    processes: AudioProcesses,
}

struct AudioProcesses(Vec<(String, Child)>);

impl AudioProcesses {
    fn failure(&mut self) -> Option<String> {
        for (name, child) in &mut self.0 {
            match child.try_wait() {
                Ok(Some(status)) if !status.success() => {
                    return Some(format!("{name} exited with {status}"));
                }
                Err(e) => return Some(format!("Couldn't check {name}: {e}")),
                _ => {}
            }
        }
        None
    }
}

impl Drop for AudioProcesses {
    fn drop(&mut self) {
        for (_, child) in &mut self.0 {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

struct PcmStream {
    stdout: ChildStdout,
    samples: VecDeque<f32>,
    pending_byte: Option<u8>,
    ended: bool,
    duration: Option<Duration>,
    read_error: Arc<std::sync::Mutex<Option<String>>>,
}

fn enqueue_pcm(samples: &mut VecDeque<f32>, pending_byte: &mut Option<u8>, bytes: &[u8]) {
    let mut offset = 0;
    if let Some(previous) = pending_byte.take() {
        if let Some(&next) = bytes.first() {
            samples.push_back(i16::from_le_bytes([previous, next]) as f32 / 32768.0);
            offset = 1;
        } else {
            *pending_byte = Some(previous);
            return;
        }
    }
    let remaining = bytes.len() - offset;
    let even_count = remaining & !1;
    for sample in bytes[offset..offset + even_count].chunks_exact(2) {
        samples.push_back(i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0);
    }
    if even_count < remaining {
        *pending_byte = Some(bytes[bytes.len() - 1]);
    }
}

impl PcmStream {
    fn new(
        stdout: ChildStdout,
        duration: Option<Duration>,
        read_error: Arc<std::sync::Mutex<Option<String>>>,
    ) -> Result<Self, String> {
        let mut stream = Self {
            stdout,
            samples: VecDeque::new(),
            pending_byte: None,
            ended: false,
            duration,
            read_error,
        };
        while stream.samples.is_empty() && !stream.ended {
            stream.read_more()?;
        }
        if stream.samples.is_empty() {
            return Err("Audio stream ended before producing any samples".into());
        }
        Ok(stream)
    }

    fn read_more(&mut self) -> Result<(), String> {
        let mut bytes = [0; 8192];
        let count = match self.stdout.read(&mut bytes) {
            Ok(count) => count,
            Err(e) => {
                let error = format!("Audio stream read failed: {e}");
                if let Ok(mut shared) = self.read_error.lock() {
                    *shared = Some(error.clone());
                }
                self.ended = true;
                return Err(error);
            }
        };
        if count == 0 {
            self.ended = true;
            if self.pending_byte.is_some() {
                let error = "Audio stream ended with an incomplete sample".to_string();
                if let Ok(mut shared) = self.read_error.lock() {
                    *shared = Some(error);
                }
            }
            return Ok(());
        }
        enqueue_pcm(&mut self.samples, &mut self.pending_byte, &bytes[..count]);
        Ok(())
    }
}

impl Iterator for PcmStream {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sample) = self.samples.pop_front() {
                return Some(sample);
            }
            if self.ended || self.read_more().is_err() {
                return None;
            }
        }
    }
}

impl Source for PcmStream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> rodio::ChannelCount {
        2
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        44_100
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

fn bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    ureq::get(url)
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .take(5_000_000)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

fn ytdlp(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = quiet("yt-dlp");
    cmd.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-remote-components",
        "--no-exec",
        "--no-warnings",
    ]);
    if profile().join("cookies.sqlite").exists() {
        cmd.arg("--cookies-from-browser")
            .arg(format!("firefox:{}", profile().display()));
    }
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| format!("yt-dlp: {e}"))?;
    if out.status.success() && !out.stdout.is_empty() {
        return Ok(out.stdout);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err
        .lines()
        .last()
        .unwrap_or("yt-dlp returned nothing")
        .to_string();
    log(&format!("yt-dlp failed: {last}"));
    Err(last)
}

/// Streams audio through ffmpeg as bounded, decoded PCM instead of buffering the whole track.
fn stream_audio(id: &str, duration: Option<Duration>) -> Result<StreamAudio, String> {
    let url = format!("https://music.youtube.com/watch?v={id}");
    let mut downloader = quiet("yt-dlp");
    downloader.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-remote-components",
        "--no-exec",
        "--no-warnings",
        "--no-progress",
    ]);
    if profile().join("cookies.sqlite").exists() {
        downloader
            .arg("--cookies-from-browser")
            .arg(format!("firefox:{}", profile().display()));
    }
    downloader.args([
        "--no-playlist",
        "-f",
        "bestaudio[ext=webm]/bestaudio[ext=m4a]",
        "-o",
        "-",
        &url,
    ]);
    let mut downloader = downloader
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("yt-dlp: {e}"))?;
    let input = match downloader.stdout.take() {
        Some(output) => output,
        None => {
            let _ = downloader.kill();
            let _ = downloader.wait();
            return Err("yt-dlp audio output was unavailable".into());
        }
    };

    let mut decoder = quiet("ffmpeg");
    let mut decoder = match decoder
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-vn",
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            "44100",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let _ = downloader.kill();
            let _ = downloader.wait();
            return Err(format!("ffmpeg: {e}"));
        }
    };
    let output = match decoder.stdout.take() {
        Some(output) => output,
        None => {
            let _ = decoder.kill();
            let _ = decoder.wait();
            let _ = downloader.kill();
            let _ = downloader.wait();
            return Err("ffmpeg audio output was unavailable".into());
        }
    };
    let processes = AudioProcesses(vec![
        ("yt-dlp".into(), downloader),
        ("ffmpeg".into(), decoder),
    ]);
    let read_error = Arc::new(std::sync::Mutex::new(None));
    let source = PcmStream::new(output, duration, read_error.clone())?;
    Ok(StreamAudio { source, processes })
}

fn capped_audio(id: &str) -> Result<Decoder<Cursor<Vec<u8>>>, String> {
    let url = format!("https://music.youtube.com/watch?v={id}");
    let bytes = ytdlp(&[
        "--no-playlist",
        "-f",
        "bestaudio[ext=m4a]",
        "--max-filesize",
        "40M",
        "-o",
        "-",
        &url,
    ])?;
    let len = bytes.len() as u64;
    Decoder::builder()
        .with_data(Cursor::new(bytes))
        .with_byte_len(len)
        .with_seekable(true)
        .build()
        .map_err(|e| e.to_string())
}

fn load_audio(
    id: &str,
    duration: Option<Duration>,
    mode: PlaybackMode,
) -> Result<AudioPlayback, String> {
    match mode {
        PlaybackMode::Streaming => stream_audio(id, duration).map(AudioPlayback::Streaming),
        PlaybackMode::CappedDownload => capped_audio(id).map(AudioPlayback::CappedDownload),
    }
}

fn search(q: &str) -> Result<Vec<Track>, String> {
    let q = if q.is_empty() {
        "popular songs official audio"
    } else {
        q
    };
    entries(&["--flat-playlist", "-J", &format!("ytsearch20:{q}")])
}

fn suggestions(q: &str) -> Result<Vec<String>, String> {
    let reply: serde_json::Value = ureq::get("https://suggestqueries.google.com/complete/search")
        .query("client", "firefox")
        .query("ds", "yt")
        .query("q", q)
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())?;
    parse_suggestions(&reply)
}

fn parse_suggestions(reply: &serde_json::Value) -> Result<Vec<String>, String> {
    Ok(reply[1]
        .as_array()
        .ok_or("unexpected suggestions reply")?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .take(6)
        .collect())
}

/// YouTube's own "Mix" list for a song is the recommendation source.
fn mix(id: &str) -> Result<Vec<Track>, String> {
    let url = format!("https://www.youtube.com/watch?v={id}&list=RD{id}");
    entries(&["--flat-playlist", "--playlist-end", "25", "-J", &url])
}

fn entries(args: &[&str]) -> Result<Vec<Track>, String> {
    let out = ytdlp(args)?;
    let json: serde_json::Value = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    Ok(json["entries"]
        .as_array()
        .ok_or("unexpected reply")?
        .iter()
        .map(|t| {
            let id = s(&t["id"]);
            Track {
                art: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
                title: s(&t["title"]),
                artist: s(&t["channel"]),
                id,
                url: String::new(),
                duration: t["duration"].as_u64(),
            }
        })
        .collect())
}

/// Live stations from Radio Browser: matches the name first, then genre, then country.
fn stations(q: &str) -> Result<Vec<Track>, String> {
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").trim().to_string();
    for field in ["name", "tag", "country"] {
        let json: serde_json::Value =
            ureq::get("https://all.api.radio-browser.info/json/stations/search")
                .set("User-Agent", "tinytune/0.1")
                .query(field, q)
                .query("limit", "30")
                .query("hidebroken", "true")
                .query("order", "clickcount")
                .query("reverse", "true")
                .timeout(Duration::from_secs(20))
                .call()
                .map_err(|e| e.to_string())?
                .into_json()
                .map_err(|e| e.to_string())?;
        let found: Vec<Track> = json
            .as_array()
            .ok_or("unexpected reply")?
            .iter()
            .map(|t| Track {
                id: String::new(),
                title: s(&t["name"]),
                artist: s(&t["country"]),
                art: s(&t["favicon"]),
                url: s(&t["url_resolved"]),
                duration: None,
            })
            .filter(|t| t.url.starts_with("http"))
            .collect();
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Err("No stations found".into())
}

/// ffplay (part of FFmpeg) handles endless MP3, AAC and HLS streams.
fn ffplay(url: &str, volume: f32) -> Result<Child, String> {
    quiet("ffplay")
        .args([
            "-nodisp",
            "-autoexit",
            "-loglevel",
            "quiet",
            "-volume",
            &((volume * 100.0).min(100.0) as u32).to_string(),
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffplay: {e}"))
}

fn stop(radio: &mut Option<Child>) {
    if let Some(mut c) = radio.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn save_path() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .unwrap_or_default();
    std::path::Path::new(&home).join("tinytune_playlists.json")
}

fn settings_path() -> std::path::PathBuf {
    home("tinytune_settings.json")
}

fn load_playback_mode() -> Result<PlaybackMode, String> {
    match std::fs::read_to_string(settings_path()) {
        Ok(settings) => serde_json::from_str(&settings).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PlaybackMode::Streaming),
        Err(e) => Err(e.to_string()),
    }
}

fn save_playback_mode(mode: PlaybackMode) -> Result<(), String> {
    let settings = serde_json::to_string(&mode).map_err(|e| e.to_string())?;
    std::fs::write(settings_path(), settings).map_err(|e| e.to_string())
}

enum Act {
    Play(usize),
    AddTo(Track, String),
    Remove(usize),
}

struct App {
    stream: OutputStream,
    sink: Sink,
    radio: Option<Child>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    results: Vec<Track>,
    queue: Vec<Track>,
    current: usize,
    job: u64,
    playing: bool,
    waiting: bool,
    autoplay: bool,
    volume: f32,
    playback_mode: PlaybackMode,
    audio_processes: Option<AudioProcesses>,
    audio_error: Option<Arc<std::sync::Mutex<Option<String>>>>,
    lists: BTreeMap<String, Vec<Track>>,
    open: Option<String>,
    query: String,
    new_name: String,
    status: String,
    searching: bool,
    loading_track: bool,
    show_queue: bool,
    art: Option<egui::TextureHandle>,
    duration: Option<Duration>,
    seek_position: f64,
    suggestions: Vec<String>,
    suggestion_error: Option<String>,
    suggestion_job: u64,
    suggestion_epoch: Arc<AtomicU64>,
}

impl App {
    fn find(&mut self, live: bool) {
        let (q, tx) = (self.query.clone(), self.tx.clone());
        self.status = "Searching…".into();
        self.searching = true;
        self.open = None;
        self.show_queue = false;
        self.suggestion_job += 1;
        self.suggestion_epoch
            .store(self.suggestion_job, Ordering::Relaxed);
        self.suggestions.clear();
        self.suggestion_error = None;
        thread::spawn(move || tx.send(Msg::Tracks(if live { stations(&q) } else { search(&q) })));
    }

    fn suggest(&mut self) {
        let q = self.query.trim().to_string();
        self.suggestion_job += 1;
        let job = self.suggestion_job;
        self.suggestions.clear();
        self.suggestion_error = None;
        self.suggestion_epoch.store(job, Ordering::Relaxed);
        if q.len() < 2 {
            return;
        }
        let (tx, epoch) = (self.tx.clone(), self.suggestion_epoch.clone());
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            if epoch.load(Ordering::Relaxed) == job {
                let _ = tx.send(Msg::Suggestions(job, suggestions(&q)));
            }
        });
    }

    fn play(&mut self, i: usize) {
        let Some(t) = self.queue.get(i).cloned() else {
            return;
        };
        self.current = i;
        self.job += 1;
        self.playing = false;
        self.loading_track = t.url.is_empty();
        self.waiting = false;
        self.art = None;
        self.duration = t.duration.map(Duration::from_secs);
        self.seek_position = 0.0;
        self.sink.stop();
        self.stop_audio();
        stop(&mut self.radio);
        self.status = format!("Loading {}…", t.title);
        let (j, tx, art, id, url) = (
            self.job,
            self.tx.clone(),
            t.art.clone(),
            t.id.clone(),
            t.url.clone(),
        );
        thread::spawn(move || {
            if let Some(img) = bytes(&art)
                .ok()
                .and_then(|b| image::load_from_memory(&b).ok())
            {
                let side = img.width().min(img.height());
                let img = img
                    .crop_imm(
                        (img.width() - side) / 2,
                        (img.height() - side) / 2,
                        side,
                        side,
                    )
                    .to_rgb8();
                let _ = tx.send(Msg::Art(
                    j,
                    egui::ColorImage::from_rgb([side as usize; 2], img.as_raw()),
                ));
            }
        });
        if url.is_empty() {
            let tx = self.tx.clone();
            let duration = t.duration.map(Duration::from_secs);
            let mode = self.playback_mode;
            thread::spawn(move || tx.send(Msg::Song(j, load_audio(&id, duration, mode))));
            if self.autoplay && i + 1 == self.queue.len() {
                let (tx, id) = (self.tx.clone(), t.id);
                thread::spawn(move || tx.send(Msg::Mix(j, mix(&id))));
            }
        } else {
            self.loading_track = false;
            match ffplay(&url, self.volume) {
                Ok(c) => {
                    self.radio = Some(c);
                    self.status = format!("LIVE: {}", t.title);
                }
                Err(e) => self.status = e,
            }
        }
    }

    fn next(&mut self) {
        if self.current + 1 < self.queue.len() {
            self.play(self.current + 1)
        } else {
            self.waiting = true
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Tracks(Ok(t)) => {
                    self.searching = false;
                    self.status = format!("{} results", t.len());
                    self.results = t;
                }
                Msg::Tracks(Err(e)) => {
                    self.searching = false;
                    self.status = e;
                }
                Msg::Suggestions(j, Ok(found)) if j == self.suggestion_job => {
                    self.suggestions = found;
                    self.suggestion_error = None;
                }
                Msg::Suggestions(j, Err(e)) if j == self.suggestion_job => {
                    self.suggestions.clear();
                    self.suggestion_error = Some(format!("Suggestions unavailable: {e}"));
                }
                Msg::Mix(j, Ok(found)) if j == self.job => {
                    for t in found {
                        if !self.queue.iter().any(|q| q.id == t.id) {
                            self.queue.push(t);
                        }
                    }
                    if self.waiting && self.current + 1 < self.queue.len() {
                        self.play(self.current + 1);
                    }
                }
                Msg::Mix(j, Err(e)) if j == self.job => {
                    self.status = format!("No recommendations: {e}")
                }
                Msg::Song(j, Ok(_)) if j != self.job => {}
                Msg::Song(j, Ok(source)) if j == self.job => {
                    self.sink = Sink::connect_new(self.stream.mixer());
                    self.sink.set_volume(self.volume);
                    self.loading_track = false;
                    match source {
                        AudioPlayback::Streaming(stream) => {
                            let StreamAudio { source, processes } = stream;
                            self.duration = source.total_duration().or(self.duration);
                            self.audio_error = Some(source.read_error.clone());
                            self.audio_processes = Some(processes);
                            self.sink.append(source);
                            self.status = "Streaming".into();
                        }
                        AudioPlayback::CappedDownload(source) => {
                            self.duration = source.total_duration().or(self.duration);
                            self.audio_error = None;
                            self.audio_processes = None;
                            self.sink.append(source);
                            self.status = "Playing".into();
                        }
                    }
                    self.playing = true;
                }
                Msg::Song(j, Err(e)) if j == self.job => {
                    self.loading_track = false;
                    self.status = format!("Can't play: {e}");
                }
                Msg::Art(j, img) if j == self.job => {
                    self.art = Some(ctx.load_texture("art", img, Default::default()))
                }
                _ => {}
            }
        }
        let process_error = self
            .audio_processes
            .as_mut()
            .and_then(AudioProcesses::failure);
        let stream_error = self
            .audio_error
            .as_ref()
            .and_then(|error| error.lock().ok().and_then(|mut shared| shared.take()));
        if let Some(error) = process_error.or(stream_error) {
            self.status = error;
            self.playing = false;
            self.loading_track = false;
            self.sink.stop();
            self.stop_audio();
        }
        if self.playing && self.sink.empty() {
            self.playing = false;
            self.stop_audio();
            self.next();
        }
    }

    fn stop_audio(&mut self) {
        self.audio_processes = None;
        self.audio_error = None;
    }

    fn toggle_playback(&mut self) {
        if self.radio.is_some() {
            stop(&mut self.radio);
            self.playing = false;
            self.status = "Live stream stopped".into();
        } else if self
            .queue
            .get(self.current)
            .is_some_and(|t| !t.url.is_empty())
        {
            self.play(self.current);
        } else if self.sink.is_paused() {
            self.sink.play();
            self.playing = true;
            self.status = "Playing".into();
        } else if self.sink.empty() {
            if self.queue.get(self.current).is_some() {
                self.play(self.current);
            }
        } else {
            self.sink.pause();
            self.playing = false;
            self.status = "Paused".into();
        }
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let (toggle, previous, next, volume_delta) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::Space),
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
                (input.key_pressed(egui::Key::ArrowUp) as i8)
                    - (input.key_pressed(egui::Key::ArrowDown) as i8),
            )
        });
        if toggle {
            self.toggle_playback();
        }
        if previous && self.current > 0 {
            self.play(self.current - 1);
        }
        if next {
            self.next();
        }
        if volume_delta != 0 {
            self.volume = (self.volume + volume_delta as f32 * 0.05).clamp(0.0, 1.0);
            self.sink.set_volume(self.volume);
            if self.radio.is_some() {
                self.play(self.current);
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        ctx.set_visuals(egui::Visuals::dark());
        self.receive(ctx);
        self.handle_keyboard(ctx);
        let mut changed = false;

        let window_width = ctx.screen_rect().width();
        let compact = window_width < 850.0;
        let show_queue_panel = window_width >= 1100.0;
        let animation_phase = ctx.input(|input| input.time) as f32;
        let accent = egui::Color32::from_rgb(30, 210, 110);
        let muted = egui::Color32::from_rgb(155, 165, 172);
        egui::TopBottomPanel::top("search")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(20, 23, 27))
                    .inner_margin(12.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("TinyTune");
                    ui.add_space(18.0);
                    let search_width =
                        (ui.available_width() - if compact { 380.0 } else { 400.0 }).max(140.0);
                    let r = ui.add_sized(
                        [search_width, 34.0],
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("What do you want to play?")
                            .margin(egui::vec2(12.0, 8.0)),
                    );
                    if r.changed() {
                        self.suggest();
                    }
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Search").clicked() || enter {
                        self.find(false);
                    }
                    if ui.button("Live radio").clicked() {
                        self.find(true);
                    }
                    ui.separator();
                    let mut playback_mode_changed = false;
                    ui.menu_button("⚙ Settings", |ui| {
                        ui.label("Song playback");
                        if ui
                            .radio_value(
                                &mut self.playback_mode,
                                PlaybackMode::Streaming,
                                "Stream early (no seeking)",
                            )
                            .changed()
                        {
                            playback_mode_changed = true;
                            ui.close_menu();
                        }
                        if ui
                            .radio_value(
                                &mut self.playback_mode,
                                PlaybackMode::CappedDownload,
                                "Download (max 40 MB, seekable)",
                            )
                            .changed()
                        {
                            playback_mode_changed = true;
                            ui.close_menu();
                        }
                        ui.separator();
                        ui.label("Applies to the next song.");
                    });
                    if playback_mode_changed {
                        self.status = match save_playback_mode(self.playback_mode) {
                            Ok(()) => "Playback setting saved; it applies to the next song.".into(),
                            Err(e) => format!("Couldn't save playback setting: {e}"),
                        };
                    }
                    ui.menu_button("Account", |ui| {
                        if ui.button("Log in").clicked() {
                            self.status = login().err().unwrap_or(
                                "Sign in with a spare account, then close Firefox".into(),
                            );
                            ui.close_menu();
                        }
                        if ui.button("Log out").clicked() {
                            self.status = logout()
                                .err()
                                .unwrap_or("Session removed from this PC".into());
                            ui.close_menu();
                        }
                    });
                });
                if !self.suggestions.is_empty() && self.query.trim().len() >= 2 {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Suggestions").color(muted));
                        let picks = self.suggestions.clone();
                        for suggestion in picks {
                            if ui.small_button(&suggestion).clicked() {
                                self.query = suggestion;
                                self.suggestions.clear();
                                self.suggestion_error = None;
                                self.find(false);
                            }
                        }
                    });
                } else if let Some(error) = &self.suggestion_error {
                    ui.label(egui::RichText::new(error).color(egui::Color32::LIGHT_RED));
                }
            });

        egui::TopBottomPanel::bottom("player")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(13, 15, 18))
                    .inner_margin(12.0),
            )
            .show(ctx, |ui| {
                let available_width = ui.available_width();
                let artwork_size = if compact { 42.0 } else { 54.0 };
                let controls_width = if compact {
                    260.0
                } else if window_width < 1000.0 {
                    360.0
                } else {
                    400.0
                };
                let volume_width = if compact {
                    90.0
                } else if window_width < 1000.0 {
                    120.0
                } else {
                    140.0
                };
                let gap = 8.0;
                let metadata_width = (available_width - controls_width - volume_width - gap * 2.0)
                    .clamp(
                        if compact { 220.0 } else { 250.0 },
                        if compact { 300.0 } else { 380.0 },
                    );
                let remaining_width =
                    (available_width - metadata_width - controls_width - volume_width - gap * 2.0)
                        .max(0.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(metadata_width, 68.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if let Some(art) = &self.art {
                                ui.add(
                                    egui::Image::new(art)
                                        .fit_to_exact_size(egui::vec2(artwork_size, artwork_size)),
                                );
                            } else if self.loading_track {
                                skeleton_block(
                                    ui,
                                    egui::vec2(artwork_size, artwork_size),
                                    animation_phase,
                                );
                            } else {
                                logo_mark(ui, artwork_size);
                            }
                            ui.add_space(10.0);
                            let text_width = metadata_width - artwork_size - 10.0;
                            ui.vertical(|ui| {
                                if self.loading_track {
                                    skeleton_block(
                                        ui,
                                        egui::vec2(text_width * 0.86, 16.0),
                                        animation_phase + 0.15,
                                    );
                                    ui.add_space(3.0);
                                    skeleton_block(
                                        ui,
                                        egui::vec2(text_width * 0.58, 12.0),
                                        animation_phase + 0.35,
                                    );
                                    ui.add_space(5.0);
                                    skeleton_block(
                                        ui,
                                        egui::vec2(text_width * 0.74, 10.0),
                                        animation_phase + 0.55,
                                    );
                                } else {
                                    let now = self.queue.get(self.current);
                                    let title = now
                                        .map_or("Nothing playing", |track| track.title.as_str());
                                    let artist = now.map_or("", |track| track.artist.as_str());
                                    ui.add_sized(
                                        [text_width, 20.0],
                                        egui::Label::new(egui::RichText::new(title).strong())
                                            .truncate(),
                                    );
                                    ui.add_sized(
                                        [text_width, 18.0],
                                        egui::Label::new(egui::RichText::new(artist).color(muted))
                                            .truncate(),
                                    );
                                    if let Some(duration) = self
                                        .duration
                                        .filter(|duration| {
                                            self.radio.is_none() && !duration.is_zero()
                                        })
                                    {
                                        let position = self.sink.get_pos().min(duration);
                                        let progress_width = (text_width - 86.0).max(40.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(format_time(position)).small(),
                                            );
                                            if self.audio_processes.is_some() {
                                                let progress = (position.as_secs_f64()
                                                    / duration.as_secs_f64())
                                                .clamp(0.0, 1.0)
                                                    as f32;
                                                ui.add_sized(
                                                    [progress_width, 12.0],
                                                    egui::ProgressBar::new(progress),
                                                )
                                                .on_hover_text(
                                                    "Seeking is unavailable during streamed playback",
                                                );
                                            } else {
                                                if !ui.input(|i| i.pointer.primary_down()) {
                                                    self.seek_position = position.as_secs_f64();
                                                }
                                                let response = ui.add_sized(
                                                    [progress_width, 12.0],
                                                    egui::Slider::new(
                                                        &mut self.seek_position,
                                                        0.0..=duration.as_secs_f64(),
                                                    )
                                                    .show_value(false),
                                                );
                                                if response.drag_stopped() {
                                                    if let Err(e) = self.sink.try_seek(
                                                        Duration::from_secs_f64(
                                                            self.seek_position,
                                                        ),
                                                    ) {
                                                        self.status = format!("Can't seek: {e}");
                                                    }
                                                }
                                            }
                                            ui.label(
                                                egui::RichText::new(format_time(duration)).small(),
                                            );
                                        });
                                    } else if self.radio.is_some() {
                                        ui.label(egui::RichText::new("LIVE").small().color(muted));
                                    } else if self.audio_processes.is_some() {
                                        ui.label(
                                            egui::RichText::new("STREAMING").small().color(muted),
                                        );
                                    }
                                }
                            });
                        },
                    );
                    ui.add_space(gap);
                    ui.allocate_ui_with_layout(
                        egui::vec2(controls_width, 68.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                if ui
                                    .button(if compact { "Prev" } else { "Previous" })
                                    .clicked()
                                    && self.current > 0
                                {
                                    self.play(self.current - 1);
                                }
                                let play_text = if self.playing || self.radio.is_some() {
                                    "Pause"
                                } else {
                                    "Play"
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(play_text)
                                                .strong()
                                                .color(egui::Color32::BLACK),
                                        )
                                        .fill(accent),
                                    )
                                    .clicked()
                                {
                                    self.toggle_playback();
                                }
                                if ui.button("Next").clicked() {
                                    self.next();
                                }
                                ui.checkbox(
                                    &mut self.autoplay,
                                    if compact { "Auto" } else { "Autoplay similar" },
                                )
                                .on_hover_text("Autoplay similar tracks");
                            });
                        },
                    );
                    ui.add_space(remaining_width + gap);
                    ui.allocate_ui_with_layout(
                        egui::vec2(volume_width, 68.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(if compact { "VOL" } else { "VOLUME" })
                                        .small()
                                        .color(muted),
                                );
                                let response = ui.add_sized(
                                    [volume_width, 18.0],
                                    egui::Slider::new(&mut self.volume, 0.0..=1.0)
                                        .show_value(false),
                                );
                                if response.changed() {
                                    self.sink.set_volume(self.volume);
                                }
                                if response.drag_stopped() && self.radio.is_some() {
                                    self.play(self.current);
                                }
                            });
                        },
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&self.status).small().color(muted));
                    if !compact {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(
                                    "Space play/pause  •  ←/→ tracks  •  ↑/↓ volume",
                                )
                                .small()
                                .color(muted),
                            );
                        });
                    }
                });
            });

        egui::SidePanel::left("lists")
            .default_width(230.0)
            .resizable(true)
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(18, 20, 23))
                    .inner_margin(14.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    logo_mark(ui, 38.0);
                    ui.vertical(|ui| {
                        ui.heading("TinyTune");
                        ui.label(egui::RichText::new("YOUR MUSIC").small().color(muted));
                    });
                });
                ui.add_space(18.0);
                if ui
                    .selectable_label(
                        self.open.is_none() && !self.show_queue,
                        "⌂   Search results",
                    )
                    .clicked()
                {
                    self.open = None;
                    self.show_queue = false;
                }
                if ui
                    .selectable_label(self.show_queue, "≡   Up next")
                    .clicked()
                {
                    self.open = None;
                    self.show_queue = true;
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong("Your library");
                    if ui.button("+").clicked() {
                        self.new_name = "New playlist".into();
                    }
                });
                ui.add_space(6.0);
                for name in self.lists.keys() {
                    if ui
                        .selectable_label(self.open.as_ref() == Some(name), format!("♫  {name}"))
                        .clicked()
                    {
                        self.open = Some(name.clone());
                        self.show_queue = false;
                    }
                }
                ui.add_space(12.0);
                ui.add(egui::TextEdit::singleline(&mut self.new_name).hint_text("Playlist name"));
                if ui.button("Create playlist").clicked() && !self.new_name.trim().is_empty() {
                    let name = self.new_name.trim().to_string();
                    self.open = Some(name.clone());
                    self.show_queue = false;
                    self.lists.entry(name).or_default();
                    self.new_name.clear();
                    changed = true;
                }
                if let Some(name) = self.open.clone() {
                    if ui.button("Delete this playlist").clicked() {
                        self.lists.remove(&name);
                        self.open = None;
                        changed = true;
                    }
                }
            });

        if show_queue_panel {
            egui::SidePanel::right("queue")
                .default_width(265.0)
                .resizable(true)
                .frame(
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(18, 20, 23))
                        .inner_margin(14.0),
                )
                .show(ctx, |ui| {
                    ui.heading("Now playing");
                    ui.add_space(8.0);
                    if let Some(track) = self.queue.get(self.current) {
                        if let Some(art) = &self.art {
                            ui.add(egui::Image::new(art).fit_to_exact_size(egui::vec2(
                                ui.available_width(),
                                ui.available_width(),
                            )));
                        }
                        ui.add_space(8.0);
                        ui.strong(&track.title);
                        ui.label(egui::RichText::new(&track.artist).color(muted));
                    } else {
                        ui.label(
                            egui::RichText::new("Choose a song to start listening.").color(muted),
                        );
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.heading("Up next");
                        if ui.button("View queue").clicked() {
                            self.open = None;
                            self.show_queue = true;
                        }
                    });
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .show(ui, |ui| {
                            let queued: Vec<_> = self
                                .queue
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| *i != self.current)
                                .map(|(i, t)| (i, t.title.clone(), t.artist.clone()))
                                .collect();
                            for (i, title, artist) in queued {
                                if ui.button(format!("{title}\n{artist}")).clicked() {
                                    self.play(i);
                                }
                            }
                        });
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            let show_search_skeleton = self.searching && self.open.is_none() && !self.show_queue;
            let view = match &self.open {
                Some(n) => self.lists.get(n).cloned().unwrap_or_default(),
                None if self.show_queue => self.queue.clone(),
                None => self.results.clone(),
            };
            let mut act = None;
            ui.horizontal(|ui| {
                let title = if let Some(name) = &self.open {
                    name.as_str()
                } else if self.show_queue {
                    "Up next"
                } else {
                    "Discover music"
                };
                ui.heading(title);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(if show_search_skeleton {
                            "Searching…".into()
                        } else {
                            format!("{} tracks", view.len())
                        })
                        .color(muted),
                    );
                });
            });
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    if show_search_skeleton {
                        for row in 0..6 {
                            egui::Frame::group(ui.style())
                                .fill(egui::Color32::from_rgb(28, 31, 36))
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        skeleton_block(
                                            ui,
                                            egui::vec2(36.0, 36.0),
                                            animation_phase + row as f32 * 0.17,
                                        );
                                        ui.add_space(10.0);
                                        ui.vertical(|ui| {
                                            let line_width =
                                                (ui.available_width() * 0.52).clamp(120.0, 300.0);
                                            skeleton_block(
                                                ui,
                                                egui::vec2(line_width, 14.0),
                                                animation_phase + row as f32 * 0.17 + 0.2,
                                            );
                                            ui.add_space(5.0);
                                            skeleton_block(
                                                ui,
                                                egui::vec2(line_width * 0.64, 10.0),
                                                animation_phase + row as f32 * 0.17 + 0.4,
                                            );
                                        });
                                    });
                                });
                            ui.add_space(5.0);
                        }
                    } else {
                        for (i, t) in view.iter().enumerate() {
                            egui::Frame::group(ui.style())
                                .fill(egui::Color32::from_rgb(28, 31, 36))
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(egui::Button::new(
                                                egui::RichText::new("▶").color(accent),
                                            ))
                                            .clicked()
                                        {
                                            act = Some(Act::Play(i));
                                        }
                                        ui.vertical(|ui| {
                                            ui.strong(&t.title);
                                            ui.label(
                                                egui::RichText::new(&t.artist).small().color(muted),
                                            );
                                        });
                                        if let Some(seconds) = t.duration {
                                            ui.label(
                                                egui::RichText::new(format_time(
                                                    Duration::from_secs(seconds),
                                                ))
                                                .small()
                                                .color(muted),
                                            );
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if self.open.is_some()
                                                    && ui.button("Remove").clicked()
                                                {
                                                    act = Some(Act::Remove(i));
                                                }
                                                ui.menu_button("Add to playlist", |ui| {
                                                    if self.lists.is_empty() {
                                                        ui.label(
                                                        "Create a playlist in Your library first.",
                                                    );
                                                    }
                                                    for name in self.lists.keys() {
                                                        if ui.button(name).clicked() {
                                                            act = Some(Act::AddTo(
                                                                t.clone(),
                                                                name.clone(),
                                                            ));
                                                            ui.close_menu();
                                                        }
                                                    }
                                                });
                                            },
                                        );
                                    });
                                });
                            ui.add_space(5.0);
                        }
                    }
                });
            match act {
                // A search result starts a fresh queue so recommendations follow that song.
                Some(Act::Play(i)) => {
                    if self.open.is_some() || self.show_queue {
                        self.queue = view;
                        self.play(i);
                    } else {
                        self.queue = vec![view[i].clone()];
                        self.play(0);
                    }
                }
                Some(Act::AddTo(t, name)) => {
                    if let Some(list) = self.lists.get_mut(&name) {
                        list.push(t);
                        self.status = format!("Added to {name}");
                        changed = true;
                    }
                }
                Some(Act::Remove(i)) => {
                    if let Some(l) = self.open.as_ref().and_then(|n| self.lists.get_mut(n)) {
                        l.remove(i);
                        changed = true;
                    }
                }
                None => {}
            }
        });

        if changed {
            if let Err(e) = serde_json::to_string(&self.lists)
                .map_err(std::io::Error::from)
                .and_then(|s| std::fs::write(save_path(), s))
            {
                self.status = format!("Couldn't save playlists: {e}");
            }
        }
        ctx.request_repaint_after(Duration::from_millis(
            if self.searching || self.loading_track {
                50
            } else {
                200
            },
        ));
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        stop(&mut self.radio);
        self.stop_audio();
    }
}

fn logo_mark(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 10.0, egui::Color32::from_rgb(30, 210, 110));
    let center = rect.center();
    let note = egui::Color32::from_rgb(11, 18, 15);
    painter.line_segment(
        [
            center + egui::vec2(5.0, -size * 0.23),
            center + egui::vec2(5.0, size * 0.05),
        ],
        egui::Stroke::new((size * 0.09).max(2.0), note),
    );
    painter.line_segment(
        [
            center + egui::vec2(5.0, -size * 0.23),
            center + egui::vec2(size * 0.24, -size * 0.17),
        ],
        egui::Stroke::new((size * 0.09).max(2.0), note),
    );
    painter.circle_filled(center + egui::vec2(-1.0, size * 0.13), size * 0.11, note);
    painter.circle_filled(
        center + egui::vec2(size * 0.12, size * 0.08),
        size * 0.11,
        note,
    );
}

fn skeleton_block(ui: &mut egui::Ui, size: egui::Vec2, phase: f32) {
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 4.0, egui::Color32::from_gray(36));

    let shimmer_width = (size.x * 0.28).clamp(12.0, 80.0).min(size.x);
    let progress = (phase * 0.65).rem_euclid(1.0);
    let left = rect.left() - shimmer_width + progress * (rect.width() + shimmer_width);
    let shimmer = egui::Rect::from_min_size(
        egui::pos2(left, rect.top()),
        egui::vec2(shimmer_width, rect.height()),
    );
    ui.painter()
        .with_clip_rect(rect)
        .rect_filled(shimmer, 4.0, egui::Color32::from_gray(58));
}

fn format_time(time: Duration) -> String {
    let seconds = time.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn app_icon() -> egui::IconData {
    let size = 32;
    let mut rgba = vec![0; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let qx = dx.abs() - 9.0;
            let qy = dy.abs() - 9.0;
            let rounded = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) <= 5.0;
            if rounded {
                let offset = (y * size + x) * 4;
                rgba[offset..offset + 4].copy_from_slice(&[30, 210, 110, 255]);
            }
        }
    }
    for &(x, y) in &[
        (20, 8),
        (20, 9),
        (20, 10),
        (20, 11),
        (20, 12),
        (20, 13),
        (14, 17),
        (15, 17),
        (16, 17),
        (17, 16),
        (18, 16),
        (19, 16),
        (20, 16),
        (22, 15),
        (23, 15),
        (24, 15),
        (25, 15),
        (26, 15),
        (17, 18),
        (18, 18),
        (23, 17),
        (24, 17),
        (25, 17),
    ] {
        let offset = (y * size + x) * 4;
        rgba[offset..offset + 4].copy_from_slice(&[11, 18, 15, 255]);
    }
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    log("started");
    let mut stream = OutputStreamBuilder::open_default_stream()?;
    stream.log_on_drop(false);
    let sink = Sink::connect_new(stream.mixer());
    let (tx, rx) = mpsc::channel();
    // A damaged save file is kept aside instead of being overwritten.
    let lists = match std::fs::read_to_string(save_path()) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|_| {
            let _ = std::fs::rename(save_path(), save_path().with_extension("bak"));
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    };
    let (playback_mode, settings_warning) = match load_playback_mode() {
        Ok(mode) => (mode, None),
        Err(error) => (
            PlaybackMode::Streaming,
            Some(format!(
                "Couldn't load playback setting; using streaming: {error}"
            )),
        ),
    };
    let mut app = App {
        stream,
        sink,
        radio: None,
        tx,
        rx,
        results: vec![],
        queue: vec![],
        current: 0,
        job: 0,
        playing: false,
        waiting: false,
        autoplay: true,
        volume: 0.8,
        playback_mode,
        audio_processes: None,
        audio_error: None,
        lists,
        open: None,
        query: String::new(),
        new_name: String::new(),
        status: String::new(),
        searching: false,
        loading_track: false,
        show_queue: false,
        art: None,
        duration: None,
        seek_position: 0.0,
        suggestions: vec![],
        suggestion_error: None,
        suggestion_job: 0,
        suggestion_epoch: Arc::new(AtomicU64::new(0)),
    };
    app.find(false);
    if let Some(warning) = settings_warning {
        app.status = warning;
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(Arc::new(app_icon())),
        ..Default::default()
    };
    eframe::run_native("TinyTune", options, Box::new(|_| Ok(Box::new(app))))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_search_suggestions() {
        let reply: serde_json::Value = serde_json::json!(["des", ["despacito", "desire"]]);
        let parsed = parse_suggestions(&reply).unwrap();
        assert_eq!(parsed, ["despacito", "desire"]);
    }

    #[test]
    fn rejects_unexpected_suggestion_reply() {
        assert!(parse_suggestions(&serde_json::json!(["des", null])).is_err());
    }

    #[test]
    fn loads_playlists_saved_before_track_durations_were_added() {
        let track: Track = serde_json::from_value(serde_json::json!({
            "id": "song",
            "title": "Song",
            "artist": "Artist",
            "art": "",
            "url": ""
        }))
        .unwrap();
        assert_eq!(track.duration, None);
    }

    #[test]
    fn decodes_pcm_across_arbitrary_stream_chunk_boundaries() {
        let mut samples = VecDeque::new();
        let mut pending_byte = None;
        enqueue_pcm(&mut samples, &mut pending_byte, &[0x00]);
        enqueue_pcm(&mut samples, &mut pending_byte, &[0x80, 0xFF, 0x7F]);

        assert_eq!(samples.pop_front(), Some(-1.0));
        assert!(samples.pop_front().unwrap() > 0.99);
        assert!(samples.is_empty());
        assert_eq!(pending_byte, None);
    }

    #[test]
    fn playback_mode_settings_round_trip() {
        for mode in [PlaybackMode::Streaming, PlaybackMode::CappedDownload] {
            let saved = serde_json::to_string(&mode).unwrap();
            assert!(serde_json::from_str::<PlaybackMode>(&saved).unwrap() == mode);
        }
    }
}
