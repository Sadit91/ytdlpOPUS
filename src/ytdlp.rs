//! The download pipeline: yt-dlp invocation, metadata extraction, lossless
//! WebM→Opus remux, and album-art embedding.
//!
//! Core guarantee (the whole point of this program): the audio is the ORIGINAL
//! YouTube stream, never re-encoded. No `-x` / `--audio-format` flags anywhere.
//! YouTube audio arrives as Opus-in-WebM; we remux it with `ffmpeg -c copy`
//! (stream copy, container swap only) and embed cover art ourselves.

use crate::Msg;
use crate::ogg;
use crate::tools;

use image::codecs::jpeg::JpegEncoder;
use image::ImageEncoder;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

const AUDIO_EXTS: &[&str] = &["mp3", "opus", "m4a", "webm", "ogg"];

pub fn detect_platform(url: &str) -> &'static str {
    let l = url.to_lowercase();
    if l.contains("soundcloud.com") {
        "soundcloud"
    } else if l.contains("youtube.com") || l.contains("youtu.be") {
        if l.contains("music.youtube.com") {
            "youtube_music"
        } else {
            "youtube"
        }
    } else if l.contains("spotify.com") {
        "spotify"
    } else if l.contains("bandcamp.com") {
        "bandcamp"
    } else if l.contains("vimeo.com") {
        "vimeo"
    } else {
        "unknown"
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str().to_lowercase().as_str(),
        None => String::new(),
    }
}

fn format_spec(platform: &str) -> String {
    match platform {
        // SoundCloud: prefer original upload, then best audio
        "soundcloud" => "soundcloud:original+bestaudio/bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio".to_string(),
        // YouTube Music / YouTube: native Opus first — never re-encode
        "youtube_music" | "youtube" => "bestaudio[ext=webm][acodec=opus]/bestaudio[ext=m4a]/bestaudio".to_string(),
        _ => "bestaudio".to_string(),
    }
}

/// Sanitize a string for use as a filename component (mirrors the Python
/// original: invalid chars → '_', drop control chars, NFKD → ASCII, collapse
/// whitespace, truncate at 150 chars).
fn sanitize(name: &str) -> String {
    let mut name = name.to_string();
    for ch in ["<", ">", "\"", ":", "/", "\\", "|", "?", "*"] {
        name = name.replace(ch, "_");
    }
    name = name.chars().filter(|c| (*c as u32) >= 32).collect();
    let decomposed: String = name.nfd().collect();
    name = decomposed.chars().filter(|c| c.is_ascii()).collect();
    name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = name.chars().collect();
    if chars.len() > 150 {
        name = chars[..150].iter().collect::<String>() + "...";
    }
    name
}

pub fn safe_filename(title: &str, artist: &str) -> String {
    if title.is_empty() || title == "Unknown" {
        return "unknown_track".to_string();
    }
    if artist.is_empty() || artist == "Unknown Artist" || artist == "Unknown" {
        sanitize(title)
    } else {
        sanitize(&format!("{artist} - {title}"))
    }
}

pub fn safe_folder_name(name: &str) -> String {
    if name.is_empty() || name == "Unknown" {
        "Unknown Folder".to_string()
    } else {
        sanitize(name)
    }
}

fn ytdlp_path() -> Result<PathBuf, String> {
    tools::find_ytdlp().ok_or_else(|| {
        "yt-dlp is missing and could not be set up automatically \
         (check your internet connection and try again)."
            .to_string()
    })
}

fn tail(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 600 {
        let rest: Vec<char> = s.chars().collect();
        format!("...{}", rest[rest.len() - 600..].iter().collect::<String>())
    } else {
        s.to_string()
    }
}

