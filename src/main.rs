//! FFMPEG TOOL — конвертер видео/аудио/картинок с пресетами (порт import_os.py), всё в одном файле.
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

// ════════════════════ UI ════════════════════
pub type Rgb = (u8, u8, u8);

pub const RESET: &str = "\x1b[0m";
const STOPS: [(i32, i32, i32); 3] = [(220, 255, 215), (130, 225, 140), (85, 115, 95)];
pub const LIGHT: Rgb = (220, 255, 215);
pub const ACCENT: Rgb = (130, 225, 140);
pub const DIM: Rgb = (85, 115, 95);
pub const RED: Rgb = (255, 110, 110);
pub const YELLOW: Rgb = (240, 215, 120);

/// Идёт ли сейчас обработка (тогда Ctrl+C отменяет её, а не закрывает программу).
pub static BUSY: AtomicBool = AtomicBool::new(false);
/// Ctrl+C во время обработки.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Ctrl+C вне обработки: при следующем возврате из ввода программа завершается.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Кодеры текущей сборки ffmpeg (заполняется в run()).
static ENCODERS: OnceLock<HashSet<String>> = OnceLock::new();

fn has_enc(name: &str) -> bool {
    ENCODERS.get().map_or(false, |e| e.contains(name))
}

// ───────────────────────── БАННЕР ─────────────────────────
pub const TEXT: &str = "FFMPEG";
const SCALE_X: usize = 2;
const SCALE_Y: usize = 1;

fn glyph(ch: char) -> [&'static str; 7] {
    match ch {
        'F' => ["#####", "#....", "#....", "####.", "#....", "#....", "#...."],
        'M' => ["#...#", "##.##", "#.#.#", "#...#", "#...#", "#...#", "#...#"],
        'P' => ["####.", "#...#", "#...#", "####.", "#....", "#....", "#...."],
        'E' => ["#####", "#....", "#....", "####.", "#....", "#....", "#####"],
        'G' => [".####", "#....", "#....", "#.###", "#...#", "#...#", ".###."],
        _ => ["     "; 7],
    }
}

/// t от 0 (верх) до 1 (низ) -> (r, g, b)
pub fn gradient(t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let seg = t * (STOPS.len() - 1) as f64;
    let i = (seg as usize).min(STOPS.len() - 2);
    let f = seg - i as f64;
    let (a, b) = (STOPS[i], STOPS[i + 1]);
    let mix = |x: i32, y: i32| (x as f64 + (y - x) as f64 * f) as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

pub fn render(text: &str) -> String {
    let height = 7 * SCALE_Y;
    let mut lines = Vec::new();
    for y in 0..height {
        let row_src = y / SCALE_Y;
        let (r, g, b) = gradient(y as f64 / (height - 1) as f64);
        let mut line = String::new();
        for ch in text.chars() {
            for px in glyph(ch)[row_src].chars() {
                if px == '#' {
                    line.push_str(&"█".repeat(SCALE_X));
                } else {
                    line.push_str(&" ".repeat(SCALE_X));
                }
            }
            line.push_str(&" ".repeat(SCALE_X));
        }
        lines.push(format!("\x1b[38;2;{r};{g};{b}m{line}\x1b[0m"));
    }
    lines.join("\n")
}

// ───────────────────────── ЦВЕТА / UI ─────────────────────────
pub fn paint(color: Rgb, text: &str) -> String {
    format!("\x1b[38;2;{};{};{}m{}{}", color.0, color.1, color.2, text, RESET)
}

pub fn paint_b(color: Rgb, text: &str) -> String {
    format!("\x1b[1m\x1b[38;2;{};{};{}m{}{}", color.0, color.1, color.2, text, RESET)
}

pub fn term_cols() -> usize {
    terminal_size::terminal_size().map(|(w, _)| w.0 as usize).unwrap_or(80)
}

pub fn hr() {
    let cols = term_cols();
    let n = cols.saturating_sub(4).min(60);
    println!("{}", paint(DIM, &format!("  {}", "─".repeat(n))));
}

pub fn human_size(n: u64) -> String {
    let mut n = n as f64;
    let units = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    for (i, u) in units.iter().enumerate() {
        if n < 1024.0 || i == units.len() - 1 {
            return if i == 0 { format!("{:.0} {}", n, u) } else { format!("{:.1} {}", n, u) };
        }
        n /= 1024.0;
    }
    String::new()
}

pub fn fmt_time(sec: f64) -> String {
    let sec = if sec.is_finite() { sec.max(0.0) as u64 } else { 0 };
    let (h, rem) = (sec / 3600, sec % 3600);
    let (m, s) = (rem / 60, rem % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

pub fn show_cursor() {
    print!("\x1b[?25h");
    let _ = io::stdout().flush();
}

pub fn hide_cursor() {
    print!("\x1b[?25l");
    let _ = io::stdout().flush();
}

pub fn shutdown_exit() -> ! {
    show_cursor();
    std::process::exit(0)
}

fn check_shutdown() {
    if SHUTDOWN.load(Ordering::SeqCst) {
        shutdown_exit();
    }
}

pub fn prompt(text: &str) -> String {
    check_shutdown();
    print!("  {} {}", paint_b(ACCENT, "›"), text);
    let _ = io::stdout().flush();
    let mut s = String::new();
    match io::stdin().read_line(&mut s) {
        Ok(0) | Err(_) => shutdown_exit(),
        Ok(_) => {}
    }
    check_shutdown();
    s.trim_end_matches(['\r', '\n']).to_string()
}

pub fn yes(s: &str) -> bool {
    matches!(s.trim().to_lowercase().as_str(), "y" | "yes" | "д" | "да")
}

/// items: [(название, описание)]. Возвращает индекс или None (назад).
pub fn menu(title: &str, items: &[(String, String)], back: bool) -> Option<usize> {
    println!();
    println!("{}", paint_b(LIGHT, &format!("  {title}")));
    for (i, (name, desc)) in items.iter().enumerate() {
        println!(
            "  {} {:<38}{}",
            paint_b(ACCENT, &format!("[{}]", i + 1)),
            name,
            paint(DIM, desc)
        );
    }
    if back {
        println!("  {}", paint(DIM, "[0] ← назад"));
    }
    loop {
        let raw = prompt("Выбор: ");
        let raw = raw.trim();
        if back && raw == "0" {
            return None;
        }
        if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = raw.parse::<usize>() {
                if n >= 1 && n <= items.len() {
                    return Some(n - 1);
                }
            }
        }
        println!("{}", paint(RED, "  Введи номер из списка"));
    }
}

fn bar_str(w: usize, pct: f64) -> String {
    let filled = (w as f64 * pct) as usize;
    let mut bar = String::new();
    for i in 0..w {
        if i < filled {
            let (r, g, b) = gradient(1.0 - i as f64 / (w.max(2) - 1) as f64);
            bar.push_str(&format!("\x1b[38;2;{r};{g};{b}m█"));
        } else {
            bar.push_str(&format!("\x1b[38;2;{};{};{}m░", DIM.0, DIM.1, DIM.2));
        }
    }
    bar
}

pub fn draw_progress(pct: f64, speed: f64, eta: f64, cur: f64, known: bool) {
    let cols = term_cols();
    let line = if known {
        let tail = format!(" {:5.1}%  {:4.1}x  ETA {:>7}", pct * 100.0, speed, fmt_time(eta));
        let bar_w = (cols as i64 - tail.chars().count() as i64 - 5).clamp(10, 40) as usize;
        format!("  {}{}{}", bar_str(bar_w, pct), RESET, paint(LIGHT, &tail))
    } else {
        format!("  обработано {}  {:.1}x", fmt_time(cur), speed)
    };
    print!("\r{line}\x1b[K");
    let _ = io::stdout().flush();
}

pub fn draw_batch(done: usize, total: usize, run: usize, pct: f64, eta: f64) {
    let cols = term_cols();
    let tail = format!(
        " {}/{}  {:5.1}%  в работе: {}  ETA {:>7}",
        done, total, pct * 100.0, run, fmt_time(eta)
    );
    let bar_w = (cols as i64 - tail.chars().count() as i64 - 5).clamp(10, 40) as usize;
    print!("\r  {}{}{}\x1b[K", bar_str(bar_w, pct), RESET, paint(LIGHT, &tail));
    let _ = io::stdout().flush();
}

// ════════════════════ FFMPEG ════════════════════
pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn find_tool(base: &str) -> Option<String> {
    let name = if cfg!(windows) { format!("{base}.exe") } else { base.to_string() };
    // порядок поиска: bin рядом с программой, рядом с программой, bin в текущей папке, текущая папка
    let mut dirs = vec![app_dir().join("bin"), app_dir()];
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("bin"));
        dirs.push(cwd);
    }
    for d in dirs {
        let p = d.join(&name);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    which_in_path(&name)
}

fn which_in_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn find_ffmpeg() -> Option<String> {
    find_tool("ffmpeg")
}

pub fn find_oxipng() -> Option<String> {
    find_tool("oxipng")
}

pub struct Captured {
    pub stdout: String,
    pub stderr: String,
}

pub fn run_capture(cmd: &[&str]) -> std::io::Result<Captured> {
    let out = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .output()?;
    Ok(Captured {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

pub fn get_encoders(ffmpeg: &str) -> HashSet<String> {
    let out = match run_capture(&[ffmpeg, "-hide_banner", "-encoders"]) {
        Ok(o) => o.stdout,
        Err(_) => return HashSet::new(),
    };
    let re = Regex::new(r"(?m)^\s*[VAS][\w.]{5}\s+(\S+)").unwrap();
    re.captures_iter(&out).map(|c| c[1].to_string()).collect()
}

/// Список контейнеров, в которые умеет писать эта сборка ffmpeg (нужно, например, для AVIF).
pub fn get_muxers(ffmpeg: &str) -> HashSet<String> {
    let out = match run_capture(&[ffmpeg, "-hide_banner", "-muxers"]) {
        Ok(o) => o.stdout,
        Err(_) => return HashSet::new(),
    };
    let re = Regex::new(r"(?m)^\s[D ]E\s+(\S+)").unwrap();
    let mut names = HashSet::new();
    for c in re.captures_iter(&out) {
        for n in c[1].split(',') {
            names.insert(n.to_string());
        }
    }
    names
}

#[derive(Clone)]
pub struct Info {
    pub duration: f64,
    pub video: Option<String>,
    pub audio: Option<String>,
    pub size: u64,
    pub ach: i64,
    pub abr: i64,
    pub kbps: f64,
}

pub fn probe(ffmpeg: &str, src: &Path) -> std::io::Result<Info> {
    let src_s = src.to_string_lossy().into_owned();
    let err = run_capture(&[ffmpeg, "-hide_banner", "-i", &src_s])?.stderr;
    let size = std::fs::metadata(src)?.len();
    let mut info = Info { duration: 0.0, video: None, audio: None, size, ach: 2, abr: 0, kbps: 0.0 };

    let re_dur = Regex::new(r"Duration:\s*(\d+):(\d+):(\d+(?:\.\d+)?)").unwrap();
    if let Some(m) = re_dur.captures(&err) {
        let h: f64 = m[1].parse().unwrap_or(0.0);
        let mi: f64 = m[2].parse().unwrap_or(0.0);
        let s: f64 = m[3].parse().unwrap_or(0.0);
        info.duration = h * 3600.0 + mi * 60.0 + s;
    }
    info.kbps = if info.duration > 0.0 { size as f64 * 8.0 / info.duration / 1000.0 } else { 0.0 };

    let re_vcodec = Regex::new(r"Video:\s*([\w\d_]+)").unwrap();
    let re_res = Regex::new(r"\b(\d{3,5})x(\d{3,5})\b").unwrap();
    let re_fps = Regex::new(r"(\d+(?:\.\d+)?)\s*fps").unwrap();
    let re_acodec = Regex::new(r"Audio:\s*([\w\d_]+)").unwrap();
    let re_ch = Regex::new(r"(\d+) channels").unwrap();
    let re_abr = Regex::new(r"(\d+)\s*kb/s").unwrap();

    for line in err.lines() {
        if !line.contains("Stream #") {
            continue;
        }
        if line.contains("Video:") && !line.contains("attached pic") && info.video.is_none() {
            let codec = re_vcodec.captures(line).map(|c| c[1].to_string()).unwrap_or_else(|| "?".into());
            let res = re_res.captures(line).map(|c| format!("{}x{}", &c[1], &c[2])).unwrap_or_default();
            let fps = re_fps.captures(line).map(|c| format!("{} fps", &c[1])).unwrap_or_default();
            let parts: Vec<String> = [codec, res, fps].into_iter().filter(|s| !s.is_empty()).collect();
            info.video = Some(parts.join(" "));
        } else if line.contains("Audio:") && info.audio.is_none() {
            info.audio = Some(re_acodec.captures(line).map(|c| c[1].to_string()).unwrap_or_else(|| "?".into()));
            info.ach = if line.contains("mono") {
                1
            } else if line.contains("stereo") {
                2
            } else if line.contains("5.1") {
                6
            } else if line.contains("7.1") {
                8
            } else {
                re_ch.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(2)
            };
            info.abr = re_abr.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(0);
        }
    }
    Ok(info)
}

/// Запуск ffmpeg с прогресс-баром. Возвращает (код, строки ошибок, секунды). Код -1 — отмена.
pub fn run_ffmpeg(
    ffmpeg: &str,
    src: &Path,
    out: &Path,
    args: &[String],
    duration: f64,
) -> (i32, Vec<String>, f64) {
    let start = Instant::now();
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y", "-i"])
        .arg(src)
        .args(args)
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (-2, vec![e.to_string()], 0.0),
    };
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).lines().map(String::from).collect::<Vec<_>>()
    });

    let child = Arc::new(Mutex::new(child));
    let done = Arc::new(AtomicBool::new(false));
    INTERRUPTED.store(false, Ordering::SeqCst);
    BUSY.store(true, Ordering::SeqCst);
    let watcher = {
        let (child, done) = (Arc::clone(&child), Arc::clone(&done));
        thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if INTERRUPTED.load(Ordering::SeqCst) {
                    let _ = child.lock().unwrap().kill();
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        })
    };

    let known = duration > 0.0;
    let (mut cur, mut speed) = (0.0f64, 0.0f64);
    hide_cursor();
    draw_progress(0.0, 0.0, 0.0, 0.0, known);

    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let raw = String::from_utf8_lossy(&buf);
        let line = raw.trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "out_time_us" | "out_time_ms" => {
                if let Ok(n) = v.trim().parse::<i64>() {
                    cur = (n as f64 / 1e6).max(0.0);
                }
            }
            "speed" => {
                speed = v.trim().trim_end_matches('x').trim().parse::<f64>().unwrap_or(0.0);
            }
            "progress" => {
                let pct = if known { (cur / duration).min(1.0) } else { 0.0 };
                let elapsed = start.elapsed().as_secs_f64();
                let eta = if speed > 0.0 && known {
                    (duration - cur) / speed
                } else if pct > 0.01 {
                    elapsed / pct - elapsed
                } else {
                    0.0
                };
                draw_progress(pct, speed, eta, cur, known);
            }
            _ => {}
        }
    }

    let status = child.lock().unwrap().wait();
    done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    let err_lines = err_thread.join().unwrap_or_default();
    let cancelled = INTERRUPTED.swap(false, Ordering::SeqCst);
    BUSY.store(false, Ordering::SeqCst);
    let took = start.elapsed().as_secs_f64();

    let code = match status {
        Ok(s) => s.code().unwrap_or(-2),
        Err(_) => -2,
    };
    if cancelled {
        println!();
        show_cursor();
        return (-1, vec!["Отменено пользователем.".to_string()], took);
    }
    if code == 0 {
        draw_progress(1.0, speed, 0.0, duration, known);
    }
    println!();
    show_cursor();
    (code, err_lines, took)
}

