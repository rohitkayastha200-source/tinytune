#![cfg_attr(windows, windows_subsystem = "windows")]
use eframe::egui::{self, pos2, vec2, Color32, RichText, Sense, Stroke};
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink, Source};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

const PRELOAD: usize = 2;
const PREVIOUS_TRACKS: usize = 2;
const DISK_LIMIT: u64 = 500 * 1024 * 1024;
const ART_LIMIT: usize = 200;
const ART_REQUESTS: usize = 4;
const ARTWORK_SIDE: u32 = 128;
const PLAYER_HEIGHT: f32 = 124.0;
const PLAYER_MIN_SCALE: f32 = 0.74;
const ROW_HEIGHT: f32 = 52.0;
const ACCENT: Color32 = Color32::from_rgb(55, 190, 116);
const MUTED: Color32 = Color32::from_rgb(167, 175, 182);
const CARD: Color32 = Color32::from_rgb(32, 35, 40);
const BAR: Color32 = Color32::from_rgb(24, 27, 31);
const SIDE: Color32 = Color32::from_rgb(22, 25, 29);

// ---------------------------------------------------------------- files

fn home(name: &str) -> PathBuf {
    let h = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .unwrap_or_default();
    Path::new(&h).join(name)
}

/// Events and errors only: never search terms.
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

fn spawn_detached(job: impl FnOnce() + Send + 'static) {
    drop(thread::spawn(job));
}

fn safe_filename_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        let ch = if ch.is_control() || "<>:/\\|?*\"".contains(ch) {
            '_'
        } else {
            ch
        };
        if out.encode_utf16().count() + ch.len_utf16() > 80 {
            break;
        }
        out.push(ch);
    }
    let out = out.trim().trim_end_matches('.').trim();
    if out.is_empty() {
        return "track".into();
    }
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| ('1'..='9').contains(&c));
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) {
        format!("_{out}")
    } else {
        out.into()
    }
}

// ---------------------------------------------------------------- disk cache

fn cache_dir() -> PathBuf {
    home("tinytune-cache")
}

fn files_in(dir: &Path) -> impl Iterator<Item = (PathBuf, std::fs::Metadata)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .filter(|(_, m)| m.is_file())
}

/// A download that is still being written.
fn is_partial(path: &Path) -> bool {
    path.to_string_lossy().contains(".tmp.")
}

/// Removes the least recently played songs until the cache fits.
fn trim_cache(dir: &Path, limit: u64, keep: Option<&Path>) {
    let mut files: Vec<_> = files_in(dir)
        .filter(|(p, _)| !is_partial(p))
        .map(|(p, m)| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), p))
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    for (_, size, path) in files {
        if total <= limit {
            break;
        }
        if keep != Some(path.as_path()) && std::fs::remove_file(&path).is_ok() {
            total -= size;
        }
    }
}

/// At startup: drop unfinished downloads and files from older cache formats.
fn prune_cache() {
    for (path, _) in files_in(&cache_dir()) {
        if is_partial(&path) || path.extension().is_none_or(|e| e != "m4a") {
            let _ = std::fs::remove_file(path);
        }
    }
    trim_cache(&cache_dir(), DISK_LIMIT, None);
}

fn clear_cache() {
    for (path, _) in files_in(&cache_dir()) {
        if !is_partial(&path) {
            if let Err(e) = std::fs::remove_file(path) {
                log(&format!("Couldn't clear a cache file: {e}"));
            }
        }
    }
}

// ---------------------------------------------------------------- yt-dlp

fn quiet(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}

fn ytdlp(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = quiet("yt-dlp")
        .args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-remote-components",
            "--no-exec",
            "--no-warnings",
            "--no-progress",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("yt-dlp: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(err.lines().last().unwrap_or("yt-dlp failed").to_string())
}

fn watch_url(id: &str) -> String {
    format!("https://music.youtube.com/watch?v={id}")
}

/// Returns the cached audio file, downloading it first if needed. The original
/// AAC stream is kept as it is: no re-encoding, smaller files, correct length.
fn fetch(id: &str) -> Result<PathBuf, String> {
    let name = safe_filename_component(id);
    let path = cache_dir().join(format!("{name}.m4a"));
    if path.is_file() {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        return Ok(path);
    }
    std::fs::create_dir_all(cache_dir()).map_err(|e| format!("Cache folder: {e}"))?;
    let raw = cache_dir().join(format!("{name}.tmp.src.m4a"));
    let part = cache_dir().join(format!("{name}.tmp.m4a"));
    let download = (|| {
        ytdlp(&[
            "--no-playlist",
            "--no-part",
            "--force-overwrites",
            "--fixup",
            "never",
            "-f",
            "bestaudio[ext=m4a]/best[ext=mp4]",
            "-o",
            &raw.to_string_lossy(),
            &watch_url(id),
        ])?;
        // YouTube serves fragmented MP4, which the decoder can't seek or measure.
        // Remuxing it fixes both without re-encoding.
        let remuxed = quiet("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
            .arg(&raw)
            .args(["-map", "0:a:0", "-c", "copy"])
            .arg(&part)
            .status()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        if !remuxed.success() {
            return Err("ffmpeg couldn't read the downloaded audio".into());
        }
        std::fs::rename(&part, &path).map_err(|e| format!("Cache file: {e}"))
    })();
    let _ = std::fs::remove_file(&raw);
    if download.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    download?;
    trim_cache(&cache_dir(), DISK_LIMIT, Some(&path));
    Ok(path)
}

fn save_mp3(track: &Track) -> Result<(), String> {
    let downloads = home("Downloads");
    std::fs::create_dir_all(&downloads).map_err(|e| format!("Downloads folder: {e}"))?;
    let base = format!(
        "{} - {} [{}]",
        safe_filename_component(&track.artist),
        safe_filename_component(&track.title),
        safe_filename_component(&track.id)
    );
    let mut output = downloads.join(format!("{base}.mp3"));
    for n in 2.. {
        if !output.exists() {
            break;
        }
        output = downloads.join(format!("{base} ({n}).mp3"));
    }
    ytdlp(&[
        "--no-playlist",
        "-f",
        "bestaudio/best",
        "--extract-audio",
        "--audio-format",
        "mp3",
        "--audio-quality",
        "0",
        "--parse-metadata",
        "channel:%(artist)s",
        "--embed-metadata",
        "--embed-thumbnail",
        "--convert-thumbnails",
        "jpg",
        "-o",
        &output.to_string_lossy(),
        &watch_url(&track.id),
    ])?;
    if output.is_file() {
        Ok(())
    } else {
        Err("yt-dlp finished without creating the MP3 file".into())
    }
}

// ---------------------------------------------------------------- search

#[derive(Clone, Default, Serialize, Deserialize)]
struct Track {
    id: String,
    title: String,
    artist: String,
    art: String,
    url: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    album_id: String,
    #[serde(default)]
    duration: Option<u64>,
}

impl Track {
    fn is_radio(&self) -> bool {
        !self.url.is_empty()
    }
    fn art_key(&self) -> &str {
        if self.id.is_empty() {
            &self.art
        } else {
            &self.id
        }
    }
}

/// One page of tracks, plus the token for the next page.
type Page = (Vec<Track>, Option<String>);

struct SearchAlbum {
    id: String,
    title: String,
    artist: String,
    art: String,
}

struct SearchResults {
    album: Option<SearchAlbum>,
    album_tracks: Vec<Track>,
    results: Vec<Track>,
    next: Option<String>,
}

fn album_candidate<'a>(query: &str, tracks: &'a [Track]) -> Option<&'a Track> {
    if query.trim().is_empty() {
        None
    } else {
        tracks
            .first()
            .filter(|track| !track.album_id.is_empty() && !track.album.trim().is_empty())
    }
}

/// YouTube Music's own web API: clean song, artist and album names, and paging.
fn music_api(endpoint: &str, query: &[(&str, &str)], mut body: Value) -> Result<Value, String> {
    body["context"] = json!({"client": {
        "clientName": "WEB_REMIX", "clientVersion": "1.20250101.01.00", "hl": "en"
    }});
    let mut request = ureq::post(&format!("https://music.youtube.com/youtubei/v1/{endpoint}"))
        .set("Origin", "https://music.youtube.com")
        .set("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_secs(15));
    for (key, value) in query {
        request = request.query(key, value);
    }
    request
        .send_json(body)
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())
}

/// Every value stored under `key`, at any depth.
fn find_all<'a>(value: &'a Value, key: &str, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    found.push(v);
                } else {
                    find_all(v, key, found);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| find_all(v, key, found)),
        _ => {}
    }
}

fn parse_time(text: &str) -> Option<u64> {
    if !text.contains(':') {
        return None;
    }
    text.split(':').try_fold(0u64, |total, part| {
        total
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)
    })
}

fn text_of(runs: &Value) -> String {
    let runs = runs.as_array().map_or(&[][..], Vec::as_slice);
    runs.iter().filter_map(|r| r["text"].as_str()).collect()
}

fn artwork_url(thumbs: &Value) -> &str {
    let thumbnails = thumbs.as_array().map_or(&[][..], Vec::as_slice);
    let min_side = u64::from(ARTWORK_SIDE);
    thumbnails
        .iter()
        .filter(|t| {
            t["width"].as_u64().is_some_and(|w| w >= min_side)
                && t["height"].as_u64().is_some_and(|h| h >= min_side)
        })
        .min_by_key(|t| {
            t["width"]
                .as_u64()
                .unwrap_or(u64::MAX)
                .saturating_mul(t["height"].as_u64().unwrap_or(u64::MAX))
        })
        .or_else(|| thumbnails.last())
        .and_then(|t| t["url"].as_str())
        .unwrap_or("")
}

