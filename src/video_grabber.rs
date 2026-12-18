//! Video extractor for SwiftChunk.
//!
//! How it works:
//! * A background job runs yt-dlp to probe a page and to download the chosen
//!   format. FFmpeg is used only when a quality needs stream merging.
//! * deno.exe is used as the cookie/http layer for YouTube pages when a
//!   cookies.txt import is not available.
//! * The three engine binaries (yt-dlp.exe, ffmpeg.exe, deno.exe) are
//!   downloaded on demand, assembled, and kept current in the engines folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::downloader::{Snapshot, Status};
use crate::downloader::Stage as DownloadStage;

// ---------------------------------------------------------------------------
// Public types the app imports
// ---------------------------------------------------------------------------

/// Which video quality the user chose.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    VideoAuto,
    Video1080,
    Video720,
    Video480,
    Video360,
    VideoBest,
    AudioBest,
}

impl Quality {
    pub fn label(&self) -> &'static str {
        match self {
            Quality::VideoAuto => "Auto (page default)",
            Quality::Video1080 => "1080p video",
            Quality::Video720 => "720p video",
            Quality::Video480 => "480p video",
            Quality::Video360 => "360p video",
            Quality::VideoBest => "Best video + best audio",
            Quality::AudioBest => "Best audio only",
        }
    }

    /// True when this choice must run FFmpeg to merge streams.
    pub fn needs_ffmpeg(&self) -> bool {
        matches!(
            self,
            Quality::Video1080 | Quality::VideoBest | Quality::AudioBest
        )
    }

    /// All choices shown in the quality combo box.
    pub const ALL: [Quality; 7] = [
        Quality::VideoAuto,
        Quality::Video1080,
        Quality::Video720,
        Quality::Video480,
        Quality::Video360,
        Quality::VideoBest,
        Quality::AudioBest,
    ];

    /// The yt-dlp format selector that matches this choice, when no FFmpeg
    /// merge is needed.
    fn yt_dlp_format(&self) -> &'static str {
        match self {
            Quality::VideoAuto => "best",
            Quality::Video1080 => "bestvideo[height<=1080]+bestaudio/best[height<=1080]",
            Quality::Video720 => "bestvideo[height<=720]+bestaudio/best[height<=720]",
            Quality::Video480 => "bestvideo[height<=480]+bestaudio/best[height<=480]",
            Quality::Video360 => "bestvideo[height<=360]+bestaudio/best[height<=360]",
            Quality::VideoBest => "bestvideo+bestaudio/best",
            Quality::AudioBest => "bestaudio",
        }
    }
}

/// Where the cookies for this grab come from.
#[derive(Clone)]
pub enum CookieSource {
    None,
    File(PathBuf),
}

impl CookieSource {
    pub fn label(&self) -> &'static str {
        match self {
            CookieSource::None => "None (yt-dlp only)",
            CookieSource::File(_) => "cookies.txt file",
        }
    }
}

/// One video grab job.
pub struct VideoJob {
    pub url: String,
    pub dir: PathBuf,
    pub output: Mutex<Option<PathBuf>>,
    pub attempt: Mutex<usize>,
    pub total: AtomicU64,
    pub downloaded: AtomicU64,
    pub speed: AtomicU64,
    pub pause: AtomicBool,
    pub active: AtomicBool,
    pub stage: Mutex<DownloadStage>,
    pub note: Mutex<String>,
    pub status: Mutex<Status>,
    pub last_error: Mutex<Option<String>>,
    pub fallback_format: AtomicBool,
    /// True when the user skipped FFmpeg, so yt-dlp must pick a single
    /// pre-merged MP4 stream and never leave separate tracks behind.
    pub force_single_mp4: AtomicBool,
    pub cookie_source: Mutex<CookieSource>,
    pub quality: Mutex<Quality>,
    pub probe_state: Mutex<ProbeState>,
    pub probe_title: Mutex<String>,
    pub probe_duration: Mutex<Option<u64>>,
    pub probe_heights: Mutex<Vec<u64>>,
    pub probe_combined: Mutex<bool>,
    pub eta: Mutex<String>,
    pub ranges: Mutex<Vec<(u64, u64)>>,
    pub offsets: Mutex<Vec<u64>>,
}

impl VideoJob {
    pub fn new(url: String, dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self {
            url,
            dir,
            output: Mutex::new(None),
            attempt: Mutex::new(0),
            total: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            speed: AtomicU64::new(0),
            pause: AtomicBool::new(false),
            active: AtomicBool::new(false),
            stage: Mutex::new(DownloadStage::Resolving),
            note: Mutex::new(String::new()),
            status: Mutex::new(Status::Checking),
            last_error: Mutex::new(None),
            fallback_format: AtomicBool::new(false),
            force_single_mp4: AtomicBool::new(false),
            cookie_source: Mutex::new(CookieSource::None),
            quality: Mutex::new(Quality::Video720),
            probe_state: Mutex::new(ProbeState::Checking),
            probe_title: Mutex::new(String::new()),
            probe_duration: Mutex::new(None),
            probe_heights: Mutex::new(Vec::new()),
            probe_combined: Mutex::new(false),
            eta: Mutex::new(String::new()),
            ranges: Mutex::new(Vec::new()),
            offsets: Mutex::new(Vec::new()),
        }
    }