/// Run yt-dlp capturing stdout (for --dump-json / --dump-single-json).
fn run_capture(args: &[&str]) -> Result<String, String> {
    let ytdlp = ytdlp_path()?;
    let out = tools::quiet_command(&ytdlp.to_string_lossy(), args)
        .output()
        .map_err(|e| format!("failed to run yt-dlp: {e}"))?;
    if !out.status.success() {
        let mut err = String::from_utf8_lossy(&out.stderr).to_string();
        if err.trim().is_empty() {
            err = String::from_utf8_lossy(&out.stdout).to_string();
        }
        return Err(format!("yt-dlp exited with {}: {}", out.status, tail(&err)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Pump a stream into log messages, splitting on both \n and \r so progress
/// updates show up live.
fn pump<R: std::io::Read>(mut r: R, tx: Sender<Msg>, prefix: &str) {
    let mut buf = [0u8; 4096];
    let mut acc: Vec<u8> = Vec::new();
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                loop {
                    let split = acc
                        .iter()
                        .position(|&b| b == b'\n' || b == b'\r');
                    match split {
                        Some(i) => {
                            let line = String::from_utf8_lossy(&acc[..i]).trim().to_string();
                            if !line.is_empty() {
                                if prefix.is_empty() {
                                    let _ = tx.send(Msg::Log(line));
                                } else {
                                    let _ = tx.send(Msg::Log(format!("{prefix}{line}")));
                                }
                            }
                            acc.drain(..=i);
                        }
                        None => break,
                    }
                }
            }
            Err(_) => break,
        }
    }
    let line = String::from_utf8_lossy(&acc).trim().to_string();
    if !line.is_empty() {
        let _ = tx.send(Msg::Log(line));
    }
}

/// Run a program streaming its output to the log (stdout and stderr merged,
/// like the Python original).
fn stream_run(program: &str, args: &[&str], tx: &Sender<Msg>) -> Result<(), String> {
    use std::process::Stdio;
    let mut child = tools::quiet_command(program, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start {program}: {e}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let tx1 = tx.clone();
    let tx2 = tx.clone();
    let h1 = std::thread::spawn(move || pump(stdout, tx1, ""));
    let h2 = std::thread::spawn(move || pump(stderr, tx2, "[stderr] "));
    let status = child
        .wait()
        .map_err(|e| format!("failed to wait for {program}: {e}"))?;
    let _ = h1.join();
    let _ = h2.join();
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

fn now_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let sod = secs % 86400;
    let (h, mi, se) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // civil calendar from days since epoch (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{se:02} (UTC)")
}

fn log_failed(failed_file: &Path, url: &str, title: &str, artist: &str, error: &str, tx: &Sender<Msg>) {
    let _ = tx.send(Msg::Log(format!("[!] {error}")));
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).open(failed_file) {
        let _ = writeln!(f, "Title: {title}");
        let _ = writeln!(f, "Artist: {artist}");
        let _ = writeln!(f, "URL: {url}");
        let _ = writeln!(f, "Error: {error}");
        let _ = writeln!(f, "Time: {}", now_utc());
        let _ = writeln!(f, "{}", "-".repeat(50));
        let _ = writeln!(f);
    }
}

/// Find an existing downloaded file whose name starts with `stem` and has an
/// audio extension (mirrors the Python `glob(f"{stem}.*")` check — done
/// properly, i.e. it actually skips re-downloads).
fn find_existing(out_dir: &Path, stem: &str) -> Option<PathBuf> {
    let rd = fs::read_dir(out_dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            if AUDIO_EXTS.contains(&ext.to_lowercase().as_str())
                && p.file_stem().and_then(|s| s.to_str()) == Some(stem)
            {
                return Some(p);
            }
        }
    }
    None
}

struct TrackInfo {
    title: String,
    artist: String,
    album: String,
    thumbnail: Option<String>,
    quality: String,
    duration: f64,
}