/// Builds a track from a title and a "Artist • Album • 3:20" byline.
fn track_from(id: &Value, title: String, byline: &Value, thumbs: &Value) -> Option<Track> {
    let id = id.as_str()?.to_string();
    let runs = byline.as_array().map_or(&[][..], Vec::as_slice);
    let texts = runs.iter().filter_map(|r| r["text"].as_str());
    let mut artist: String = texts.clone().take_while(|t| t.trim() != "•").collect();
    // A row with no artist starts with its length.
    if parse_time(&artist).is_some() {
        artist.clear();
    }
    let album = runs.iter().find(|r| {
        r["navigationEndpoint"]["browseEndpoint"]["browseId"]
            .as_str()
            .is_some_and(|b| b.starts_with("MPRE"))
    });
    let album_id = album
        .and_then(|r| r["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str())
        .unwrap_or("");
    (!title.is_empty()).then(|| Track {
        id,
        title,
        artist,
        album: album.and_then(|r| r["text"].as_str()).unwrap_or("").into(),
        album_id: album_id.into(),
        duration: texts.filter_map(parse_time).next(),
        art: artwork_url(thumbs).into(),
        url: String::new(),
    })
}

fn parse_page(reply: &Value) -> Page {
    let mut items = Vec::new();
    find_all(reply, "musicResponsiveListItemRenderer", &mut items);
    let mut tracks: Vec<Track> = items
        .iter()
        .filter_map(|item| {
            let column = |i: usize| {
                &item["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
            };
            let mut byline = column(1).clone();
            let mut length = Vec::new();
            find_all(&item["fixedColumns"], "runs", &mut length);
            if let (Some(all), Some(extra)) = (byline.as_array_mut(), length.first()) {
                // Without a separator the length is read as part of the artist.
                all.push(json!({"text": " • "}));
                all.extend(extra.as_array().into_iter().flatten().cloned());
            }
            track_from(
                &item["playlistItemData"]["videoId"],
                text_of(column(0)),
                &byline,
                &item["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"],
            )
        })
        .collect();
    let mut panel = Vec::new();
    find_all(reply, "playlistPanelVideoRenderer", &mut panel);
    tracks.extend(panel.iter().filter_map(|item| {
        let mut track = track_from(
            &item["videoId"],
            text_of(&item["title"]["runs"]),
            &item["longBylineText"]["runs"],
            &item["thumbnail"]["thumbnails"],
        )?;
        track.duration = parse_time(&text_of(&item["lengthText"]["runs"]));
        Some(track)
    }));
    let mut tokens = Vec::new();
    find_all(reply, "nextContinuationData", &mut tokens);
    let next = tokens.first().and_then(|t| t["continuation"].as_str());
    (tracks, next.map(str::to_string))
}

/// Plain yt-dlp listing, used if the web API stops answering. It has no albums.
fn ytdlp_list(url: &str) -> Result<Vec<Track>, String> {
    let out = ytdlp(&["--flat-playlist", "--playlist-end", "25", "-J", url])?;
    let reply: Value = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    Ok(reply["entries"]
        .as_array()
        .ok_or("unexpected reply")?
        .iter()
        .map(|t| Track {
            id: s(&t["id"]),
            title: s(&t["title"]),
            artist: s(&t["channel"]).trim_end_matches(" - Topic").into(),
            art: format!("https://i.ytimg.com/vi/{}/default.jpg", s(&t["id"])),
            duration: t["duration"].as_u64(),
            ..Track::default()
        })
        .filter(|t| !t.id.is_empty() && !t.title.is_empty())
        .collect())
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn unique_tracks(mut tracks: Vec<Track>) -> Vec<Track> {
    let (mut ids, mut songs) = (HashSet::new(), HashSet::new());
    tracks.retain(|track| ids.insert(track.art_key().to_owned()) && songs.insert(song_key(track)));
    tracks
}

/// Lowercase words without punctuation. Works for non-Latin scripts too.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| c.is_whitespace() || c.is_ascii_punctuation() || "–—“”•·।".contains(c))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// The same song is often listed twice under different ids.
fn song_key(track: &Track) -> String {
    format!(
        "{}|{}",
        words(&track.title).join(" "),
        words(&track.artist).join(" ")
    )
}

/// Splits "Song (Live) [Remix]" or "Song - Acoustic" into the name and the extras.
fn split_title(title: &str) -> (&str, &str) {
    let end = [" (", " [", " - "]
        .iter()
        .filter_map(|mark| title.find(mark))
        .min()
        .unwrap_or(title.len());
    title.split_at(end)
}

/// Versions that are pushed down unless the search asks for them.
const VARIANTS: [&str; 14] = [
    "karaoke", "instrumental", "cover", "remix", "live", "slowed", "reverb", "sped", "nightcore",
    "lofi", "mashup", "8d", "tribute", "acoustic",
];

/// How well a song matches the search. Higher is better.
fn relevance(query: &[String], track: &Track) -> i32 {
    let (name, extras) = split_title(&track.title);
    let (name, title) = (words(name), words(&track.title));
    let (artist, album) = (words(&track.artist), words(&track.album));
    let found = |list: &[String], word: &String| list.contains(word);
    let mut score = 0;
    let mut matched = 0;
    for word in query {
        if found(&title, word) || found(&artist, word) {
            matched += 1;
            score += 10;
        } else if title.iter().chain(&artist).any(|w| w.starts_with(word.as_str())) {
            score += 5;
        } else if found(&album, word) {
            score += 3;
        }
    }
    if matched == query.len() {
        score += 40;
    }
    // The whole search is the song or the artist, or names both.
    let names_both = !name.is_empty()
        && name.iter().all(|w| found(query, w))
        && artist.iter().any(|w| found(query, w));
    if names_both || name == query || title == query || artist == query {
        score += 60;
    }
    let mut unwanted = words(extras);
    unwanted.extend(artist.into_iter().filter(|w| w == "karaoke" || w == "tribute"));
    if unwanted
        .iter()
        .any(|w| VARIANTS.contains(&w.as_str()) && !found(query, w))
    {
        score -= 30;
    }
    score
}

/// Best matches first. Ties keep the order YouTube Music returned.
fn rank_tracks(query: &str, mut tracks: Vec<Track>) -> Vec<Track> {
    let query = words(query);
    if !query.is_empty() {
        tracks.sort_by_cached_key(|track| std::cmp::Reverse(relevance(&query, track)));
    }
    unique_tracks(tracks)
}

fn filter_related_tracks(
    tracks: Vec<Track>,
    current_id: &str,
    album_tracks: &[Track],
) -> Vec<Track> {
    let mut seen: HashSet<String> = album_tracks
        .iter()
        .map(|track| track.art_key().to_owned())
        .collect();
    seen.insert(current_id.to_owned());
    tracks
        .into_iter()
        .filter(|track| seen.insert(track.art_key().to_owned()))
        .collect()
}

fn search_album(track: &Track) -> Result<Option<(SearchAlbum, Vec<Track>)>, String> {
    if track.album_id.is_empty() || track.album.trim().is_empty() {
        return Ok(None);
    }
    let body = json!({"browseId": track.album_id});
    let reply = music_api("browse", &[], body)?;
    let artwork = album_artwork(&reply).unwrap_or(&track.art).to_string();
    let (mut tracks, _) = parse_page(&reply);
    if tracks.is_empty() {
        return Ok(None);
    }
    let name = words(&track.title);
    if !tracks
        .iter()
        .any(|item| item.id == track.id || words(&item.title) == name)
    {
        tracks.push(track.clone());
    }
    for item in &mut tracks {
        // Album pages usually leave these out of each row.
        if item.artist.is_empty() {
            item.artist.clone_from(&track.artist);
        }
        item.album.clone_from(&track.album);
        item.album_id.clone_from(&track.album_id);
        if item.art.is_empty() {
            item.art.clone_from(&artwork);
        }
    }
    let tracks = unique_album_tracks(tracks);
    Ok(Some((
        SearchAlbum {
            id: track.album_id.clone(),
            title: track.album.clone(),
            artist: track.artist.clone(),
            art: artwork,
        },
        tracks,
    )))
}

fn album_artwork(reply: &Value) -> Option<&str> {
    for renderer in [
        "musicResponsiveHeaderRenderer",
        "musicDetailHeaderRenderer",
        "musicImmersiveHeaderRenderer",
    ] {
        let mut headers = Vec::new();
        find_all(reply, renderer, &mut headers);
        for header in headers {
            let mut thumbnails = Vec::new();
            find_all(header, "thumbnails", &mut thumbnails);
            if let Some(url) = thumbnails
                .iter()
                .map(|items| artwork_url(items))
                .find(|url| !url.is_empty())
            {
                return Some(url);
            }
        }
    }
    None
}

fn unique_album_tracks(mut tracks: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::new();
    tracks.retain(|track| seen.insert(track.art_key().to_owned()));
    tracks
}

fn search(query: &str) -> Result<SearchResults, String> {
    let explicit_query = !query.trim().is_empty();
    let query = if !explicit_query {
        "popular songs"
    } else {
        query.trim()
    };
    // "params" restricts the results to songs.
    let body = json!({"query": query, "params": "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D"});
    let (tracks, next) = match music_api("search", &[], body).map(|reply| parse_page(&reply)) {
        Ok(page) if !page.0.is_empty() => page,
        other => {
            log(&format!("Music search unavailable: {:?}", other.err()));
            let url = format!(
                "https://music.youtube.com/search?q={}",
                percent_encode(query)
            );
            (ytdlp_list(&url)?, None)
        }
    };
    let results = rank_tracks(if explicit_query { query } else { "" }, tracks);
    let album_result =
        album_candidate(if explicit_query { query } else { "" }, &results).and_then(|track| {
            match search_album(track) {
                Ok(album) => album,
                Err(error) => {
                    log(&format!("Couldn't load searched song's album: {error}"));
                    None
                }
            }
        });
    let (album, album_tracks) = album_result
        .map(|(album, tracks)| (Some(album), tracks))
        .unwrap_or_default();
    Ok(SearchResults {
        album,
        album_tracks,
        results,
        next,
    })
}

fn search_more(search: &str, token: &str) -> Result<Page, String> {
    let query = [("ctoken", token), ("continuation", token), ("type", "next")];
    let (tracks, next) = parse_page(&music_api("search", &query, json!({}))?);
    Ok((rank_tracks(search, tracks), next))
}

/// YouTube's own "Mix" list for a song is the recommendation source.
fn mix(id: &str) -> Result<Vec<Track>, String> {
    let body = json!({"videoId": id, "playlistId": format!("RDAMVM{id}"), "isAudioOnly": true});
    match music_api("next", &[], body).map(|reply| parse_page(&reply).0) {
        Ok(tracks) if !tracks.is_empty() => Ok(tracks),
        _ => ytdlp_list(&format!("{}&list=RD{id}", watch_url(id))),
    }
}

fn suggestions(q: &str) -> Result<Vec<String>, String> {
    let reply: Value = ureq::get("https://suggestqueries.google.com/complete/search")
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

fn parse_suggestions(reply: &Value) -> Result<Vec<String>, String> {
    Ok(reply[1]
        .as_array()
        .ok_or("unexpected suggestions reply")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .take(6)
        .collect())
}

/// Live stations from Radio Browser: matches the name first, then genre, then
/// country. Several servers are tried because any one of them can be down.
fn stations(q: &str) -> Result<Page, String> {
    let s = |v: &Value| v.as_str().unwrap_or("").trim().to_string();
    let mut error = "No stations found".to_string();
    for server in ["de1", "de2", "fi1", "all"] {
        for field in ["name", "tag", "country"] {
            let url = format!("https://{server}.api.radio-browser.info/json/stations/search");
            let reply: Result<Value, String> = ureq::get(&url)
                .set("User-Agent", "tinytune/0.1")
                .query(field, q)
                .query("limit", "60")
                .query("hidebroken", "true")
                .query("order", "clickcount")
                .query("reverse", "true")
                .timeout(Duration::from_secs(10))
                .call()
                .map_err(|e| e.to_string())
                .and_then(|r| r.into_json().map_err(|e| e.to_string()));
            let reply = match reply {
                Ok(reply) => reply,
                Err(e) => {
                    error = format!("Radio directory unreachable: {e}");
                    break;
                }
            };
            let found: Vec<Track> = reply
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| Track {
                    title: s(&t["name"]),
                    artist: s(&t["country"]),
                    art: s(&t["favicon"]),
                    url: s(&t["url_resolved"]),
                    ..Track::default()
                })
                .filter(|t| t.url.starts_with("http"))
                .collect();
            if !found.is_empty() {
                return Ok((found, None));
            }
        }
    }
    Err(error)
}

// ---------------------------------------------------------------- live radio

/// PCM decoded by ffmpeg, so radio plays through the same output as songs
/// (live volume control, and MP3, AAC, Ogg and HLS streams all work).
struct Live {
    rx: mpsc::Receiver<Vec<f32>>,
    buffer: std::vec::IntoIter<f32>,
    silence_remaining: u8,
}

impl Iterator for Live {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        loop {
            if let Some(sample) = self.buffer.next() {
                return Some(sample);
            }
            if self.silence_remaining > 0 {
                self.silence_remaining -= 1;
                return Some(0.0);
            }
            self.buffer = match self.rx.try_recv() {
                Ok(chunk) => chunk.into_iter(),
                // Still buffering: one silent stereo frame, never block or allocate.
                Err(mpsc::TryRecvError::Empty) => {
                    self.silence_remaining = 1;
                    return Some(0.0);
                }
                Err(mpsc::TryRecvError::Disconnected) => return None,
            };
        }
    }
}

impl Source for Live {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        2
    }
    fn sample_rate(&self) -> u32 {
        44_100
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

fn open_radio(url: &str) -> Result<(Child, Live), String> {
    let mut child = quiet("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "quiet",
            "-rw_timeout",
            "15000000",
            "-i",
            url,
        ])
        .args(["-vn", "-f", "s16le", "-ac", "2", "-ar", "44100", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let mut out = child.stdout.take().ok_or("ffmpeg gave no output")?;
    let (tx, rx) = mpsc::sync_channel(256);
    spawn_detached(move || {
        let mut raw = [0; 8192];
        while out.read_exact(&mut raw).is_ok() {
            let chunk = raw
                .chunks_exact(2)
                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
                .collect();
            if tx.send(chunk).is_err() {
                break;
            }
        }
    });
    let live = Live {
        rx,
        buffer: Vec::new().into_iter(),
        silence_remaining: 0,
    };
    Ok((child, live))
}

// ---------------------------------------------------------------- app state

enum Msg {
    Search(u64, Result<SearchResults, String>),
    Related(u64, String, Result<Vec<Track>, String>),
    Page(u64, bool, Result<Page, String>),
    Suggestions(u64, Result<Vec<String>, String>),
    Mix(String, Result<Vec<Track>, String>),
    Ready(String, Result<PathBuf, String>),
    Saved(Result<(), String>),
    Art(String, Option<egui::ColorImage>),
    Command(Cmd),
}

/// Actions shared by in-window keys and system-wide shortcuts.
#[derive(Clone, Copy)]
enum Cmd {
    Toggle,
    Previous,
    Next,
    Volume(f32),
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Discover,
    Queue,
    Playlist,
}

/// The lists on the discovery screen.
#[derive(Clone, Copy, PartialEq)]
enum Section {
    Results,
    Album,
    Related,
}

/// One line of the track list.
#[derive(Clone, Copy)]
enum Row {
    AlbumHeader,
    Heading(&'static str),
    Track(Section, usize),
    More,
}

#[derive(Clone, Copy, PartialEq)]
enum PlaylistSort {
    Song,
    Artist,
    Album,
}

impl PlaylistSort {
    fn label(self) -> &'static str {
        match self {
            Self::Song => "Song name",
            Self::Artist => "Artist",
            Self::Album => "Album",
        }
    }
}

struct App {
    output: OutputStream,
    sink: Sink,
    radio: Option<Child>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    _hotkeys: Option<GlobalHotKeyManager>,
    results: Vec<Track>,
    queue: Vec<Track>,
    queued_keys: HashSet<String>,
    current: usize,
    shuffle_restore: Option<Vec<Track>>,
    playlist_queue: Option<String>,
    lists: BTreeMap<String, Vec<Track>>,
    open: String,
    view: View,
    window_centered: bool,
    shuffle_entire_playlist: bool,
    playing: bool,
    waiting_for_mix: bool,
    autoplay: bool,
    volume: f32,
    duration: Option<Duration>,
    seek_position: f64,
    /// Songs being downloaded right now.
    loading: HashSet<String>,
    /// The current song starts as soon as its download finishes.
    pending: bool,
    query: String,
    search_query: String,
    suggestions: Vec<String>,
    suggestion_job: u64,
    suggestion_due: Option<Instant>,
    search_job: u64,
    searching: bool,
    next_page: Option<String>,
    search_album: Option<SearchAlbum>,
    album_tracks: Vec<Track>,
    album_open: bool,
    related: Vec<Track>,
    /// The discovery list the current song was picked from.
    source: Section,
    related_job: u64,
    related_for: Option<String>,
    new_name: Option<String>,
    artwork: BTreeMap<String, Option<egui::TextureHandle>>,
    artwork_order: VecDeque<String>,
    artwork_pending: HashSet<String>,
    saving: bool,
    error: Option<(String, Instant)>,
}

fn shuffle<T>(items: &mut [T], mut state: u64) {
    state |= 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state as usize) % (i + 1));
    }
}

fn sort_tracks(tracks: &mut [Track], by: PlaylistSort) {
    tracks.sort_by_cached_key(|track| match by {
        PlaylistSort::Song => track.title.to_lowercase(),
        PlaylistSort::Artist => track.artist.to_lowercase(),
        PlaylistSort::Album => track.album.to_lowercase(),
    });
}

fn toggle_shuffle_queue(
    queue: &mut Vec<Track>,
    current: usize,
    restore: &mut Option<Vec<Track>>,
    playlist: Option<&[Track]>,
    entire_playlist: bool,
    state: u64,
) -> bool {
    if let Some(default_upcoming) = restore.take() {
        queue.truncate(current.saturating_add(1).min(queue.len()));
        queue.extend(default_upcoming);
        return false;
    }

    let current_end = current.saturating_add(1).min(queue.len());
    let default_upcoming = queue[current_end..].to_vec();
    if let (Some(now_key), Some(playlist)) = (
        queue.get(current).map(|now| now.art_key().to_owned()),
        playlist,
    ) {
        if entire_playlist || default_upcoming.is_empty() {
            let mut skipped_current = false;
            let playlist_upcoming = playlist
                .iter()
                .filter(|track| {
                    if !skipped_current && track.art_key() == now_key {
                        skipped_current = true;
                        false
                    } else {
                        true
                    }
                })
                .cloned()
                .collect::<Vec<_>>();
            if entire_playlist {
                queue.truncate(current_end);
            }
            queue.extend(playlist_upcoming);
        }
    }
    *restore = Some(default_upcoming);
    shuffle(&mut queue[current_end..], state);
    true
}

fn tracks_after_current(tracks: &[Track], current_key: &str) -> Vec<Track> {
    let Some(index) = tracks
        .iter()
        .position(|track| track.art_key() == current_key)
    else {
        return tracks.to_vec();
    };
    tracks[index + 1..]
        .iter()
        .chain(&tracks[..index])
        .cloned()
        .collect()
}

fn trim_queue_history(queue: &mut Vec<Track>, current: &mut usize) {
    let discard = current.saturating_sub(PREVIOUS_TRACKS);
    if discard > 0 {
        queue.drain(..discard);
        *current -= discard;
    }
}

fn seed() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .map_or(1, |d| d.as_nanos() as u64)
}

fn load_artwork(url: &str) -> Option<egui::ColorImage> {
    let mut data = Vec::new();
    ureq::get(url)
        .timeout(Duration::from_secs(20))
        .call()
        .ok()?
        .into_reader()
        .take(5_000_000)
        .read_to_end(&mut data)
        .ok()?;
    let image = image::load_from_memory(&data).ok()?;
    let side = image.width().min(image.height()).min(ARTWORK_SIDE);
    let image = image.resize_to_fill(side, side, image::imageops::FilterType::Triangle);
    Some(egui::ColorImage::from_rgb(
        [side as usize; 2],
        image.to_rgb8().as_raw(),
    ))
}

fn cached_artwork<'a>(
    artwork: &'a mut BTreeMap<String, Option<egui::TextureHandle>>,
    order: &mut VecDeque<String>,
    pending: &mut HashSet<String>,
    tx: &mpsc::Sender<Msg>,
    key: &str,
    url: &str,
) -> Option<&'a egui::TextureHandle> {
    if let Some(position) = order.iter().position(|cached| cached == key) {
        if let Some(cached) = order.remove(position) {
            order.push_back(cached);
        }
    }
    if !url.is_empty()
        && !artwork.contains_key(key)
        && pending.len() < ART_REQUESTS
        && pending.insert(key.to_string())
    {
        let (key, url, tx) = (key.to_string(), url.to_string(), tx.clone());
        spawn_detached(move || {
            let _ = tx.send(Msg::Art(key, load_artwork(&url)));
        });
    }
    artwork.get(key).and_then(Option::as_ref)
}