// ════════════════════ PRESETS ════════════════════
pub const REMUX_GROUP: &str = "Формат файла";
pub const SAVED_GROUP: &str = "Сохранённые";
pub const CUSTOM_ITEM: (&str, &str) = ("Свой пресет", "создать и сохранить");

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video, // нужен видеопоток
    Audio, // достаточно звука
}

#[derive(Clone)]
pub struct P {
    pub group: String,
    pub name: String,
    pub desc: String,
    pub ext: String,
    #[allow(dead_code)]
    pub tag: String,
    pub args: Vec<String>,
    pub needs: Vec<String>, // нужные кодеки (проверяются в сборке ffmpeg)
    pub kind: Kind,
    pub cap: Option<f64>,   // потолок видеобитрейта как доля от исходного
    pub relax: Vec<String>, // флаги, которые убираются при повторной попытке
}

pub fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn cat(parts: Vec<Vec<String>>) -> Vec<String> {
    parts.concat()
}

impl P {
    pub fn new(group: &str, name: &str, desc: &str, ext: &str, tag: &str, args: Vec<String>) -> P {
        P {
            group: group.into(),
            name: name.into(),
            desc: desc.into(),
            ext: ext.into(),
            tag: tag.into(),
            args,
            needs: vec![],
            kind: Kind::Video,
            cap: None,
            relax: vec![],
        }
    }
    fn needs(mut self, n: &[&str]) -> Self {
        self.needs = sv(n);
        self
    }
    fn audio(mut self) -> Self {
        self.kind = Kind::Audio;
        self
    }
    fn cap(mut self, c: f64) -> Self {
        self.cap = Some(c);
        self
    }
    fn relax(mut self, d: &[&str]) -> Self {
        self.relax = sv(d);
        self
    }
}

/// Явный AAC с фиксированным битрейтом.
fn aac(rate: &str) -> Vec<String> {
    sv(&["-c:a", "aac", "-b:a", rate])
}
/// Копировать уже сжатый звук, тяжёлый (DTS/TrueHD/FLAC/PCM/AC3) пережать.
fn smart() -> Vec<String> {
    sv(&["@AUDIO"])
}
/// Максимальное сжатие звука без заметной потери (Opus / AAC).
fn maxaud() -> Vec<String> {
    sv(&["@AUDIO_MAX"])
}
fn vmap() -> Vec<String> {
    sv(&["-map", "0:v:0", "-map", "0:a?"])
}
fn vsmap() -> Vec<String> {
    sv(&["-map", "0:v:0", "-map", "0:a?", "-map", "0:s?"])
}
fn h264() -> Vec<String> {
    sv(&["-c:v", "libx264", "-pix_fmt", "yuv420p"])
}
fn fast() -> Vec<String> {
    sv(&["-movflags", "+faststart"])
}
const NV_DROP: [&str; 4] = ["-multipass", "-temporal-aq", "-rc-lookahead", "-tune"];

fn nvenc(codec: &str, cq: u32) -> Vec<String> {
    sv(&[
        "-c:v", codec, "-preset", "p6", "-tune", "hq", "-rc", "vbr", "-cq", &cq.to_string(),
        "-b:v", "0", "-multipass", "fullres", "-spatial-aq", "1", "-temporal-aq", "1",
        "-rc-lookahead", "32", "-pix_fmt", "yuv420p",
    ])
}

/// Смена контейнера (видео): метки @RV/@RA сами решают, копировать поток или перекодировать.
fn rv(extra: &[&str]) -> Vec<String> {
    let mut v = sv(&["-map", "0:v:0", "-map", "0:a:0?", "@RV", "@RA"]);
    v.extend(sv(extra));
    v
}
/// Смена контейнера (только звук).
fn ra(extra: &[&str]) -> Vec<String> {
    let mut v = sv(&["-vn", "-map", "0:a:0", "@RA"]);
    v.extend(sv(extra));
    v
}

fn audio_only(args: &[&str]) -> Vec<String> {
    let mut v = sv(&["-vn", "-map", "0:a:0"]);
    v.extend(sv(args));
    v
}