    pub fn set_note(&self, text: &str) {
        let mut note = self.note.lock().unwrap();
        *note = text.to_string();
    }

    pub fn note(&self) -> String {
        self.note.lock().unwrap().clone()
    }

    pub fn set_status(&self, status: Status) {
        *self.status.lock().unwrap() = status;
    }

    pub fn set_note_string(&self, text: String) {
        let mut note = self.note.lock().unwrap();
        *note = text;
    }

    /// Snapshot for the table. Video jobs reuse the downloader Snapshot so the
    /// table can show one row type for both direct downloads and video grabs.
    pub fn snapshot(&self) -> Snapshot {
        let active = 1usize;
        let stage = *self.stage.lock().unwrap();
        let note = self.note.lock().unwrap().clone().into();
        Snapshot {
            file_name: {
                let out = self.output.lock().unwrap();
                out.as_ref().map_or_else(|| "Resolving file name\u{2026}".to_string(), |p| {
                    p.file_name()
                        .map_or_else(|| "video".to_string(), |n| n.to_string_lossy().to_string())
                })
            },
            status: *self.status.lock().unwrap(),
            stage,
            active_chunks: active,
            total: self.total.load(Ordering::Relaxed),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            offsets: self.offsets.lock().unwrap().clone(),
            ranges: self.ranges.lock().unwrap().clone(),
            error: self.last_error.lock().unwrap().clone(),
            single_stream: true,
            note,
        }
    }

    pub fn output_path(&self) -> PathBuf {
        self.output.lock().unwrap().clone().unwrap_or_default()
    }

    pub fn needs_ffmpeg(&self, quality: Quality) -> bool {
        quality.needs_ffmpeg() || (!self.has_combined() && !self.fits_single_stream(quality))
    }

    fn fits_single_stream(&self, quality: Quality) -> bool {
        if quality.needs_ffmpeg() {
            return false;
        }
        let combined = self.has_combined();
        match quality {
            Quality::Video720 | Quality::Video480 => !combined,
            Quality::Video1080 | Quality::Video360 | Quality::VideoAuto | Quality::VideoBest | Quality::AudioBest => false,
        }
    }

    pub fn has_combined(&self) -> bool {
        self.probe_combined.lock().unwrap().clone()
    }

    pub fn heights(&self) -> Vec<u64> {
        self.probe_heights.lock().unwrap().clone()
    }

    pub fn fail(&self, reason: String) {
        *self.last_error.lock().unwrap() = Some(reason.clone());
        *self.status.lock().unwrap() = Status::Failed;
        *self.stage.lock().unwrap() = DownloadStage::Error;
        self.set_note(&reason);
        let _ = self.eta.lock().unwrap().clone();
        *self.eta.lock().unwrap() = String::new();
    }

    pub fn set_quality(&self, quality: Quality) {
        *self.quality.lock().unwrap() = quality;
    }

    pub fn set_force_single_mp4(&self, force: bool) {
        self.force_single_mp4.store(force, Ordering::SeqCst);
    }

    /// Methods the table dialog calls.
    pub fn eta(&self) -> String {
        self.eta.lock().unwrap().clone()
    }

    pub fn speed(&self) -> u64 {
        self.speed.load(Ordering::Relaxed)
    }

    pub fn quality(&self) -> Quality {
        *self.quality.lock().unwrap()
    }

    pub fn title(&self) -> String {
        self.probe_title.lock().unwrap().clone()
    }

    pub fn duration(&self) -> Option<u64> {
        self.probe_duration.lock().unwrap().clone()
    }

    pub fn probe_state(&self) -> ProbeState {
        *self.probe_state.lock().unwrap()
    }

    fn set_probe_state(&self, state: ProbeState) {
        *self.probe_state.lock().unwrap() = state;
    }

    /// Update the ETA text from the current speed.
    fn update_eta(&self) {
        let total = self.total.load(Ordering::Relaxed);
        let downloaded = self.downloaded.load(Ordering::Relaxed);
        let speed = self.speed.load(Ordering::Relaxed) as f64;
        let remaining = total.saturating_sub(downloaded) as f64;
        let eta = if speed < 1.0 || remaining < 1.0 {
            String::new()
        } else {
            let secs = (remaining / speed) as u64;
            if secs >= 3600 {
                format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
            } else if secs >= 60 {
                format!("{}m {}s", secs / 60, secs % 60)
            } else {
                format!("{secs}s")
            }
        };
        *self.eta.lock().unwrap() = eta;
    }

    fn update_ranges_and_offsets(&self, path: &Path) {
        if let Ok(meta) = fs::metadata(path) {
            let len = meta.len();
            let mut ranges = self.ranges.lock().unwrap();
            let mut offsets = self.offsets.lock().unwrap();
            ranges.clear();
            offsets.clear();
            ranges.push((0, len));
            offsets.push(len);
        }
    }