/// Album art in a fixed square, or a placeholder while there is none.
fn cover(
    ui: &mut egui::Ui,
    artwork: &mut BTreeMap<String, Option<egui::TextureHandle>>,
    order: &mut VecDeque<String>,
    pending: &mut HashSet<String>,
    tx: &mpsc::Sender<Msg>,
    track: Option<&Track>,
    side: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    let cached = track.and_then(|track| {
        cached_artwork(
            artwork,
            order,
            pending,
            tx,
            track.art_key(),
            &track.art,
        )
    });
    match cached {
        Some(art) => egui::Image::new(art).corner_radius(6).paint_at(ui, rect),
        None => {
            ui.painter().rect_filled(rect, 6.0, Color32::from_gray(48));
            paint_icon(ui.painter(), rect.shrink(side * 0.25), Icon::Music, MUTED);
        }
    }
    response
}

fn album_cover(
    ui: &mut egui::Ui,
    artwork: &mut BTreeMap<String, Option<egui::TextureHandle>>,
    order: &mut VecDeque<String>,
    pending: &mut HashSet<String>,
    tx: &mpsc::Sender<Msg>,
    album: &SearchAlbum,
    side: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    match cached_artwork(
        artwork,
        order,
        pending,
        tx,
        &album.id,
        &album.art,
    ) {
        Some(art) => egui::Image::new(art).corner_radius(6).paint_at(ui, rect),
        None => {
            ui.painter().rect_filled(rect, 6.0, Color32::from_gray(48));
            paint_icon(ui.painter(), rect.shrink(side * 0.25), Icon::Music, MUTED);
        }
    }
    response
}

fn queue_entry(
    ui: &mut egui::Ui,
    artwork: &mut BTreeMap<String, Option<egui::TextureHandle>>,
    order: &mut VecDeque<String>,
    pending: &mut HashSet<String>,
    tx: &mpsc::Sender<Msg>,
    track: &Track,
    art_only: bool,
) -> bool {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 62.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(vec2(width, 62.0));
            if art_only {
                ui.add_space(((width - 54.0) / 2.0).max(0.0));
            }
            let mut clicked = cover(ui, artwork, order, pending, tx, Some(track), 54.0)
                .on_hover_text(&track.title)
                .clicked();
            if !art_only {
                ui.vertical(|ui| {
                    ui.add_space(12.0);
                    for text in [
                        RichText::new(&track.title).strong(),
                        RichText::new(&track.artist).color(MUTED),
                    ] {
                        let label = egui::Label::new(text).truncate().sense(Sense::click());
                        clicked |= ui.add(label).clicked();
                    }
                });
            }
            clicked
        },
    )
    .inner
}

impl App {
    fn new(output: OutputStream, lists: BTreeMap<String, Vec<Track>>) -> Self {
        let sink = Sink::connect_new(output.mixer());
        let (tx, rx) = mpsc::channel();
        App {
            output,
            sink,
            radio: None,
            tx,
            rx,
            _hotkeys: None,
            results: vec![],
            queue: vec![],
            queued_keys: HashSet::new(),
            current: 0,
            shuffle_restore: None,
            playlist_queue: None,
            lists,
            open: String::new(),
            view: View::Discover,
            window_centered: false,
            shuffle_entire_playlist: false,
            playing: false,
            waiting_for_mix: false,
            autoplay: true,
            volume: 0.8,
            duration: None,
            seek_position: 0.0,
            loading: HashSet::new(),
            pending: false,
            query: String::new(),
            search_query: String::new(),
            suggestions: vec![],
            suggestion_job: 0,
            suggestion_due: None,
            search_job: 0,
            searching: false,
            next_page: None,
            search_album: None,
            album_tracks: vec![],
            album_open: false,
            related: vec![],
            source: Section::Results,
            related_job: 0,
            related_for: None,
            new_name: None,
            artwork: BTreeMap::new(),
            artwork_order: VecDeque::new(),
            artwork_pending: HashSet::new(),
            saving: false,
            error: None,
        }
    }

    /// Runs `job` on a thread and delivers its message to the UI.
    fn background(&self, job: impl FnOnce() -> Msg + Send + 'static) {
        let tx = self.tx.clone();
        spawn_detached(move || {
            let _ = tx.send(job());
        });
    }

    fn fail(&mut self, message: String) {
        log(&message);
        self.error = Some((message, Instant::now()));
    }

    fn now(&self) -> Option<&Track> {
        self.queue.get(self.current)
    }

    fn set_queue(&mut self, queue: Vec<Track>) {
        self.queued_keys = queue
            .iter()
            .map(|track| track.art_key().to_string())
            .collect();
        self.queue = queue;
    }

    fn append_results(&mut self, tracks: Vec<Track>) {
        let key = |track: &Track| {
            if track.is_radio() {
                track.art_key().to_owned()
            } else {
                song_key(track)
            }
        };
        let mut seen: HashSet<String> = self.results.iter().map(key).collect();
        self.results
            .extend(tracks.into_iter().filter(|track| seen.insert(key(track))));
    }