pub fn build_presets() -> Vec<P> {
    let g = "Лучшие";
    let mut v: Vec<P> = vec![
        P::new(g, "x265 + Opus (макс. сжатие)", "MKV · малые потери · очень медленно",
               ".mkv", "best_x265",
               cat(vec![vsmap(),
                        sv(&["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-preset", "medium", "-crf", "27"]),
                        maxaud(), sv(&["-c:s", "copy"])]))
            .needs(&["libx265", "libopus"]).cap(0.5),
        P::new(g, "x265 + AAC (MP4, макс. сжатие)", "MP4 · малые потери · очень медленно",
               ".mp4", "best_x265_mp4",
               cat(vec![vmap(),
                        sv(&["-c:v", "libx265", "-pix_fmt", "yuv420p", "-preset", "medium", "-crf", "27", "-tag:v", "hvc1"]),
                        maxaud(), fast()]))
            .needs(&["libx265"]).cap(0.5),
        P::new(g, "NVENC HEVC + Opus", "MKV · малые потери · быстро",
               ".mkv", "best_nvenc",
               cat(vec![vsmap(), nvenc("hevc_nvenc", 29), maxaud(), sv(&["-c:s", "copy"])]))
            .needs(&["hevc_nvenc", "libopus"]).cap(0.5).relax(&NV_DROP),
        P::new(g, "NVENC HEVC + AAC (MP4)", "MP4 · малые потери · быстро",
               ".mp4", "best_nvenc_mp4",
               cat(vec![vmap(), nvenc("hevc_nvenc", 29), sv(&["-tag:v", "hvc1"]), maxaud(), fast()]))
            .needs(&["hevc_nvenc"]).cap(0.5).relax(&NV_DROP),
        P::new(g, "NVENC HEVC 10-bit + Opus", "MKV · малые потери · быстро · RTX 20+",
               ".mkv", "best_nvenc_10",
               cat(vec![vsmap(),
                        sv(&["-c:v", "hevc_nvenc", "-preset", "p7", "-tune", "hq", "-rc", "vbr", "-cq", "29",
                             "-b:v", "0", "-multipass", "fullres", "-spatial-aq", "1", "-temporal-aq", "1",
                             "-rc-lookahead", "32", "-profile:v", "main10", "-pix_fmt", "p010le"]),
                        maxaud(), sv(&["-c:s", "copy"])]))
            .needs(&["hevc_nvenc", "libopus"]).cap(0.5).relax(&NV_DROP),

        // ── MP4 ──
        P::new("MP4", "NVENC HEVC", "малые потери · быстро",
               ".mp4", "nvenc_hevc",
               cat(vec![vmap(), nvenc("hevc_nvenc", 30), sv(&["-tag:v", "hvc1"]), smart(), fast()]))
            .needs(&["hevc_nvenc"]).cap(0.5).relax(&NV_DROP),
        P::new("MP4", "HEVC / H.265 (макс. сжатие)", "малые потери · медленно",
               ".mp4", "hevc",
               cat(vec![vmap(),
                        sv(&["-c:v", "libx265", "-pix_fmt", "yuv420p", "-preset", "medium", "-crf", "28", "-tag:v", "hvc1"]),
                        smart(), fast()]))
            .needs(&["libx265"]).cap(0.5),
        P::new("MP4", "Компактный H.264", "заметные потери · медленно",
               ".mp4", "h264_small",
               cat(vec![vmap(), h264(), sv(&["-preset", "slow", "-crf", "28"]), smart(), fast()]))
            .needs(&["libx264"]).cap(0.5),
        P::new("MP4", "Универсальный H.264", "малые потери · средне",
               ".mp4", "h264",
               cat(vec![vmap(), h264(), sv(&["-preset", "medium", "-crf", "24"]), smart(), fast()]))
            .needs(&["libx264"]).cap(0.8),
        P::new("MP4", "Full HD 1080p", "малые потери · средне · до 1080p",
               ".mp4", "1080p",
               cat(vec![vmap(), sv(&["-vf", "scale=-2:min(1080\\,ih)"]), h264(),
                        sv(&["-preset", "medium", "-crf", "23"]), smart(), fast()]))
            .needs(&["libx264"]).cap(0.7),
        P::new("MP4", "Для мессенджеров 720p", "заметные потери · средне · до 720p",
               ".mp4", "720p",
               cat(vec![vmap(), sv(&["-vf", "scale=-2:min(720\\,ih)"]), h264(),
                        sv(&["-preset", "medium", "-crf", "28"]), aac("96k"), fast()]))
            .needs(&["libx264"]).cap(0.35),
        P::new("MP4", "NVENC H.264", "малые потери · быстро",
               ".mp4", "nvenc",
               cat(vec![vmap(), nvenc("h264_nvenc", 28), smart(), fast()]))
            .needs(&["h264_nvenc"]).cap(0.7).relax(&NV_DROP),

        // ── MKV ──
        P::new("MKV", "HEVC высокое качество", "минимальные потери · медленно",
               ".mkv", "mkv_hevc",
               cat(vec![vsmap(),
                        sv(&["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-preset", "slow", "-crf", "24"]),
                        smart(), sv(&["-c:s", "copy"])]))
            .needs(&["libx265"]).cap(0.7),
        P::new("MKV", "H.264 высокое качество", "минимальные потери · медленно",
               ".mkv", "mkv_h264",
               cat(vec![vsmap(), h264(), sv(&["-preset", "slow", "-crf", "22"]), smart(), sv(&["-c:s", "copy"])]))
            .needs(&["libx264"]).cap(0.8),

        // ── WebM ──
        P::new("WebM", "AV1 + Opus", "малые потери · очень медленно",
               ".webm", "av1",
               cat(vec![vmap(),
                        sv(&["-c:v", "libsvtav1", "-crf", "35", "-preset", "6", "-pix_fmt", "yuv420p",
                             "-c:a", "libopus", "-b:a", "128k"])]))
            .needs(&["libsvtav1", "libopus"]).cap(0.5),
        P::new("WebM", "VP9 + Opus", "малые потери · медленно",
               ".webm", "vp9",
               cat(vec![vmap(),
                        sv(&["-c:v", "libvpx-vp9", "-crf", "32", "-b:v", "0", "-row-mt", "1", "-cpu-used", "4",
                             "-pix_fmt", "yuv420p", "-c:a", "libopus", "-b:a", "128k"])]))
            .needs(&["libvpx-vp9", "libopus"]).cap(0.6),

        // ── GIF ──
        P::new("GIF", "GIF 480px / 15 fps", "сильные потери · быстро",
               ".gif", "gif",
               sv(&["-vf", "fps=15,scale=480:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
                    "-an", "-loop", "0"])),
        P::new("GIF", "GIF 320px / 12 fps", "сильные потери · быстро · малый файл",
               ".gif", "gif_small",
               sv(&["-vf", "fps=12,scale=320:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
                    "-an", "-loop", "0"])),
    ];

    // ── Аудио ──
    let a = "Аудио";
    let aud: Vec<P> = vec![
        P::new(a, "OPUS 128k", "малые потери · быстро", ".opus", "opus",
               audio_only(&["-c:a", "libopus", "-b:a", "128k"])).needs(&["libopus"]),
        P::new(a, "OPUS 160k", "минимальные потери · быстро", ".opus", "opus160",
               audio_only(&["-c:a", "libopus", "-b:a", "160k"])).needs(&["libopus"]),
        P::new(a, "M4A (AAC 192k)", "малые потери · быстро", ".m4a", "aac",
               audio_only(&["-c:a", "aac", "-b:a", "192k"])),
        P::new(a, "MP3 VBR ~190 кбит/с", "малые потери · быстро", ".mp3", "v2",
               audio_only(&["-c:a", "libmp3lame", "-q:a", "2"])).needs(&["libmp3lame"]),
        P::new(a, "MP3 320 кбит/с", "минимальные потери · быстро", ".mp3", "320k",
               audio_only(&["-c:a", "libmp3lame", "-b:a", "320k"])).needs(&["libmp3lame"]),
        P::new(a, "FLAC", "без потерь · быстро", ".flac", "flac",
               audio_only(&["-c:a", "flac"])),

        // ── OGG ──
        P::new(a, "OGG Vorbis (~160 кбит/с)", "малые потери · быстро", ".ogg", "ogg",
               audio_only(&["-c:a", "libvorbis", "-q:a", "5"])).needs(&["libvorbis"]),
        P::new(a, "OGG Vorbis (~112 кбит/с)", "заметные потери · быстро", ".ogg", "ogg_q3",
               audio_only(&["-c:a", "libvorbis", "-q:a", "3"])).needs(&["libvorbis"]),
        P::new(a, "OGG Vorbis (~224 кбит/с)", "минимальные потери · быстро", ".ogg", "ogg_q7",
               audio_only(&["-c:a", "libvorbis", "-q:a", "7"])).needs(&["libvorbis"]),
        P::new(a, "OGG Opus 128k", "малые потери · быстро", ".ogg", "ogg_opus",
               audio_only(&["-c:a", "libopus", "-b:a", "128k"])).needs(&["libopus"]),
        P::new(a, "OGG Opus 64k", "заметные потери · быстро", ".ogg", "ogg_opus64",
               audio_only(&["-c:a", "libopus", "-b:a", "64k"])).needs(&["libopus"]),
        P::new(a, "OGG Opus 32k моно", "сильные потери · быстро · голос", ".ogg", "ogg_opus32m",
               audio_only(&["-c:a", "libopus", "-b:a", "32k", "-ac", "1"])).needs(&["libopus"]),
        P::new(a, "OGG Opus 192k", "минимальные потери · быстро", ".ogg", "ogg_opus192",
               audio_only(&["-c:a", "libopus", "-b:a", "192k"])).needs(&["libopus"]),

        // ── WAV ──
        P::new(a, "WAV 16 бит", "без потерь · файл большой", ".wav", "wav",
               audio_only(&["-c:a", "pcm_s16le"])),
        P::new(a, "WAV 24 бит", "без потерь · файл очень большой", ".wav", "wav24",
               audio_only(&["-c:a", "pcm_s24le"])),
        P::new(a, "WAV ADPCM", "малые потери · файл в 4 раза меньше", ".wav", "wav_adpcm",
               audio_only(&["-c:a", "adpcm_ima_wav"])).needs(&["adpcm_ima_wav"]),
        P::new(a, "WAV 16 бит / 22 кГц моно", "сильные потери · файл в 4 раза меньше", ".wav", "wav_small",
               audio_only(&["-c:a", "pcm_s16le", "-ar", "22050", "-ac", "1"])),
        P::new(a, "WAV 8 бит / 16 кГц моно", "очень сильные потери · минимальный файл", ".wav", "wav_tiny",
               audio_only(&["-c:a", "pcm_u8", "-ar", "16000", "-ac", "1"])),
    ];
    v.extend(aud.into_iter().map(|p| p.audio()));

    // ── Раздел «Формат файла»: смена контейнера без перекодирования ──
    // ── Раздел «Формат файла»: любой файл -> нужный формат (копия, если подходит, иначе перекодирование) ──
    let r = REMUX_GROUP;
    let d_copy = "копия, если кодеки подходят · иначе перекодирование";
    let d_lossless = "без потерь · копия или декодирование";
    let d_lossy = "копия, если кодек подходит · иначе малые потери";
    v.extend(vec![
        // видео
        P::new(r, "→ MKV", "копия всего: видео, звук, субтитры · без потерь",
               ".mkv", "remux_mkv",
               sv(&["-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-c", "copy"])),
        P::new(r, "→ MP4", d_copy, ".mp4", "remux_mp4", rv(&["-movflags", "+faststart"])),
        P::new(r, "→ MOV", d_copy, ".mov", "remux_mov", rv(&[])),
        P::new(r, "→ M4V", d_copy, ".m4v", "remux_m4v", rv(&["-f", "mp4", "-movflags", "+faststart"])),
        P::new(r, "→ AVI", d_copy, ".avi", "remux_avi", rv(&[])),
        P::new(r, "→ WebM", d_copy, ".webm", "remux_webm", rv(&[])),
        P::new(r, "→ TS", d_copy, ".ts", "remux_ts", rv(&[])),
        P::new(r, "→ FLV", d_copy, ".flv", "remux_flv", rv(&[])),

        // только звук
        P::new(r, "→ MKA (только звук)", "без потерь · любой звук как есть",
               ".mka", "remux_mka", ra(&[])).audio(),
        P::new(r, "→ MKV (только звук)", "без потерь · любой звук как есть",
               ".mkv", "remux_mkv_audio", ra(&[])).audio(),
        P::new(r, "→ MP4 (только звук)", d_lossy, ".mp4", "remux_mp4_audio", ra(&["-movflags", "+faststart"])).audio(),
        P::new(r, "→ M4A (только звук)", d_lossy, ".m4a", "remux_m4a", ra(&["-movflags", "+faststart"])).audio(),
        P::new(r, "→ AAC (только звук)", d_lossy, ".aac", "remux_aac", ra(&[])).audio(),
        P::new(r, "→ MP3 (только звук)", d_lossy, ".mp3", "remux_mp3", ra(&[])).audio(),
        P::new(r, "→ OGG (только звук)", d_lossy, ".ogg", "remux_ogg", ra(&[])).audio(),
        P::new(r, "→ OPUS (только звук)", d_lossy, ".opus", "remux_opus", ra(&[])).audio(),
        P::new(r, "→ WAV (только звук)", d_lossless, ".wav", "remux_wav", ra(&[])).audio(),
        P::new(r, "→ FLAC (только звук)", d_lossless, ".flac", "remux_flac", ra(&[])).audio(),
        P::new(r, "→ AIFF (только звук)", d_lossless, ".aiff", "remux_aiff", ra(&[])).audio(),
    ]);
    v
}

// ───────────────────────── СОХРАНЁННЫЕ ПРЕСЕТЫ ─────────────────────────
fn user_presets_path() -> PathBuf {
    app_dir().join("user_presets.json")
}

pub fn read_user_presets() -> Vec<Value> {
    let Ok(text) = fs::read_to_string(user_presets_path()) else { return vec![] };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(a)) => a,
        _ => vec![],
    }
}

pub fn write_user_presets(items: &[Value]) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(items).map_err(std::io::Error::other)?;
    fs::write(user_presets_path(), text)
}

/// Находит кодеки в аргументах, чтобы проверить их наличие в сборке ffmpeg.
pub fn encoders_from_args(args: &[String]) -> Vec<String> {
    const FLAGS: [&str; 8] = ["-c", "-c:v", "-c:a", "-c:s", "-codec", "-codec:v", "-codec:a", "-codec:s"];
    let mut found: Vec<String> = vec![];
    for i in 0..args.len().saturating_sub(1) {
        if FLAGS.contains(&args[i].as_str()) {
            let v = &args[i + 1];
            if v != "copy" && !v.starts_with('@') && !found.contains(v) {
                found.push(v.clone());
            }
        }
    }
    found
}

/// Пересобирает раздел «Сохранённые» (появляется, только если есть пресеты).
pub fn reload_saved_presets(presets: &mut Vec<P>) {
    let mut saved = vec![];
    for it in read_user_presets() {
        let (Some(name), Some(ext), Some(raw)) =
            (it["name"].as_str(), it["ext"].as_str(), it["args"].as_str())
        else {
            continue;
        };
        let Ok(args) = shell_words::split(raw) else { continue };
        let desc = it["desc"].as_str().filter(|s| !s.is_empty()).unwrap_or("Мой пресет");
        let mut p = P::new(SAVED_GROUP, name, desc, ext, "user", args.clone());
        p.needs = encoders_from_args(&args);
        if it["audio"].as_bool().unwrap_or(false) {
            p.kind = Kind::Audio;
        }
        saved.push(p);
    }
    presets.retain(|p| p.group != SAVED_GROUP);
    presets.extend(saved);
}

pub fn available(p: &P, has_video: bool, encoders: &HashSet<String>) -> bool {
    (p.kind == Kind::Audio || has_video) && p.needs.iter().all(|n| encoders.contains(n))
}

// ───────────────────────── ЗВУК ─────────────────────────
#[derive(Clone, Copy, PartialEq)]
pub enum AMode {
    Smart, // копировать уже сжатый звук, тяжёлый перекодировать
    Max,   // то же, но ещё и пережимает до «прозрачного» битрейта
}

pub fn audio_args(info: &Info, ext: &str, mode: AMode) -> Vec<String> {
    let codec = info.audio.clone().unwrap_or_default().to_lowercase();
    if codec.is_empty() {
        return vec![];
    }
    let ch = info.ach;
    let abr = info.abr;
    let mp4 = ext == ".mp4";
    let ok: &[&str] = if mp4 { &["aac", "mp3"] } else { &["aac", "mp3", "opus", "vorbis"] };
    let is_ok = ok.contains(&codec.as_str());

    let mut target: i64 = if mp4 {
        match ch { 1 => 96, 2 => 160, 6 => 384, 8 => 480, _ => 384 }
    } else {
        match ch { 1 => 56, 2 => 112, 6 => 256, 8 => 340, _ => 256 }
    };

    match mode {
        AMode::Smart => {
            if is_ok {
                return sv(&["-c:a", "copy"]);
            }
            target = if mp4 {
                match ch { 1 => 96, 2 => 192, 6 => 384, 8 => 480, _ => 384 }
            } else {
                match ch { 1 => 64, 2 => 128, 6 => 320, 8 => 400, _ => 320 }
            };
        }
        AMode::Max => {
            if is_ok && abr > 0 && abr <= target {
                return sv(&["-c:a", "copy"]);
            }
        }
    }

    if mp4 {
        return sv(&["-c:a", "aac", "-b:a", &format!("{target}k")]);
    }
    let mut v = sv(&["-c:a", "libopus", "-b:a", &format!("{target}k"), "-vbr", "on"]);
    if ch == 6 {
        v.extend(sv(&["-af", "aformat=channel_layouts=5.1"]));
    }
    v
}