    fn set_note_from_string(&self, text: String) {
        let mut note = self.note.lock().unwrap();
        *note = text;
    }
}

/// What the probe step has produced so far.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProbeState {
    Checking,
    Resolving,
    Ready,
    Failed,
}

// ---------------------------------------------------------------------------
// Engine binaries
// ---------------------------------------------------------------------------

/// Where the engine files live: an `engines` folder next to the app .exe.
pub fn engines_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join("engines")))
        .unwrap_or_else(|| PathBuf::from("engines"))
}

pub fn ytdlp_path() -> PathBuf {
    engines_dir().join("yt-dlp.exe")
}

pub fn ffmpeg_path() -> PathBuf {
    engines_dir().join("ffmpeg.exe")
}

pub fn deno_path() -> PathBuf {
    engines_dir().join("deno.exe")
}

/// Direct downloads kept current with the upstream releases.
pub const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
pub const FFMPEG_ZIP_URL: &str =
    "https://github.com/GyanD/codexffmpeg/releases/download/7.0.2/ffmpeg-7.0.2-full_build.zip";
pub const DENO_URL: &str = "https://github.com/denoland/deno/releases/latest/download/deno.exe";

/// Sizes shown in the on-demand download prompts (approximate, in MB).
pub const YTDLP_SIZE: &str = "18 MB";
pub const FFMPEG_SIZE: &str = "85 MB";

/// True when the file is a real Windows executable: larger than 1 MB and
/// starts with the `MZ` magic bytes. A 0-byte or truncated file is not valid.
fn valid_windows_exe(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() <= 1_000_000 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic).is_ok() && &magic == b"MZ"
}

/// Delete a corrupted engine file so the caller can download it again.
fn remove_if_invalid(path: &Path) {
    if path.exists() && !valid_windows_exe(path) {
        let _ = fs::remove_file(path);
    }
}

/// True when yt-dlp.exe is present and looks like a real binary.
pub fn ytdlp_ready() -> bool {
    let path = ytdlp_path();
    if valid_windows_exe(&path) {
        return true;
    }
    remove_if_invalid(&path);
    false
}

/// True when ffmpeg.exe is present and looks like a real binary.
pub fn ffmpeg_ready() -> bool {
    let path = ffmpeg_path();
    if valid_windows_exe(&path) {
        return true;
    }
    remove_if_invalid(&path);
    false
}

fn deno_ready() -> bool {
    let path = deno_path();
    if valid_windows_exe(&path) {
        return true;
    }
    remove_if_invalid(&path);
    false
}

/// Make sure the engines needed for a page are present before we probe it.
/// FFmpeg is not fetched here: the download step asks the user first, because
/// the archive is large and most probes do not need it.
pub fn ensure_engines_for(_url: &str) {
    if !ytdlp_ready() {
        let dir = engines_dir();
        let _ = fs::create_dir_all(&dir);
        let _ = download_engine_to(YTDLP_URL, &ytdlp_path());
    }
    if !deno_ready() {
        let deno_exe = deno_path();
        if let Some(parent) = deno_exe.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = download_engine_to(DENO_URL, &deno_exe);
    }
}

/// Is this URL a known video site?
pub fn is_video_site(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("youtube.com")
        || lower.contains("youtu.be")
        || lower.contains("vimeo.com")
        || lower.contains("dailymotion.com")
        || lower.contains("twitch.tv")
        || lower.contains("tiktok.com")
        || lower.contains("instagram.com")
        || lower.contains("twitter.com")
        || lower.contains("x.com")
        || lower.contains("facebook.com")
        || lower.contains("reddit.com")
        || lower.contains("streamable.com")
        || lower.contains("mixcloud.com")
}

/// Engine files use fewer connections than user downloads, so the GitHub CDN
/// does not rate-limit or drop the setup download.
const ENGINE_CHUNKS: usize = 8;
const ENGINE_MAX_RETRIES: u32 = 4;

fn engine_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(crate::downloader::BROWSER_USER_AGENT)
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("engine client: {}", crate::downloader::error_chain(&e)))
}

fn engine_status_error(url: &str, status: reqwest::StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("engine download failed: HTTP {} {reason} from {url}", status.as_u16()),
        None => format!("engine download failed: HTTP {} from {url}", status.as_u16()),
    }
}

