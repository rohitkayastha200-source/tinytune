#![cfg_attr(windows, windows_subsystem = "windows")]
use eframe::egui;
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::{Cursor, Read}, process::{Child, Command, Stdio}, sync::mpsc, thread, time::Duration};

fn home(name: &str) -> std::path::PathBuf {
    let h = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    std::path::Path::new(&h).join(name)
}

/// Firefox profile used only by tinytune.
fn profile() -> std::path::PathBuf { home("tinytune-profile") }

/// Events and errors only: never cookies or search terms.
fn log(msg: &str) {
    use std::io::Write;
    let path = home("tinytune.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) { let _ = std::fs::remove_file(&path); }
    let t = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{t} {msg}");
    }
}

fn login() -> Result<(), String> {
    std::fs::create_dir_all(profile()).map_err(|e| e.to_string())?;
    let win = r"C:\Program Files\Mozilla Firefox\firefox.exe";
    let exe = if std::path::Path::new(win).exists() { win } else { "firefox" };
    Command::new(exe).arg("-no-remote").arg("-profile").arg(profile()).arg("https://www.youtube.com")
        .spawn().map(|_| log("login window opened")).map_err(|e| format!("Firefox: {e}"))
}

fn logout() -> Result<(), String> {
    match std::fs::remove_dir_all(profile()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("Close the login Firefox first: {e}")),
        _ => { log("session removed"); Ok(()) }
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
struct Track { id: String, title: String, artist: String, art: String, url: String }

enum Msg {
    Tracks(Result<Vec<Track>, String>),
    Mix(u64, Result<Vec<Track>, String>),
    Song(u64, Result<Vec<u8>, String>),
    Art(u64, egui::ColorImage),
}

fn bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    ureq::get(url).timeout(Duration::from_secs(20)).call().map_err(|e| e.to_string())?
        .into_reader().take(5_000_000).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

fn ytdlp(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = quiet("yt-dlp");
    cmd.args(["--ignore-config", "--no-plugin-dirs", "--no-remote-components", "--no-exec", "--no-warnings"]);
    if profile().join("cookies.sqlite").exists() {
        cmd.arg("--cookies-from-browser").arg(format!("firefox:{}", profile().display()));
    }
    let out = cmd.args(args)
        .output().map_err(|e| format!("yt-dlp: {e}"))?;
    if out.status.success() && !out.stdout.is_empty() { return Ok(out.stdout); }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().last().unwrap_or("yt-dlp returned nothing").to_string();
    log(&format!("yt-dlp failed: {last}"));
    Err(last)
}

/// M4A (AAC) audio only: no video is downloaded.
fn audio(id: &str) -> Result<Vec<u8>, String> {
    let url = format!("https://music.youtube.com/watch?v={id}");
    ytdlp(&["--no-playlist", "-f", "bestaudio[ext=m4a]", "--max-filesize", "40M", "-o", "-", &url])
}

fn search(q: &str) -> Result<Vec<Track>, String> {
    let q = if q.is_empty() { "popular songs official audio" } else { q };
    entries(&["--flat-playlist", "-J", &format!("ytsearch20:{q}")])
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
    Ok(json["entries"].as_array().ok_or("unexpected reply")?.iter().map(|t| {
        let id = s(&t["id"]);
        Track {
            art: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
            title: s(&t["title"]),
            artist: s(&t["channel"]),
            id,
            url: String::new(),
        }
    }).collect())
}

/// Live stations from Radio Browser: matches the name first, then genre, then country.
fn stations(q: &str) -> Result<Vec<Track>, String> {
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").trim().to_string();
    for field in ["name", "tag", "country"] {
        let json: serde_json::Value = ureq::get("https://all.api.radio-browser.info/json/stations/search")
            .set("User-Agent", "tinytune/0.1")
            .query(field, q).query("limit", "30").query("hidebroken", "true")
            .query("order", "clickcount").query("reverse", "true")
            .timeout(Duration::from_secs(20)).call().map_err(|e| e.to_string())?
            .into_json().map_err(|e| e.to_string())?;
        let found: Vec<Track> = json.as_array().ok_or("unexpected reply")?.iter().map(|t| Track {
            id: String::new(),
            title: s(&t["name"]),
            artist: s(&t["country"]),
            art: s(&t["favicon"]),
            url: s(&t["url_resolved"]),
        }).filter(|t| t.url.starts_with("http")).collect();
        if !found.is_empty() { return Ok(found); }
    }
    Err("No stations found".into())
}

/// ffplay (part of FFmpeg) handles endless MP3, AAC and HLS streams.
fn ffplay(url: &str, volume: f32) -> Result<Child, String> {
    quiet("ffplay")
        .args(["-nodisp", "-autoexit", "-loglevel", "quiet", "-volume", &((volume * 100.0).min(100.0) as u32).to_string(), url])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map_err(|e| format!("ffplay: {e}"))
}

fn stop(radio: &mut Option<Child>) {
    if let Some(mut c) = radio.take() { let _ = c.kill(); let _ = c.wait(); }
}

/// MP4 needs the length and seek support declared, or the decoder panics.
fn decode(b: Vec<u8>) -> Result<Decoder<Cursor<Vec<u8>>>, String> {
    let len = b.len() as u64;
    Decoder::builder().with_data(Cursor::new(b)).with_byte_len(len).with_seekable(true)
        .build().map_err(|e| e.to_string())
}

fn save_path() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    std::path::Path::new(&home).join("tinytune_playlists.json")
}