/// Убирает флаги (и их значения) из списка аргументов.
pub fn strip_flags(args: &[String], names: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if names.contains(a) {
            skip = true;
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn codec_of(s: &Option<String>) -> String {
    s.as_deref().and_then(|v| v.split_whitespace().next()).unwrap_or("").to_lowercase()
}

fn is_lossless(c: &str) -> bool {
    c.starts_with("pcm_") || matches!(c, "flac" | "alac" | "wavpack" | "ape" | "tta" | "truehd" | "mlp")
}

fn x264_hq() -> Vec<String> {
    if has_enc("libx264") {
        sv(&["-c:v", "libx264", "-crf", "16", "-preset", "medium", "-pix_fmt", "yuv420p"])
    } else {
        sv(&["-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p"])
    }
}

fn webm_video() -> Vec<String> {
    if has_enc("libvpx-vp9") {
        sv(&["-c:v", "libvpx-vp9", "-crf", "24", "-b:v", "0", "-row-mt", "1", "-cpu-used", "4", "-pix_fmt", "yuv420p"])
    } else if has_enc("libsvtav1") {
        sv(&["-c:v", "libsvtav1", "-crf", "28", "-preset", "6", "-pix_fmt", "yuv420p"])
    } else {
        sv(&["-c:v", "libvpx", "-crf", "10", "-b:v", "0", "-pix_fmt", "yuv420p"])
    }
}

/// Видео: копировать, если контейнер принимает кодек, иначе перекодировать (WebM: VP9/AV1, остальные: H.264).
pub fn remux_video_args(info: &Info, ext: &str) -> Vec<String> {
    let c = codec_of(&info.video);
    let (ok, fallback): (Vec<&str>, Vec<String>) = match ext {
        ".mp4" | ".m4v" => (vec!["h264", "hevc", "av1", "vp9", "mpeg4"], x264_hq()),
        ".mov" => (vec!["h264", "hevc", "mpeg4", "mjpeg", "prores"], x264_hq()),
        ".avi" => (vec!["h264", "mpeg4", "mjpeg", "mpeg2video"], x264_hq()),
        ".ts" => (vec!["h264", "hevc", "mpeg2video"], x264_hq()),
        ".flv" => (vec!["h264", "flv1"], x264_hq()),
        ".webm" => (vec!["vp8", "vp9", "av1"], webm_video()),
        _ => return sv(&["-c:v", "copy"]),
    };
    if !ok.contains(&c.as_str()) {
        return fallback;
    }
    let mut v = sv(&["-c:v", "copy"]);
    if c == "hevc" && matches!(ext, ".mp4" | ".m4v" | ".mov") {
        v.extend(sv(&["-tag:v", "hvc1"]));
    }
    v
}

/// Звук: копировать, если контейнер принимает кодек, иначе перекодировать.
pub fn remux_audio_args(info: &Info, ext: &str) -> Vec<String> {
    let c = codec_of(&info.audio);
    if c.is_empty() {
        return vec![];
    }
    let lossless = is_lossless(&c);
    let stereo: Vec<String> = if info.ach > 2 { sv(&["-ac", "2"]) } else { vec![] };
    let aac_enc = |rate: &str| sv(&["-c:a", "aac", "-b:a", rate]);
    let opus = || {
        let mut v = sv(&["-c:a", "libopus", "-b:a", "192k"]);
        if info.ach == 6 {
            v.extend(sv(&["-af", "aformat=channel_layouts=5.1"]));
        }
        v
    };
    let mp3 = || [sv(&["-c:a", "libmp3lame", "-q:a", "0"]), stereo.clone()].concat();

    let (ok, fb): (Vec<&str>, Vec<String>) = match ext {
        ".mp4" | ".m4v" => (vec!["aac", "mp3", "ac3", "eac3", "alac"], aac_enc("256k")),
        ".mov" => (vec!["aac", "mp3", "alac", "ac3", "pcm_s16le", "pcm_s24le"], aac_enc("256k")),
        ".ts" => (vec!["aac", "mp3", "ac3", "eac3", "mp2", "opus"], aac_enc("256k")),
        ".flv" => (vec!["aac", "mp3"], [aac_enc("192k"), stereo.clone()].concat()),
        ".avi" => (
            vec!["mp3", "ac3", "mp2", "pcm_s16le", "pcm_u8", "pcm_s24le"],
            if has_enc("libmp3lame") { mp3() } else { sv(&["-c:a", "ac3", "-b:a", "448k"]) },
        ),
        ".webm" => (
            vec!["opus", "vorbis"],
            if has_enc("libopus") { opus() } else { sv(&["-c:a", "libvorbis", "-q:a", "6"]) },
        ),
        ".m4a" => (vec!["aac", "alac"], if lossless { sv(&["-c:a", "alac"]) } else { aac_enc("256k") }),
        ".aac" => (vec!["aac"], aac_enc("256k")),
        ".mp3" => (vec!["mp3"], mp3()),
        ".ogg" => (
            vec!["vorbis", "opus"],
            if has_enc("libvorbis") { sv(&["-c:a", "libvorbis", "-q:a", "6"]) } else { opus() },
        ),
        ".opus" => (vec!["opus"], opus()),
        ".wav" => (
            vec!["pcm_s16le", "pcm_s24le", "pcm_s32le", "pcm_u8", "pcm_f32le"],
            sv(&["-c:a", if lossless { "pcm_s24le" } else { "pcm_s16le" }]),
        ),
        ".flac" => (vec!["flac"], sv(&["-c:a", "flac", "-compression_level", "8"])),
        ".aiff" => (
            vec!["pcm_s16be", "pcm_s24be", "pcm_s32be"],
            sv(&["-c:a", if lossless { "pcm_s24be" } else { "pcm_s16be" }]),
        ),
        _ => return sv(&["-c:a", "copy"]), // mkv / mka принимают всё
    };
    if ok.contains(&c.as_str()) { sv(&["-c:a", "copy"]) } else { fb }
}

pub fn build_args(preset: &P, info: &Info, relaxed: bool) -> Vec<String> {
    let base = if relaxed { strip_flags(&preset.args, &preset.relax) } else { preset.args.clone() };
    let mut args = vec![];
    for a in base {
        match a.as_str() {
            "@AUDIO" => args.extend(audio_args(info, &preset.ext, AMode::Smart)),
            "@AUDIO_MAX" => args.extend(audio_args(info, &preset.ext, AMode::Max)),
            "@RV" => args.extend(remux_video_args(info, &preset.ext)),
            "@RA" => args.extend(remux_audio_args(info, &preset.ext)),
            _ => args.push(a),
        }
    }
    if let Some(cap) = preset.cap {
        if info.kbps > 0.0 {
            let v = 300.max((info.kbps * cap) as i64);
            args.extend(sv(&["-maxrate", &format!("{v}k"), "-bufsize", &format!("{}k", v * 2)]));
        }
    }
    args
}

// ════════════════════ FILES ════════════════════
pub const MEDIA_EXT: &[&str] = &[
    ".mp4", ".mkv", ".mov", ".avi", ".webm", ".m4v", ".ts", ".mts", ".m2ts", ".wmv", ".flv",
    ".mpg", ".mpeg", ".3gp", ".ogv", ".gif",
    ".mp3", ".m4a", ".aac", ".flac", ".wav", ".ogg", ".opus", ".wma", ".mka", ".aiff", ".ac3",
];
pub const IMG_EXT: &[&str] = &[
    ".jpg", ".jpeg", ".jfif", ".png", ".webp", ".bmp", ".tif", ".tiff", ".avif", ".svg",
];

const QUOTES: &str = "\"'“”‘’";

pub fn ext_of(p: &Path) -> String {
    p.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

pub fn abspath(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Ключ для сравнения путей (на Windows регистр не важен).
pub fn norm_key(p: &Path) -> String {
    let s = abspath(p).to_string_lossy().into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub fn basename(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn safe_size(p: &Path) -> u64 {
    fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn expand_user_vars(s: &str) -> String {
    let mut s = s.to_string();
    if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
        if !home.is_empty() {
            s = format!("{}{}", home, &s[1..]);
        }
    }
    let re = Regex::new(r"%([^%\s]+)%|\$\{(\w+)\}|\$(\w+)").unwrap();
    re.replace_all(&s, |c: &regex::Captures| {
        let name = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str()).unwrap_or("");
        match std::env::var(name) {
            Ok(v) => v,
            Err(_) => c[0].to_string(),
        }
    })
    .into_owned()
}

pub fn clean_path(s: &str) -> String {
    let mut s = s.trim().to_string();
    if let Some(rest) = s.strip_prefix("& ") {
        s = rest.trim().to_string(); // PowerShell при перетаскивании
    }
    loop {
        let chars: Vec<char> = s.chars().collect();
        if chars.len() > 1 && QUOTES.contains(chars[0]) && QUOTES.contains(chars[chars.len() - 1]) {
            s = chars[1..chars.len() - 1].iter().collect::<String>().trim().to_string();
        } else {
            break;
        }
    }
    let s = s.trim_matches('"').to_string();
    expand_user_vars(&s)
}

/// Один путь (в т.ч. с пробелами) или несколько, перетащенных/вставленных через пробел.
pub fn parse_paths(raw: &str) -> Vec<PathBuf> {
    let mut s = raw.trim().to_string();
    if let Some(rest) = s.strip_prefix("& ") {
        s = rest.trim().to_string();
    }
    let whole = clean_path(&s);
    if Path::new(&whole).exists() {
        return vec![PathBuf::from(whole)];
    }
    let re = Regex::new(r#""([^"]+)"|'([^']+)'|(\S+)"#).unwrap();
    re.captures_iter(&s)
        .map(|c| {
            let part = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str()).unwrap_or("");
            PathBuf::from(clean_path(part))
        })
        .collect()
}

pub fn is_image_file(p: &Path) -> bool {
    p.is_file() && IMG_EXT.contains(&ext_of(p).as_str())
}

// ───────────────────────── ПРОВОДНИК ─────────────────────────
pub fn pick_files() -> Vec<PathBuf> {
    rfd::FileDialog::new().set_title("Выберите файлы").pick_files().unwrap_or_default()
}

pub fn pick_image_files() -> Vec<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Выберите картинки")
        .add_filter(
            "Картинки",
            &["jpg", "jpeg", "jfif", "png", "webp", "bmp", "tif", "tiff", "avif", "svg"],
        )
        .pick_files()
        .unwrap_or_default()
}

/// Окно проводника для выбора папки. None — отмена.
pub fn pick_folder(initial: &Path, title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).set_directory(initial).pick_folder()
}

// ───────────────────────── СБОР ФАЙЛОВ ─────────────────────────
fn walk(dir: &Path, exts: &[&str], found: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let (mut files, mut dirs) = (vec![], vec![]);
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { dirs.push(p) } else { files.push(p) }
    }
    files.sort_by_key(|p| basename(p));
    dirs.sort_by_key(|p| basename(p));
    for f in files {
        if exts.contains(&ext_of(&f).as_str()) {
            found.push(abspath(&f));
        }
    }
    for d in dirs {
        walk(&d, exts, found);
    }
}

/// (найденные файлы, отвергнутые файлы).
/// strict=false: файлы, указанные напрямую, берутся как есть; фильтр по расширению — только для папок.
pub fn collect_by_ext(paths: &[PathBuf], exts: &[&str], recursive: bool, strict: bool) -> (Vec<PathBuf>, Vec<String>) {
    let (mut found, mut rejected) = (vec![], vec![]);
    for p in paths {
        if p.is_file() {
            if !strict || exts.contains(&ext_of(p).as_str()) {
                found.push(abspath(p));
            } else {
                rejected.push(basename(p));
            }
        } else if p.is_dir() {
            if recursive {
                walk(p, exts, &mut found);
            } else if let Ok(rd) = fs::read_dir(p) {
                let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                names.sort_by_key(|p| basename(p));
                for fp in names {
                    if fp.is_file() && exts.contains(&ext_of(&fp).as_str()) {
                        found.push(abspath(&fp));
                    }
                }
            }
        }
    }
    (found, rejected)
}

fn queue_add(qfiles: &mut Vec<PathBuf>, seen: &mut HashSet<String>, paths: Vec<PathBuf>, exts: &[&str], strict: bool) {
    for p in paths.iter().filter(|p| !p.exists()) {
        println!("{}{}", paint(RED, "  Не найдено: "), p.display());
    }
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
    if paths.is_empty() {
        return;
    }
    let mut recursive = false;
    if paths.iter().any(|p| p.is_dir()) {
        recursive = yes(&prompt("Включить подпапки? (y/N): "));
    }
    let (found, rejected) = collect_by_ext(&paths, exts, recursive, strict);
    let (mut added, mut dup) = (0usize, 0usize);
    for f in found {
        let key = norm_key(&f);
        if seen.contains(&key) {
            dup += 1;
            continue;
        }
        seen.insert(key);
        qfiles.push(f);
        added += 1;
    }
    let total: u64 = qfiles.iter().map(|f| safe_size(f)).sum();
    if added > 0 {
        println!(
            "{}{}",
            paint(ACCENT, &format!("  +{added}")),
            paint(DIM, &format!("  (в очереди: {}, {})", qfiles.len(), human_size(total)))
        );
    }
    if dup > 0 {
        println!("{}", paint(DIM, &format!("    уже были в очереди: {dup}")));
    }
    if !rejected.is_empty() {
        let mut shown = rejected.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if rejected.len() > 3 {
            shown.push_str(" …");
        }
        println!("{}", paint(YELLOW, &format!("  Не подходят, пропущены: {shown}")));
    }
    if added == 0 && dup == 0 && rejected.is_empty() {
        println!("{}", paint(RED, "  Подходящих файлов не найдено."));
    }
}

/// Очередь файлов: можно перетаскивать по одному или пачкой, они накапливаются.
/// true — запускать обработку, false — назад к выбору режима (ввод 0 или q).
pub fn collect_queue(
    qfiles: &mut Vec<PathBuf>,
    exts: &[&str],
    pending: &[String],
    what: &str,
    picker: fn() -> Vec<PathBuf>,
    folder_title: &str,
    strict: bool,
) -> bool {
    let mut seen: HashSet<String> = qfiles.iter().map(|p| norm_key(p)).collect();

    println!();
    hr();
    println!("{}", paint_b(LIGHT, &format!("  Очередь: {what}")));
    println!("{}", paint(DIM, "  Перетаскивай файлы/папки по одному или пачкой — они копятся в очереди."));
    println!("{}", paint(DIM, "  Enter — начать · l — список · u — убрать последний · c — очистить"));
    println!("{}", paint(DIM, "  o — выбрать файлы · d — выбрать папку · 0 — назад к выбору режима"));
    if !pending.is_empty() {
        let paths = pending.iter().map(|p| PathBuf::from(clean_path(p))).collect();
        queue_add(qfiles, &mut seen, paths, exts, strict);
    }

    loop {
        let raw = prompt(&format!("[в очереди: {}] ", qfiles.len()));
        let low = raw.trim().to_lowercase();
        match low.as_str() {
            "0" | "q" | "й" | "quit" | "exit" => return false,
            "" => {
                if !qfiles.is_empty() {
                    return true;
                }
                println!("{}", paint(RED, "  Очередь пуста — перетащи файлы."));
            }
            "l" | "д" => {
                if qfiles.is_empty() {
                    println!("{}", paint(DIM, "    очередь пуста"));
                }
                let start = qfiles.len().saturating_sub(15);
                for f in &qfiles[start..] {
                    println!("{}", paint(DIM, &format!("    {}  ({})", basename(f), human_size(safe_size(f)))));
                }
                if qfiles.len() > 15 {
                    println!("{}", paint(DIM, &format!("    … показаны последние 15 из {}", qfiles.len())));
                }
            }
            "c" | "с" => {
                qfiles.clear();
                seen.clear();
                println!("{}", paint(ACCENT, "  Очередь очищена."));
            }
            "u" | "г" => {
                if let Some(last) = qfiles.pop() {
                    seen.remove(&norm_key(&last));
                    println!("{}", paint(DIM, &format!("    убрано: {}  (осталось {})", basename(&last), qfiles.len())));
                }
            }
            "o" | "о" | "щ" => {
                let paths = picker();
                queue_add(qfiles, &mut seen, paths, exts, strict);
            }
            "d" | "в" => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                if let Some(d) = pick_folder(&cwd, folder_title) {
                    queue_add(qfiles, &mut seen, vec![d], exts, strict);
                }
            }
            _ => queue_add(qfiles, &mut seen, parse_paths(&raw), exts, strict),
        }
    }
}

// ───────────────────────── ПАПКА И ИМЯ РЕЗУЛЬТАТА ─────────────────────────
/// Папка сохранения. None — рядом с исходником (для пакета у каждого файла своя).
pub fn ask_out_dir(src: &Path, batch: bool) -> Option<PathBuf> {
    let default = abspath(src).parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let hint = if batch { "рядом с каждым исходником" } else { "рядом с исходником" };
    loop {
        let raw = prompt(&format!("Папка [Enter — {hint}, o — проводник, или путь]: "));
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if matches!(raw.to_lowercase().as_str(), "o" | "о") {
            if let Some(d) = pick_folder(&default, "Куда сохранить результат") {
                return Some(d);
            }
            continue;
        }
        let d = abspath(Path::new(&clean_path(raw)));
        match fs::create_dir_all(&d) {
            Ok(_) => return Some(d),
            Err(e) => println!("{}", paint(RED, &format!("  Не удалось использовать папку: {e}"))),
        }
    }
}

/// Имя файла. Пусто -> имя+ffmpeg. Для пакета не спрашивается.
pub fn ask_out_name(ext: &str, batch: bool) -> String {
    if batch {
        println!("{}", paint(DIM, "  Имена файлов: имя+ffmpeg"));
        return String::new();
    }
    let raw = prompt("Имя файла [Enter — имя+ffmpeg.формат файла]: ");
    let raw = raw.trim();
    let bad = Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap();
    let cleaned = if raw.is_empty() { String::new() } else { clean_path(raw) };
    let replaced = bad.replace_all(&cleaned, "_").into_owned();
    let mut name = replaced.trim_matches(|c| c == ' ' || c == '.').to_string();
    if name.to_lowercase().ends_with(&ext.to_lowercase()) {
        let keep = name.chars().count().saturating_sub(ext.chars().count());
        name = name.chars().take(keep).collect();
    }
    name
}

/// Итоговый путь. Существующие файлы и сам исходник не перезаписываются.
pub fn build_out_path(src: &Path, folder: Option<&Path>, name: &str, ext: &str) -> PathBuf {
    let folder = folder
        .map(|f| f.to_path_buf())
        .unwrap_or_else(|| abspath(src).parent().map(|p| p.to_path_buf()).unwrap_or_default());
    let name = if name.is_empty() {
        format!("{}+ffmpeg", src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
    } else {
        name.to_string()
    };
    let src_key = norm_key(src);
    let mut out = folder.join(format!("{name}{ext}"));
    let mut n = 2;
    while out.exists() || norm_key(&out) == src_key {
        out = folder.join(format!("{name} ({n}){ext}"));
        n += 1;
    }
    out
}

// ════════════════════ IMAGES ════════════════════
const IMG2_EXTS: &[&str] = &[".jpg", ".jpeg", ".png", ".bmp", ".tif", ".tiff"]; // image2-muxer: нужен -update 1

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Ffmpeg,
    Oxipng,
    Chain,  // ffmpeg, затем oxipng
    Svg,    // SVG -> PNG через resvg (+ ffmpeg для JPEG/WebP)
    Vector, // растр -> SVG через vtracer
}

#[derive(Clone)]
pub struct IP {
    group: String,
    name: String,
    desc: String,
    ext: String,
    engine: Engine,
    args: Vec<String>,   // ffmpeg / oxipng; для Vector — режим vtracer ("bw" | "poster" | "photo")
    needs: Vec<String>,  // кодеки ffmpeg
    mux: Option<String>, // нужный контейнер ffmpeg (например, avif)
    relax: Vec<String>,  // флаги, которые убираются при повторе после ошибки
    post: Vec<String>,   // аргументы oxipng для второго шага (chain)
    scale: f32,          // масштаб рендера SVG
}

impl IP {
    fn new(group: &str, name: &str, desc: &str, ext: &str, engine: Engine, args: Vec<String>) -> IP {
        IP {
            group: group.into(), name: name.into(), desc: desc.into(), ext: ext.into(),
            engine, args, needs: vec![], mux: None, relax: vec![], post: vec![], scale: 1.0,
        }
    }
    fn needs(mut self, n: &[&str]) -> Self { self.needs = sv(n); self }
    fn mux(mut self, m: &str) -> Self { self.mux = Some(m.into()); self }
    fn relax(mut self, d: &[&str]) -> Self { self.relax = sv(d); self }
    fn post(mut self, a: &[&str]) -> Self { self.post = sv(a); self }
    fn scale(mut self, s: f32) -> Self { self.scale = s; self }
}

fn jpg(q: u32) -> Vec<String> {
    sv(&["-c:v", "mjpeg", "-q:v", &q.to_string(), "-pix_fmt", "yuvj420p"])
}
fn webp(q: u32) -> Vec<String> {
    sv(&["-c:v", "libwebp", "-quality", &q.to_string(), "-compression_level", "6"])
}
fn webp_ll() -> Vec<String> {
    sv(&["-c:v", "libwebp", "-lossless", "1", "-quality", "100", "-compression_level", "6"])
}
fn avif(crf: u32, cpu: u32) -> Vec<String> {
    sv(&["-c:v", "libaom-av1", "-crf", &crf.to_string(), "-b:v", "0", "-cpu-used", &cpu.to_string(),
         "-row-mt", "1", "-still-picture", "1", "-pix_fmt", "yuv420p"])
}
const AVIF_DROP: [&str; 2] = ["-still-picture", "-row-mt"];
/// PNG с палитрой из `colors` цветов (с потерями), дальше его дожимает oxipng.
fn png_pal(colors: u32) -> Vec<String> {
    sv(&["-vf",
         &format!("split[a][b];[a]palettegen=max_colors={colors}[p];[b][p]paletteuse=dither=sierra2_4a"),
         "-c:v", "png", "-compression_level", "9"])
}

/// Какие входные файлы подходят для векторизации.
const VEC_IN: &[&str] = &[".png", ".jpg", ".jpeg", ".bmp", ".tif", ".tiff"];

/// Подходит ли файл движку (SVG идёт только в resvg, остальные движки SVG не читают).
fn accepts(e: Engine, f: &Path) -> bool {
    let x = ext_of(f);
    match e {
        Engine::Oxipng => x == ".png",
        Engine::Svg => x == ".svg",
        Engine::Vector => VEC_IN.contains(&x.as_str()),
        Engine::Ffmpeg | Engine::Chain => x != ".svg",
    }
}

pub fn img_presets() -> Vec<IP> {
    let g_oxi = "oxipng — PNG без потерь";
    let g_ff = "ffmpeg — сжатие с потерями (JPEG / WebP / AVIF)";
    let g_chain = "oxipng + ffmpeg — PNG (палитра + oxipng)";
    let g_conv = "Смена формата без сжатия (ffmpeg)";
    let g_svg = "SVG → растр (resvg)";
    let g_vec = "Растр → SVG (vtracer)";
    use Engine::*;
    vec![
        // ══ oxipng: без потерь ══
        IP::new(g_oxi, "Слабое сжатие (-o 2)", "без потерь · быстро", ".png", Oxipng,
                sv(&["-o", "2", "--strip", "safe"])),
        IP::new(g_oxi, "Среднее сжатие (-o 4)", "без потерь · средне", ".png", Oxipng,
                sv(&["-o", "4", "--strip", "safe"])),
        IP::new(g_oxi, "Сильное сжатие (-o max)", "без потерь · медленно", ".png", Oxipng,
                sv(&["-o", "max", "--strip", "safe"])),
        IP::new(g_oxi, "Максимальное сжатие (Zopfli)", "без потерь · очень медленно", ".png", Oxipng,
                sv(&["-o", "max", "--zopfli", "--strip", "safe"])),

        // ══ ffmpeg: с потерями ══
        IP::new(g_ff, "JPEG слабое (q2)", "малые потери · быстро", ".jpg", Ffmpeg, jpg(2)).needs(&["mjpeg"]),
        IP::new(g_ff, "JPEG среднее (q5)", "малые потери · быстро", ".jpg", Ffmpeg, jpg(5)).needs(&["mjpeg"]),
        IP::new(g_ff, "JPEG сильное (q9)", "заметные потери · быстро", ".jpg", Ffmpeg, jpg(9)).needs(&["mjpeg"]),
        IP::new(g_ff, "JPEG максимальное (q14)", "сильные потери · быстро", ".jpg", Ffmpeg, jpg(14)).needs(&["mjpeg"]),

        IP::new(g_ff, "WebP слабое (90)", "малые потери · быстро", ".webp", Ffmpeg, webp(90)).needs(&["libwebp"]),
        IP::new(g_ff, "WebP среднее (80)", "малые потери · быстро", ".webp", Ffmpeg, webp(80)).needs(&["libwebp"]),
        IP::new(g_ff, "WebP сильное (65)", "заметные потери · быстро", ".webp", Ffmpeg, webp(65)).needs(&["libwebp"]),
        IP::new(g_ff, "WebP максимальное (45)", "сильные потери · быстро", ".webp", Ffmpeg, webp(45)).needs(&["libwebp"]),

        IP::new(g_ff, "AVIF слабое (CRF 24)", "малые потери · медленно", ".avif", Ffmpeg, avif(24, 6))
            .needs(&["libaom-av1"]).mux("avif").relax(&AVIF_DROP),
        IP::new(g_ff, "AVIF среднее (CRF 30)", "малые потери · медленно", ".avif", Ffmpeg, avif(30, 6))
            .needs(&["libaom-av1"]).mux("avif").relax(&AVIF_DROP),
        IP::new(g_ff, "AVIF сильное (CRF 36)", "заметные потери · медленно", ".avif", Ffmpeg, avif(36, 6))
            .needs(&["libaom-av1"]).mux("avif").relax(&AVIF_DROP),
        IP::new(g_ff, "AVIF максимальное (CRF 42)", "сильные потери · очень медленно", ".avif", Ffmpeg, avif(42, 4))
            .needs(&["libaom-av1"]).mux("avif").relax(&AVIF_DROP),

        // ══ oxipng + ffmpeg: палитра, затем oxipng ══
        IP::new(g_chain, "Слабое (256 цв., -o 2)", "малые потери · быстро", ".png", Chain, png_pal(256))
            .needs(&["png"]).post(&["-o", "2", "--strip", "safe"]),
        IP::new(g_chain, "Среднее (256 цв., -o 4)", "малые потери · средне", ".png", Chain, png_pal(256))
            .needs(&["png"]).post(&["-o", "4", "--strip", "safe"]),
        IP::new(g_chain, "Сильное (128 цв., -o max)", "заметные потери · медленно", ".png", Chain, png_pal(128))
            .needs(&["png"]).post(&["-o", "max", "--strip", "safe"]),
        IP::new(g_chain, "Максимальное (64 цв., Zopfli)", "сильные потери · очень медленно", ".png", Chain, png_pal(64))
            .needs(&["png"]).post(&["-o", "max", "--zopfli", "--strip", "safe"]),

        // ══ Смена формата без сжатия ══
        IP::new(g_conv, "→ PNG", "без потерь", ".png", Ffmpeg,
                sv(&["-c:v", "png", "-compression_level", "6"])).needs(&["png"]),
        IP::new(g_conv, "→ BMP", "без потерь · файл большой", ".bmp", Ffmpeg,
                sv(&["-c:v", "bmp"])).needs(&["bmp"]),
        IP::new(g_conv, "→ TIFF", "без потерь", ".tiff", Ffmpeg,
                sv(&["-c:v", "tiff"])).needs(&["tiff"]),
        IP::new(g_conv, "→ WebP без потерь", "без потерь", ".webp", Ffmpeg, webp_ll()).needs(&["libwebp"]),
        IP::new(g_conv, "→ JPEG (макс. качество)", "минимальные потери", ".jpg", Ffmpeg,
                sv(&["-c:v", "mjpeg", "-q:v", "1", "-pix_fmt", "yuvj444p"])).needs(&["mjpeg"]),

        // ══ SVG → растр ══
        IP::new(g_svg, "SVG → PNG (1x)", "без потерь · быстро", ".png", Svg, vec![]).scale(1.0),
        IP::new(g_svg, "SVG → PNG (2x)", "без потерь · быстро", ".png", Svg, vec![]).scale(2.0),
        IP::new(g_svg, "SVG → PNG (4x)", "без потерь · быстро", ".png", Svg, vec![]).scale(4.0),
        IP::new(g_svg, "SVG → JPEG (2x)", "малые потери · белый фон", ".jpg", Svg, jpg(2))
            .needs(&["mjpeg"]).scale(2.0),
        IP::new(g_svg, "SVG → WebP (2x)", "малые потери · быстро", ".webp", Svg, webp(90))
            .needs(&["libwebp"]).scale(2.0),

        // ══ Растр → SVG ══
        IP::new(g_vec, "→ SVG чёрно-белый", "сильные потери · быстро", ".svg", Vector, sv(&["bw"])),
        IP::new(g_vec, "→ SVG цветной", "сильные потери · средне", ".svg", Vector, sv(&["poster"])),
        IP::new(g_vec, "→ SVG детальный", "малые потери · медленно · большой файл", ".svg", Vector, sv(&["photo"])),
    ]
}

fn img_available(p: &IP, oxipng: &Option<String>, encoders: &HashSet<String>, muxers: &HashSet<String>, has_input: bool) -> bool {
    if matches!(p.engine, Engine::Oxipng | Engine::Chain) && oxipng.is_none() {
        return false;
    }
    if matches!(p.engine, Engine::Ffmpeg | Engine::Chain | Engine::Svg) {
        if p.needs.iter().any(|n| !encoders.contains(n)) {
            return false;
        }
        if let Some(m) = &p.mux {
            if !muxers.contains(m) {
                return false;
            }
        }
    }
    has_input
}

// ── выходные пути ──
#[derive(Clone)]
struct Job {
    src: PathBuf,
    out: PathBuf,
    size: u64,
}

/// Уникальные выходные пути заранее (параллельные задачи не должны столкнуться по именам).
fn assign_outputs(files: &[PathBuf], out_dir: Option<&Path>, ext: &str, suffix: &str) -> Vec<Job> {
    let mut reserved: HashSet<String> = HashSet::new();
    let mut jobs = vec![];
    for src in files {
        let size = safe_size(src);
        if size == 0 {
            continue;
        }
        let folder = out_dir
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| abspath(src).parent().map(|p| p.to_path_buf()).unwrap_or_default());
        let base = format!("{}{}", src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), suffix);
        let src_key = norm_key(src);
        let mut out = folder.join(format!("{base}{ext}"));
        let mut n = 2;
        while out.exists() || reserved.contains(&norm_key(&out)) || norm_key(&out) == src_key {
            out = folder.join(format!("{base} ({n}){ext}"));
            n += 1;
        }
        reserved.insert(norm_key(&out));
        jobs.push(Job { src: src.clone(), out, size });
    }
    jobs
}