/// Download yt-dlp.exe, deno.exe or ffmpeg.zip with 8 parallel range requests
/// and automatic retries. Falls back to one clean stream when the server does
/// not support ranges. Returns the path written, or a clear error.
fn download_engine_to(url: &str, target: &Path) -> Result<PathBuf, String> {
    let client = engine_client()?;
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }

    // Probe with a 1-byte range GET so redirects and CDN quirks are handled
    // the same way as the real transfer.
    let probe = client
        .get(url)
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .map_err(|e| {
            format!(
                "engine download: cannot reach {url}: {}",
                crate::downloader::error_chain(&e)
            )
        })?;
    let status = probe.status();
    if !status.is_success() {
        return Err(engine_status_error(url, status));
    }
    let (size, supports_ranges) = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        (engine_total_from_content_range(probe.headers()), true)
    } else {
        (None, false)
    };
    drop(probe);

    let mut range_error: Option<String> = None;
    let mut ranges_done = false;
    if supports_ranges {
        if let Some(size) = size {
            if size > 0 {
                match download_engine_ranges(&client, url, target, size) {
                    Ok(()) => ranges_done = true,
                    Err(err) => range_error = Some(err),
                }
            } else {
                range_error = Some(format!("the server reported 0 bytes for {url}"));
            }
        }
    }

    if !ranges_done {
        // One whole-file GET, with retries.
        if let Err(single_err) = download_engine_single(&client, url, target) {
            if let Some(range_err) = range_error {
                return Err(format!("{range_err}; single stream failed too: {single_err}"));
            }
            return Err(single_err);
        }
    }

    let len = fs::metadata(target).map(|m| m.len()).unwrap_or(0);
    if len < 1_000_000 {
        let _ = fs::remove_file(target);
        return Err(format!("engine download too small: {len} bytes from {url}"));
    }
    let is_exe = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if is_exe {
        use std::io::Read;
        let mut magic = [0u8; 2];
        let ok = fs::File::open(target)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_ok()
            && &magic == b"MZ";
        if !ok {
            let _ = fs::remove_file(target);
            return Err(format!("engine download is not a valid .exe from {url}"));
        }
    }
    Ok(target.to_path_buf())
}

fn engine_total_from_content_range(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    value.rsplit('/').next()?.trim().parse::<u64>().ok()
}

fn download_engine_ranges(
    client: &reqwest::blocking::Client,
    url: &str,
    target: &Path,
    size: u64,
) -> Result<(), String> {
    let file = fs::File::create(target).map_err(|e| format!("engine write: {e}"))?;
    file.set_len(size).map_err(|e| format!("engine allocate: {e}"))?;
    drop(file);

    let count = (ENGINE_CHUNKS as u64).min(size).max(1);
    let base = size / count;
    let extra = size % count;
    let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(count as usize);
    let mut start = 0u64;
    for i in 0..count {
        let len = base + u64::from(i < extra);
        ranges.push((start, start + len));
        start += len;
    }

    let outcomes: Vec<Result<(), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = ranges
            .iter()
            .map(|&(start, end)| {
                scope.spawn(move || {
                    download_engine_range(client, url, target, start, end)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|_| Err("engine worker stopped".to_string())))
            .collect()
    });

    for outcome in outcomes {
        outcome?;
    }
    Ok(())
}

fn download_engine_range(
    client: &reqwest::blocking::Client,
    url: &str,
    target: &Path,
    start: u64,
    end: u64,
) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut position = start;
    let mut attempt = 0u32;
    let mut last_error = String::new();
    while position < end {
        if attempt > ENGINE_MAX_RETRIES {
            return Err(format!(
                "engine range {start}-{end} failed after {ENGINE_MAX_RETRIES} retries: {last_error}"
            ));
        }
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500 * u64::from(attempt)));
        }
        attempt += 1;

        let response = match client
            .get(url)
            .header(
                reqwest::header::RANGE,
                format!("bytes={position}-{}", end - 1),
            )
            .send()
        {
            Ok(response) => response,
            Err(err) => {
                last_error = format!("cannot reach {url}: {}", crate::downloader::error_chain(&err));
                continue;
            }
        };
        let status = response.status();
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            last_error = engine_status_error(url, status);
            if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(last_error);
            }
            continue;
        }

        let mut file = match fs::OpenOptions::new().write(true).open(target) {
            Ok(file) => file,
            Err(err) => return Err(format!("engine write: {err}")),
        };
        if let Err(err) = file.seek(SeekFrom::Start(position)) {
            return Err(format!("engine write: {err}"));
        }
        let remaining = end - position;
        let mut body = response.take(remaining);
        match std::io::copy(&mut body, &mut file) {
            Ok(0) => {
                last_error = format!("the server closed the connection at byte {position} of {end}");
            }
            Ok(copied) => {
                position += copied;
                attempt = 0;
            }
            Err(err) => {
                last_error = format!("engine body error at byte {position}: {err}");
            }
        }
    }
    Ok(())
}

fn download_engine_single(
    client: &reqwest::blocking::Client,
    url: &str,
    target: &Path,
) -> Result<(), String> {
    let mut attempt = 0u32;
    let mut last_error = String::new();
    while attempt <= ENGINE_MAX_RETRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500 * u64::from(attempt)));
        }
        attempt += 1;
        let mut response = match client.get(url).send() {
            Ok(response) => response,
            Err(err) => {
                last_error = format!("cannot reach {url}: {}", crate::downloader::error_chain(&err));
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            last_error = engine_status_error(url, status);
            if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(last_error);
            }
            continue;
        }
        let mut file = match fs::File::create(target) {
            Ok(file) => file,
            Err(err) => return Err(format!("engine write: {err}")),
        };
        match std::io::copy(&mut response, &mut file) {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_error = format!("engine body error: {err}");
            }
        }
    }
    Err(format!(
        "engine download failed after {ENGINE_MAX_RETRIES} retries: {last_error}"
    ))
}