enum Act { Play(usize), Add(Track), Remove(usize) }

struct App {
    stream: OutputStream, sink: Sink, radio: Option<Child>,
    tx: mpsc::Sender<Msg>, rx: mpsc::Receiver<Msg>,
    results: Vec<Track>, queue: Vec<Track>, current: usize, job: u64,
    playing: bool, waiting: bool, autoplay: bool, volume: f32,
    lists: BTreeMap<String, Vec<Track>>, open: Option<String>, target: String,
    query: String, new_name: String, status: String, show_queue: bool,
    art: Option<egui::TextureHandle>,
}

impl App {
    fn find(&mut self, live: bool) {
        let (q, tx) = (self.query.clone(), self.tx.clone());
        self.status = "Searching…".into();
        self.open = None;
        self.show_queue = false;
        thread::spawn(move || tx.send(Msg::Tracks(if live { stations(&q) } else { search(&q) })));
    }

    fn play(&mut self, i: usize) {
        let Some(t) = self.queue.get(i).cloned() else { return };
        self.current = i;
        self.job += 1;
        self.playing = false;
        self.waiting = false;
        self.art = None;
        self.sink.stop();
        stop(&mut self.radio);
        self.status = format!("Loading {}…", t.title);
        let (j, tx, art, id, url) = (self.job, self.tx.clone(), t.art.clone(), t.id.clone(), t.url.clone());
        thread::spawn(move || {
            if let Some(img) = bytes(&art).ok().and_then(|b| image::load_from_memory(&b).ok()) {
                let side = img.width().min(img.height());
                let img = img.crop_imm((img.width() - side) / 2, (img.height() - side) / 2, side, side).to_rgb8();
                let _ = tx.send(Msg::Art(j, egui::ColorImage::from_rgb([side as usize; 2], img.as_raw())));
            }
        });
        if url.is_empty() {
            let tx = self.tx.clone();
            thread::spawn(move || tx.send(Msg::Song(j, audio(&id))));
            if self.autoplay && i + 1 == self.queue.len() {
                let (tx, id) = (self.tx.clone(), t.id);
                thread::spawn(move || tx.send(Msg::Mix(j, mix(&id))));
            }
        } else {
            match ffplay(&url, self.volume) {
                Ok(c) => { self.radio = Some(c); self.status = format!("LIVE: {}", t.title); }
                Err(e) => self.status = e,
            }
        }
    }