// ── параллельный запуск процессов ──
#[derive(PartialEq, Clone, Copy)]
enum Status {
    Ok,
    Fail,
    Skip,
    Cancel,
}

struct Res {
    src: PathBuf,
    old: u64,
    new: u64,
    status: Status,
    err: String,
}

#[derive(Default)]
struct Shared {
    results: Vec<Res>,
    running: usize,
    done_bytes: u64,
}

struct ImgCtx {
    preset: IP,
    ffmpeg: String,
    oxipng: String,
    threads: usize, // потоков на один процесс
    cancel: AtomicBool,
    shared: Mutex<Shared>,
    fontdb: Option<Arc<resvg::usvg::fontdb::Database>>, // шрифты для текста в SVG
}

fn remove_quiet(p: &Path) {
    if p.is_file() {
        let _ = fs::remove_file(p);
    }
}

/// Запуск одного процесса (ffmpeg/oxipng). На Windows — с пониженным приоритетом.
fn run_tool(ctx: &ImgCtx, cmd: Vec<String>) -> (i32, String) {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0000_4000); // BELOW_NORMAL_PRIORITY_CLASS
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return (-2, e.to_string()),
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t_out = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        String::from_utf8_lossy(&b).into_owned()
    });
    let t_err = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        String::from_utf8_lossy(&b).into_owned()
    });
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-2),
            Ok(None) => {
                if ctx.cancel.load(Ordering::SeqCst) {
                    let _ = child.kill();
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break -2,
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    let text = if !err.trim().is_empty() { err } else { out };
    (code, text.trim().to_string())
}

fn ffmpeg_cmd(ctx: &ImgCtx, src: &Path, out: &Path, args: &[String]) -> Vec<String> {
    let mut cmd = sv(&["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-filter_threads"]);
    cmd.insert(0, ctx.ffmpeg.clone());
    cmd.push(ctx.threads.to_string());
    cmd.extend(sv(&["-i"]));
    cmd.push(src.to_string_lossy().into_owned());
    cmd.extend(sv(&["-frames:v", "1"]));
    if IMG2_EXTS.contains(&ext_of(out).as_str()) {
        cmd.extend(sv(&["-update", "1"]));
    }
    cmd.extend(args.iter().cloned());
    cmd.extend(sv(&["-threads"]));
    cmd.push(ctx.threads.to_string());
    cmd.push(out.to_string_lossy().into_owned());
    cmd
}

fn oxipng_cmd(ctx: &ImgCtx, args: &[String], src: &Path, out: Option<&Path>) -> Vec<String> {
    let mut cmd = vec![ctx.oxipng.clone()];
    cmd.extend(args.iter().cloned());
    cmd.extend(sv(&["-t"]));
    cmd.push(ctx.threads.to_string());
    cmd.push("-q".into());
    if let Some(o) = out {
        cmd.push("--out".into());
        cmd.push(o.to_string_lossy().into_owned());
    }
    cmd.push(src.to_string_lossy().into_owned());
    cmd
}

/// Рендер SVG в PNG через resvg (в процессе, без внешних программ).
fn render_svg(ctx: &ImgCtx, src: &Path, dst: &Path, scale: f32, white_bg: bool) -> Result<(), String> {
    use resvg::{tiny_skia, usvg};
    let data = fs::read(src).map_err(|e| e.to_string())?;
    let mut opt = usvg::Options::default();
    opt.resources_dir = src.parent().map(|p| p.to_path_buf());
    if let Some(db) = &ctx.fontdb {
        opt.fontdb = Arc::clone(db);
    }
    let tree = usvg::Tree::from_data(&data, &opt).map_err(|e| e.to_string())?;
    let size = tree.size();
    let w = ((size.width() * scale).ceil() as u32).max(1);
    let h = ((size.height() * scale).ceil() as u32).max(1);
    if (w as u64) * (h as u64) > 80_000_000 {
        return Err(format!("слишком большой размер: {w}x{h}"));
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or("не удалось создать холст")?;
    if white_bg {
        pixmap.fill(tiny_skia::Color::WHITE);
    }
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    pixmap.save_png(dst).map_err(|e| e.to_string())
}

fn process_inner(ctx: &ImgCtx, job: &Job, res: &mut Res) -> Result<(), String> {
    let p = &ctx.preset;
    let (src, out) = (&job.src, &job.out);
    let cancelled = || ctx.cancel.load(Ordering::SeqCst);

    let (code, err): (i32, String) = match p.engine {
        Engine::Oxipng => {
            if ext_of(src) != ".png" {
                res.status = Status::Skip;
                res.err = "не PNG".into();
                return Ok(());
            }
            let r = run_tool(ctx, oxipng_cmd(ctx, &p.args, src, Some(out)));
            // oxipng не пишет файл, если выигрыша нет, — тогда просто копируем исходник
            if r.0 == 0 && !out.is_file() && !cancelled() {
                fs::copy(src, out).map_err(|e| e.to_string())?;
            }
            r
        }
        Engine::Ffmpeg | Engine::Chain => {
            let mut r = run_tool(ctx, ffmpeg_cmd(ctx, src, out, &p.args));
            if r.0 != 0 && !p.relax.is_empty() && !cancelled() {
                remove_quiet(out);
                r = run_tool(ctx, ffmpeg_cmd(ctx, src, out, &strip_flags(&p.args, &p.relax)));
            }
            if r.0 == 0 && p.engine == Engine::Chain && !cancelled() {
                run_tool(ctx, oxipng_cmd(ctx, &p.post, out, None)); // на месте; ошибка здесь не критична
            }
            r
        }
        Engine::Svg => {
            let direct = p.ext == ".png";
            let white = p.ext == ".jpg";
            let tmp = if direct { out.clone() } else { out.with_extension("svgtmp.png") };
            if cancelled() {
                (-1, String::new())
            } else {
                match render_svg(ctx, src, &tmp, p.scale, white) {
                    Err(e) => {
                        remove_quiet(&tmp);
                        (-3, e)
                    }
                    Ok(()) if direct => (0, String::new()),
                    Ok(()) => {
                        let r = run_tool(ctx, ffmpeg_cmd(ctx, &tmp, out, &p.args));
                        remove_quiet(&tmp);
                        r
                    }
                }
            }
        }
        Engine::Vector => {
            if cancelled() {
                (-1, String::new())
            } else {
                let preset = match p.args.first().map(|s| s.as_str()) {
                    Some("bw") => vtracer::Preset::Bw,
                    Some("poster") => vtracer::Preset::Poster,
                    _ => vtracer::Preset::Photo,
                };
                let cfg = vtracer::Config::from_preset(preset);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    vtracer::convert_image_to_svg(src, out, cfg)
                }));
                match r {
                    Ok(Ok(())) => (0, String::new()),
                    Ok(Err(e)) => (-3, e),
                    Err(_) => (-3, "vtracer: внутренняя ошибка".to_string()),
                }
            }
        }
    };

    if cancelled() {
        res.status = Status::Cancel;
    } else if code == 0 && out.is_file() && safe_size(out) > 0 {
        res.status = Status::Ok;
        res.new = safe_size(out);
    } else {
        let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        res.err = if lines.is_empty() {
            format!("код {code}")
        } else {
            lines[lines.len().saturating_sub(2)..].join(" | ")
        };
    }
    Ok(())
}