/// Extract ffmpeg.exe from the downloaded zip into the engines folder.
pub fn extract_ffmpeg(zip_path: &Path) -> Result<PathBuf, String> {
    let zip_file = fs::File::open(zip_path).map_err(|e| format!("open zip: {e}"))?;
    let mut archive = zip::ZipArchive::new(zip_file).map_err(|e| format!("read zip: {e}"))?;
    // The Windows build keeps the tool inside a top-level folder, for example
    // "ffmpeg-7.0.2-full_build/bin/ffmpeg.exe", so find it by suffix.
    let index = (0..archive.len())
        .find(|&i| {
            archive
                .by_index(i)
                .map(|entry| {
                    let name = entry.name().replace('\\', "/").to_ascii_lowercase();
                    name == "ffmpeg.exe" || name.ends_with("/ffmpeg.exe")
                })
                .unwrap_or(false)
        })
        .ok_or_else(|| "find ffmpeg.exe in zip: not found".to_string())?;
    let mut name = archive
        .by_index(index)
        .map_err(|e| format!("find ffmpeg.exe in zip: {e}"))?;
    let mut data = Vec::new();
    use std::io::Read;
    name.read_to_end(&mut data).map_err(|e| format!("read ffmpeg.exe from zip: {e}"))?;
    if data.len() <= 1_000_000 || !data.starts_with(b"MZ") {
        let _ = fs::remove_file(ffmpeg_path());
        return Err(format!("ffmpeg.exe from zip is not a valid executable ({} bytes)", data.len()));
    }
    let target = ffmpeg_path();
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&target, &data).map_err(|e| format!("write ffmpeg.exe: {e}"))?;
    Ok(target)
}

// ---------------------------------------------------------------------------
// Background busy counter (shared with the main loop)
// ---------------------------------------------------------------------------

/// Number of video jobs currently running a process. The app uses this to
/// decide when to repaint the table.
pub static BUSY: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// Probe and download flows
// ---------------------------------------------------------------------------

/// Start a probe job in the background.
pub fn start_probe(job: Arc<VideoJob>) {
    job.set_probe_state(ProbeState::Checking);
    *job.stage.lock().unwrap() = DownloadStage::Resolving;
    job.set_status(Status::Checking);
    let url = job.url.clone();
    let dir = job.dir.clone();
    std::thread::spawn(move || {
        probe_site(job, url, dir);
    });
}

/// Start the real download after the probe finished and a quality was chosen.
pub fn start_download(job: Arc<VideoJob>, quality: Quality, cookie: CookieSource) {
    job.set_quality(quality);
    *job.cookie_source.lock().unwrap() = cookie;
    let url = job.url.clone();
    let dir = job.dir.clone();
    let _fmt = quality.yt_dlp_format();
    std::thread::spawn(move || {
        run_grab(job, url, dir, _fmt);
    });
}

/// Pause a job that is downloading. The running yt-dlp process is stopped
/// within a moment; the next Resume starts it again from the saved part.
pub fn pause(job: &Arc<VideoJob>) {
    job.pause.store(true, Ordering::SeqCst);
    *job.stage.lock().unwrap() = DownloadStage::Downloading;
    job.set_status(Status::Paused);
    job.set_note("Paused. Press Resume to continue.");
}

pub fn resume(job: Arc<VideoJob>) {
    job.pause.store(false, Ordering::SeqCst);
    if job.active.load(Ordering::SeqCst) {
        // The worker is still running and will continue now.
        job.set_status(Status::Downloading);
        job.set_note("Resumed.");
        return;
    }
    *job.stage.lock().unwrap() = DownloadStage::Downloading;
    job.set_status(Status::Downloading);
    job.set_note("Resumed.");
    let quality = job.quality();
    let fmt = quality.yt_dlp_format().to_string();
    let url = job.url.clone();
    let dir = job.dir.clone();
    std::thread::spawn(move || {
        run_grab(job, url, dir, &fmt);
    });
}

/// Try to keep yt-dlp current without blocking startup. Errors are silent.
pub fn spawn_auto_update() {
    std::thread::spawn(|| {
        if let Err(err) = auto_update_ytdlp() {
            let _ = fs::write(
                engines_dir().join("ytdlp_update_error.txt"),
                format!("yt-dlp update check failed: {err}"),
            );
        }
    });
}

