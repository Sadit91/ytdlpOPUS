//! Locating external tools (yt-dlp, ffmpeg, node) and spawning children
//! without flashing console windows. Anything that is missing is fetched
//! automatically into a per-user cache folder — the program stays a single
//! executable and never shows a console window.

use std::path::{Path, PathBuf};
use std::process::Command;

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts = if name.ends_with(".exe") {
        vec![name.to_string()]
    } else {
        vec![format!("{name}.exe"), name.to_string()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let cand = dir.join(ext);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Where auto-provisioned tools are cached (per-user, needs no admin rights).
pub fn tools_dir() -> PathBuf {
    local_appdata().join("ytdlpopus").join("tools")
}

/// Find ffmpeg.exe: cache, next to the exe, parent dir, WinGet links, PATH.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let candidates = [
        tools_dir().join("ffmpeg.exe"),
        exe_dir().join("ffmpeg.exe"),
        exe_dir().join("..").join("ffmpeg.exe"),
        local_appdata().join(r"Microsoft\WinGet\Links\ffmpeg.exe"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    find_in_path("ffmpeg.exe")
}

/// Find yt-dlp: cache, next to the exe (bundled), venv script dir, PATH.
pub fn find_ytdlp() -> Option<PathBuf> {
    let candidates = [
        tools_dir().join("yt-dlp.exe"),
        exe_dir().join("yt-dlp.exe"),
        exe_dir().join(r"venv\Scripts\yt-dlp.exe"),
        exe_dir().join("..").join("venv").join("Scripts").join("yt-dlp.exe"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    find_in_path("yt-dlp.exe").or_else(|| find_in_path("yt-dlp"))
}

/// Find node.exe: cache, Program Files, WinGet links, PATH. YouTube's
/// signature challenge needs a JS runtime; yt-dlp finds node through PATH.
pub fn find_node() -> Option<PathBuf> {
    let candidates = [
        tools_dir().join("node.exe"),
        PathBuf::from(r"C:\Program Files\nodejs\node.exe"),
        local_appdata().join(r"Microsoft\WinGet\Links\node.exe"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    find_in_path("node.exe")
}

/// Build a Command that runs quietly on Windows and can find node.exe
/// even if it is not on the current PATH (GUI apps launched from Explorer
/// may miss it).
pub fn quiet_command(program: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);

    // Make sure node (system install or auto-provisioned cache) and winget
    // links are reachable for the child.
    let mut extra = String::new();
    for dir in [
        tools_dir().display().to_string(),
        r"C:\Program Files\nodejs".to_string(),
        local_appdata().join(r"Microsoft\WinGet\Links").display().to_string(),
    ] {
        if Path::new(&dir).is_dir() {
            if !extra.is_empty() {
                extra.push(';');
            }
            extra.push_str(&dir);
        }
    }
    if !extra.is_empty() {
        let mut path = std::env::var_os("PATH").unwrap_or_default();
        path.push(";");
        path.push(&extra);
        cmd.env("PATH", path);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd
}

// ---------------------------------------------------------------------------
// Auto-provisioning: download missing tools once into the cache folder.
// ---------------------------------------------------------------------------

use crate::Msg;
use serde_json::Value;
use std::fs;
use std::sync::mpsc::Sender;
use std::time::Duration;

fn tmp_sibling(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

/// Download `url` into `dest` (via a .part file, then rename), logging
/// progress every 16 MB.
fn download_file(url: &str, dest: &Path, tx: &Sender<Msg>) -> Result<(), String> {
    use std::io::{Read, Write};
    let resp = ureq::get(url)
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ytdlpopus/1.0")
        .timeout(Duration::from_secs(600))
        .call()
        .map_err(|e| format!("download of {url} failed: {e}"))?;
    let total = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let mut reader = resp.into_reader();
    let part = tmp_sibling(dest);
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut out =
        fs::File::create(&part).map_err(|e| format!("cannot write {}: {e}", part.display()))?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut written: u64 = 0;
    let mut next_report: u64 = 16 * 1024 * 1024;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read from {url} failed: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("write to {} failed: {e}", part.display()))?;
        written += n as u64;
        if written >= next_report {
            let msg = if total > 0 {
                format!(
                    "[*] ... {:.1} / {:.1} MB",
                    written as f64 / 1_048_576.0,
                    total as f64 / 1_048_576.0
                )
            } else {
                format!("[*] ... {:.1} MB", written as f64 / 1_048_576.0)
            };
            let _ = tx.send(Msg::Log(msg));
            next_report += 16 * 1024 * 1024;
        }
    }
    drop(out);
    // A Windows executable must start with the MZ magic; a redirect or an
    // error page would produce something else.
    if dest.extension().and_then(|e| e.to_str()) == Some("exe") {
        let mut head = [0u8; 2];
        let ok = fs::File::open(&part)
            .and_then(|mut f| f.read_exact(&mut head).map(|_| ()))
            .map(|_| head == *b"MZ")
            .unwrap_or(false);
        if !ok {
            let _ = fs::remove_file(&part);
            return Err(format!("{url} did not deliver a valid executable"));
        }
    }
    fs::rename(&part, dest)
        .map_err(|e| format!("cannot finalize {}: {e}", dest.display()))?;
    let _ = tx.send(Msg::Log(format!(
        "[+] {} ready ({:.1} MB)",
        dest.display(),
        written as f64 / 1_048_576.0
    )));
    Ok(())
}

/// Find `want_name` inside a zip and extract it to `dest`.
fn extract_from_zip(zip_path: &Path, want_name: &str, dest: &Path, tx: &Sender<Msg>) -> Result<(), String> {
    use std::io::copy;
    let file =
        fs::File::open(zip_path).map_err(|e| format!("cannot open {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("{} is not a valid zip: {e}", zip_path.display()))?;
    let mut target: Option<usize> = None;
    for i in 0..archive.len() {
        let f = archive.by_index(i).map_err(|e| format!("zip read error: {e}"))?;
        if Path::new(f.name()).file_name().and_then(|s| s.to_str()) == Some(want_name) {
            target = Some(i);
            break;
        }
    }
    let idx = target.ok_or_else(|| format!("{} does not contain {want_name}", zip_path.display()))?;
    let mut src = archive.by_index(idx).map_err(|e| format!("zip read error: {e}"))?;
    let part = tmp_sibling(dest);
    let mut out =
        fs::File::create(&part).map_err(|e| format!("cannot write {}: {e}", part.display()))?;
    copy(&mut src, &mut out).map_err(|e| format!("zip extraction failed: {e}"))?;
    drop(out);
    fs::rename(&part, dest)
        .map_err(|e| format!("cannot finalize {}: {e}", dest.display()))?;
    let _ = tx.send(Msg::Log(format!("[+] {} installed", dest.display())));
    Ok(())
}

/// Fetch ffmpeg.exe: Gyan essentials (smaller), falling back to BtbN builds.
fn download_ffmpeg(tx: &Sender<Msg>) -> Result<(), String> {
    let dest = tools_dir().join("ffmpeg.exe");
    let zip = tools_dir().join("ffmpeg.zip");
    let urls = [
        "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
        "https://github.com/BtbN/FFmpeg-Builds/releases/latest/download/ffmpeg-master-latest-win64-gpl.zip",
    ];
    let mut last_err = String::from("no source worked");
    for url in urls {
        match download_file(url, &zip, tx) {
            Ok(_) => match extract_from_zip(&zip, "ffmpeg.exe", &dest, tx) {
                Ok(_) => {
                    let _ = fs::remove_file(&zip);
                    return Ok(());
                }
                Err(e) => last_err = format!("{url}: {e}"),
            },
            Err(e) => last_err = format!("{url}: {e}"),
        }
    }
    Err(format!("ffmpeg could not be set up automatically: {last_err}"))
}

/// Fetch node.exe: newest LTS from the official version index.
fn download_node(tx: &Sender<Msg>) -> Result<(), String> {
    let resp = ureq::get("https://nodejs.org/dist/index.json")
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ytdlpopus/1.0")
        .timeout(Duration::from_secs(60))
        .call()
        .map_err(|e| format!("cannot fetch the Node.js version list: {e}"))?;
    let text = resp.into_string().map_err(|e| format!("bad version list: {e}"))?;
    let entries: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("bad version list: {e}"))?;
    let version = entries
        .iter()
        .filter_map(|e| {
            let lts = e.get("lts")?;
            if lts.as_str().is_some() {
                e.get("version").and_then(|v| v.as_str()).map(str::to_string)
            } else {
                None
            }
        })
        .next()
        .ok_or_else(|| "no LTS Node.js version listed".to_string())?;
    let url = format!("https://nodejs.org/dist/{version}/node-{version}-win-x64.zip");
    let zip = tools_dir().join("node.zip");
    download_file(&url, &zip, tx)?;
    extract_from_zip(&zip, "node.exe", &tools_dir().join("node.exe"), tx)?;
    let _ = fs::remove_file(&zip);
    Ok(())
}

/// Make sure the pipeline's external tools (yt-dlp, ffmpeg, node) exist.
/// Whatever is missing is downloaded once into the per-user cache folder —
/// silently, with no console windows and nothing to install by hand.
pub fn ensure_tools(tx: &Sender<Msg>) -> Result<(), String> {
    if find_ytdlp().is_none() {
        let _ = tx.send(
            Msg::Log("[*] yt-dlp missing — downloading it now (one-time, ~23 MB)".to_string()),
        );
        download_file(
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
            &tools_dir().join("yt-dlp.exe"),
            tx,
        )?;
    }
    if find_ffmpeg().is_none() {
        let _ = tx.send(
            Msg::Log("[*] ffmpeg missing — downloading it now (one-time, ~120 MB)".to_string()),
        );
        download_ffmpeg(tx)?;
    }
    if find_node().is_none() {
        let _ = tx.send(
            Msg::Log("[*] Node.js missing — downloading it now (one-time)".to_string()),
        );
        download_node(tx)?;
    }
    Ok(())
}