fn process_image(ctx: &ImgCtx, job: &Job) -> Res {
    let mut res = Res { src: job.src.clone(), old: job.size, new: 0, status: Status::Fail, err: String::new() };
    if let Err(e) = process_inner(ctx, job, &mut res) {
        res.err = e;
    }
    if res.status != Status::Ok {
        remove_quiet(&job.out);
    }
    res
}

fn img_worker(ctx: Arc<ImgCtx>, q: Arc<Mutex<VecDeque<Job>>>) {
    while !ctx.cancel.load(Ordering::SeqCst) {
        let Some(job) = q.lock().unwrap().pop_front() else { return };
        ctx.shared.lock().unwrap().running += 1;
        let res = process_image(&ctx, &job);
        let mut sh = ctx.shared.lock().unwrap();
        sh.running -= 1;
        sh.results.push(res);
        sh.done_bytes += job.size;
    }
}

/// Пул из `workers` потоков-надзирателей, каждый держит один процесс ffmpeg/oxipng.
/// Крупные файлы идут первыми, чтобы в конце не оставался один долгий «хвост».
fn run_image_batch(ctx: &Arc<ImgCtx>, jobs: &[Job], workers: usize) -> (bool, f64) {
    let mut sorted = jobs.to_vec();
    sorted.sort_by_key(|j| std::cmp::Reverse(j.size));
    let q = Arc::new(Mutex::new(VecDeque::from(sorted)));
    let total = jobs.len();
    let total_bytes = jobs.iter().map(|j| j.size).sum::<u64>().max(1);
    let start = Instant::now();
    let mut cancelled = false;

    INTERRUPTED.store(false, Ordering::SeqCst);
    BUSY.store(true, Ordering::SeqCst);
    hide_cursor();
    draw_batch(0, total, 0, 0.0, 0.0);

    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let (c, q) = (Arc::clone(ctx), Arc::clone(&q));
            thread::spawn(move || img_worker(c, q))
        })
        .collect();

    while handles.iter().any(|h| !h.is_finished()) {
        if INTERRUPTED.load(Ordering::SeqCst) {
            cancelled = true;
            ctx.cancel.store(true, Ordering::SeqCst);
            break;
        }
        let (done, run, db) = {
            let sh = ctx.shared.lock().unwrap();
            (sh.results.len(), sh.running, sh.done_bytes)
        };
        let pct = (db as f64 / total_bytes as f64).min(1.0);
        let elapsed = start.elapsed().as_secs_f64();
        let eta = if pct > 0.01 { elapsed / pct - elapsed } else { 0.0 };
        draw_batch(done, total, run, pct, eta);
        thread::sleep(Duration::from_millis(100));
    }
    if cancelled {
        for h in handles {
            let _ = h.join();
        }
    } else {
        for h in handles {
            let _ = h.join();
        }
        let done = ctx.shared.lock().unwrap().results.len();
        draw_batch(done, total, 0, 1.0, 0.0);
    }
    BUSY.store(false, Ordering::SeqCst);
    INTERRUPTED.store(false, Ordering::SeqCst);
    show_cursor();
    println!();
    (cancelled, start.elapsed().as_secs_f64())
}