    fn section(&self, section: Section) -> &[Track] {
        match section {
            Section::Results => &self.results,
            Section::Album => &self.album_tracks,
            Section::Related => &self.related,
        }
    }

    /// Fills "Related content" with songs like this one.
    fn request_related(&mut self, id: String) {
        if self.search_query.is_empty() || self.related_for.as_deref() == Some(id.as_str()) {
            return;
        }
        self.related_for = Some(id.clone());
        self.related_job += 1;
        let job = self.related_job;
        self.background(move || Msg::Related(job, id.clone(), mix(&id)));
    }

    fn save_lists(&mut self) {
        let result = serde_json::to_string(&self.lists)
            .map_err(std::io::Error::from)
            .and_then(|s| std::fs::write(home("tinytune_playlists.json"), s));
        if let Err(e) = result {
            self.fail(format!("Couldn't save playlists: {e}"));
        }
    }

    fn add_to(&mut self, name: String, track: Track) {
        self.lists.entry(name).or_default().push(track);
        self.save_lists();
    }

    fn find(&mut self, live: bool) {
        self.search_job += 1;
        self.suggestion_job += 1;
        self.suggestion_due = None;
        self.suggestions.clear();
        self.searching = true;
        self.next_page = None;
        self.view = View::Discover;
        self.results.clear();
        self.search_album = None;
        self.album_tracks.clear();
        self.album_open = false;
        self.related.clear();
        self.source = Section::Results;
        self.search_query = if live {
            String::new()
        } else {
            self.query.trim().to_string()
        };
        self.related_job += 1;
        self.related_for = None;
        let (job, q) = (self.search_job, self.query.clone());
        self.background(move || {
            if live {
                Msg::Page(job, false, stations(&q))
            } else {
                Msg::Search(job, search(&q))
            }
        });
    }

    fn more_results(&mut self) {
        if self.searching {
            return;
        }
        let Some(token) = self.next_page.take() else {
            return;
        };
        self.searching = true;
        let (job, q) = (self.search_job, self.search_query.clone());
        self.background(move || Msg::Page(job, true, search_more(&q, &token)));
    }

    fn suggest(&mut self) {
        let q = self.query.trim().to_string();
        self.suggestion_job += 1;
        self.suggestions.clear();
        if q.len() >= 2 {
            self.suggestion_due = Some(Instant::now() + Duration::from_millis(250));
        } else {
            self.suggestion_due = None;
        }
    }

    fn start_due_suggestions(&mut self) {
        if !self.suggestion_due.is_some_and(|due| Instant::now() >= due) {
            return;
        }
        self.suggestion_due = None;
        let q = self.query.trim().to_string();
        let job = self.suggestion_job;
        self.background(move || Msg::Suggestions(job, suggestions(&q)));
    }

    fn load(&mut self, id: String) {
        if !id.is_empty() && self.loading.insert(id.clone()) {
            self.background(move || {
                let result = fetch(&id);
                Msg::Ready(id, result)
            });
        }
    }

    fn preload(&mut self) {
        let ids: Vec<String> = self
            .queue
            .iter()
            .skip(self.current + 1)
            .take(PRELOAD)
            .filter(|t| !t.is_radio())
            .map(|t| t.id.clone())
            .collect();
        ids.into_iter().for_each(|id| self.load(id));
    }

    fn stop_audio(&mut self) {
        self.sink.stop();
        if let Some(mut child) = self.radio.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.playing = false;
        self.pending = false;
    }

    fn start(&mut self, source: impl Source<Item = f32> + Send + 'static) {
        self.sink = Sink::connect_new(self.output.mixer());
        self.sink.set_volume(self.volume);
        self.sink.append(source);
        self.playing = true;
    }

    fn play(&mut self, i: usize) {
        let Some(track) = self.queue.get(i).cloned() else {
            return;
        };
        if let Some(default_upcoming) = &mut self.shuffle_restore {
            if let Some(position) = default_upcoming
                .iter()
                .position(|queued| queued.art_key() == track.art_key())
            {
                default_upcoming.remove(position);
            }
        }
        self.stop_audio();
        self.current = i;
        trim_queue_history(&mut self.queue, &mut self.current);
        self.waiting_for_mix = false;
        self.seek_position = 0.0;
        self.duration = track.duration.map(Duration::from_secs);
        if track.is_radio() {
            match open_radio(&track.url) {
                Ok((child, live)) => {
                    self.radio = Some(child);
                    self.start(live);
                }
                Err(e) => self.fail(e),
            }
            return;
        }
        self.pending = true;
        if self.view == View::Discover {
            self.request_related(track.id.clone());
        }
        self.load(track.id);
        if self.current + 1 == self.queue.len() {
            if self.autoplay {
                self.request_mix();
            } else {
                self.extend_from_results();
            }
        }
    }

    fn request_mix(&mut self) {
        if let Some(id) = self.now().filter(|t| !t.is_radio()).map(|t| t.id.clone()) {
            self.background(move || {
                let result = mix(&id);
                Msg::Mix(id, result)
            });
        }
    }

    /// With autoplay off, carry on down the list on the discovery screen.
    fn extend_from_results(&mut self) {
        let Some(id) = self.now().map(|t| t.art_key().to_string()) else {
            return;
        };
        // Carry on in the list the song was picked from, if it is still there.
        let found = [
            self.source,
            Section::Results,
            Section::Album,
            Section::Related,
        ]
        .into_iter()
        .find_map(|section| {
            let at = self
                .section(section)
                .iter()
                .position(|t| t.art_key() == id)?;
            Some((section, at))
        });
        if let Some((section, at)) = found {
            let queued_keys = &self.queued_keys;
            let more: Vec<Track> = self.section(section)[at + 1..]
                .iter()
                .filter(|track| !queued_keys.contains(track.art_key()))
                .cloned()
                .collect();
            self.queued_keys
                .extend(more.iter().map(|track| track.art_key().to_string()));
            if let Some(default_upcoming) = &mut self.shuffle_restore {
                default_upcoming.extend(more.iter().cloned());
            }
            self.queue.extend(more);
            if self.shuffle_restore.is_some() {
                let from = (self.current + 1).min(self.queue.len());
                shuffle(&mut self.queue[from..], seed());
            }
        }
    }

    fn next(&mut self) {
        if self.current + 1 >= self.queue.len() && !self.autoplay {
            self.extend_from_results();
        }
        if self.current + 1 < self.queue.len() {
            self.play(self.current + 1);
        } else if self.autoplay && !self.queue.is_empty() {
            self.waiting_for_mix = true;
            self.request_mix();
        }
    }

    fn toggle_shuffle(&mut self) {
        let playlist = self
            .playlist_queue
            .as_ref()
            .and_then(|name| self.lists.get(name))
            .cloned();
        if self.shuffle_restore.is_none()
            && self.queue.get(self.current + 1).is_none()
            && playlist.is_none()
            && !self.autoplay
        {
            self.extend_from_results();
        }
        toggle_shuffle_queue(
            &mut self.queue,
            self.current,
            &mut self.shuffle_restore,
            playlist.as_deref(),
            self.shuffle_entire_playlist,
            seed(),
        );
        self.queued_keys
            .extend(self.queue.iter().map(|track| track.art_key().to_string()));
        if self.playing {
            self.preload();
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Previous if self.current > 0 => self.play(self.current - 1),
            Cmd::Previous => {}
            Cmd::Next => self.next(),
            Cmd::Volume(step) => {
                self.volume = (self.volume + step).clamp(0.0, 1.0);
                self.sink.set_volume(self.volume);
            }
            Cmd::Toggle if self.pending => {}
            // A live stream can't be paused, only stopped and reconnected.
            Cmd::Toggle if self.radio.is_some() => self.stop_audio(),
            Cmd::Toggle if self.sink.empty() => self.play(self.current),
            Cmd::Toggle => {
                self.playing = self.sink.is_paused();
                if self.playing {
                    self.sink.play();
                } else {
                    self.sink.pause();
                }
            }
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Search(job, result) if job == self.search_job => {
                    self.searching = false;
                    match result {
                        Ok(search) => {
                            self.search_album = search.album;
                            self.album_tracks = search.album_tracks;
                            self.next_page = search.next;
                            self.append_results(search.results);
                            // Until something is picked, relate to the best match.
                            if let Some(id) = self.results.first().map(|t| t.id.clone()) {
                                self.request_related(id);
                            }
                        }
                        Err(e) => self.fail(e),
                    }
                }
                Msg::Related(job, id, result) if job == self.related_job => match result {
                    Ok(tracks) => {
                        // Never repeat what is already listed above.
                        let listed = [self.results.as_slice(), &self.album_tracks].concat();
                        self.related = filter_related_tracks(tracks, &id, &listed);
                    }
                    Err(error) => log(&format!("Couldn't load related songs: {error}")),
                },
                Msg::Page(job, append, result) if job == self.search_job => {
                    self.searching = false;
                    match result {
                        Ok((tracks, next)) => {
                            if !append {
                                self.results.clear();
                                self.search_album = None;
                            }
                            // An empty page ends the scrolling.
                            self.next_page = next.filter(|_| !tracks.is_empty());
                            self.append_results(tracks);
                        }
                        Err(e) => self.fail(e),
                    }
                }
                Msg::Suggestions(job, Ok(found)) if job == self.suggestion_job => {
                    self.suggestions = found;
                }
                Msg::Suggestions(job, Err(e)) if job == self.suggestion_job => {
                    log(&format!("Suggestions unavailable: {e}"));
                }
                Msg::Mix(id, result) if self.now().is_some_and(|t| t.id == id) => match result {
                    Ok(found) => {
                        let shuffling = self.shuffle_restore.is_some();
                        let mut added = Vec::new();
                        for track in found {
                            if self.queued_keys.insert(track.art_key().to_string()) {
                                if shuffling {
                                    added.push(track.clone());
                                }
                                self.queue.push(track);
                            }
                        }
                        if let Some(default_upcoming) = &mut self.shuffle_restore {
                            default_upcoming.extend(added);
                            let from = (self.current + 1).min(self.queue.len());
                            shuffle(&mut self.queue[from..], seed());
                        }
                        if self.waiting_for_mix && self.current + 1 < self.queue.len() {
                            self.play(self.current + 1);
                        } else if self.playing {
                            self.preload();
                        }
                    }
                    Err(e) => self.fail(format!("No recommendations: {e}")),
                },
                Msg::Ready(id, result) => {
                    self.loading.remove(&id);
                    let wanted = self.pending && self.now().is_some_and(|t| t.id == id);
                    match result {
                        Ok(path) if wanted => {
                            self.pending = false;
                            let source = std::fs::File::open(&path)
                                .map_err(|e| e.to_string())
                                .and_then(|f| Decoder::try_from(f).map_err(|e| e.to_string()));
                            match source {
                                Ok(source) => {
                                    self.duration = source.total_duration().or(self.duration);
                                    self.start(source);
                                    self.preload();
                                }
                                Err(e) => {
                                    let _ = std::fs::remove_file(path);
                                    self.fail(format!("Can't decode this song: {e}"));
                                }
                            }
                        }
                        Err(e) if wanted => {
                            self.pending = false;
                            self.fail(format!("Can't play: {e}"));
                        }
                        Err(e) => log(&format!("Couldn't preload: {e}")),
                        Ok(_) => {}
                    }
                }
                Msg::Saved(result) => {
                    self.saving = false;
                    if let Err(e) = result {
                        self.fail(format!("MP3 download failed: {e}"));
                    }
                }
                Msg::Art(key, image) => {
                    self.artwork_pending.remove(&key);
                    if !self.artwork.contains_key(&key) {
                        while self.artwork.len() >= ART_LIMIT {
                            let Some(oldest) = self.artwork_order.pop_front() else {
                                break;
                            };
                            self.artwork.remove(&oldest);
                        }
                        self.artwork_order.push_back(key.clone());
                    }
                    let texture = image
                        .map(|i| ctx.load_texture(format!("art-{key}"), i, Default::default()));
                    self.artwork.insert(key, texture);
                }
                Msg::Command(cmd) => self.command(cmd),
                _ => {}
            }
        }
        if self.playing && self.sink.empty() {
            if self.radio.is_some() {
                self.stop_audio();
                self.fail("This station stopped or could not be reached".into());
            } else {
                self.playing = false;
                self.next();
            }
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let keys = [
            (egui::Key::Space, Cmd::Toggle),
            (egui::Key::ArrowLeft, Cmd::Previous),
            (egui::Key::ArrowRight, Cmd::Next),
            (egui::Key::ArrowUp, Cmd::Volume(0.05)),
            (egui::Key::ArrowDown, Cmd::Volume(-0.05)),
        ];
        let pressed: Vec<Cmd> = ctx.input(|i| {
            // Ctrl/Alt combinations belong to the system-wide shortcuts.
            let plain = !i.modifiers.ctrl && !i.modifiers.alt;
            keys.iter()
                .filter(|(key, _)| plain && i.key_pressed(*key))
                .map(|(_, cmd)| *cmd)
                .collect()
        });
        pressed.into_iter().for_each(|cmd| self.command(cmd));
    }