fn str_field(v: Option<&Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(val) = v.and_then(|info| info.get(k)) {
            if let Some(s) = val.as_str() {
                if !s.is_empty() && s != "null" {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

fn extract(info: &Value, platform: &str) -> TrackInfo {
    let title = str_field(Some(info), &["title"]).unwrap_or_else(|| "Unknown Title".to_string());
    let mut artist = if platform == "soundcloud" {
        str_field(Some(info), &["uploader", "artist", "creator"])
    } else {
        str_field(Some(info), &["artist", "uploader", "creator"])
    }
    .unwrap_or_else(|| "Unknown Artist".to_string());
    // Strip " - Topic" from YouTube Music channel names
    if artist.contains(" - Topic") {
        artist = artist.replace(" - Topic", "");
    }
    let album = str_field(Some(info), &["album", "playlist"])
        .unwrap_or_else(|| "Unknown Album".to_string());
    // thumbnail: info['thumbnail'] or last of info['thumbnails']
    let thumbnail = str_field(Some(info), &["thumbnail"]).or_else(|| {
        info.get("thumbnails")
            .and_then(|t| t.as_array())
            .and_then(|a| a.last())
            .and_then(|v| str_field(Some(v), &["url"]))
    });
    let quality = if let Some(abr) = info.get("abr").and_then(|v| v.as_f64()) {
        format!("{abr}kbps")
    } else if let Some(asr) = info.get("asr").and_then(|v| v.as_f64()) {
        format!("{asr}Hz")
    } else {
        "Unknown".to_string()
    };
    let duration = info.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    TrackInfo {
        title,
        artist,
        album,
        thumbnail,
        quality,
        duration,
    }
}

/// Fetch a thumbnail, decode it, and re-encode as JPEG q90 (mirrors the
/// Python Pillow pipeline). Unknown formats (e.g. WebP) go through ffmpeg.
fn fetch_and_encode_jpeg(url: &str) -> Result<(Vec<u8>, u32, u32), String> {
    use std::io::Read;
    let resp = ureq::get(url)
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ytdlpopus/1.0")
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|e| format!("thumbnail download failed: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(20 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("thumbnail read failed: {e}"))?;

    let img = match image::load_from_memory(&bytes) {
        Ok(img) => img,
        Err(_) => {
            // Not a format the image crate knows (WebP etc.) → let ffmpeg do it
            let tmp = std::env::temp_dir().join(format!(
                "ytdlpopus_thumb_{}.img",
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::write(&tmp, &bytes).map_err(|e| format!("temp write failed: {e}"))?;
            let jpg = tmp.with_extension("jpg");
            let ffmpeg = tools::find_ffmpeg().ok_or_else(|| {
                "ffmpeg not found (needed to convert this thumbnail format)".to_string()
            })?;
            let out = tools::quiet_command(&ffmpeg.to_string_lossy(), &["-y", "-i", &tmp.to_string_lossy(), "-frames:v", "1", "-q:v", "2", &jpg.to_string_lossy()])
                .output()
                .map_err(|e| format!("ffmpeg thumbnail conversion failed: {e}"))?;
            let _ = fs::remove_file(&tmp);
            if !out.status.success() || !jpg.exists() {
                return Err("thumbnail conversion failed".to_string());
            }
            image::load_from_memory(&fs::read(&jpg).map_err(|e| format!("read failed: {e}"))?)
                .map_err(|e| format!("converted thumbnail is not decodable: {e}"))?
        }
    };
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    let mut out = Vec::new();
    let enc = JpegEncoder::new_with_quality(&mut out, 90);
    let raw = rgb.into_raw();
    enc.write_image(&raw, w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok((out, w, h))
}

pub fn download_track(url: &str, out_dir: &Path, failed_file: &Path, tx: &Sender<Msg>) -> bool {
    let mut title = "Unknown Title".to_string();
    let mut artist = "Unknown Artist".to_string();

    let platform = detect_platform(url);
    let _ = tx.send(Msg::Log(format!(
        "[*] Detected platform: {}",
        capitalize(platform)
    )));
    let _ = tx.send(Msg::Log("[*] Getting audio information...".to_string()));

    // ---- metadata via --dump-json ----
    let mut info_args: Vec<&str> = vec!["--dump-json", "--no-playlist"];
    info_args.extend_from_slice(&["--js-runtimes", "node", "--remote-components", "ejs:github"]);
    info_args.push(url);
    let info_str = match run_capture(&info_args) {
        Ok(s) => s,
        Err(e) => {
            log_failed(failed_file, url, &title, &artist, &format!("Failed to get audio information: {e}"), tx);
            return false;
        }
    };
    let info: Value = match serde_json::from_str(&info_str) {
        Ok(v) => v,
        Err(e) => {
            log_failed(failed_file, url, &title, &artist, &format!("Bad info JSON: {e}"), tx);
            return false;
        }
    };
    let meta = extract(&info, platform);
    title = meta.title.clone();
    artist = meta.artist.clone();

    let spec = format_spec(platform);
    let stem = safe_filename(&title, &artist);
    let out_file = out_dir.join(&stem);

    // ---- already downloaded? (fixed: the Python check never matched because
    // it tested the extension-less path) ----
    if let Some(existing) = find_existing(out_dir, &stem) {
        let size = fs::metadata(&existing).map(|m| m.len()).unwrap_or(0);
        let _ = tx.send(Msg::Log(format!(
            "[*] File already exists: {} ({:.1} MB)",
            existing.file_name().unwrap_or_default().to_string_lossy(),
            size as f64 / 1_048_576.0
        )));
        return true;
    }
    if let Err(e) = fs::create_dir_all(out_dir) {
        log_failed(failed_file, url, &title, &artist, &format!("Cannot create output folder: {e}"), tx);
        return false;
    }

    let _ = tx.send(Msg::Log(format!("[*] Downloading: {artist} - {title}")));
    if meta.quality != "Unknown" {
        let _ = tx.send(Msg::Log(format!("[*] Quality: {}", meta.quality)));
    }
    if meta.duration > 0.0 {
        let mins = (meta.duration as u64) / 60;
        let secs = (meta.duration as u64) % 60;
        let _ = tx.send(Msg::Log(format!("[*] Duration: {mins}:{secs:02}")));
    }

    // ---- the yt-dlp download command (all the fixes) ----
    // NOTE: no -x / --audio-format here — that would re-encode the original
    // Opus stream. The output template ends in %(ext)s so yt-dlp writes the
    // native container extension (literal '%' in titles escaped as '%%').
    let template = format!(
        "{}.%(ext)s",
        out_file.to_string_lossy().replace('%', "%%")
    );
    let mut args: Vec<String> = vec![
        "-f".to_string(),
        spec,
        "--no-playlist".to_string(),
        "--embed-metadata".to_string(),
        "--no-embed-thumbnail".to_string(), // album art is embedded by us afterwards
        "--no-embed-chapters".to_string(),
        "--no-embed-info-json".to_string(),
        "--add-metadata".to_string(),
        "-o".to_string(),
        template,
        // Node.js + EJS challenge solver: without these, YouTube often
        // returns HTTP 403 on the audio stream.
        "--js-runtimes".to_string(),
        "node".to_string(),
        "--remote-components".to_string(),
        "ejs:github".to_string(),
    ];
    if let Some(ff) = tools::find_ffmpeg() {
        args.push("--ffmpeg-location".to_string());
        args.push(ff.to_string_lossy().to_string());
    }
    args.push(url.to_string());
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

    let _ = tx.send(Msg::Log(format!("[*] Output file: {stem}")));
    let _ = tx.send(Msg::Log("[*] Album art: will embed track thumbnail if available".to_string()));

    let ytdlp = match ytdlp_path() {
        Ok(p) => p,
        Err(e) => {
            log_failed(failed_file, url, &title, &artist, &e, tx);
            return false;
        }
    };
    let dl_result = stream_run(&ytdlp.to_string_lossy(), &arg_refs, tx);

    // ---- locate the downloaded file ----
    let downloaded = find_existing(out_dir, &stem);
    let ok = dl_result.is_ok() && downloaded.as_ref().map_or(false, |p| p.exists());
    if !ok {
        let err = match dl_result {
            Ok(_) => "downloaded file not found after yt-dlp finished".to_string(),
            Err(e) => e,
        };
        log_failed(failed_file, url, &title, &artist, &err, tx);
        return false;
    }

    let mut final_file = downloaded.unwrap();

    // ---- remux WebM → Opus (lossless stream copy, no re-encode) ----
    if final_file.extension().and_then(|e| e.to_str()) == Some("webm") {
        if let Some(ffmpeg) = tools::find_ffmpeg() {
            let opus_file = out_dir.join(format!("{}.opus", stem));
            let remux = tools::quiet_command(
                &ffmpeg.to_string_lossy(),
                &[
                    "-y",
                    "-i",
                    &final_file.to_string_lossy(),
                    "-c",
                    "copy",
                    "-vn",
                    &opus_file.to_string_lossy(),
                ],
            )
            .output();
            match remux {
                Ok(out) if out.status.success() && opus_file.exists() => {
                    let _ = fs::remove_file(&final_file);
                    final_file = opus_file;
                    let _ = tx.send(Msg::Log(
                        "[*] Remuxed WebM → Opus (stream copy — audio untouched)".to_string(),
                    ));
                }
                Ok(out) => {
                    let _ = tx.send(Msg::Log(format!(
                        "[!] Remux failed ({}): {}",
                        out.status,
                        tail(&String::from_utf8_lossy(&out.stderr))
                    )));
                }
                Err(e) => {
                    let _ = tx.send(Msg::Log(format!("[!] Could not run ffmpeg: {e}")));
                }
            }
        } else {
            let _ = tx.send(Msg::Log(
                "[!] ffmpeg not found — keeping the .webm file as-is".to_string(),
            ));
        }
    }

    // ---- embed album art (front cover) into the .opus file ----
    if let Some(thumb) = &meta.thumbnail {
        if final_file.extension().and_then(|e| e.to_str()) == Some("opus") {
            match fetch_and_encode_jpeg(thumb) {
                Ok((jpeg, w, h)) => {
                    let bytes = match fs::read(&final_file) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = tx.send(Msg::Log(format!("[!] Album art embedding failed: {e}")));
                            report_done(final_file, tx);
                            return true;
                        }
                    };
                    match ogg::embed(
                        &bytes,
                        Some(&meta.title),
                        Some(&meta.artist),
                        Some(&meta.album),
                        Some((&jpeg, "image/jpeg", w, h)),
                    ) {
                        Ok(new_bytes) => {
                            if fs::write(&final_file, &new_bytes).is_ok() {
                                let _ = tx.send(Msg::Log(format!(
                                    "[+] Album art embedded: {}",
                                    final_file.file_name().unwrap_or_default().to_string_lossy()
                                )));
                            } else {
                                let _ = tx.send(Msg::Log("[!] Could not write updated file".to_string()));
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Msg::Log(format!("[!] Album art embedding failed: {e}")));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Msg::Log(format!("[!] Album art embedding failed: {e}")));
                }
            }
        }
    }

    report_done(final_file, tx);
    true
}

fn report_done(final_file: PathBuf, tx: &Sender<Msg>) {
    let size = fs::metadata(&final_file).map(|m| m.len()).unwrap_or(0);
    let _ = tx.send(Msg::Log(format!(
        "[+] Download complete: {} ({:.1} MB)",
        final_file.file_name().unwrap_or_default().to_string_lossy(),
        size as f64 / 1_048_576.0
    )));
}

pub fn process_playlist(url: &str, out_dir: &Path, failed_file: &Path, tx: &Sender<Msg>) -> bool {
    let _ = tx.send(Msg::Log(format!("[*] Processing playlist: {url}")));
    let platform = detect_platform(url);
    let _ = tx.send(Msg::Log(format!(
        "[*] Detected platform: {}",
        capitalize(platform)
    )));

    let mut args: Vec<&str> = vec!["--flat-playlist", "--dump-single-json"];
    args.extend_from_slice(&["--js-runtimes", "node", "--remote-components", "ejs:github"]);
    args.push(url);
    let raw = match run_capture(&args) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(Msg::Log(format!("[!] Failed to get playlist info: {e}")));
            return false;
        }
    };
    let data: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Msg::Log(format!("[!] Bad playlist JSON: {e}")));
            return false;
        }
    };
    let playlist_title = str_field(Some(&data), &["title"]).unwrap_or_else(|| "Playlist".to_string());
    let entries: Vec<Value> = data
        .get("entries")
        .or_else(|| data.get("_entries"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let _ = tx.send(Msg::Log(format!("[*] Playlist: {playlist_title}")));
    let _ = tx.send(Msg::Log(format!("[*] Total tracks: {}", entries.len())));

    let playlist_dir = out_dir.join(safe_folder_name(&playlist_title));
    if let Err(e) = fs::create_dir_all(&playlist_dir) {
        let _ = tx.send(Msg::Log(format!("[!] Cannot create playlist folder: {e}")));
        return false;
    }

    let total = entries.len();
    let mut successful = 0usize;
    for (i, entry) in entries.iter().enumerate() {
        let track_url = str_field(Some(entry), &["url", "webpage_url"]).or_else(|| {
            str_field(Some(entry), &["id"]).map(|id| {
                if platform == "soundcloud" {
                    format!("https://soundcloud.com/{id}")
                } else {
                    format!("https://youtube.com/watch?v={id}")
                }
            })
        });
        match track_url {
            Some(u) => {
                let _ = tx.send(Msg::Log(format!("[*] Track {}/{total}", i + 1)));
                if download_track(&u, &playlist_dir, failed_file, tx) {
                    successful += 1;
                }
            }
            None => {
                let _ = tx.send(Msg::Log(format!("[!] Skipping entry {} - no URL found", i + 1)));
            }
        }
        if i + 1 < total {
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    let _ = tx.send(Msg::Log("[*] Playlist download completed!".to_string()));
    let _ = tx.send(Msg::Log(format!(
        "[*] Successful: {successful}/{total} tracks"
    )));
    successful > 0
}

pub fn process_url(url: &str, out_dir: &Path, failed_file: &Path, tx: &Sender<Msg>) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        let _ = tx.send(Msg::Log(
            "[*] Please provide a valid URL (starting with http:// or https://)".to_string(),
        ));
        let _ = tx.send(Msg::Done("Invalid URL".to_string()));
        return;
    }
    // First run (or a fresh machine): fetch any missing tools, silently.
    if let Err(e) = tools::ensure_tools(tx) {
        let _ = tx.send(Msg::Log(format!("[!] Setup failed: {e}")));
        let _ = tx.send(Msg::Done("Setup failed".to_string()));
        return;
    }
    let lower = url.to_lowercase();
    let is_playlist = ["playlist", "set/", "album", "list="]
        .iter()
        .any(|x| lower.contains(x));
    if is_playlist {
        let _ = tx.send(Msg::Log("[*] Detected playlist/set/album".to_string()));
        let ok = process_playlist(url, out_dir, failed_file, tx);
        let _ = tx.send(Msg::Done(if ok {
            "Playlist finished".to_string()
        } else {
            "Playlist failed".to_string()
        }));
    } else {
        let _ = tx.send(Msg::Log("[*] Detected single track".to_string()));
        let ok = download_track(url, out_dir, failed_file, tx);
        let _ = tx.send(Msg::Done(if ok {
            "Done".to_string()
        } else {
            "Download failed".to_string()
        }));
    }
}

pub fn retry_failed(failed_file: &Path, out_dir: &Path, tx: &Sender<Msg>) {
    let content = match fs::read_to_string(failed_file) {
        Ok(s) => s,
        Err(_) => {
            let _ = tx.send(Msg::Log("[*] No failed downloads to retry.".to_string()));
            let _ = tx.send(Msg::Done("Nothing to retry".to_string()));
            return;
        }
    };
    let urls: Vec<String> = content
        .lines()
        .filter(|l| l.starts_with("URL: "))
        .map(|l| l[5..].trim().to_string())
        .collect();
    if urls.is_empty() {
        let _ = tx.send(Msg::Log("[*] No failed downloads to retry.".to_string()));
        let _ = tx.send(Msg::Done("Nothing to retry".to_string()));
        return;
    }
    if let Err(e) = tools::ensure_tools(tx) {
        let _ = tx.send(Msg::Log(format!("[!] Setup failed: {e}")));
        let _ = tx.send(Msg::Done("Setup failed".to_string()));
        return;
    }
    // Clear the log first; new failures during the retry get appended.
    let _ = fs::write(failed_file, "");
    let _ = tx.send(Msg::Log(format!(
        "[*] Retrying {} failed downloads...",
        urls.len()
    )));
    let mut ok = 0usize;
    for (i, url) in urls.iter().enumerate() {
        let _ = tx.send(Msg::Log(format!(
            "[*] Retrying {}/{}: {url}",
            i + 1,
            urls.len()
        )));
        if download_track(url, out_dir, failed_file, tx) {
            ok += 1;
            let _ = tx.send(Msg::Log("[+] Successfully retried".to_string()));
        } else {
            let _ = tx.send(Msg::Log("[!] Still failed".to_string()));
        }
        if i + 1 < urls.len() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    let _ = tx.send(Msg::Log(format!(
        "[*] Retry completed: {ok}/{} successful",
        urls.len()
    )));
    let _ = tx.send(Msg::Done(format!("Retry: {ok}/{} succeeded", urls.len())));
}