// ── сессия «Картинки» ──
/// true — выйти из программы, false — вернуться в главное меню.
pub fn image_session(
    oxipng: &Option<String>,
    ffmpeg: &str,
    encoders: &HashSet<String>,
    muxers: &HashSet<String>,
    preseed: Vec<String>,
) -> bool {
    if oxipng.is_none() {
        println!(
            "{}",
            paint(YELLOW, &format!("  oxipng не найден — положи oxipng.exe в папку bin рядом с программой: {}",
                                   app_dir().display()))
        );
    }
    let all = img_presets();
    let mut qfiles: Vec<PathBuf> = vec![];
    let mut pending = preseed;
    let cpu = thread::available_parallelism().map(|n| n.get()).unwrap_or(4);

    loop {
        if !collect_queue(&mut qfiles, IMG_EXT, &pending, "картинки", pick_image_files,
                          "Выберите папку с картинками", true) {
            return false;
        }
        pending.clear();

        // ── выбор пресета ──
        let mut preset: Option<IP> = None;
        while preset.is_none() {
            let avail: Vec<&IP> = all
                .iter()
                .filter(|p| {
                    let has_input = qfiles.iter().any(|f| accepts(p.engine, f));
                    img_available(p, oxipng, encoders, muxers, has_input)
                })
                .collect();
            if avail.is_empty() {
                println!("{}", paint(RED, "  Нет доступных пресетов для этой очереди и этой сборки ffmpeg."));
                return false;
            }
            let mut groups: Vec<String> = vec![];
            for p in &avail {
                if !groups.contains(&p.group) {
                    groups.push(p.group.clone());
                }
            }
            let items: Vec<(String, String)> = groups
                .iter()
                .map(|g| (g.clone(), format!("{} пресетов", avail.iter().filter(|p| &p.group == g).count())))
                .collect();
            // если группа одна, меню групп пропускаем
            let single = groups.len() == 1;
            let gi = if single {
                0
            } else {
                let Some(gi) = menu("Картинки — способ сжатия:", &items, true) else { break };
                gi
            };
            let plist: Vec<&IP> = avail.iter().copied().filter(|p| p.group == groups[gi]).collect();
            let pitems: Vec<(String, String)> = plist.iter().map(|p| (p.name.clone(), p.desc.clone())).collect();
            let Some(pi) = menu(&format!("Пресеты — {}:", groups[gi]), &pitems, true) else {
                if single { break } else { continue }
            };
            preset = Some(plist[pi].clone());
        }
        let Some(preset) = preset else { continue }; // назад к очереди, файлы сохранены

        // ── что именно будем обрабатывать ──
        let files_run: Vec<PathBuf> = qfiles.iter().filter(|f| accepts(preset.engine, f)).cloned().collect();
        let skipped = qfiles.len() - files_run.len();
        if skipped > 0 {
            println!("{}", paint(YELLOW, &format!("  {skipped} файл(ов) не подходят для этого пресета — будут пропущены.")));
        }
        if files_run.is_empty() {
            println!("{}", paint(RED, "  Нет подходящих файлов для этого пресета."));
            continue;
        }

        println!();
        println!(
            "  {} Пресет  {}{}",
            paint(ACCENT, "▸"),
            paint(LIGHT, &preset.name),
            paint(DIM, &format!("   файлов: {}", files_run.len()))
        );
        let out_dir = ask_out_dir(&files_run[0], true);
        let suffix = match preset.engine {
            Engine::Oxipng => "+oxipng",
            Engine::Chain => "+ffmpeg+oxipng",
            Engine::Ffmpeg => "+ffmpeg",
            Engine::Svg => "+resvg",
            Engine::Vector => "+vtracer",
        };
        println!("{}", paint(DIM, &format!("  Имена файлов: имя{suffix}")));
        let jobs = assign_outputs(&files_run, out_dir.as_deref(), &preset.ext, suffix);
        if jobs.is_empty() {
            println!("{}", paint(RED, "  Файлы пустые или недоступны."));
            continue;
        }

        // ── потоки: процессы × потоки на процесс ≈ число логических ядер ──
        let auto_w = jobs.len().min(cpu);
        let auto_t = (cpu / auto_w).max(1);
        println!("{}", paint(DIM, &format!("  Логических ядер: {cpu}. Авто: {auto_w} процесс(ов) × {auto_t} поток(ов)")));
        let raw = prompt(&format!("Процессов одновременно [Enter — {auto_w}]: "));
        let raw = raw.trim();
        let mut workers = auto_w;
        if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = raw.parse::<usize>() {
                if n > 0 {
                    workers = n.min(jobs.len());
                }
            }
        }
        let threads = (cpu / workers).max(1);

        println!("{}", paint(DIM, "    (Ctrl+C — отмена)"));
        println!();
        hr();

        // шрифты для текста внутри SVG грузим только когда они нужны
        let fontdb = if preset.engine == Engine::Svg {
            let mut db = resvg::usvg::fontdb::Database::new();
            db.load_system_fonts();
            Some(Arc::new(db))
        } else {
            None
        };
        let ctx = Arc::new(ImgCtx {
            preset: preset.clone(),
            ffmpeg: ffmpeg.to_string(),
            oxipng: oxipng.clone().unwrap_or_default(),
            threads,
            cancel: AtomicBool::new(false),
            shared: Mutex::new(Shared::default()),
            fontdb,
        });
        let (cancelled, took) = run_image_batch(&ctx, &jobs, workers);

        // ── итог ──
        let sh = ctx.shared.lock().unwrap();
        let ok: Vec<&Res> = sh.results.iter().filter(|r| r.status == Status::Ok).collect();
        let fail: Vec<&Res> = sh.results.iter().filter(|r| r.status == Status::Fail).collect();
        let not_done = jobs.len() - ok.len() - fail.len();
        let sum_old: u64 = ok.iter().map(|r| r.old).sum();
        let sum_new: u64 = ok.iter().map(|r| r.new).sum();
        println!();
        hr();
        println!(
            "{}  за {}{}",
            paint_b(ACCENT, "  Итог"),
            fmt_time(took),
            paint(DIM, &format!("   ({workers} × {threads} поток.)"))
        );
        println!(
            "    готово: {}   ошибок: {}   пропущено: {}{}{}",
            ok.len(), fail.len(), skipped,
            if not_done > 0 { format!("   не обработано: {not_done}") } else { String::new() },
            if cancelled { "   (прервано)" } else { "" }
        );
        if !ok.is_empty() && sum_old > 0 {
            let d = (1.0 - sum_new as f64 / sum_old as f64) * 100.0;
            println!(
                "    {} → {}  ({}{:.0}%)",
                human_size(sum_old),
                paint_b(LIGHT, &human_size(sum_new)),
                if d >= 0.0 { "−" } else { "+" },
                d.abs()
            );
        }
        let no_gain = ok.iter().filter(|r| r.new >= r.old).count();
        if no_gain > 0 {
            if preset.engine == Engine::Oxipng {
                println!("{}", paint(DIM, &format!("    уже оптимальны (без выигрыша): {no_gain}")));
            } else if matches!(preset.engine, Engine::Ffmpeg | Engine::Chain) {
                println!(
                    "{}",
                    paint(YELLOW, &format!(
                        "    Результат не меньше исходника у {no_gain} файл(ов) — они уже хорошо сжаты, попробуй oxipng или более сильный пресет."
                    ))
                );
            }
        }
        for r in fail.iter().take(5) {
            println!("{}{}", paint(RED, "  Ошибка: "), basename(&r.src));
            let msg = if r.err.is_empty() { "неизвестная ошибка".to_string() } else { r.err.chars().take(200).collect() };
            println!("{}", paint(YELLOW, &format!("    {msg}")));
        }
        if fail.len() > 5 {
            println!("{}", paint(DIM, &format!("    … и ещё ошибок: {}", fail.len() - 5)));
        }
        if !ok.is_empty() {
            let dest = out_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_else(|| "рядом с исходниками".into());
            println!("{}", paint(DIM, &format!("    результат: {dest}")));
        }
        drop(sh);

        println!();
        hr();
        let again = prompt("Enter — ещё картинки, m — главное меню, q — выход: ").trim().to_lowercase();
        match again.as_str() {
            "q" | "quit" | "exit" | "й" => return true,
            "m" | "ь" | "menu" => return false,
            _ => qfiles.clear(),
        }
    }
}

// ════════════════════ VIDEO ════════════════════
// ───────────────────────── СВОИ ПРЕСЕТЫ ─────────────────────────
fn create_custom_preset(encoders: &HashSet<String>, presets: &mut Vec<P>) {
    println!();
    println!("{}{}", paint_b(LIGHT, "  Новый пресет"), paint(DIM, "  (пустое название — отмена)"));
    let name = prompt("Название: ").trim().to_string();
    if name.is_empty() {
        return;
    }
    let mut items = read_user_presets();
    if items.iter().any(|it| it["name"].as_str().unwrap_or("").to_lowercase() == name.to_lowercase()) {
        println!("{}", paint(RED, "  Пресет с таким названием уже есть."));
        return;
    }
    let desc = {
        let d = prompt("Описание (можно пусто): ").trim().to_string();
        if d.is_empty() { "Мой пресет".to_string() } else { d }
    };

    let mut ext = prompt("Расширение результата [.mp4]: ").trim().to_lowercase();
    if ext.is_empty() {
        ext = ".mp4".into();
    }
    if !ext.starts_with('.') {
        ext = format!(".{ext}");
    }
    if !Regex::new(r"^\.[a-z0-9]{1,6}$").unwrap().is_match(&ext) {
        println!("{}", paint(RED, "  Некорректное расширение."));
        return;
    }

    println!("{}", paint(DIM, "  Аргументы ffmpeg — без -i и без выходного файла. Пример:"));
    println!("{}", paint(DIM, "    -map 0:v:0 -map 0:a? -c:v libx265 -crf 27 -preset medium -c:a copy"));
    println!("{}", paint(DIM, "  Фильтры с символом \\ бери в кавычки. Доступны метки @AUDIO и @AUDIO_MAX."));
    let raw = prompt("Аргументы: ").trim().to_string();
    if raw.is_empty() {
        return;
    }
    let tokens = match shell_words::split(&raw) {
        Ok(t) => t,
        Err(e) => {
            println!("{}", paint(RED, &format!("  Ошибка в аргументах: {e}")));
            return;
        }
    };
    if tokens.iter().any(|t| t == "-i") {
        println!("{}", paint(RED, "  Уберите -i: входной и выходной файл подставляются сами."));
        return;
    }

    let audio = yes(&prompt("Только аудио? (y/N): "));

    let missing: Vec<String> = encoders_from_args(&tokens).into_iter().filter(|e| !encoders.contains(e)).collect();
    if !missing.is_empty() {
        println!("{}", paint(YELLOW, &format!("  В этой сборке ffmpeg нет кодеков: {}", missing.join(", "))));
        println!("{}", paint(YELLOW, "    Пресет сохранится, но в меню не появится, пока их нет."));
    }

    items.push(json!({"name": name, "desc": desc, "ext": ext, "args": raw, "audio": audio}));
    if let Err(e) = write_user_presets(&items) {
        println!("{}", paint(RED, &format!("  Не удалось сохранить: {e}")));
        return;
    }
    reload_saved_presets(presets);
    println!("{}", paint(ACCENT, &format!("  Сохранено в разделе «{SAVED_GROUP}».")));
}

fn delete_custom_preset(presets: &mut Vec<P>) {
    let mut items = read_user_presets();
    if items.is_empty() {
        return;
    }
    let menu_items: Vec<(String, String)> = items
        .iter()
        .map(|it| (
            it["name"].as_str().unwrap_or("?").to_string(),
            it["desc"].as_str().unwrap_or("").to_string(),
        ))
        .collect();
    let Some(i) = menu("Какой пресет удалить?", &menu_items, true) else { return };
    let ok = prompt(&format!("Удалить «{}»? (y/N): ", menu_items[i].0));
    if yes(&ok) {
        items.remove(i);
        if let Err(e) = write_user_presets(&items) {
            println!("{}", paint(RED, &format!("  Не удалось сохранить: {e}")));
            return;
        }
        reload_saved_presets(presets);
        println!("{}", paint(ACCENT, "  Удалено."));
    }
}