    /// Media keys, plus Ctrl+Alt+Space / arrows, while other windows have focus.
    fn register_hotkeys(&mut self, ctx: egui::Context) {
        let manager = match GlobalHotKeyManager::new() {
            Ok(manager) => manager,
            Err(e) => return log(&format!("Global shortcuts unavailable: {e}")),
        };
        let both = Some(Modifiers::CONTROL | Modifiers::ALT);
        let mut actions = BTreeMap::new();
        for (mods, code, cmd) in [
            (None, Code::MediaPlayPause, Cmd::Toggle),
            (None, Code::MediaTrackPrevious, Cmd::Previous),
            (None, Code::MediaTrackNext, Cmd::Next),
            (both, Code::Space, Cmd::Toggle),
            (both, Code::ArrowLeft, Cmd::Previous),
            (both, Code::ArrowRight, Cmd::Next),
            (both, Code::ArrowUp, Cmd::Volume(0.05)),
            (both, Code::ArrowDown, Cmd::Volume(-0.05)),
        ] {
            let key = HotKey::new(mods, code);
            match manager.register(key) {
                Ok(()) => {
                    actions.insert(key.id(), cmd);
                }
                Err(e) => log(&format!("Shortcut already taken: {e}")),
            }
        }
        let tx = self.tx.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if let (HotKeyState::Pressed, Some(cmd)) = (event.state, actions.get(&event.id)) {
                let _ = tx.send(Msg::Command(*cmd));
                ctx.request_repaint();
            }
        }));
        self._hotkeys = Some(manager);
    }

    // ------------------------------------------------------------ panels

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let (mut search_now, mut radio_now) = (false, false);
        ui.horizontal(|ui| {
            logo(ui, 34.0);
            ui.heading("TinyTune");
            ui.add_space(12.0);
            let width = (ui.available_width() - 3.0 * 34.0 - 4.0 * 8.0).max(140.0);
            let field = ui.add_sized(
                [width, 34.0],
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("What do you want to play?")
                    .margin(vec2(12.0, 8.0)),
            );
            if field.changed() {
                self.suggest();
            }
            search_now = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, Icon::Trash, 34.0, false, true, "Clear the song cache").clicked()
                {
                    clear_cache();
                }
                radio_now = icon_button(ui, Icon::Radio, 34.0, false, true, "Live radio").clicked();
                search_now |= icon_button(ui, Icon::Search, 34.0, false, true, "Search").clicked();
            });
        });
        let mut picked = None;
        if !self.suggestions.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Suggestions").color(MUTED));
                for s in &self.suggestions {
                    if ui.small_button(s).clicked() {
                        picked = Some(s.clone());
                    }
                }
            });
        }
        if let Some(s) = picked {
            self.query = s;
            search_now = true;
        }
        if let Some((message, since)) = &self.error {
            if since.elapsed() < Duration::from_secs(8) {
                let text = RichText::new(message).color(Color32::LIGHT_RED);
                ui.add(egui::Label::new(text).truncate());
            }
        }
        if search_now || radio_now {
            self.find(radio_now);
        }
    }

    fn player(&mut self, ui: &mut egui::Ui, compact: bool) {
        let height = ui.available_height();
        ui.set_min_height(height);
        let s = (height / PLAYER_HEIGHT).clamp(PLAYER_MIN_SCALE, 1.0);
        let style = ui.style_mut();
        style
            .text_styles
            .values_mut()
            .for_each(|font| font.size *= 1.14 * s);
        style.spacing.interact_size *= s;
        style.spacing.icon_width *= 1.25 * s;
        style.spacing.item_spacing.y *= s;

        let now = self.now().cloned();
        let playable = now.as_ref().is_some_and(|t| !t.is_radio());
        let (row, button) = (88.0 * s, 44.0 * s);
        let gap = ui.spacing().item_spacing.x;
        let center = 6.0 * button + 5.0 * gap;
        let side = ((ui.available_width() - center - 2.0 * gap) / 2.0).max(0.0);
        let left_to_right = egui::Layout::left_to_right(egui::Align::Center);
        let mut add_to = None;
        let can_shuffle_entire_playlist = self
            .playlist_queue
            .as_ref()
            .and_then(|name| self.lists.get(name))
            .is_some_and(|tracks| !tracks.is_empty());

        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(vec2(side, row), left_to_right, |ui| {
                ui.set_min_width(side);
                cover(
                    ui,
                    &mut self.artwork,
                    &mut self.artwork_order,
                    &mut self.artwork_pending,
                    &self.tx,
                    now.as_ref(),
                    row,
                );
                ui.vertical(|ui| {
                    ui.add_space(row * 0.22);
                    let title = now.as_ref().map_or("Nothing playing", |t| &t.title);
                    let artist = now.as_ref().map_or("", |t| &t.artist);
                    let title = RichText::new(title).size(17.0 * s).strong();
                    ui.add(egui::Label::new(title).truncate());
                    let second = if self.pending {
                        "Loading…".to_string()
                    } else if self.radio.is_some() {
                        format!("LIVE  {artist}")
                    } else {
                        artist.to_string()
                    };
                    ui.add(egui::Label::new(RichText::new(second).color(MUTED)).truncate());
                });
            });
            ui.allocate_ui_with_layout(vec2(center, row), left_to_right, |ui| {
                let any = !self.queue.is_empty();
                if icon_button(
                    ui,
                    Icon::Shuffle,
                    button,
                    self.shuffle_restore.is_some(),
                    any,
                    if self.shuffle_restore.is_some() {
                        "Turn shuffle off"
                    } else {
                        "Shuffle up next"
                    },
                )
                .clicked()
                {
                    self.toggle_shuffle();
                }
                let scope_tip = if can_shuffle_entire_playlist {
                    if self.shuffle_entire_playlist {
                        "Entire playlist on next shuffle; click for upcoming only"
                    } else {
                        "Upcoming only on next shuffle; click for entire playlist"
                    }
                } else {
                    "Entire-playlist shuffle is available while playing a playlist"
                };
                let scope_fill = if self.shuffle_entire_playlist {
                    ACCENT
                } else {
                    ui.visuals().widgets.inactive.weak_bg_fill
                };
                let scope_color = if self.shuffle_entire_playlist {
                    Color32::BLACK
                } else {
                    ui.visuals().text_color()
                };
                let scope_button =
                    egui::Button::new(RichText::new("All").strong().color(scope_color))
                        .fill(scope_fill)
                        .min_size(vec2(button, button));
                let scope_response = ui
                    .add_enabled_ui(can_shuffle_entire_playlist, |ui| {
                        ui.spacing_mut().button_padding = vec2(0.0, 0.0);
                        ui.spacing_mut().interact_size = vec2(button, button);
                        ui.add(scope_button)
                    })
                    .inner
                    .on_hover_text(scope_tip);
                if scope_response.clicked() {
                    self.shuffle_entire_playlist = !self.shuffle_entire_playlist;
                }
                let back = self.current > 0;
                if icon_button(ui, Icon::Previous, button, false, back, "Previous").clicked() {
                    self.command(Cmd::Previous);
                }
                let (icon, tip) = if self.playing {
                    (Icon::Pause, "Pause")
                } else {
                    (Icon::Play, "Play")
                };
                if icon_button(ui, icon, button, true, any, tip).clicked() {
                    self.command(Cmd::Toggle);
                }
                if icon_button(ui, Icon::Next, button, false, any, "Next").clicked() {
                    self.next();
                }
                add_to = playlist_menu(ui, &self.lists, button, now.is_some());
            });
            let top_down = egui::Layout::top_down(egui::Align::Max);
            ui.allocate_ui_with_layout(vec2(side, row), top_down, |ui| {
                let right_to_left = egui::Layout::right_to_left(egui::Align::Center);
                ui.add_space(4.0 * s);
                ui.allocate_ui_with_layout(vec2(side, 36.0 * s), right_to_left, |ui| {
                    ui.spacing_mut().slider_width = (side - 70.0 * s).clamp(45.0, 170.0);
                    let slider = egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false);
                    if ui.add(slider).changed() {
                        self.sink.set_volume(self.volume);
                    }
                    ui.label(RichText::new("VOL").small().color(MUTED));
                });
                ui.allocate_ui_with_layout(vec2(side, 36.0 * s), right_to_left, |ui| {
                    let label = if compact { "Auto" } else { "Autoplay similar" };
                    ui.checkbox(&mut self.autoplay, label)
                        .on_hover_text("Autoplay similar tracks");
                    let can = playable && !self.saving;
                    let tip = if self.saving {
                        "Saving MP3…"
                    } else {
                        "Save MP3 to Downloads"
                    };
                    if icon_button(ui, Icon::Download, 36.0 * s, false, can, tip).clicked() {
                        if let Some(track) = now.clone() {
                            self.saving = true;
                            self.background(move || Msg::Saved(save_mp3(&track)));
                        }
                    }
                    if icon_button(ui, Icon::Queue, 36.0 * s, false, true, "View queue").clicked() {
                        self.view = View::Queue;
                    }
                });
            });
        });
        if let (Some(name), Some(track)) = (add_to, now) {
            self.add_to(name, track);
        }

        // This row is always reserved, so the bar doesn't jump when a song loads.
        let seek = 24.0 * s;
        ui.allocate_ui_with_layout(vec2(ui.available_width(), seek), left_to_right, |ui| {
            let duration = self
                .duration
                .filter(|d| self.radio.is_none() && !d.is_zero());
            let Some(duration) = duration else { return };
            let position = if self.pending {
                Duration::ZERO
            } else {
                self.sink.get_pos().min(duration)
            };
            let time = |ui: &mut egui::Ui, d: Duration| {
                let text = RichText::new(format_time(d)).small();
                ui.add_sized(vec2(44.0 * s, seek), egui::Label::new(text));
            };
            time(ui, position);
            // Not on the release frame either, or a click would be overwritten.
            if !ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released()) {
                self.seek_position = position.as_secs_f64();
            }
            ui.spacing_mut().slider_width = (ui.available_width() - 44.0 * s - gap).max(40.0);
            let slider = egui::Slider::new(&mut self.seek_position, 0.0..=duration.as_secs_f64())
                .show_value(false);
            let response = ui.add_enabled(!self.pending && !self.sink.empty(), slider);
            if response.drag_stopped() || response.clicked() {
                let target = Duration::from_secs_f64(self.seek_position);
                if let Err(e) = self.sink.try_seek(target) {
                    self.fail(format!("Can't seek: {e}"));
                }
            }
            time(ui, duration);
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        if nav(
            ui,
            "Search results",
            self.view == View::Discover,
            Icon::Search,
        ) {
            self.view = View::Discover;
        }
        if nav(ui, "Up next", self.view == View::Queue, Icon::Queue) {
            self.view = View::Queue;
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Add Playlist");
            if icon_button(ui, Icon::Plus, 24.0, false, true, "New playlist").clicked() {
                self.new_name.get_or_insert_with(|| "New playlist".into());
            }
        });
        ui.add_space(6.0);
        let show_delete = self.view == View::Playlist;
        let reserved_height = if show_delete { 38.0 } else { 0.0 };
        let scroll_height = (ui.available_height() - reserved_height).max(0.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height(scroll_height)
            .show(ui, |ui| {
                for name in self.lists.keys() {
                    let selected = self.view == View::Playlist && *name == self.open;
                    if nav(ui, name, selected, Icon::Music) {
                        self.open = name.clone();
                        self.view = View::Playlist;
                    }
                }
                let mut close = false;
                let mut create = None;
                if let Some(name) = &mut self.new_name {
                    ui.add_space(12.0);
                    ui.add(egui::TextEdit::singleline(name).hint_text("Playlist name"));
                    ui.horizontal(|ui| {
                        let ok = !name.trim().is_empty();
                        if ui
                            .add_enabled(ok, egui::Button::new("Create playlist"))
                            .clicked()
                        {
                            create = Some(name.trim().to_string());
                        }
                        close = ui.small_button("Cancel").clicked();
                    });
                }
                if let Some(name) = create {
                    self.lists.entry(name.clone()).or_default();
                    (self.open, self.view, close) = (name, View::Playlist, true);
                    self.save_lists();
                }
                if close {
                    self.new_name = None;
                }
            });
        if show_delete {
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, Icon::Trash, 22.0, false, true, "Delete this playlist").clicked()
                {
                    self.lists.remove(&self.open);
                    self.view = View::Discover;
                    self.save_lists();
                }
            });
        }
    }

    fn queue_panel(&mut self, ui: &mut egui::Ui) {
        // When narrow, show nothing but album art.
        let art_only = ui.available_width() < 150.0;
        if !art_only {
            ui.heading("Now playing");
        }
        if let Some(track) = self.queue.get(self.current) {
            queue_entry(
                ui,
                &mut self.artwork,
                &mut self.artwork_order,
                &mut self.artwork_pending,
                &self.tx,
                track,
                art_only,
            );
        }
        ui.separator();
        if !art_only {
            ui.heading("Up next");
        }
        let upcoming = self.current + 1;
        let total = self.queue.len().saturating_sub(upcoming);
        let mut clicked = None;
        let bar = if art_only {
            egui::scroll_area::ScrollBarVisibility::AlwaysHidden
        } else {
            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded
        };
        let queue = &self.queue;
        let artwork = &mut self.artwork;
        let artwork_order = &mut self.artwork_order;
        let artwork_pending = &mut self.artwork_pending;
        let tx = &self.tx;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .scroll_bar_visibility(bar)
            .show_rows(ui, 62.0, total, |ui, rows| {
                for i in rows {
                    let Some(track) = queue.get(upcoming + i) else {
                        break;
                    };
                    if queue_entry(
                        ui,
                        artwork,
                        artwork_order,
                        artwork_pending,
                        tx,
                        track,
                        art_only,
                    ) {
                        clicked = Some(upcoming + i);
                    }
                }
            });
        if let Some(i) = clicked {
            self.play(i);
        }
    }

    fn track_list(&mut self, ui: &mut egui::Ui) {
        let view = self.view;
        let mut requested_sort = None;
        let track_count = match view {
            View::Discover => self.results.len(),
            View::Queue => self.queue.len(),
            View::Playlist => self.lists.get(&self.open).map_or(0, Vec::len),
        };
        let (mut play, mut add, mut remove, mut shuffle_play) = (None, None, None, false);
        let (mut toggle_album, mut load_more) = (false, false);
        ui.horizontal(|ui| {
            ui.heading(match view {
                View::Discover => "Discover music",
                View::Queue => "Up next",
                View::Playlist => &self.open,
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let playlist = view == View::Playlist && track_count != 0;
                shuffle_play = playlist && ui.button("Shuffle play").clicked();
                if view == View::Playlist {
                    egui::ComboBox::from_id_salt(("playlist-sort", self.open.as_str()))
                        .selected_text("Sort")
                        .show_ui(ui, |ui| {
                            for sort in [
                                PlaylistSort::Song,
                                PlaylistSort::Artist,
                                PlaylistSort::Album,
                            ] {
                                if ui.button(sort.label()).clicked() {
                                    requested_sort = Some(sort);
                                    ui.close_menu();
                                }
                            }
                        });
                }
                let count = if view == View::Discover && self.searching {
                    "Searching…".to_string()
                } else {
                    format!("{track_count} tracks")
                };
                ui.label(RichText::new(count).color(MUTED));
            });
        });
        ui.add_space(8.0);
        let sectioned = view == View::Discover && !self.search_query.is_empty();
        let mut layout = Vec::new();
        let tracks_of = |section, n: usize| (0..n).map(move |i| Row::Track(section, i));
        if sectioned {
            if self.search_album.is_some() {
                layout.push(Row::AlbumHeader);
                if self.album_open {
                    layout.extend(tracks_of(Section::Album, self.album_tracks.len()));
                }
            }
            if !self.results.is_empty() {
                layout.push(Row::Heading("Search results"));
                layout.extend(tracks_of(Section::Results, self.results.len()));
                // A button, so that scrolling can reach the related songs below.
                if self.next_page.is_some() || self.searching {
                    layout.push(Row::More);
                }
            }
            if !self.related.is_empty() {
                layout.push(Row::Heading("Related content"));
                layout.extend(tracks_of(Section::Related, self.related.len()));
            }
        } else {
            layout.extend(tracks_of(Section::Results, track_count));
        }

        let current_key = self.now().map(|track| track.art_key().to_owned());
        let open = self.open.as_str();
        let (results, queue, lists) = (&self.results, &self.queue, &self.lists);
        let (album, album_tracks, related) = (&self.search_album, &self.album_tracks, &self.related);
        let (album_open, searching) = (self.album_open, self.searching);
        let (artwork, artwork_order, artwork_pending, tx) = (
            &mut self.artwork,
            &mut self.artwork_order,
            &mut self.artwork_pending,
            &self.tx,
        );
        let scrolled = egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            ROW_HEIGHT,
            layout.len(),
            |ui, rows| {
                for &line in &layout[rows] {
                    let width = ui.available_width();
                    let (section, track_index) = match line {
                        Row::Track(section, i) => (section, i),
                        Row::Heading(text) => {
                            ui.add_sized(
                                [width, ROW_HEIGHT],
                                egui::Label::new(RichText::new(text).color(MUTED).strong()),
                            );
                            continue;
                        }
                        Row::More => {
                            let text = if searching {
                                "Searching…"
                            } else {
                                "Show more results"
                            };
                            let button = egui::Button::new(text);
                            load_more |= ui.add_sized([width, ROW_HEIGHT], button).clicked();
                            continue;
                        }
                        Row::AlbumHeader => {
                            if let Some(album) = album {
                                let (row, _) = ui
                                    .allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
                                ui.painter().rect_filled(row, 6.0, CARD);
                                let mut head = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(row.shrink2(vec2(8.0, 0.0)))
                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                );
                                let (chevron, _) =
                                    head.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                                let icon = if album_open {
                                    Icon::Expanded
                                } else {
                                    Icon::Collapsed
                                };
                                paint_icon(head.painter(), chevron.shrink(9.0), icon, ACCENT);
                                album_cover(
                                    &mut head,
                                    artwork,
                                    artwork_order,
                                    artwork_pending,
                                    tx,
                                    album,
                                    40.0,
                                );
                                head.vertical(|ui| {
                                    ui.add_space(8.0);
                                    let title = RichText::new(&album.title).strong();
                                    ui.add(egui::Label::new(title).truncate());
                                    let about = format!(
                                        "Album • {} • {} tracks",
                                        album.artist,
                                        album_tracks.len()
                                    );
                                    let about = RichText::new(about).small().color(MUTED);
                                    ui.add(egui::Label::new(about).truncate());
                                });
                                // Added last, so the whole card takes the tap.
                                let tip = if album_open {
                                    "Hide album songs"
                                } else {
                                    "Show album songs"
                                };
                                toggle_album |= ui
                                    .interact(row, ui.id().with("album-header"), Sense::click())
                                    .on_hover_text(tip)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked();
                            }
                            continue;
                        }
                    };
                    let track = match view {
                        View::Discover => match section {
                            Section::Results => results.get(track_index),
                            Section::Album => album_tracks.get(track_index),
                            Section::Related => related.get(track_index),
                        },
                        View::Queue => queue.get(track_index),
                        View::Playlist => {
                            lists.get(open).and_then(|tracks| tracks.get(track_index))
                        }
                    };
                    let Some(track) = track else {
                        continue;
                    };
                    let (mut row, _) =
                        ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
                    // Album songs sit indented under their album.
                    if section == Section::Album {
                        row.min.x += 24.0;
                    }
                    let playing = current_key.as_deref() == Some(track.art_key());
                    let fill = if playing {
                        Color32::from_rgb(40, 53, 47)
                    } else {
                        CARD
                    };
                    ui.painter().rect_filled(row, 6.0, fill);

                    // Columns: play and song | album (centred) | artist | buttons.
                    let ltr = egui::Layout::left_to_right(egui::Align::Center);
                    let rtl = egui::Layout::right_to_left(egui::Align::Center);
                    let centred =
                        egui::Layout::centered_and_justified(egui::Direction::LeftToRight);
                    let inner = row.shrink2(vec2(8.0, 0.0));
                    let gap = 16.0;
                    let buttons = if view == View::Playlist { 64.0 } else { 28.0 };
                    let text = (inner.width() - buttons - 3.0 * gap).max(0.0);
                    let column = |ui: &mut egui::Ui, left: f32, width: f32, layout| {
                        let rect = egui::Rect::from_min_size(
                            pos2(left, row.top()),
                            vec2(width, row.height()),
                        );
                        let mut child =
                            ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
                        child.set_clip_rect(rect.intersect(ui.clip_rect()));
                        child
                    };
                    let (song_width, album_width, artist_width) =
                        (text * 0.40, text * 0.30, text * 0.30);
                    let album_left = inner.left() + song_width + gap;
                    let artist_left = album_left + album_width + gap;

                    let mut left = column(ui, inner.left(), song_width, ltr);
                    if icon_button(&mut left, Icon::Play, 30.0, false, true, "Play").clicked() {
                        play = Some((section, track_index));
                    }
                    if view == View::Queue {
                        cover(
                            &mut left,
                            artwork,
                            artwork_order,
                            artwork_pending,
                            tx,
                            Some(track),
                            36.0,
                        );
                    }
                    let title = egui::Label::new(RichText::new(&track.title).strong()).truncate();
                    if let Some(seconds) = track.duration {
                        left.vertical(|ui| {
                            ui.add_space(8.0);
                            ui.add(title);
                            let time = format_time(Duration::from_secs(seconds));
                            ui.label(RichText::new(time).small().color(MUTED));
                        });
                    } else {
                        left.add(title);
                    }

                    let album_name = if track.album.is_empty() && !track.is_radio() {
                        "—"
                    } else {
                        &track.album
                    };
                    column(ui, album_left, album_width, centred)
                        .add(egui::Label::new(RichText::new(album_name).color(MUTED)).truncate());
                    column(ui, artist_left, artist_width, rtl).add(
                        egui::Label::new(RichText::new(&track.artist).color(MUTED)).truncate(),
                    );

                    let mut right = column(ui, inner.right() - buttons, buttons, rtl);
                    if view == View::Playlist
                        && icon_button(&mut right, Icon::Close, 28.0, false, true, "Remove")
                            .clicked()
                    {
                        remove = Some(track_index);
                    }
                    if let Some(name) = playlist_menu(&mut right, lists, 28.0, true) {
                        add = Some((name, track.clone()));
                    }
                }
            },
        );
        if toggle_album {
            self.album_open = !self.album_open;
        }
        // Infinite scrolling: fetch the next page shortly before the end.
        let bottom = scrolled.state.offset.y + scrolled.inner_rect.height();
        let near_end = bottom > scrolled.content_size.y - 4.0 * ROW_HEIGHT;
        if load_more || (view == View::Discover && !sectioned && near_end) {
            self.more_results();
        }

        if let Some(sort) = requested_sort {
            if let Some(tracks) = self.lists.get_mut(&self.open) {
                sort_tracks(tracks, sort);
            }
            self.save_lists();
        }

        if shuffle_play {
            let default_queue = self.lists.get(&self.open).cloned().unwrap_or_default();
            self.set_queue(default_queue.clone());
            shuffle(&mut self.queue, seed());
            self.current = 0;
            self.shuffle_restore = self
                .queue
                .first()
                .map(|track| tracks_after_current(&default_queue, track.art_key()));
            self.playlist_queue = Some(self.open.clone());
            self.play(0);
        } else if let Some((section, i)) = play {
            match view {
                View::Queue => self.play(i),
                View::Playlist => {
                    self.set_queue(self.lists.get(&self.open).cloned().unwrap_or_default());
                    self.shuffle_restore = None;
                    self.playlist_queue = Some(self.open.clone());
                    self.play(i);
                }
                // A search result starts a fresh queue, so recommendations follow it.
                View::Discover => {
                    if let Some(track) = self.section(section).get(i).cloned() {
                        self.source = section;
                        self.set_queue(vec![track]);
                        self.shuffle_restore = None;
                        self.playlist_queue = None;
                        self.play(0);
                    }
                }
            }
        }
        if let Some((name, track)) = add {
            self.add_to(name, track);
        }
        if let (Some(i), Some(list)) = (remove, self.lists.get_mut(&self.open)) {
            list.remove(i);
            self.save_lists();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if !self.window_centered {
            let center = ctx.input(|input| {
                let viewport = input.raw.viewports.get(&input.raw.viewport_id)?;
                let monitor_size = viewport.monitor_size?;
                let window_size = viewport.outer_rect?.size();
                Some(pos2(
                    (monitor_size.x - window_size.x) / 2.0,
                    (monitor_size.y - window_size.y) / 2.0,
                ))
            });
            if let Some(position) = center {
                ctx.send_viewport_cmd(egui::viewport::ViewportCommand::OuterPosition(position));
                self.window_centered = true;
            }
        }
        self.start_due_suggestions();
        self.receive(ctx);
        self.keyboard(ctx);
        let width = ctx.screen_rect().width();
        let compact = width < 850.0;
        let frame = |fill, margin: f32| egui::Frame::new().fill(fill).inner_margin(margin);
        egui::TopBottomPanel::top("search")
            .frame(frame(BAR, 12.0))
            .show(ctx, |ui| self.top_bar(ui));
        egui::TopBottomPanel::bottom("player")
            .frame(frame(BAR, 10.0))
            .resizable(true)
            // Start at the minimum height; the previous default remains the maximum.
            .default_height(PLAYER_HEIGHT * PLAYER_MIN_SCALE + 20.0)
            .height_range(PLAYER_HEIGHT * PLAYER_MIN_SCALE + 20.0..=PLAYER_HEIGHT + 20.0)
            .show(ctx, |ui| self.player(ui, compact));
        egui::SidePanel::left("lists")
            .default_width(if compact { 180.0 } else { 230.0 })
            .frame(frame(SIDE, 14.0))
            .show(ctx, |ui| self.sidebar(ui));
        if width >= 1100.0 {
            egui::SidePanel::right("queue")
                .default_width(265.0)
                .width_range(90.0..=420.0)
                .frame(frame(SIDE, 14.0))
                .show(ctx, |ui| self.queue_panel(ui));
        }
        egui::CentralPanel::default().show(ctx, |ui| self.track_list(ui));
        ctx.request_repaint_after(Duration::from_millis(if self.playing { 50 } else { 200 }));
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.stop_audio();
        drop(self._hotkeys.take());
        GlobalHotKeyEvent::set_event_handler(None::<fn(GlobalHotKeyEvent)>);
    }
}