fn auto_update_ytdlp() -> Result<(), String> {
    let current = ytdlp_path();
    if !valid_windows_exe(&current) {
        let _ = fs::remove_file(&current);
        return download_engine_to(YTDLP_URL, &current).map(|_| ());
    }
    let threshold = Utc::now() - chrono::Duration::days(30);
    let needs_refresh = fs::metadata(&current)
        .and_then(|m| m.modified().map(|t| DateTime::<Utc>::from(t)))
        .map(|mtime| mtime < threshold)
        .unwrap_or(true);
    if !needs_refresh {
        return Ok(());
    }
    let tmp = current.with_extension("tmp");
    download_engine_to(YTDLP_URL, &tmp)?;
    fs::rename(&tmp, &current).map_err(|e| format!("replace yt-dlp: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Probe logic
// ---------------------------------------------------------------------------

fn probe_site(job: Arc<VideoJob>, url: String, dir: PathBuf) {
    BUSY.fetch_add(1, Ordering::SeqCst);
    defer_busy();
    ensure_engines_for(&url);
    if !ytdlp_ready() {
        job.set_probe_state(ProbeState::Failed);
        job.fail("Video Extractor (yt-dlp.exe) is missing.".to_string());
        return;
    }
    job.set_probe_state(ProbeState::Resolving);
    job.set_note("Probing the page...");
    let probe_args = build_probe_args(&url);
    let output = run_ytdlp(&probe_args, &dir, None, None);
    if !output.status.success() {
        let mut err = last_line(&output.stderr);
        if err.is_empty() {
            err = last_line(&output.stdout);
        }
        if err.is_empty() {
            let code = output
                .status
                .code()
                .map_or_else(|| "unknown".to_string(), |c| c.to_string());
            err = format!(
                "yt-dlp exited with code {code} ({})",
                ytdlp_path().display()
            );
        }
        job.set_probe_state(ProbeState::Failed);
        job.fail(format!("Could not probe the page: {err}"));
        return;
    }
    let title = extract_title(&output.stdout);
    let duration = extract_duration(&output.stdout);
    let heights = extract_heights(&output.stdout);
    let combined = extract_combined(&output.stdout);
    job.probe_title.lock().unwrap().clone_from(&title);
    job.probe_duration.lock().unwrap().clone_from(&duration);
    job.probe_heights.lock().unwrap().clone_from(&heights);
    job.probe_combined.lock().unwrap().clone_from(&combined);
    job.set_probe_state(ProbeState::Ready);
    job.set_note_from_string(format!("Ready: {title}"));
    job.set_status(Status::Checking);
}

fn build_probe_args(url: &str) -> Vec<String> {
    vec![
        "--dump-single-json".into(),
        "--no-warnings".into(),
        "--no-check-certificate".into(),
        url.into(),
    ]
}

/// Hide the console window of any child process on Windows.
fn apply_no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

fn run_ytdlp(
    args: &[String],
    dir: &Path,
    cookie: Option<&CookieSource>,
    stop: Option<&AtomicBool>,
) -> std::process::Output {
    let ytdlp = ytdlp_path();
    let mut command = Command::new(&ytdlp);
    apply_no_window(&mut command);
    command.args(args);
    if let Some(cookie) = cookie {
        match cookie {
            CookieSource::File(path) => {
                command.arg("--cookies").arg(path.to_string_lossy().to_string());
            }
            CookieSource::None => {}
        }
    }
    if deno_ready() {
        let deno_exe = deno_path();
        command.arg("--js-runtimes").arg(format!("deno:{}", deno_exe.display()));
    }
    command.current_dir(dir);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return std::process::Output {
                status: failure_exit_status(),
                stdout: Vec::new(),
                stderr: format!("Failed to run yt-dlp: {e}").into_bytes(),
            };
        }
    };
    // Drain both pipes in threads so a full pipe never blocks yt-dlp.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || read_pipe(stdout_pipe));
    let stderr_thread = std::thread::spawn(move || read_pipe(stderr_pipe));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Some(failure_exit_status());
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break Some(failure_exit_status());
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    std::process::Output {
        status: status.unwrap_or_else(failure_exit_status),
        stdout,
        stderr,
    }
}

fn read_pipe<R: std::io::Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

fn failure_exit_status() -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1)
}

fn last_line(output: &[u8]) -> String {
    String::from_utf8_lossy(output)
        .lines()
        .next_back()
        .map(|l| l.trim().to_string())
        .unwrap_or_else(|| String::from_utf8_lossy(output).trim().to_string())
}

fn parse_probe_json(json: &[u8]) -> Option<serde_json::Value> {
    serde_json::from_slice::<serde_json::Value>(json).ok()
}

fn extract_title(json: &[u8]) -> String {
    if let Some(value) = parse_probe_json(json) {
        if let Some(title) = value.get("title").and_then(|v| v.as_str()) {
            if !title.trim().is_empty() {
                return title.trim().to_string();
            }
        }
    }
    String::from_utf8_lossy(json).trim().chars().take(80).collect()
}

fn extract_duration(json: &[u8]) -> Option<u64> {
    let value = parse_probe_json(json)?;
    let duration = value.get("duration")?;
    duration
        .as_u64()
        .or_else(|| duration.as_f64().map(|v| v.max(0.0) as u64))
}

