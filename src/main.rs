//! ytdlpopus — native Opus downloader for YouTube Music / YouTube / SoundCloud.
//!
//! GUI (egui/eframe) front-end over the yt-dlp + ffmpeg pipeline. The audio
//! is never re-encoded: YouTube's original Opus stream is kept, remuxed loss
//! into .opus, and cover art is embedded as a METADATA_BLOCK_PICTURE comment.
//!
//! Also usable from the command line:
//!   ytdlpopus.exe <url>          download one track/playlist
//!   ytdlpopus.exe --retry        retry previously failed downloads
//!   ytdlpopus.exe -f list.txt    download every URL in a file
#![windows_subsystem = "windows"]

mod ogg;
mod tools;
mod ytdlp;

use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn AllocConsole() -> i32;
}

pub enum Msg {
    Log(String),
    Done(String),
}

pub struct App {
    url: String,
    out_dir: String,
    log: Vec<String>,
    busy: bool,
    status: String,
    files: Vec<(String, u64, String)>,
    failed: usize,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    failed_file: PathBuf,
    out_path: PathBuf,
}

fn fmt_time(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let sod = secs % 86400;
    let (h, mi, _s) = (sod / 3600, (sod % 3600) / 60, sod % 60);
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
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let exe_dir = tools::exe_dir();
        let out_path = exe_dir.join("Audio Downloads");
        let failed_file = exe_dir.join("failed_downloads.txt");
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            url: String::new(),
            out_dir: out_path.display().to_string(),
            log: Vec::new(),
            busy: false,
            status: "Ready".to_string(),
            files: Vec::new(),
            failed: 0,
            tx,
            rx,
            failed_file,
            out_path,
        };
        app.log.push(format!("[*] Downloading to: {}", app.out_dir));
        app.refresh_files();
        app.count_failed();
        let _ = cc;
        app
    }

    fn refresh_files(&mut self) {
        self.files.clear();
        let mut stack = vec![self.out_path.clone()];
        while let Some(dir) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if matches!(
                            ext.to_lowercase().as_str(),
                            "opus" | "webm" | "m4a" | "ogg" | "mp3"
                        ) {
                            let rel = p
                                .strip_prefix(&self.out_path)
                                .unwrap_or(&p)
                                .display()
                                .to_string();
                            let meta = e.metadata();
                            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                            let mt = meta
                                .and_then(|m| m.modified())
                                .map(fmt_time)
                                .unwrap_or_default();
                            self.files.push((rel, size, mt));
                        }
                    }
                }
            }
        }
        self.files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    fn count_failed(&mut self) {
        self.failed = std::fs::read_to_string(&self.failed_file)
            .map(|s| s.lines().filter(|l| l.starts_with("URL: ")).count())
            .unwrap_or(0);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain messages from the worker thread.
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Log(l) => {
                    self.log.push(l);
                    if self.log.len() > 3000 {
                        let drop_n = self.log.len() - 3000;
                        self.log.drain(0..drop_n);
                    }
                }
                Msg::Done(s) => {
                    self.busy = false;
                    self.status = s;
                    self.refresh_files();
                    self.count_failed();
                }
            }
        }
        if self.busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.heading("ytdlpopus — Native Opus Downloader");
            ui.horizontal(|ui| {
                ui.label(format!("Status: {}", self.status));
                if self.busy {
                    ui.colored_label(egui::Color32::YELLOW, "working…");
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .hint_text("Paste a YouTube Music / YouTube / SoundCloud URL (playlists OK)"),
            );
            ui.add(egui::TextEdit::singleline(&mut self.out_dir).hint_text("Output folder"));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let can = !self.busy;
                if ui
                    .add_enabled(can, egui::Button::new("Download"))
                    .clicked()
                {
                    let url = self.url.trim().to_string();
                    if !url.is_empty() {
                        self.busy = true;
                        self.status = "Working…".to_string();
                        self.log.push(format!("[*] Processing: {url}"));
                        let tx = self.tx.clone();
                        let out = self.out_path.clone();
                        let ff = self.failed_file.clone();
                        std::thread::spawn(move || ytdlp::process_url(&url, &out, &ff, &tx));
                    } else {
                        self.log.push("[*] Please paste a URL first.".to_string());
                    }
                }
                if ui
                    .add_enabled(can, egui::Button::new("Retry failed"))
                    .clicked()
                {
                    self.busy = true;
                    self.status = "Retrying…".to_string();
                    let tx = self.tx.clone();
                    let out = self.out_path.clone();
                    let ff = self.failed_file.clone();
                    std::thread::spawn(move || ytdlp::retry_failed(&ff, &out, &tx));
                }
                if ui.button("Refresh").clicked() {
                    self.refresh_files();
                    self.count_failed();
                }
                if ui.button("Open folder").clicked() {
                    let _ = std::process::Command::new("explorer").arg(&self.out_path).spawn();
                }
            });
            ui.add_space(4.0);
            ui.separator();
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
        });

        egui::TopBottomPanel::bottom("files").show(ctx, |ui| {
            ui.label(format!(
                "Downloaded files: {}   |   Failed: {}",
                self.files.len(),
                self.failed
            ));
            egui::Grid::new("files_grid")
                .num_columns(3)
                .show(ui, |ui| {
                    ui.strong("File");
                    ui.strong("Size");
                    ui.strong("Modified");
                    ui.end_row();
                    for (name, size, mt) in &self.files {
                        ui.monospace(name);
                        ui.label(format!("{:.1} MB", *size as f64 / 1_048_576.0));
                        ui.label(mt.as_str());
                        ui.end_row();
                    }
                });
        });
    }
}