// ---------------------------------------------------------------- widgets

#[derive(Clone, Copy)]
enum Icon {
    Play,
    Pause,
    Previous,
    Next,
    Shuffle,
    Plus,
    Close,
    Download,
    Trash,
    Search,
    Queue,
    Music,
    Radio,
    Collapsed,
    Expanded,
}

/// Every icon is drawn on the same -1..1 grid, so all scale to their box alike.
fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: Icon, color: Color32) {
    let half = rect.width().min(rect.height()) / 2.0;
    let p = |x: f32, y: f32| rect.center() + vec2(x, y) * half;
    let stroke = Stroke::new((half * 0.22).max(1.2), color);
    let line = |points: &[(f32, f32)]| {
        let points = points.iter().map(|&(x, y)| p(x, y)).collect();
        painter.add(egui::Shape::line(points, stroke));
    };
    let solid = |points: &[(f32, f32)]| {
        let points = points.iter().map(|&(x, y)| p(x, y)).collect();
        painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
    };
    let dot = |x, y, r: f32| {
        painter.circle_filled(p(x, y), r * half, color);
    };
    match icon {
        Icon::Play => solid(&[(-0.55, -0.85), (0.85, 0.0), (-0.55, 0.85)]),
        Icon::Pause => {
            line(&[(-0.4, -0.75), (-0.4, 0.75)]);
            line(&[(0.4, -0.75), (0.4, 0.75)]);
        }
        Icon::Previous => {
            line(&[(-0.75, -0.75), (-0.75, 0.75)]);
            solid(&[(0.75, -0.75), (0.75, 0.75), (-0.45, 0.0)]);
        }
        Icon::Next => {
            line(&[(0.75, -0.75), (0.75, 0.75)]);
            solid(&[(-0.75, -0.75), (0.45, 0.0), (-0.75, 0.75)]);
        }
        Icon::Shuffle => {
            for s in [-1.0, 1.0] {
                line(&[
                    (-0.9, 0.55 * s),
                    (-0.4, 0.55 * s),
                    (0.3, -0.55 * s),
                    (0.9, -0.55 * s),
                ]);
                line(&[(0.55, -0.9 * s), (0.9, -0.55 * s), (0.55, -0.2 * s)]);
            }
        }
        Icon::Plus => {
            line(&[(-0.75, 0.0), (0.75, 0.0)]);
            line(&[(0.0, -0.75), (0.0, 0.75)]);
        }
        Icon::Close => {
            line(&[(-0.6, -0.6), (0.6, 0.6)]);
            line(&[(-0.6, 0.6), (0.6, -0.6)]);
        }
        Icon::Download => {
            line(&[(0.0, -0.85), (0.0, 0.3)]);
            line(&[(-0.45, -0.1), (0.0, 0.35), (0.45, -0.1)]);
            line(&[(-0.8, 0.4), (-0.8, 0.8), (0.8, 0.8), (0.8, 0.4)]);
        }
        Icon::Trash => {
            line(&[(-0.85, -0.55), (0.85, -0.55)]);
            line(&[(-0.3, -0.55), (-0.3, -0.85), (0.3, -0.85), (0.3, -0.55)]);
            line(&[(-0.6, -0.5), (-0.5, 0.85), (0.5, 0.85), (0.6, -0.5)]);
        }
        Icon::Search => {
            painter.circle_stroke(p(-0.2, -0.2), 0.55 * half, stroke);
            line(&[(0.22, 0.22), (0.8, 0.8)]);
        }
        Icon::Queue => {
            for y in [-0.65, 0.0, 0.65] {
                dot(-0.75, y, 0.14);
                line(&[(-0.35, y), (0.85, y)]);
            }
        }
        Icon::Radio => {
            dot(0.0, 0.0, 0.18);
            for s in [-1.0, 1.0] {
                line(&[(0.35 * s, -0.4), (0.5 * s, 0.0), (0.35 * s, 0.4)]);
                line(&[(0.65 * s, -0.75), (0.9 * s, 0.0), (0.65 * s, 0.75)]);
            }
        }
        Icon::Collapsed => line(&[(-0.4, -0.8), (0.5, 0.0), (-0.4, 0.8)]),
        Icon::Expanded => line(&[(-0.8, -0.4), (0.0, 0.5), (0.8, -0.4)]),
        Icon::Music => {
            line(&[(0.25, 0.5), (0.25, -0.85), (0.75, -0.65)]);
            dot(-0.1, 0.55, 0.38);
        }
    }
}