fn extract_heights(json: &[u8]) -> Vec<u64> {
    let Some(value) = parse_probe_json(json) else {
        return Vec::new();
    };
    let mut heights = Vec::new();
    if let Some(formats) = value.get("formats").and_then(|v| v.as_array()) {
        for format in formats {
            if let Some(height) = format.get("height").and_then(|v| v.as_u64()) {
                if height > 0 && height <= 2160 {
                    heights.push(height);
                }
            }
        }
    }
    heights.sort();
    heights.dedup();
    heights
}

fn extract_combined(json: &[u8]) -> bool {
    let Some(value) = parse_probe_json(json) else {
        return false;
    };
    let formats = match value.get("formats").and_then(|v| v.as_array()) {
        Some(formats) => formats,
        None => return false,
    };
    formats.iter().any(|format| {
        let vcodec = format.get("vcodec").and_then(|v| v.as_str()).unwrap_or("none");
        let acodec = format.get("acodec").and_then(|v| v.as_str()).unwrap_or("none");
        vcodec != "none" && acodec != "none"
    })
}

// ---------------------------------------------------------------------------
// Download logic
// ---------------------------------------------------------------------------

fn run_grab(job: Arc<VideoJob>, _url: String, dir: PathBuf, _fmt: &str) {
    struct ActiveGuard(Arc<VideoJob>);
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.0.active.store(false, Ordering::SeqCst);
        }
    }
    if job.active.swap(true, Ordering::SeqCst) {
        return;
    }
    let _active_guard = ActiveGuard(job.clone());
    BUSY.fetch_add(1, Ordering::SeqCst);
    defer_busy();
    ensure_engines_for(&_url);
    if !ytdlp_ready() {
        job.fail("Video Extractor (yt-dlp.exe) is missing.".to_string());
        return;
    }
    let cookie = job.cookie_source.lock().unwrap().clone();
    *job.stage.lock().unwrap() = DownloadStage::Downloading;
    job.set_status(Status::Downloading);
    job.set_note_string("Downloading video...".to_string());

    let engines_temp = engines_dir().join("temp");

    // With ffmpeg.exe present, yt-dlp merges video and audio into one MP4
    // and removes the two intermediate tracks. When the user skipped
    // FFmpeg, force one pre-merged single-stream MP4 format instead.
    let ffmpeg_ok = ffmpeg_ready() && !job.force_single_mp4.load(Ordering::SeqCst);
    let format_selector = if ffmpeg_ok {
        String::from(_fmt)
    } else {
        String::from("b[ext=mp4]/b")
    };

    let mut args: Vec<String> = vec![
        String::from("-f"),
        format_selector,
        String::from("--no-playlist"),
        String::from("--no-check-certificate"),
        String::from("--no-warnings"),
        String::from("--console-title"),
        String::from("-o"),
        String::from("[%(title)s]/%(title)s.%(ext)s"),
        String::from("--paths"),
        format!("temp:{}", engines_temp.display()),
        String::from("--paths"),
        format!("home:{}", dir.display()),
        _url,
    ];
    if ffmpeg_ok {
        args.push(String::from("--ffmpeg-location"));
        args.push(ffmpeg_path().to_string_lossy().to_string());
        args.push(String::from("--merge-output-format"));
        args.push(String::from("mp4"));
    }
    if let CookieSource::File(path) = &cookie {
        args.push(String::from("--cookies"));
        args.push(path.to_string_lossy().to_string());
    }
    if deno_ready() {
        let deno_exe = deno_path();
        args.push(String::from("--js-runtimes"));
        args.push(format!("deno:{}", deno_exe.display()));
    }

    let started = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        if job.pause.load(Ordering::SeqCst) {
            *job.stage.lock().unwrap() = DownloadStage::Downloading;
            job.set_status(Status::Paused);
            job.set_note("Paused. Press Resume to continue.");
            return;
        }
        attempt += 1;
        *job.attempt.lock().unwrap() = attempt;
        let output = run_ytdlp(&args, &dir, Some(&cookie), Some(&job.pause));
        if job.pause.load(Ordering::SeqCst) && !output.status.success() {
            *job.stage.lock().unwrap() = DownloadStage::Downloading;
            job.set_status(Status::Paused);
            job.set_note("Paused. Press Resume to continue.");
            return;
        }
        if output.status.success() {
            let out = String::from_utf8_lossy(&output.stdout);
            let path = find_output_path(&out, &dir, started)
                .or_else(|| scan_new_media(&dir, started));
            if let Some(p) = path {
                job.finish(p);
                return;
            }
            job.fail("yt-dlp finished but no video file was found.".to_string());
            return;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = extract_error(&stderr);
        // Retry a few times on known ffmpeg / format errors with a simpler
        // format selector.
        if attempt < 4 && !job.fallback_format.load(Ordering::Relaxed) {
            let low = reason.to_ascii_lowercase();
            if low.contains("ffmpeg") || low.contains("no video formats") {
                job.fallback_format.store(true, Ordering::Relaxed);
                args[1] = String::from("b[ext=mp4]/b");
                job.set_note_string("Retrying with a simpler format...".to_string());
                continue;
            }
        }
        if output.status.code() == Some(0) {
            job.fail("yt-dlp finished but no video file was found.".to_string());
        } else {
            job.fail(reason);
        }
        cleanup_job_temp_files(&job.dir);
        return;
    }
}