    fn next(&mut self) {
        if self.current + 1 < self.queue.len() { self.play(self.current + 1) } else { self.waiting = true }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Tracks(Ok(t)) => { self.status = format!("{} results", t.len()); self.results = t; }
                Msg::Tracks(Err(e)) => self.status = e,
                Msg::Mix(j, Ok(found)) if j == self.job => {
                    for t in found {
                        if !self.queue.iter().any(|q| q.id == t.id) { self.queue.push(t); }
                    }
                    if self.waiting && self.current + 1 < self.queue.len() { self.play(self.current + 1); }
                }
                Msg::Mix(j, Err(e)) if j == self.job => self.status = format!("No recommendations: {e}"),
                Msg::Song(j, res) if j == self.job => match res.and_then(decode) {
                    Ok(src) => {
                        self.sink = Sink::connect_new(self.stream.mixer());
                        self.sink.set_volume(self.volume);
                        self.sink.append(src);
                        self.playing = true;
                        self.status = "Playing".into();
                    }
                    Err(e) => self.status = format!("Can't play: {e}"),
                },
                Msg::Art(j, img) if j == self.job => self.art = Some(ctx.load_texture("art", img, Default::default())),
                _ => {}
            }
        }
        if self.playing && self.sink.empty() {
            self.playing = false;
            self.next();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.receive(ctx);
        let mut changed = false;

        egui::TopBottomPanel::top("search").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.query).hint_text("Song, artist or station"));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Search songs").clicked() || enter { self.find(false); }
                if ui.button("Live radio").clicked() { self.find(true); }
                ui.separator();
                if ui.button("Log in").clicked() {
                    self.status = login().err().unwrap_or("Sign in with a spare account, then close Firefox".into());
                }
                if ui.button("Log out").clicked() {
                    self.status = logout().err().unwrap_or("Session removed from this PC".into());
                }
            });
        });

        egui::TopBottomPanel::bottom("player").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(a) = &self.art { ui.add(egui::Image::new(a).fit_to_exact_size(egui::vec2(72.0, 72.0))); }
                ui.vertical(|ui| {
                    let now = self.queue.get(self.current).map_or("Nothing playing".into(), |t| format!("{} - {}", t.title, t.artist));
                    ui.strong(now);
                    ui.horizontal(|ui| {
                        if ui.button("Prev").clicked() && self.current > 0 { self.play(self.current - 1); }
                        if ui.button("Play / Pause").clicked() {
                            if self.radio.is_some() { stop(&mut self.radio); }
                            else if self.queue.get(self.current).is_some_and(|t| !t.url.is_empty()) { self.play(self.current); }
                            else if self.sink.is_paused() { self.sink.play() } else { self.sink.pause() }
                        }
                        if ui.button("Next").clicked() { self.next(); }
                        let r = ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false).text("Volume"));
                        if r.changed() { self.sink.set_volume(self.volume); }
                        if r.drag_stopped() && self.radio.is_some() { self.play(self.current); }
                        ui.checkbox(&mut self.autoplay, "Autoplay similar");
                    });
                    ui.label(&self.status);
                });
            });
        });

        egui::SidePanel::left("lists").show(ctx, |ui| {
            if ui.button("Search results").clicked() { self.open = None; self.show_queue = false; }
            if ui.button("Up next").clicked() { self.open = None; self.show_queue = true; }
            ui.separator();
            ui.strong("Playlists");
            for name in self.lists.keys() {
                if ui.selectable_label(self.open.as_ref() == Some(name), name).clicked() {
                    self.open = Some(name.clone());
                    self.target = name.clone();
                }
            }
            ui.add(egui::TextEdit::singleline(&mut self.new_name).hint_text("New playlist").desired_width(120.0));
            if ui.button("Create").clicked() && !self.new_name.trim().is_empty() {
                self.target = self.new_name.trim().to_string();
                self.lists.entry(self.target.clone()).or_default();
                self.new_name.clear();
                changed = true;
            }
            if let Some(name) = self.open.clone() {
                if ui.button("Delete this playlist").clicked() {
                    self.lists.remove(&name);
                    self.open = None;
                    self.target.clear();
                    changed = true;
                }
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let view = match &self.open {
                Some(n) => self.lists.get(n).cloned().unwrap_or_default(),
                None if self.show_queue => self.queue.clone(),
                None => self.results.clone(),
            };
            let mut act = None;
            if !self.target.is_empty() { ui.label(format!("\"+\" adds to: {}", self.target)); }
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for (i, t) in view.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.button("▶").clicked() { act = Some(Act::Play(i)); }
                        if ui.button("+").clicked() { act = Some(Act::Add(t.clone())); }
                        if self.open.is_some() && ui.button("x").clicked() { act = Some(Act::Remove(i)); }
                        ui.label(format!("{} - {}", t.title, t.artist));
                    });
                }
            });
            match act {
                // A search result starts a fresh queue so recommendations follow that song.
                Some(Act::Play(i)) => {
                    if self.open.is_some() || self.show_queue { self.queue = view; self.play(i); }
                    else { self.queue = vec![view[i].clone()]; self.play(0); }
                }
                Some(Act::Add(t)) => match self.lists.get_mut(&self.target) {
                    Some(l) => { l.push(t); changed = true; }
                    None => self.status = "Create or select a playlist first".into(),
                },
                Some(Act::Remove(i)) => {
                    if let Some(l) = self.open.as_ref().and_then(|n| self.lists.get_mut(n)) { l.remove(i); changed = true; }
                }
                None => {}
            }
        });

        if changed {
            if let Err(e) = serde_json::to_string(&self.lists).map_err(std::io::Error::from).and_then(|s| std::fs::write(save_path(), s)) {
                self.status = format!("Couldn't save playlists: {e}");
            }
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        stop(&mut self.radio);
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
    let mut app = App {
        stream, sink, radio: None, tx, rx, results: vec![], queue: vec![], current: 0, job: 0,
        playing: false, waiting: false, autoplay: true, volume: 0.8, lists, open: None,
        target: String::new(), query: String::new(), new_name: String::new(),
        status: String::new(), show_queue: false, art: None,
    };
    app.find(false);
    eframe::run_native("tinytune", Default::default(), Box::new(|_| Ok(Box::new(app))))?;
    Ok(())
}