/// The one button style used everywhere: a square box with a centred icon.
fn icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    side: f32,
    filled: bool,
    enabled: bool,
    tip: &str,
) -> egui::Response {
    let fill = if filled {
        ACCENT
    } else {
        ui.visuals().widgets.inactive.weak_bg_fill
    };
    let button = egui::Button::new("").fill(fill).min_size(vec2(side, side));
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            ui.spacing_mut().button_padding = vec2(0.0, 0.0);
            ui.spacing_mut().interact_size = vec2(side, side);
            ui.add(button)
        })
        .inner;
    let color = match (filled, enabled) {
        (true, _) => Color32::BLACK,
        (false, true) => ui.visuals().text_color(),
        (false, false) => ui.visuals().weak_text_color().gamma_multiply(0.5),
    };
    paint_icon(ui.painter(), response.rect.shrink(side * 0.28), icon, color);
    response.on_hover_text(tip)
}

/// The "+" button. Returns the playlist the user picked.
fn playlist_menu(
    ui: &mut egui::Ui,
    lists: &BTreeMap<String, Vec<Track>>,
    side: f32,
    enabled: bool,
) -> Option<String> {
    let mut picked = None;
    let button = egui::Button::new("").min_size(vec2(side, side));
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            ui.spacing_mut().button_padding = vec2(0.0, 0.0);
            ui.spacing_mut().interact_size = vec2(side, side);
            egui::menu::menu_custom_button(ui, button, |ui| {
                for name in lists.keys() {
                    if ui.button(name).clicked() {
                        picked = Some(name.clone());
                        ui.close_menu();
                    }
                }
                if lists.is_empty() && ui.button("New playlist").clicked() {
                    picked = Some("My playlist".into());
                    ui.close_menu();
                }
            })
            .response
        })
        .inner;
    let color = ui.visuals().text_color();
    paint_icon(
        ui.painter(),
        response.rect.shrink(side * 0.28),
        Icon::Plus,
        color,
    );
    response.on_hover_text("Add to playlist");
    picked
}

fn nav(ui: &mut egui::Ui, label: &str, selected: bool, icon: Icon) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
    let fill = if selected {
        Color32::from_rgb(40, 53, 47)
    } else if response.hovered() {
        Color32::from_rgb(35, 39, 44)
    } else {
        Color32::TRANSPARENT
    };
    let color = if selected { Color32::WHITE } else { MUTED };
    ui.painter().rect_filled(rect, 6.0, fill);
    let icon_box =
        egui::Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(15.0, 15.0));
    paint_icon(
        ui.painter(),
        icon_box,
        icon,
        if selected { ACCENT } else { color },
    );
    ui.painter()
        .with_clip_rect(rect.intersect(ui.clip_rect()))
        .text(
            rect.left_center() + vec2(38.0, 0.0),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(14.0),
            color,
        );
    response.clicked()
}

fn logo(ui: &mut egui::Ui, side: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    ui.painter()
        .rect_filled(rect, 10.0, Color32::from_rgb(30, 210, 110));
    paint_icon(
        ui.painter(),
        rect.shrink(side * 0.22),
        Icon::Music,
        Color32::from_rgb(11, 18, 15),
    );
}