fn extract_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().rev().take(6).collect();
    lines
        .iter()
        .rev()
        .find_map(|l| {
            let trimmed = l.trim();
            if trimmed.starts_with('[') && trimmed.contains(']') {
                None
            } else if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .unwrap_or_else(|| "yt-dlp stopped with an unknown error.".to_string())
}

fn is_media_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4a" | "mp3" | "opus" | "flv" | "ts"
            )
        })
        .unwrap_or(false)
}

fn find_output_path(stdout: &str, dir: &Path, started: std::time::Instant) -> Option<PathBuf> {
    let mut best: Option<PathBuf> = None;
    let mut best_len = 0u64;
    for line in stdout.lines() {
        if let Some(path) = parse_downloaded_path(line, dir) {
            if is_media_file(&path) && media_is_new(&path, started) {
                if let Ok(meta) = fs::metadata(&path) {
                    if meta.len() >= best_len {
                        best_len = meta.len();
                        best = Some(path);
                    }
                }
            }
        }
    }
    best
}

fn media_is_new(path: &Path, started: std::time::Instant) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|m| m.modified()) else {
        return true;
    };
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(since_epoch) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(since_epoch);
            let age = now.saturating_sub(since_epoch);
            age <= started.elapsed() + Duration::from_secs(30)
        }
        Err(_) => true,
    }
}

fn scan_new_media(dir: &Path, started: std::time::Instant) -> Option<PathBuf> {
    let mut best: Option<PathBuf> = None;
    let mut best_len = 0u64;
    fn walk(dir: &Path, depth: usize, started: std::time::Instant, best: &mut Option<PathBuf>, best_len: &mut u64) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < 2 {
                    walk(&path, depth + 1, started, best, best_len);
                }
                continue;
            }
            if !is_media_file(&path) || !media_is_new(&path, started) {
                continue;
            }
            if let Ok(meta) = fs::metadata(&path) {
                if meta.len() >= *best_len {
                    *best_len = meta.len();
                    *best = Some(path);
                }
            }
        }
    }
    walk(dir, 0, started, &mut best, &mut best_len);
    best
}

fn candidate_from_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let trimmed = trimmed
        .strip_prefix("[download]")
        .or_else(|| trimmed.strip_prefix("[Merger]"))
        .or_else(|| trimmed.strip_prefix("[ExtractAudio]"))
        .unwrap_or(trimmed)
        .trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("Destination:") {
        rest.trim()
    } else if let Some(pos) = trimmed.find("Merging formats into ") {
        trimmed[pos + "Merging formats into ".len()..].trim()
    } else if let Some(rest) = trimmed.strip_prefix("Extracting audio to ") {
        rest.trim()
    } else if let Some(pos) = trimmed.find(" has already been downloaded") {
        trimmed[..pos].trim()
    } else if trimmed.starts_with('[') {
        let end = trimmed.find(']')?;
        trimmed[end + 1..].trim()
    } else {
        trimmed
    };
    let candidate = candidate.trim_matches(|c| c == '"' || c == '\'').trim();
    if candidate.is_empty() || !candidate.contains('.') {
        return None;
    }
    Some(candidate.to_string())
}

fn parse_downloaded_path(line: &str, dir: &Path) -> Option<PathBuf> {
    let candidate = candidate_from_line(line)?;
    let raw = PathBuf::from(&candidate);
    let path = if raw.is_absolute() {
        raw
    } else {
        dir.join(raw)
    };
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

impl VideoJob {
    fn finish(&self, path: PathBuf) {
        let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        self.total.store(size, Ordering::Relaxed);
        self.downloaded.store(size, Ordering::Relaxed);
        self.speed.store(0, Ordering::Relaxed);
        *self.output.lock().unwrap() = Some(path.clone());
        self.update_ranges_and_offsets(&path);
        cleanup_job_temp_files(&self.dir);
        cleanup_job_temp_files(&engines_dir().join("temp"));
        *self.stage.lock().unwrap() = DownloadStage::Completed;
        self.set_note("Completed");
        self.set_status(Status::Completed);
        self.update_eta();
    }
}

// ---------------------------------------------------------------------------
// Cleanup of leftover temp fragments from the engines.
// ---------------------------------------------------------------------------

/// Remove files that yt-dlp or FFmpeg may leave behind when a job ends
/// early. The real output is already saved; this is a safety net.
pub fn cleanup_job_temp_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".part")
                || lower.ends_with(".ytdl")
                || lower.ends_with(".tmp")
                || lower.ends_with(".ff-work")
                || lower.ends_with(".ffmpeg-work")
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn defer_busy() {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            BUSY.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _guard = Guard;
}