fn run_cli(args: &[String]) -> i32 {
    // This build has no console window (GUI subsystem). When used from a
    // command line, allocate one so output is visible.
    #[cfg(windows)]
    {
        let _ = unsafe { AllocConsole() };
    }
    let exe_dir = tools::exe_dir();
    let out_dir = exe_dir.join("Audio Downloads");
    let failed_file = exe_dir.join("failed_downloads.txt");

    // --retry
    if args.iter().any(|a| a == "--retry" || a == "-r") {
        let (tx, rx) = mpsc::channel();
        let ff = failed_file.clone();
        let od = out_dir.clone();
        std::thread::spawn(move || ytdlp::retry_failed(&ff, &od, &tx));
        loop {
            match rx.recv() {
                Ok(Msg::Log(l)) => println!("{l}"),
                Ok(Msg::Done(s)) => {
                    println!("[*] {s}");
                    break;
                }
                Err(_) => break,
            }
        }
        return 0;
    }

    // -f <file>: one URL per line
    if let Some(pos) = args.iter().position(|a| a == "-f" || a == "--file") {
        if let Some(path) = args.get(pos + 1) {
            let content = std::fs::read_to_string(path).unwrap_or_default();
            let urls: Vec<String> = content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();
            if urls.is_empty() {
                println!("[*] No URLs found in {path}");
                return 1;
            }
            let mut failed = 0usize;
            for url in urls {
                let (tx, rx) = mpsc::channel();
                let u = url.clone();
                let od = out_dir.clone();
                let ff = failed_file.clone();
                std::thread::spawn(move || ytdlp::process_url(&u, &od, &ff, &tx));
                loop {
                    match rx.recv() {
                        Ok(Msg::Log(l)) => println!("{l}"),
                        Ok(Msg::Done(_)) => break,
                        Err(_) => break,
                    }
                }
                if std::fs::metadata(&failed_file)
                    .map(|m| m.len())
                    .unwrap_or(0)
                    > 0
                {
                    // some failure recorded; count it
                    failed += 1;
                }
            }
            return if failed == 0 { 0 } else { 1 };
        }
        println!("[*] -f needs a file path");
        return 1;
    }

    // first non-flag argument = URL
    if let Some(url) = args.iter().find(|a| !a.starts_with('-')) {
        let (tx, rx) = mpsc::channel();
        let u = url.clone();
        let od = out_dir.clone();
        let ff = failed_file.clone();
        std::thread::spawn(move || ytdlp::process_url(&u, &od, &ff, &tx));
        loop {
            match rx.recv() {
                Ok(Msg::Log(l)) => println!("{l}"),
                Ok(Msg::Done(s)) => {
                    println!("[*] {s}");
                    break;
                }
                Err(_) => break,
            }
        }
        return 0;
    }

    println!("usage: ytdlpopus.exe <url> | --retry | -f <file>");
    1
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // If arguments were given, run in CLI mode (no GUI).
    if !args.is_empty() {
        std::process::exit(run_cli(&args));
    }

    let options = eframe::NativeOptions::default();
    if let Err(e) = eframe::run_native(
        "ytdlpopus — Native Opus Downloader",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    ) {
        // No console in this build; leave a trace for debugging.
        let _ = std::fs::write(
            std::env::temp_dir().join("ytdlpopus_gui_error.log"),
            format!("GUI failed to start: {e}"),
        );
        std::process::exit(1);
    }
}