fn format_time(time: Duration) -> String {
    let seconds = time.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A green rounded square with a note.
fn app_icon() -> egui::IconData {
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32 {
        for x in 0..32 {
            let (x, y) = (x as f32 - 15.5, y as f32 - 15.5);
            let corner = (x.abs() - 9.0).max(0.0).hypot((y.abs() - 9.0).max(0.0));
            let note = (x + 3.0).hypot(y - 5.0) < 4.5
                || ((0.0..2.5).contains(&x) && (-9.0..5.0).contains(&y))
                || ((0.0..7.0).contains(&x) && (-9.0..-6.0).contains(&y));
            rgba.extend_from_slice(&match (corner <= 6.0, note) {
                (true, true) => [11, 18, 15, 255],
                (true, false) => [30, 210, 110, 255],
                _ => [0; 4],
            });
        }
    }
    egui::IconData {
        rgba,
        width: 32,
        height: 32,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    log("started");
    let mut output = OutputStreamBuilder::open_default_stream()?;
    output.log_on_drop(false);
    // A damaged save file is kept aside instead of being overwritten.
    let saved = home("tinytune_playlists.json");
    let lists = match std::fs::read_to_string(&saved) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|_| {
            let _ = std::fs::rename(&saved, saved.with_extension("bak"));
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    };
    let mut app = App::new(output, lists);
    spawn_detached(prune_cache);
    app.find(false);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(std::sync::Arc::new(app_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "TinyTune",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            app.register_hotkeys(cc.egui_ctx.clone());
            Ok(Box::new(app))
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_track(id: &str, title: &str, artist: &str, album: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            ..Track::default()
        }
    }

    #[test]
    fn parses_suggestions() {
        let parsed = parse_suggestions(&json!(["des", ["despacito", "desire"]])).unwrap();
        assert_eq!(parsed, ["despacito", "desire"]);
        assert!(parse_suggestions(&json!(["des", null])).is_err());
    }

    #[test]
    fn parses_song_artist_album_and_next_page() {
        let column = |runs: Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        let album = json!({"text": "Album", "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_1"}}});
        let reply = json!({"shelf": {
            "contents": [{"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": "abc"},
                "flexColumns": [
                    column(json!([{"text": "Song"}])),
                    column(json!([{"text": "A"}, {"text": " & "}, {"text": "B"},
                                  {"text": " • "}, album, {"text": " • "}, {"text": "3:05"}]))
                ]
            }}],
            "continuations": [{"nextContinuationData": {"continuation": "more"}}]
        }});
        let (tracks, next) = parse_page(&reply);
        let t = &tracks[0];
        assert_eq!(
            (t.title.as_str(), t.artist.as_str(), t.album.as_str()),
            ("Song", "A & B", "Album")
        );
        assert_eq!(t.album_id, "MPREb_1");
        assert_eq!(t.duration, Some(185));
        assert_eq!(parse_time("18446744073709551615:1"), None);
        assert_eq!(next.as_deref(), Some("more"));
    }

    #[test]
    fn search_keeps_service_order_and_removes_duplicate_tracks() {
        let tracks = unique_tracks(vec![
            test_track("first", "First result", "Artist", ""),
            test_track("second", "Second result", "Artist", ""),
            test_track("first", "Duplicate result", "Artist", ""),
        ]);

        assert_eq!(
            tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn ranking_prefers_the_song_and_artist_asked_for() {
        let tracks = vec![
            test_track("1", "Blinding Lights (Karaoke Version)", "Sing King", ""),
            test_track("2", "Lights", "Ellie Goulding", ""),
            test_track("3", "Blinding Lights (Remix)", "The Weeknd", ""),
            test_track("4", "Blinding Lights", "The Weeknd", ""),
            test_track("5", "blinding lights", "The Weeknd", ""),
        ];
        let ids = |query| {
            rank_tracks(query, tracks.clone())
                .into_iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("blinding lights weeknd")[..2], ["4", "3"]);
        assert_eq!(ids("blinding lights remix")[0], "3");
        // "5" is the same song as "4".
        assert_eq!(ids("blinding lights").len(), 4);
        // No matching words (for example a lyric search): keep YouTube's order.
        assert_eq!(ids("zzz")[..2], ["2", "4"]);
    }

    #[test]
    fn song_length_is_not_part_of_the_artist() {
        let column = |runs: Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        for (artists, expected) in [(json!([{"text": "Artist"}]), "Artist"), (json!([]), "")] {
            let reply = json!({"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": "x"},
                "flexColumns": [column(json!([{"text": "Song"}])), column(artists)],
                "fixedColumns": [{"text": {"runs": [{"text": "3:05"}]}}]
            }});
            let track = &parse_page(&reply).0[0];
            assert_eq!((track.artist.as_str(), track.duration), (expected, Some(185)));
        }
    }

    #[test]
    fn album_is_only_selected_for_a_nonempty_search() {
        let mut first = test_track("first", "First song", "Artist", "Exact album");
        first.album_id = "MPREalbum".into();
        let second = test_track("second", "Second song", "Artist", "Other album");
        let tracks = [first, second];

        assert!(album_candidate("", &tracks).is_none());
        assert_eq!(
            album_candidate("First song", &tracks).map(|track| track.album.as_str()),
            Some("Exact album")
        );
    }

    #[test]
    fn related_tracks_skip_the_current_song_and_searched_album() {
        let album = test_track("album", "Album song", "Artist", "Album");
        let related = filter_related_tracks(
            vec![
                test_track("current", "Current song", "Artist", "Album"),
                album.clone(),
                test_track("related", "Related song", "Artist", ""),
                test_track("related", "Duplicate", "Artist", ""),
            ],
            "current",
            &[album],
        );

        assert_eq!(
            related
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["related"]
        );
    }

    #[test]
    fn artwork_uses_smallest_thumbnail_that_fills_texture() {
        let thumbs = json!([
            {"width": 90, "height": 90, "url": "small"},
            {"width": 226, "height": 226, "url": "medium"},
            {"width": 544, "height": 544, "url": "large"}
        ]);
        assert_eq!(artwork_url(&thumbs), "medium");
        assert_eq!(artwork_url(&json!([{"url": "fallback"}])), "fallback");
    }

    #[test]
    fn loads_playlists_saved_by_older_versions() {
        let track: Track = serde_json::from_value(
            json!({"id": "a", "title": "b", "artist": "c", "art": "", "url": ""}),
        )
        .unwrap();
        assert_eq!(
            (
                track.duration,
                track.album.as_str(),
                track.album_id.as_str()
            ),
            (None, "", "")
        );
    }

    #[test]
    fn shuffle_keeps_every_item() {
        let mut items: Vec<usize> = (0..10).collect();
        shuffle(&mut items, 12345);
        assert_ne!(items, (0..10).collect::<Vec<_>>());
        items.sort_unstable();
        assert_eq!(items, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn playback_history_keeps_two_previous_tracks() {
        let mut queue = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(|id| test_track(id, id, "", ""))
            .collect::<Vec<_>>();
        let mut current = 4;

        trim_queue_history(&mut queue, &mut current);

        assert_eq!(current, 2);
        assert_eq!(
            queue
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "d", "e", "f"]
        );
    }

    #[test]
    fn radio_underrun_returns_a_silent_stereo_frame() {
        let (sender, rx) = mpsc::sync_channel(1);
        let mut live = Live {
            rx,
            buffer: Vec::new().into_iter(),
            silence_remaining: 0,
        };

        assert_eq!(live.next(), Some(0.0));
        assert_eq!(live.next(), Some(0.0));
        drop(sender);
        assert_eq!(live.next(), None);
    }

    #[test]
    fn shuffle_toggle_restores_default_upcoming_order() {
        let default_queue = vec![
            test_track("a", "A", "", ""),
            test_track("b", "B", "", ""),
            test_track("c", "C", "", ""),
            test_track("d", "D", "", ""),
        ];
        let mut queue = default_queue.clone();
        let mut restore = None;

        assert!(toggle_shuffle_queue(
            &mut queue,
            1,
            &mut restore,
            None,
            false,
            12345
        ));
        assert_eq!(queue[1].id, "b");
        let mut upcoming: Vec<_> = queue[2..].iter().map(|track| track.id.as_str()).collect();
        upcoming.sort_unstable();
        assert_eq!(upcoming, ["c", "d"]);

        assert!(!toggle_shuffle_queue(
            &mut queue,
            1,
            &mut restore,
            None,
            false,
            67890
        ));
        assert_eq!(
            queue
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d"]
        );
    }

    #[test]
    fn shuffle_fills_empty_up_next_from_playlist_and_can_restore_empty() {
        let playlist = vec![
            test_track("a", "A", "", ""),
            test_track("b", "B", "", ""),
            test_track("c", "C", "", ""),
        ];
        let mut queue = playlist.clone();
        let mut restore = None;

        assert!(toggle_shuffle_queue(
            &mut queue,
            2,
            &mut restore,
            Some(&playlist),
            false,
            12345
        ));
        assert_eq!(queue[2].id, "c");
        let mut upcoming: Vec<_> = queue[3..].iter().map(|track| track.id.as_str()).collect();
        upcoming.sort_unstable();
        assert_eq!(upcoming, ["a", "b"]);

        assert!(!toggle_shuffle_queue(
            &mut queue,
            2,
            &mut restore,
            Some(&playlist),
            false,
            67890
        ));
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn entire_playlist_shuffle_includes_songs_before_current_and_restores_default_queue() {
        let playlist = vec![
            test_track("a", "A", "", ""),
            test_track("b", "B", "", ""),
            test_track("c", "C", "", ""),
            test_track("d", "D", "", ""),
        ];
        let mut queue = playlist.clone();
        let mut restore = None;

        assert!(toggle_shuffle_queue(
            &mut queue,
            2,
            &mut restore,
            Some(&playlist),
            true,
            12345
        ));
        assert_eq!(queue[2].id, "c");
        let mut upcoming: Vec<_> = queue[3..].iter().map(|track| track.id.as_str()).collect();
        upcoming.sort_unstable();
        assert_eq!(upcoming, ["a", "b", "d"]);

        assert!(!toggle_shuffle_queue(
            &mut queue,
            2,
            &mut restore,
            Some(&playlist),
            true,
            67890
        ));
        assert_eq!(
            queue
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d"]
        );
    }

    #[test]
    fn playlist_sort_orders_by_selected_field_case_insensitively() {
        let mut tracks = vec![
            test_track("1", "z song", "alpha", "Second"),
            test_track("2", "A song", "Beta", "Third"),
            test_track("3", "M song", "Gamma", "First"),
        ];
        sort_tracks(&mut tracks, PlaylistSort::Artist);
        assert_eq!(tracks[0].id, "1");
        sort_tracks(&mut tracks, PlaylistSort::Album);
        assert_eq!(tracks[0].id, "3");
        sort_tracks(&mut tracks, PlaylistSort::Song);
        assert_eq!(tracks[0].id, "2");
    }

    #[test]
    fn cache_evicts_least_recently_used_first_and_spares_partial_files() {
        let dir = std::env::temp_dir().join(format!("tinytune-test-{}", seed()));
        std::fs::create_dir(&dir).unwrap();
        let now = SystemTime::now();
        for (name, age) in [
            ("old.m4a", 30),
            ("mid.m4a", 20),
            ("new.m4a", 10),
            ("x.tmp.m4a", 40),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, [1, 2, 3]).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(now - Duration::from_secs(age)).unwrap();
        }
        trim_cache(&dir, 5, Some(&dir.join("new.m4a")));
        assert!(!dir.join("old.m4a").exists() && !dir.join("mid.m4a").exists());
        assert!(dir.join("new.m4a").exists() && dir.join("x.tmp.m4a").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filenames_are_safe() {
        assert_eq!(safe_filename_component(r"CON:/song?*"), "CON__song__");
        assert_eq!(safe_filename_component("CON."), "_CON");
        assert_eq!(safe_filename_component("lpt3"), "_lpt3");
        assert_eq!(safe_filename_component("..."), "track");
        assert_eq!(
            safe_filename_component(&"🎵".repeat(50))
                .encode_utf16()
                .count(),
            80
        );
    }
}