// ───────────────────────── СЕССИЯ ─────────────────────────
/// Видео и аудио с очередью файлов. true — выйти из программы, false — в главное меню.
pub fn video_session(
    ffmpeg: &str,
    encoders: &HashSet<String>,
    presets: &mut Vec<P>,
    preseed: Vec<String>,
) -> bool {
    let mut qfiles: Vec<PathBuf> = vec![];
    let mut pending = preseed;
    loop {
        if !collect_queue(&mut qfiles, MEDIA_EXT, &pending, "видео и аудио", pick_files,
                          "Выберите папку с файлами", false) {
            return false;
        }
        pending.clear();

        // читаем все файлы
        let mut items: Vec<(PathBuf, Info)> = vec![];
        for f in qfiles.clone() {
            let info = match probe(ffmpeg, &f) {
                Ok(i) => i,
                Err(e) => {
                    println!("{}", paint(RED, &format!("  Не удалось прочитать {}: {e}", basename(&f))));
                    continue;
                }
            };
            if info.video.is_none() && info.audio.is_none() {
                println!("{}", paint(RED, &format!("  Нет видео и звука: {}", basename(&f))));
                continue;
            }
            items.push((f, info));
        }
        qfiles = items.iter().map(|(f, _)| f.clone()).collect(); // нечитаемые файлы из очереди убираем
        if items.is_empty() {
            continue;
        }
        let batch = items.len() > 1;

        println!();
        hr();
        let arrow = paint(ACCENT, "▸");
        if !batch {
            let (src, info) = &items[0];
            println!("  {arrow} Файл    {}  {}", basename(src), paint(DIM, &format!("({})", human_size(info.size))));
            if let Some(v) = &info.video {
                println!("  {arrow} Видео   {v}");
            }
            if let Some(a) = &info.audio {
                println!("  {arrow} Звук    {a}");
            }
            if info.duration > 0.0 {
                println!("  {arrow} Длина   {}", fmt_time(info.duration));
            }
        } else {
            let total: u64 = items.iter().map(|(_, i)| i.size).sum();
            let nv = items.iter().filter(|(_, i)| i.video.is_some()).count();
            println!("  {arrow} Файлов  {}  {}", items.len(), paint(DIM, &format!("({})", human_size(total))));
            println!("  {arrow} Состав  видео: {}, только звук: {}", nv, items.len() - nv);
            for (f, _) in items.iter().take(8) {
                println!("{}", paint(DIM, &format!("      {}", basename(f))));
            }
            if items.len() > 8 {
                println!("{}", paint(DIM, &format!("      … и ещё {}", items.len() - 8)));
            }
        }
        hr();

        let has_video = items.iter().any(|(_, i)| i.video.is_some());
        let mut preset: Option<P> = None;
        while preset.is_none() {
            // доступные пресеты под эти файлы и сборку ffmpeg (пересчёт после правок «Сохранённых»)
            let avail: Vec<P> = presets.iter().filter(|p| available(p, has_video, encoders)).cloned().collect();
            let mut groups: Vec<String> = vec![];
            for p in &avail {
                if !groups.contains(&p.group) {
                    groups.push(p.group.clone());
                }
            }
            let mut gitems: Vec<(String, String)> = groups
                .iter()
                .map(|g| (g.clone(), format!("{} пресетов", avail.iter().filter(|p| &p.group == g).count())))
                .collect();
            gitems.push((CUSTOM_ITEM.0.to_string(), CUSTOM_ITEM.1.to_string()));

            let Some(gi) = menu("Выходной формат:", &gitems, true) else { break };
            if gi == groups.len() {
                create_custom_preset(encoders, presets);
                continue;
            }

            let g = &groups[gi];
            let plist: Vec<&P> = avail.iter().filter(|p| &p.group == g).collect();
            let mut menu_items: Vec<(String, String)> = plist.iter().map(|p| (p.name.clone(), p.desc.clone())).collect();
            if g == SAVED_GROUP {
                menu_items.push(("Удалить пресет…".into(), "убрать из сохранённых".into()));
            }
            let Some(pi) = menu(&format!("Пресеты — {g}:"), &menu_items, true) else { continue };
            if g == SAVED_GROUP && pi == plist.len() {
                delete_custom_preset(presets);
                continue;
            }
            preset = Some(plist[pi].clone());
        }
        let Some(preset) = preset else { continue }; // назад к очереди, файлы сохранены

        println!();
        println!("  {arrow} Пресет  {}", paint(LIGHT, &preset.name));
        let out_dir = ask_out_dir(&items[0].0, batch);
        let out_name = ask_out_name(&preset.ext, batch);
        println!("{}", paint(DIM, "    (Ctrl+C — отмена)"));

        let (mut done, mut failed, mut skipped) = (0usize, 0usize, 0usize);
        let (mut sum_old, mut sum_new) = (0u64, 0u64);
        let t_all = Instant::now();
        let mut cancelled = false;
        let n_items = items.len();

        for (idx, (src, info)) in items.iter().enumerate() {
            let idx = idx + 1;
            println!();
            hr();
            let tag = if batch { format!("[{idx}/{n_items}] ") } else { String::new() };
            println!("  {arrow} {tag}{}", basename(src));

            if preset.kind == Kind::Video && info.video.is_none() {
                println!("{}", paint(YELLOW, "    Пропуск: в файле нет видео, а пресет видео."));
                skipped += 1;
                continue;
            }

            let out = build_out_path(src, out_dir.as_deref(), &out_name, &preset.ext);
            println!("  {arrow} Выход   {}\n", out.display());

            let (mut code, mut errs, mut took) =
                run_ffmpeg(ffmpeg, src, &out, &build_args(&preset, info, false), info.duration);

            // повтор без «капризных» флагов (NVENC на старых картах / драйверах)
            if code != 0 && code != -1 && !preset.relax.is_empty() {
                println!("{}", paint(YELLOW, "  Ошибка, пробую упрощённые параметры кодера…"));
                remove_quiet(&out);
                let (c2, e2, t2) = run_ffmpeg(ffmpeg, src, &out, &build_args(&preset, info, true), info.duration);
                code = c2;
                errs = e2;
                took += t2;
            }

            println!();
            if code == 0 && out.is_file() {
                let new = safe_size(&out);
                let diff = if info.size > 0 { (1.0 - new as f64 / info.size as f64) * 100.0 } else { 0.0 };
                let sign = if diff >= 0.0 { "−" } else { "+" };
                println!("{}  за {}", paint_b(ACCENT, "  Готово!"), fmt_time(took));
                println!(
                    "    {} → {}  ({}{:.0}%)",
                    human_size(info.size),
                    paint_b(LIGHT, &human_size(new)),
                    sign,
                    diff.abs()
                );
                println!("{}", paint(DIM, &format!("    {}", out.display())));
                if info.size > 0 && new > info.size && preset.kind == Kind::Video && preset.cap.is_some() {
                    println!("{}", paint(YELLOW, "    Результат больше исходника. Исходник уже сильно сжат —"));
                    println!("{}", paint(YELLOW, "      лучше remux или пресет «Компактный»."));
                }
                done += 1;
                sum_old += info.size;
                sum_new += new;
            } else {
                println!("{}", paint_b(RED, if code != -1 { "  Ошибка." } else { "  Отменено." }));
                let start = errs.len().saturating_sub(8);
                for l in &errs[start..] {
                    println!("{}", paint(YELLOW, &format!("    {l}")));
                }
                remove_quiet(&out);
                if code == -1 {
                    cancelled = true;
                    skipped += n_items - idx;
                    break;
                }
                failed += 1;
            }
        }

        if batch {
            println!();
            hr();
            println!("{}  за {}", paint_b(ACCENT, "  Итог"), fmt_time(t_all.elapsed().as_secs_f64()));
            println!(
                "    готово: {done}   ошибок: {failed}   пропущено: {skipped}{}",
                if cancelled { "   (прервано)" } else { "" }
            );
            if done > 0 && sum_old > 0 {
                let d = (1.0 - sum_new as f64 / sum_old as f64) * 100.0;
                println!(
                    "    {} → {}  ({}{:.0}%)",
                    human_size(sum_old),
                    paint_b(LIGHT, &human_size(sum_new)),
                    if d >= 0.0 { "−" } else { "+" },
                    d.abs()
                );
            }
        }

        println!();
        hr();
        let again = prompt("Enter — ещё файлы, m — главное меню, q — выход: ").trim().to_lowercase();
        match again.as_str() {
            "q" | "quit" | "exit" | "й" => return true,
            "m" | "ь" | "menu" => return false,
            _ => qfiles.clear(),
        }
    }
}

// ════════════════════ MAIN ════════════════════
/// Главное меню режима. Возвращает "video", "image" или None (выход).
fn ask_mode() -> Option<&'static str> {
    println!();
    println!("{}", paint_b(LIGHT, "  Что обрабатываем?"));
    println!("  {} {:<38}{}", paint_b(ACCENT, "[1]"), "Видео и аудио", paint(DIM, "пресеты ffmpeg, как раньше"));
    println!("  {} {:<38}{}", paint_b(ACCENT, "[2]"), "Картинки", paint(DIM, "oxipng, ffmpeg, SVG, очередь, много процессов"));
    println!("  {}", paint(DIM, "[0] выход"));
    loop {
        let raw = prompt("Выбор: ").trim().to_lowercase();
        match raw.as_str() {
            "1" => return Some("video"),
            "2" => return Some("image"),
            "0" | "q" | "й" | "quit" | "exit" => return None,
            _ => println!("{}", paint(RED, "  Введи 1, 2 или 0")),
        }
    }
}

fn first_line(s: &str, max: usize) -> String {
    s.lines().next().unwrap_or("").chars().take(max).collect()
}

fn run() {
    print!("\x1b]0;FFMPEG TOOL\x07");
    println!();
    println!("{}", render(TEXT));
    println!("{}", paint(DIM, "   конвертер · пресеты · прогресс-бар"));
    println!();

    let Some(ffmpeg) = find_ffmpeg() else {
        println!("{}", paint(RED, "  ffmpeg.exe не найден."));
        println!("    Положи ffmpeg.exe в папку bin рядом с программой: {}", app_dir().display());
        return;
    };
    // все проверки запускаются параллельно: раньше ffmpeg/oxipng вызывались по очереди
    let oxipng = find_oxipng();
    let (ver, encoders, muxers, ox_ver) = thread::scope(|s| {
        let h_ver = s.spawn(|| run_capture(&[ffmpeg.as_str(), "-version"]));
        let h_enc = s.spawn(|| get_encoders(&ffmpeg));
        let h_mux = s.spawn(|| get_muxers(&ffmpeg));
        let h_ox = s.spawn(|| {
            oxipng.as_ref().map(|ox| {
                run_capture(&[ox.as_str(), "--version"])
                    .map(|o| first_line(o.stdout.trim(), 70))
                    .unwrap_or_default()
            })
        });
        (h_ver.join().unwrap(), h_enc.join().unwrap(), h_mux.join().unwrap(), h_ox.join().unwrap())
    });
    let _ = ENCODERS.set(encoders.clone());
    let ver = match ver {
        Ok(o) => first_line(&o.stdout, 70),
        Err(e) => {
            println!("{}", paint(RED, &format!("  Не удалось запустить ffmpeg: {e}")));
            return;
        }
    };
    println!("{}", paint(DIM, &format!("  {ver}")));
    match ox_ver {
        Some(ov) => println!("{}", paint(DIM, &format!("  {}", if ov.is_empty() { "oxipng".to_string() } else { ov }))),
        None => println!("{}", paint(DIM, "  oxipng не найден (раздел «Картинки» будет без oxipng)")),
    }
    let mut presets = build_presets();
    reload_saved_presets(&mut presets);
    hr();

    let mut arg_files: Vec<String> = std::env::args().skip(1).collect();
    loop {
        println!();

        // выбор режима: картинки / видео и аудио
        let mut mode = "video";
        if !arg_files.is_empty() && arg_files.iter().all(|a| is_image_file(std::path::Path::new(&clean_path(a)))) {
            mode = "image";
        } else if arg_files.is_empty() {
            match ask_mode() {
                Some(m) => mode = m,
                None => break,
            }
        }
        let pre = std::mem::take(&mut arg_files);
        let quit_app = if mode == "image" {
            image_session(&oxipng, &ffmpeg, &encoders, &muxers, pre)
        } else {
            video_session(&ffmpeg, &encoders, &mut presets, pre)
        };
        if quit_app {
            break;
        }
    }
}

fn main() {
    #[cfg(windows)]
    {
        let _ = enable_ansi_support::enable_ansi_support();
    }
    let _ = ctrlc::set_handler(|| {
        if BUSY.load(Ordering::SeqCst) {
            INTERRUPTED.store(true, Ordering::SeqCst); // отмена текущей обработки
        } else {
            SHUTDOWN.store(true, Ordering::SeqCst);
            println!("\n  Прервано.");
            print!("\n  Нажми Enter, чтобы закрыть окно...");
            let _ = io::stdout().flush();
        }
    });

    let _ = std::panic::catch_unwind(run);

    show_cursor();
    if !SHUTDOWN.load(Ordering::SeqCst) {
        print!("\n  Нажми Enter, чтобы закрыть окно...");
        let _ = io::stdout().flush();
        let mut s = String::new();
        let _ = io::stdin().read_line(&mut s);
    }
}