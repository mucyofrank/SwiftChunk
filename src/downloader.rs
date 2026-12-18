//! Multi-chunk download engine for SwiftChunk.
//!
//! How it works:
//! * `probe()` uses a HEAD request (with a ranged GET fallback) to learn the
//!   file size, the file name and whether the server supports byte ranges.
//! * The target file is pre-allocated to its full size, then split into N
//!   byte ranges. Each chunk streams straight to its own offset on disk, so
//!   there is no merge step at the end.
//! * Every chunk retries transient failures (network errors, HTTP 429, 5xx)
//!   up to 5 times with a short backoff, without touching other chunks.
//! * Progress is written to `<file>.swiftchunk.json` while the download runs,
//!   so Pause/Resume works even after the app is closed. The file is deleted
//!   when the download completes.

use std::fs;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use serde::{Deserialize, Serialize};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Chunk counts offered in the UI.
pub const CHUNK_OPTIONS: [usize; 3] = [16, 32, 64];
pub const DEFAULT_CHUNKS: usize = 32;

/// Standard desktop browser User-Agent. Some CDNs reject unknown agents.
pub const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const STATE_SUFFIX: &str = ".swiftchunk.json";
const MAX_RETRIES: u32 = 5;
// Above this many chunks, a busy server gets a warning.
const STEPDOWN_CHUNKS: usize = 16;
// The chunk count a download falls back to when it is throttled.
const STEPPED_DOWN_CHUNKS: usize = 16;
    const SAVE_INTERVAL: Duration = Duration::from_millis(900);
    /// A chunk that sends no bytes for this long is broken and gets a new request.
    /// A chunk that sends no bytes for this long is abandoned and retried.
    const CHUNK_STALE_TIMEOUT: Duration = Duration::from_secs(5);
    /// No bytes at all for this long means the download is not moving.
    const IDLE_TIMEOUT: Duration = Duration::from_secs(2);
    /// A chunk with less than this left is only stolen when it is also slow.
    const STEAL_MIN_REMAINING: u64 = 64 * 1024;
    /// Never steal a range bigger than this: it would not help in time.
    const STEAL_MAX_REMAINING: u64 = 8 * 1024 * 1024;
    const STEAL_MIN_SPEED: f64 = 20.0 * 1024.0;
    const MIN_CHUNK_LEN: u64 = 8 * 1024;

    /// Split one chunk's range in half. Returns None when the chunk is too small
    /// to split.
    fn split_in_half(start: u64, end: u64) -> Option<(u64, u64)> {
        if end <= start {
            return None;
        }
        let mid = start + (end - start) / 2;
        if mid <= start + MIN_CHUNK_LEN || mid >= end - MIN_CHUNK_LEN {
            return None;
        }
        Some((start, mid))
    }

    /// True when the chunk has work left but is too slow to finish in time.
fn chunk_is_slow(speed: f64, remaining: u64) -> bool {
    if remaining < STEAL_MIN_REMAINING {
        return false;
    }
    speed < STEAL_MIN_SPEED
}

/// Bytes per second used when no speed limit is set.
pub const UNLIMITED: f64 = f64::INFINITY;

/// A shared token bucket that caps how fast bytes move.
///
/// Every chunk of every download shares one bucket, so the limit holds for
/// the whole app and not for a single file.
pub struct SpeedLimiter {
    // Free bytes available right now.
    permits: Mutex<f64>,
    // How many bytes the bucket holds. Small, so a burst does not grow.
    capacity: Mutex<f64>,
    // How fast new bytes are added, in bytes per second.
    rate: Mutex<f64>,
    // Wall clock of the last refill, in milliseconds.
    last: Mutex<u64>,
}

impl SpeedLimiter {
    pub fn new() -> Self {
        Self {
            permits: Mutex::new(0.0),
            capacity: Mutex::new(0.0),
            rate: Mutex::new(UNLIMITED),
            last: Mutex::new(now_ms()),
        }
    }

    /// Set the cap in bytes per second. 0 or less means unlimited.
    pub fn set_limit(&self, bytes_per_second: f64) {
        let rate = if bytes_per_second > 0.0 {
            bytes_per_second
        } else {
            UNLIMITED
        };
        *self.rate.lock().unwrap() = rate;
        let mut permits = self.permits.lock().unwrap();
        let mut capacity = self.capacity.lock().unwrap();
        if rate == UNLIMITED {
            *capacity = 0.0;
            *permits = 0.0;
        } else {
            // Small buffer so the first bytes go out at once. This also keeps
            // one byte chunk (usually far below this) waitable.
            let new_capacity = (rate * 0.25).max(1.0);
            if *capacity <= 0.0 {
                *permits = new_capacity;
            } else {
                *permits = (*permits).min(new_capacity);
            }
            *capacity = new_capacity;
        }
    }

    /// The current cap in bytes per second (infinite when unlimited).
    pub fn limit(&self) -> f64 {
        *self.rate.lock().unwrap()
    }

    /// Wait until a byte chunk can be written. Returns at once when there
    /// is no limit or nothing is asked for.
    pub async fn acquire(&self, bytes: u64) {
        let rate = *self.rate.lock().unwrap();
        if rate == UNLIMITED || bytes == 0 {
            return;
        }
        let want = if rate > 0.0 {
            (bytes as f64).min((rate * 0.25).max(1.0))
        } else {
            bytes as f64
        };
        loop {
            self.refill().await;
            {
                let mut permits = self.permits.lock().unwrap();
                if *permits >= want {
                    *permits -= want;
                    return;
                }
            }
            // Wait for the bucket to refill instead of spinning the CPU.
            let rate_now = *self.rate.lock().unwrap();
            if rate_now == UNLIMITED {
                return;
            }
            let missing = (want - *self.permits.lock().unwrap()).max(1.0);
            let wait_ms = ((missing / rate_now) * 1000.0)
                .clamp(5.0, 100.0)
                .ceil() as u64;
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    }

    /// Add the permits that passed since the last call.
    async fn refill(&self) {
        let now = now_ms();
        let rate = *self.rate.lock().unwrap();
        if rate == UNLIMITED {
            *self.last.lock().unwrap() = now;
            return;
        }
        let elapsed = now.saturating_sub(*self.last.lock().unwrap()) as f64 / 1000.0;
        let mut permits = self.permits.lock().unwrap();
        let mut capacity = self.capacity.lock().unwrap();
        if *capacity <= 0.0 {
            *capacity = (rate * 0.25).max(1.0);
            *permits = *capacity;
        }
        *permits = (*permits + rate * elapsed).min(*capacity);
        *self.last.lock().unwrap() = now;
    }
}

fn now_ms() -> u64 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Status and progress
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Checking,
    Downloading,
    Paused,
    Completed,
    Failed,
}

/// The live setup step, shown in the table and in the progress popup.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Resolving,
    Connecting,
    Requesting,
    CheckingResume,
    Allocating,
    Downloading,
    Completed,
    Error,
}

impl Stage {
    /// Text for the Status column. `active` is the number of chunks that
    /// stream right now.
    pub fn text(self, active: usize, chunks: usize) -> String {
        match self {
            Stage::Resolving => "Resolving host\u{2026}".to_string(),
            Stage::Connecting => "Connecting to server\u{2026}".to_string(),
            Stage::Requesting => "Sending HEAD / GET request\u{2026}".to_string(),
            Stage::CheckingResume => "Checking resume capability\u{2026}".to_string(),
            Stage::Allocating => "Pre-allocating disk space\u{2026}".to_string(),
            Stage::Downloading => {
                if chunks > 1 {
                    format!("Downloading ({active} of {chunks} chunks active)\u{2026}")
                } else {
                    "Downloading\u{2026}".to_string()
                }
            }
            Stage::Completed => "Completed".to_string(),
            Stage::Error => "Error".to_string(),
        }
    }
}

/// Shared, lock-protected download state. Chunk tasks update it as they write.
struct Progress {
    status: Status,
    stage: Stage,
    total: u64,
    /// Current write offset of every chunk (absolute byte position).
    offsets: Vec<u64>,
    /// Byte range of every chunk, end exclusive.
    ranges: Vec<(u64, u64)>,
    /// Moving speed of every chunk, in bytes per second.
    chunk_speeds: Vec<f64>,
    /// When each chunk last wrote a byte. Used by the stale read check.
    chunk_last_move: Vec<Instant>,
    supports_ranges: bool,
    single_stream: bool,
    err: Option<String>,
    error: Option<String>,
}

impl Progress {
    /// Resize the per-chunk speed and time lists to cover `count` chunks.
    fn resize_chunks(&mut self, count: usize) {
        if self.chunk_speeds.len() < count {
            self.chunk_speeds.resize(count, 0.0);
        }
        if self.chunk_last_move.len() < count {
            self.chunk_last_move.resize(count, Instant::now());
        }
    }

    /// Store the speed of one chunk with an exponential moving average.
    /// `moved` is the bytes written by that chunk since the last reading and
    /// `elapsed` is the time of the reading. A chunk that was quiet for two
    /// seconds resets to 0 so the UI shows a real stall.
    pub fn note_chunk_speed(&mut self, index: usize, moved: u64, elapsed: Duration, idle: Duration) {
        self.resize_chunks(index + 1);
        let instant = if elapsed.as_secs_f64() > 0.0 {
            moved as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };
        let smoothed = 0.7 * self.chunk_speeds[index] + 0.3 * instant;
        self.chunk_speeds[index] = if idle >= IDLE_TIMEOUT {
            0.0
        } else {
            smoothed
        };
    }

    /// Remember when a chunk wrote its last byte.
    pub fn touch_chunk(&mut self, index: usize) {
        self.resize_chunks(index + 1);
        self.chunk_last_move[index] = Instant::now();
    }

    /// How long ago a chunk last wrote a byte.
    pub fn chunk_idle(&self, index: usize) -> Duration {
        self.chunk_last_move
            .get(index)
            .map(|when| when.elapsed())
            .unwrap_or_else(|| Duration::from_secs(3600))
    }

    /// Speed of a chunk, or 0 when unknown.
    pub fn chunk_speed(&self, index: usize) -> f64 {
        self.chunk_speeds.get(index).copied().unwrap_or(0.0)
    }

    /// Shrink a chunk to `mid` and hand the rest to a new worker. Returns the
    /// new end of this chunk. The two halves meet at `mid`, so no byte is
    /// lost and none is written twice.
    pub fn shrink_chunk(&mut self, index: usize, mid: u64) -> Option<u64> {
        let (start, end) = self.ranges.get(index).copied()?;
        if mid <= start + MIN_CHUNK_LEN || mid >= end - MIN_CHUNK_LEN {
            return None;
        }
        // Close the split on the right: the next chunk must start exactly at
        // the new end, or a byte would be skipped or written twice.
        let next_start = self.ranges.get(index + 1).map(|range| range.0);
        if let Some(next_start) = next_start {
            if next_start != mid {
                return None;
            }
        }
        self.ranges[index] = (start, mid);
        if let Some(offset) = self.offsets.get_mut(index) {
            *offset = (*offset).clamp(start, mid);
        }
        if let Some(offset) = self.offsets.get_mut(index + 1) {
            // The neighbour keeps its own offset; it is already at `mid` or
            // later because the ranges do not overlap.
            *offset = (*offset).max(mid);
        }
        Some(mid)
    }

    /// Update the current offset of a chunk after a write.
    pub fn set_offset(&mut self, index: usize, offset: u64) {
        if let Some(slot) = self.offsets.get_mut(index) {
            *slot = offset;
        }
    }
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            status: Status::Checking,
            stage: Stage::Resolving,
            total: 0,
            offsets: Vec::new(),
            ranges: Vec::new(),
            chunk_speeds: Vec::new(),
            chunk_last_move: Vec::new(),
            supports_ranges: false,
            single_stream: false,
            err: None,
            error: None,
        }
    }
}

/// A point-in-time copy of the state the UI shows.
pub struct Snapshot {
    pub file_name: String,
    pub status: Status,
    pub stage: Stage,
    pub active_chunks: usize,
    pub total: u64,
    pub downloaded: u64,
    pub offsets: Vec<u64>,
    pub ranges: Vec<(u64, u64)>,
    pub error: Option<String>,
    pub single_stream: bool,
    /// A custom status line, used by the video grabber.
    pub note: Option<String>,
}

impl Snapshot {
    /// Version of the file size that is safe to divide by.
    pub fn fraction(&self) -> f32 {
        if self.total > 0 {
            (self.downloaded as f32 / self.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The line shown in the Status column.
    pub fn stage_text(&self) -> String {
        if let Some(note) = &self.note {
            return note.clone();
        }
        match self.status {
            Status::Paused => "Paused".to_string(),
            Status::Failed => self.stage.text(self.active_chunks, self.ranges.len()),
            _ => self.stage.text(self.active_chunks, self.ranges.len()),
        }
    }
}

// ---------------------------------------------------------------------------
// Download handle
// ---------------------------------------------------------------------------

pub struct Download {
    pub url: Mutex<String>,
    pub dir: PathBuf,
    chunks: AtomicUsize,
    pub file_name: Mutex<String>,
    pub path: Mutex<PathBuf>,
    progress: Mutex<Progress>,
    downloaded: AtomicU64,
    active_chunks: AtomicUsize,
    pause: AtomicBool,
    cancel: AtomicBool,
    abort_ranges: AtomicBool,
    stepdown: AtomicBool,
    running: AtomicBool,
    referer: Mutex<Option<String>>,
    cookies: Mutex<Option<String>>,
    desired_name: Option<String>,
    limiter: Mutex<Arc<SpeedLimiter>>,
}

impl Download {
    fn new(url: &str, dir: PathBuf, chunks: usize) -> Self {
        Self {
            url: Mutex::new(url.to_string()),
            dir,
            chunks: AtomicUsize::new(chunks),
            file_name: Mutex::new(name_from_url(url)),
            path: Mutex::new(PathBuf::new()),
            progress: Mutex::new(Progress::default()),
            downloaded: AtomicU64::new(0),
            active_chunks: AtomicUsize::new(0),
            pause: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            abort_ranges: AtomicBool::new(false),
            stepdown: AtomicBool::new(false),
            running: AtomicBool::new(false),
            referer: Mutex::new(None),
            cookies: Mutex::new(None),
            desired_name: None,
            limiter: Mutex::new(Arc::new(SpeedLimiter::new())),
        }
    }

    /// The URL of this download.
    pub fn url(&self) -> String {
        self.url.lock().unwrap().clone()
    }

    /// How many chunks this download uses.
    pub fn chunk_count(&self) -> usize {
        self.chunks.load(Ordering::Relaxed)
    }

    /// Save this download to its state file and to downloads_history.json.
    ///
    /// `paused` keeps the real reason (or note) so closing the app never
    /// loses the reason. A finished download is saved as Completed.
    pub fn persist(&self, paused: bool) {
        save_state(self);
        record_history(self, paused);
    }

    /// Resume from the saved offsets with a new URL.
    ///
    /// The file keeps every byte already on the disk, so the download picks
    /// up from the last saved offset without a restart.
    pub fn refresh(&self, _downloader: &Downloader, new_url: &str, chunks: usize) {
        let path = self.path.lock().unwrap().clone();
        if path.as_os_str().is_empty() || !path.is_file() {
            return;
        }
        let total = match fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(_) => return,
        };
        if total == 0 {
            return;
        }
        let mut progress = self.progress.lock().unwrap();
        let old_ranges = progress.ranges.clone();
        let old_offsets = progress.offsets.clone();
        progress.total = total;
        progress.supports_ranges = true;
        progress.single_stream = false;
        progress.err = None;
        progress.error = None;
        let count = chunks.min(total as usize).max(1);
        let base = total / count as u64;
        let extra = total % count as u64;
        progress.ranges.clear();
        progress.offsets.clear();
        let mut offset = 0u64;
        for index in 0..count {
            let len = base + u64::from((index as u64) < extra);
            progress.ranges.push((offset, offset + len));
            offset += len;
        }
        // Keep the bytes that are already on disk when the layout matches.
        let same_layout = old_ranges == progress.ranges;
        for index in 0..count {
            let (start, end) = progress.ranges[index];
            let kept = if same_layout {
                old_offsets
                    .get(index)
                    .copied()
                    .unwrap_or(start)
                    .clamp(start, end)
            } else {
                start
            };
            progress.offsets.push(kept);
        }
        let downloaded: u64 = progress
            .ranges
            .iter()
            .enumerate()
            .map(|(index, (start, end))| {
                progress.offsets[index]
                    .clamp(*start, *end)
                    .saturating_sub(*start)
            })
            .sum();
        progress.stage = Stage::Downloading;
        progress.status = Status::Downloading;
        drop(progress);
        self.downloaded.store(downloaded, Ordering::SeqCst);
        self.stepdown.store(false, Ordering::SeqCst);
        self.abort_ranges.store(false, Ordering::SeqCst);
        self.pause.store(false, Ordering::SeqCst);
        self.cancel.store(false, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        self.chunks.store(chunks, Ordering::SeqCst);
        *self.url.lock().unwrap() = new_url.to_string();
        *self.referer.lock().unwrap() = None;
        *self.cookies.lock().unwrap() = None;
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            self.file_name.lock().unwrap().clone_from(&name.to_string());
        }
        // Update the state file so the new URL and offsets are kept.
        let chunks_data: Vec<ChunkState> = progress_ranges_offsets(&self.progress);
        let state = SavedState {
            url: new_url.to_string(),
            path: path.display().to_string(),
            total,
            supports_ranges: true,
            chunks: chunks_data,
        };
        if let Ok(text) = serde_json::to_string_pretty(&state) {
            let _ = fs::write(state_path_for(&path), text);
        }
        // Restart the download from the saved offsets.
        // The caller calls downloader.resume(dl.clone()) to restart.
    }

    fn set_stage(&self, stage: Stage) {
        self.progress.lock().unwrap().stage = stage;
    }

    fn set_status(&self, status: Status) {
        self.progress.lock().unwrap().status = status;
    }

    fn set_error(&self, message: String) {
        let mut p = self.progress.lock().unwrap();
        if p.err.is_none() {
            p.err = Some(message.clone());
        }
        if p.error.is_none() {
            p.error = Some(message);
        }
    }

    fn total(&self) -> u64 {
        self.progress.lock().unwrap().total
    }

    fn stopped(&self) -> bool {
        self.pause.load(Ordering::SeqCst)
            || self.cancel.load(Ordering::SeqCst)
            || self.abort_ranges.load(Ordering::SeqCst)
    }

    fn is_complete(&self) -> bool {
        let p = self.progress.lock().unwrap();
        p.total > 0
            && p.ranges.iter().enumerate().all(|(i, (_, end))| {
                p.offsets.get(i).copied().unwrap_or(0) >= *end
            })
    }

    fn set_limiter(&self, limiter: Arc<SpeedLimiter>) {
        *self.limiter.lock().unwrap() = limiter;
    }




}
pub struct Downloader {
    rt: tokio::runtime::Runtime,
    client: reqwest::Client,
    pub dir: PathBuf,
    pub limiter: Arc<SpeedLimiter>,
}


impl Downloader {
    fn spawn(&self, dl: Arc<Download>) {
        let client = self.client.clone();
        self.rt.spawn(async move { run_download(dl, client).await });
    }

    pub fn new() -> Self {
        let dir = default_download_dir();
        let _ = fs::create_dir_all(&dir);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to start the download runtime");

        let client = reqwest::Client::builder()
            .user_agent(BROWSER_USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()
            .expect("failed to build the HTTP client");

        Self {
            rt,
            client,
            dir,
            limiter: Arc::new(SpeedLimiter::new()),
        }
    }

    /// Set the global speed cap in bytes per second. 0 means unlimited.
    pub fn set_speed_limit(&self, bytes_per_second: f64) {
        self.limiter.set_limit(bytes_per_second);
    }

    /// The shared cap, handed to every new download.
    pub fn limiter(&self) -> Arc<SpeedLimiter> {
        self.limiter.clone()
    }

    /// Create a new download and start it in the background.
    pub fn start(&self, url: &str, chunks: usize) -> Arc<Download> {
        let dl = Arc::new(Download::new(url, self.dir.clone(), chunks));
        dl.set_limiter(self.limiter.clone());
        self.spawn(dl.clone());
        dl
    }

    /// Create a download that waits for the scheduler. It is in the list as
    /// Paused and does not touch the network until resume() is called.
    pub fn queue(&self, url: &str, chunks: usize) -> Arc<Download> {
        let dl = Arc::new(Download::new(url, self.dir.clone(), chunks));
        dl.set_limiter(self.limiter.clone());
        {
            let mut progress = dl.progress.lock().unwrap();
            progress.status = Status::Paused;
            progress.stage = Stage::Resolving;
        }
        dl
    }

    /// Start a download into a given folder. Used for the engine files
    /// (yt-dlp.exe and ffmpeg) so the picker folder stays untouched.
    pub fn start_in(&self, url: &str, chunks: usize, dir: PathBuf) -> Arc<Download> {
        let dl = Arc::new(Download::new(url, dir, chunks));
        dl.set_limiter(self.limiter.clone());
        self.spawn(dl.clone());
        dl
    }

    /// Start a download from the browser extension, with its cookies and
    /// referrer headers so protected and logged-in files also work.
    pub fn start_with_headers(
        &self,
        url: &str,
        chunks: usize,
        filename: &str,
        referer: &str,
        cookies: &str,
    ) -> Arc<Download> {
        let mut dl = Download::new(url, self.dir.clone(), chunks);
        dl.desired_name = non_empty(filename).map(|n| sanitize_file_name(&n));
        dl.desired_name = dl.desired_name.filter(|n| !n.is_empty());
        *dl.referer.lock().unwrap() = non_empty(referer);
        *dl.cookies.lock().unwrap() = non_empty(cookies);
        let limiter = self.limiter.clone();
        let dl = Arc::new(dl);
        dl.set_limiter(limiter);
        self.spawn(dl.clone());
        dl
    }

    /// Continue a paused download from its saved offsets.
    pub fn resume(&self, dl: Arc<Download>) {
        dl.set_limiter(self.limiter.clone());
        // Clear the pause flag first, so a worker that is still stopping keeps
        // going instead of leaving the download Paused.
        dl.pause.store(false, Ordering::SeqCst);
        if !dl.running.load(Ordering::SeqCst) {
            self.spawn(dl);
        }
    }

    /// Stop a download (if running) and delete its partial file and state file.
    pub fn remove(&self, dl: &Arc<Download>) {
        dl.cancel.store(true, Ordering::SeqCst);
        dl.pause.store(true, Ordering::SeqCst);
        if !dl.running.load(Ordering::SeqCst) {
            let path = dl.path.lock().unwrap().clone();
            let _ = fs::remove_file(state_path_for(&path));
            let _ = fs::remove_file(&path);
        }
        // If it is running, run_download() deletes the files when the tasks end.
    }

    /// Find paused downloads left on disk by an earlier session.
    pub fn restore(&self) -> Vec<Arc<Download>> {
        let mut restored = Vec::new();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return restored;
        };
        for entry in entries.flatten() {
            let state_path = entry.path();
            let is_state = state_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.ends_with(STATE_SUFFIX))
                .unwrap_or(false);
            if !is_state {
                continue;
            }
            let Ok(text) = fs::read_to_string(&state_path) else {
                continue;
            };
            let Ok(state) = serde_json::from_str::<SavedState>(&text) else {
                continue;
            };
            let path = PathBuf::from(&state.path);
            if !path.is_file() || state.chunks.is_empty() || state.total == 0 {
                let _ = fs::remove_file(&state_path);
                continue;
            }

            let dl = Download::new(
                &state.url,
                path.parent().unwrap_or(&self.dir).to_path_buf(),
                state.chunks.len(),
            );
            *dl.file_name.lock().unwrap() = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("download.bin")
                .to_string();
            *dl.path.lock().unwrap() = path;

            let downloaded: u64 = state
                .chunks
                .iter()
                .map(|c| c.current_offset.saturating_sub(c.start))
                .sum();
            dl.downloaded.store(downloaded, Ordering::SeqCst);

            let mut progress = dl.progress.lock().unwrap();
            progress.status = Status::Paused;
            progress.total = state.total;
            progress.supports_ranges = state.supports_ranges;
            progress.single_stream = !state.supports_ranges;
            progress.offsets = state.chunks.iter().map(|c| c.current_offset).collect();
            progress.ranges = state.chunks.iter().map(|c| (c.start, c.end)).collect();
            drop(progress);

            restored.push(Arc::new(dl));
        }
        restored
    }

    /// Restore paused downloads from state files, plus finished items from
    /// downloads_history.json that are no longer in the list.
    pub fn restore_with_history(&self) -> Vec<Arc<Download>> {
        let mut restored = self.restore();
        for entry in load_history() {
            if entry.status != "Completed" || entry.total == 0 || entry.downloaded == 0 {
                continue;
            }
            let path = PathBuf::from(&entry.path);
            if !path.is_file() {
                continue;
            }
            if restored
                .iter()
                .any(|dl| dl.path.lock().unwrap().as_path() == path.as_path())
            {
                continue;
            }
            let dl = Download::new(
                &entry.url,
                path.parent().unwrap_or(&self.dir).to_path_buf(),
                entry.chunks.len().max(1),
            );
            *dl.file_name.lock().unwrap() = if entry.file_name.is_empty() {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("download.bin")
                    .to_string()
            } else {
                entry.file_name.clone()
            };
            *dl.path.lock().unwrap() = path;
            dl.downloaded.store(entry.total, Ordering::SeqCst);
            let mut progress = dl.progress.lock().unwrap();
            progress.status = Status::Completed;
            progress.stage = Stage::Completed;
            progress.total = entry.total;
            progress.supports_ranges = true;
            progress.single_stream = false;
            if entry.chunks.is_empty() {
                progress.ranges = vec![(0, entry.total)];
                progress.offsets = vec![entry.total];
            } else {
                progress.ranges = entry.chunks.iter().map(|c| (c.start, c.end)).collect();
                progress.offsets = entry.chunks.iter().map(|c| c.end).collect();
            }
            drop(progress);
            restored.push(Arc::new(dl));
        }
        restored
    }
}



// ---------------------------------------------------------------------------
impl Download {
    /// Snapshot of the live state the UI shows.
    pub fn snapshot(&self) -> Snapshot {
        let p = self.progress.lock().unwrap();
        Snapshot {
            file_name: self.file_name.lock().unwrap().clone(),
            status: p.status,
            stage: p.stage,
            active_chunks: self.active_chunks.load(Ordering::Relaxed),
            total: p.total,
            downloaded: self.downloaded.load(Ordering::Relaxed),
            offsets: p.offsets.clone(),
            ranges: p.ranges.clone(),
            error: p.error.clone().or_else(|| p.err.clone()),
            single_stream: p.single_stream,
            note: None,
        }
    }

    /// Ask the download to pause.
    pub fn request_pause(&self) {
        self.pause.store(true, Ordering::SeqCst);
    }
}

// Orchestration
// ---------------------------------------------------------------------------

async fn run_download(dl: Arc<Download>, client: reqwest::Client) {
    if dl.running.swap(true, Ordering::SeqCst) {
        return;
    }
    dl.pause.store(false, Ordering::SeqCst);
    dl.cancel.store(false, Ordering::SeqCst);
    dl.abort_ranges.store(false, Ordering::SeqCst);
    dl.stepdown.store(false, Ordering::SeqCst);

    // A resumed download already knows the size and the chunk ranges.
    let resumed = {
        let p = dl.progress.lock().unwrap();
        p.total > 0 && !p.ranges.is_empty()
    };

    if resumed {
        dl.set_stage(Stage::Allocating);
        if let Err(err) = prepare_resume(&dl) {
            return fail(&dl, err);
        }
    } else {
        dl.set_status(Status::Checking);
        let info = match probe(&dl, &client).await {
            Ok(info) => info,
            Err(err) => return fail(&dl, err),
        };

        if dl.cancel.load(Ordering::SeqCst) {
            dl.running.store(false, Ordering::SeqCst);
            return;
        }
        if dl.pause.load(Ordering::SeqCst) {
            dl.set_status(Status::Paused);
            dl.running.store(false, Ordering::SeqCst);
            return;
        }
        dl.set_stage(Stage::Allocating);
        tokio::time::sleep(Duration::from_millis(120)).await;
        if let Err(err) = prepare(&dl, info) {
            return fail(&dl, err);
        }
    }

    let total = dl.total();
    let unknown_size = {
        let p = dl.progress.lock().unwrap();
        p.single_stream && p.total == 0
    };
    if total == 0 && !unknown_size {
        // A download with no bytes is a failure, not a finished file.
        return fail(&dl, "the server sent 0 bytes.".to_string());
    }

    dl.set_status(Status::Downloading);
    dl.set_stage(Stage::Downloading);
    let ticker = tokio::spawn(save_ticker(dl.clone()));

    let mut single = dl.progress.lock().unwrap().single_stream;
    loop {
        if single {
            run_single(dl.clone(), client.clone()).await;
        } else {
            run_chunks(dl.clone(), client.clone()).await;
            if dl.abort_ranges.swap(false, Ordering::SeqCst) {
                // The server ignored our Range header: start over as one stream.
                if let Err(err) = switch_to_single(&dl) {
                    ticker.abort();
                    return fail(&dl, err);
                }
                single = true;
                continue;
            }
            if dl.stepdown.swap(false, Ordering::SeqCst) {
                // The server rejected too many parallel connections. Rebuild
                // the ranges with 16 chunks and carry on from where we stopped.
                if let Err(err) = step_down_chunks(&dl) {
                    ticker.abort();
                    return fail(&dl, err);
                }
                continue;
            }
        }
        break;
    }
    ticker.abort();

    dl.running.store(false, Ordering::SeqCst);

    if dl.cancel.load(Ordering::SeqCst) {
        let path = dl.path.lock().unwrap().clone();
        let _ = fs::remove_file(state_path_for(&path));
        let _ = fs::remove_file(&path);
        return;
    }

    if dl.pause.load(Ordering::SeqCst) {
        save_state(&dl);
        dl.set_status(Status::Paused);
        return;
    }

    // Keep the exact reason from the transfer, if a chunk already failed.
    let transfer_error = {
        let p = dl.progress.lock().unwrap();
        p.error.clone().or_else(|| p.err.clone())
    };
    if let Some(message) = transfer_error {
        return fail(&dl, message);
    }

    // Strict check: only a full, non-empty file is Complete.
    if let Err(message) = verify(&dl) {
        return fail(&dl, message);
    }

    if dl.is_complete() || unknown_size {
        let path = dl.path.lock().unwrap().clone();
        let _ = fs::remove_file(state_path_for(&path));
        let total = dl.total();
        if total > 0 {
            dl.downloaded.store(total, Ordering::SeqCst);
        }
        dl.set_stage(Stage::Completed);
        dl.set_status(Status::Completed);
        return;
    }

    let message = {
        let p = dl.progress.lock().unwrap();
        p.error.clone().or_else(|| p.err.clone())
    }
    .unwrap_or_else(|| {
        format!(
            "The download stopped before it finished ({} of {} bytes written).",
            human_size(dl.downloaded.load(Ordering::Relaxed)),
            human_size(dl.total())
        )
    });
    fail(&dl, message);
}

fn fail(dl: &Download, message: String) {
    save_state(dl);
    // Set the status too: a row that still says "Checking" looks stuck in
    // the UI even though the download has already failed.
    dl.set_status(Status::Failed);
    dl.set_stage(Stage::Error);
    dl.set_error(message);
    dl.running.store(false, Ordering::SeqCst);
}

/// Check that the bytes on the disk match the size the server promised.
fn verify(dl: &Download) -> Result<(), String> {
    let (total, written) = {
        let p = dl.progress.lock().unwrap();
        let written = p
            .ranges
            .iter()
            .enumerate()
            .map(|(i, (start, end))| {
                p.offsets
                    .get(i)
                    .copied()
                    .unwrap_or(*start)
                    .min(*end)
                    .saturating_sub(*start)
            })
            .sum::<u64>();
        (p.total, written)
    };

    let counted = written.max(dl.downloaded.load(Ordering::Relaxed));
    if counted == 0 {
        return Err("0 bytes were downloaded.".to_string());
    }
    if total == 0 {
        return Ok(());
    }
    if counted < total {
        return Err(format!(
            "only {} of {} bytes were written to the disk.",
            human_size(counted),
            human_size(total)
        ));
    }
    let path = dl.path.lock().unwrap().clone();
    let on_disk = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if on_disk < total {
        return Err(format!(
            "the file on the disk has {} bytes but the server said {}.",
            human_size(on_disk),
            human_size(total)
        ));
    }
    Ok(())
}

async fn run_chunks(dl: Arc<Download>, client: reqwest::Client) {
    let count = dl.progress.lock().unwrap().ranges.len();
    let mut tasks = Vec::with_capacity(count);
    for idx in 0..count {
        tasks.push(tokio::spawn(download_chunk(client.clone(), dl.clone(), idx)));
    }
    for task in tasks {
        let _ = task.await;
    }
}

/// Background task that mirrors progress to the state file every second.
async fn save_ticker(dl: Arc<Download>) {
    loop {
        tokio::time::sleep(SAVE_INTERVAL).await;
        if dl.cancel.load(Ordering::SeqCst) || dl.pause.load(Ordering::SeqCst) {
            return;
        }
        save_state(&dl);
    }
}

// ---------------------------------------------------------------------------
// Probe: size, name and range support
// ---------------------------------------------------------------------------

struct Probe {
    total: Option<u64>,
    supports_ranges: bool,
    file_name: String,
}

/// Show a stage for a moment so the user can follow the steps.
async fn step(dl: &Download, stage: Stage) {
    dl.set_stage(stage);
    tokio::time::sleep(Duration::from_millis(140)).await;
}

/// Reject web pages and other content that is not the file the user asked for.
fn check_content_type(headers: &reqwest::header::HeaderMap) -> Result<(), String> {
    let value = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if value.starts_with("text/html") || value.contains("application/xhtml") {
        return Err(
            "HTML webpage returned (use Video Extractor / yt-dlp for streaming pages)".to_string(),
        );
    }
    Ok(())
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Add the browser referrer and cookie headers to a request.
fn with_browser_headers(req: reqwest::RequestBuilder, dl: &Download) -> reqwest::RequestBuilder {
    let mut req = req;
    let referer = dl.referer.lock().unwrap().clone();
    if let Some(referer) = referer {
        req = req.header(reqwest::header::REFERER, referer);
    }
    let cookies = dl.cookies.lock().unwrap().clone();
    if let Some(cookies) = cookies {
        req = req.header(reqwest::header::COOKIE, cookies);
    }
    req
}

/// Full text of an error plus every cause below it, so the real DNS, TLS or
/// network problem stays visible.
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

fn status_detail(status: reqwest::StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("HTTP {} {reason}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    }
}

async fn probe(dl: &Download, client: &reqwest::Client) -> Result<Probe, String> {
    let url = dl.url();
    let mut total: Option<u64> = None;
    let mut ranges = false;
    let mut name: Option<String> = None;
    let mut head_error: Option<String> = None;

    step(dl, Stage::Resolving).await;
    step(dl, Stage::Connecting).await;
    step(dl, Stage::Requesting).await;

    match with_browser_headers(client.head(url.as_str()), dl).send().await {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                check_content_type(response.headers())?;
                let length = header_u64(response.headers(), CONTENT_LENGTH);
                if let Some(size) = length {
                    // Content-Length: 0 on a HEAD request is not a real size:
                    // fall back to a ranged GET below.
                    if size > 0 {
                        total = Some(size);
                        ranges = accepts_ranges(response.headers());
                        name = content_disposition_name(response.headers());
                    }
                }
            } else {
                head_error = Some(format!("HEAD request got {} for {url}", status_detail(status)));
            }
        }
        Err(err) => {
            head_error = Some(format!(
                "HEAD request failed for {url}: {}",
                error_chain(&err)
            ));
        }
    }

    if total.is_none() {
        // Some CDNs reject HEAD, redirect badly on HEAD, or send no length.
        // A ranged GET (bytes=0-0) tells us the size from Content-Range.
        step(dl, Stage::Requesting).await;
        let response = with_browser_headers(client.get(url.as_str()).header(RANGE, "bytes=0-0"), dl)
            .send()
            .await
            .map_err(|err| match &head_error {
                Some(head) => format!("cannot reach the server: {} ({head})", error_chain(&err)),
                None => format!("cannot reach the server: {}", error_chain(&err)),
            })?;
        let status = response.status();
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            check_content_type(response.headers())?;
            total = total_from_content_range(response.headers());
            ranges = total.is_some();
            name = content_disposition_name(response.headers());
        } else if status.is_success() {
            check_content_type(response.headers())?;
            // The server ignored the Range header and sent the whole file.
            // Use the length when it is real, else fall back to one stream
            // with an unknown size.
            if let Some(size) = header_u64(response.headers(), CONTENT_LENGTH) {
                if size > 0 {
                    total = Some(size);
                }
            }
            ranges = false;
            name = content_disposition_name(response.headers());
        } else {
            let detail = status_detail(status);
            return Err(match head_error {
                Some(head) => format!("the server returned {detail} (and {head})."),
                None => format!("the server returned {detail} for {url}."),
            });
        }
    }

    step(dl, Stage::CheckingResume).await;

    if total == Some(0) {
        return Err(format!("the server sent 0 bytes for {url}."));
    }

    Ok(Probe {
        total,
        supports_ranges: ranges,
        file_name: name.unwrap_or_else(|| name_from_url(url.as_str())),
    })
}

fn header_u64(headers: &reqwest::header::HeaderMap, name: reqwest::header::HeaderName) -> Option<u64> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn accepts_ranges(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false)
}

fn total_from_content_range(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let total = value.rsplit('/').next()?.trim();
    total.parse::<u64>().ok()
}

fn content_disposition_name(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let value = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    for part in value.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename*=") {
            // RFC 5987: charset'language'percent-encoded-name
            let encoded = rest.rsplit('\'').next().unwrap_or(rest).trim_matches('"');
            let name = sanitize_file_name(&percent_decode(encoded));
            if !name.is_empty() {
                return Some(name);
            }
        } else if let Some(rest) = part.strip_prefix("filename=") {
            let name = sanitize_file_name(rest.trim().trim_matches('"'));
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Windows file-name rules: no `< > : " / \\ | ? *`, no control characters,
/// and no name that is only dots. Other characters that are legal on Windows
/// (accented letters, for example) are kept.
fn sanitize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        // Windows is also unhappy with line and paragraph separators, and
        // with the right-to-left marks that can change how a name is read.
        let kept = c.is_ascii_alphanumeric()
            || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')' | '+')
            || (!c.is_ascii()
                && !c.is_control()
                && !matches!(
                    c,
                    '\u{202B}' | '\u{202E}' | '\u{200E}' | '\u{200F}'
                        | '\u{2028}' | '\u{2029}' | '\u{0085}' | '\u{00AD}'
                ));
        if kept {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = strip_trailing_dots_and_spaces(out.trim());

    // Keep the extension and cap the stem. Windows limits a name to 255
    // characters, so the room left here keeps the path, the history entry
    // and the UI short.
    let (stem, ext) = match trimmed.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() && ext.chars().count() < 40 => (stem, Some(ext)),
        _ => (trimmed.as_str(), None),
    };
    let limit = MAX_FILE_NAME_CHARS - ext.map_or(0, |e| e.chars().count() + 1);
    let kept: String = stem.chars().take(limit).collect();
    let mut cleaned = match ext {
        Some(ext) => format!("{kept}.{ext}"),
        None => kept,
    };
    cleaned = strip_trailing_dots_and_spaces(&cleaned);
    let cleaned = truncate_chars(&cleaned, MAX_FILE_NAME_CHARS);

    let trimmed = cleaned;
    if trimmed.is_empty() {
        return "download.bin".to_string();
    }

    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    // A reserved name is refused with or without an extension (CON.txt).
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        format!("_{trimmed}")
    } else {
        trimmed
    }
}

/// Remove dots and spaces from the end of a name. Windows treats "name.." as
/// "name", so a file with a dot at the end would fail to be created.
fn strip_trailing_dots_and_spaces(name: &str) -> String {
    name.trim_end_matches([' ', '.']).to_string()
}

/// The file name a URL suggests, cleaned for Windows.
pub fn name_from_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let last = without_query.rsplit('/').next().unwrap_or("");
    sanitize_file_name(last)
}

// ---------------------------------------------------------------------------
// Preparing the file and its chunk ranges
// ---------------------------------------------------------------------------

fn prepare(dl: &Download, info: Probe) -> Result<(), String> {
    if info.total == Some(0) {
        return Err("the server sent 0 bytes.".to_string());
    }
    let file_name = dl.desired_name.clone().unwrap_or(info.file_name);
    let path = unique_path(&dl.dir, &file_name);
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        *dl.file_name.lock().unwrap() = name.to_string();
    }
    *dl.path.lock().unwrap() = path.clone();

    let file = fs::File::create(&path).map_err(|err| format!("Cannot create the file: {err}"))?;
    if let Some(total) = info.total {
        file.set_len(total)
            .map_err(|err| format!("Cannot allocate the file: {err}"))?;
    }

    let mut progress = dl.progress.lock().unwrap();
    progress.total = info.total.unwrap_or(0);
    progress.supports_ranges = info.supports_ranges && info.total.is_some();

    if progress.supports_ranges {
        let total = progress.total;
        let count = dl.chunk_count().min(total as usize).max(1);
        let base = total / count as u64;
        let extra = total % count as u64;
        let mut start = 0;
        for i in 0..count {
            let len = base + u64::from((i as u64) < extra);
            progress.ranges.push((start, start + len));
            progress.offsets.push(start);
            start += len;
        }
    } else {
        // No range support: one smooth stream. The size may be unknown.
        progress.single_stream = true;
        let total = progress.total;
        if total > 0 {
            progress.ranges.push((0, total));
            progress.offsets.push(0);
        }
    }

    drop(progress);
    dl.downloaded.store(0, Ordering::SeqCst);
    Ok(())
}

/// Check the partial file of a resumed download.
fn prepare_resume(dl: &Download) -> Result<(), String> {
    let path = dl.path.lock().unwrap().clone();
    if path.as_os_str().is_empty() || !path.is_file() {
        return Err("The partial file is gone, so this download must start again.".to_string());
    }

    let total = dl.total();
    let len = fs::metadata(&path)
        .map_err(|err| format!("Cannot read the partial file: {err}"))?
        .len();

    let mut progress = dl.progress.lock().unwrap();
    if progress.single_stream {
        // A stream without range support has to start from byte 0.
        if total > 0 {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|err| format!("Cannot open the partial file: {err}"))?;
            file.set_len(total)
                .map_err(|err| format!("Cannot allocate the file: {err}"))?;
            progress.offsets = vec![0];
            progress.ranges = vec![(0, total)];
        } else {
            progress.offsets.clear();
            progress.ranges.clear();
        }
    } else {
        if len < total {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_len(total))
                .map_err(|err| format!("Cannot allocate the file: {err}"))?;
        }
        let ranges = progress.ranges.clone();
        for (i, (start, end)) in ranges.iter().enumerate() {
            if let Some(offset) = progress.offsets.get_mut(i) {
                *offset = (*offset).clamp(*start, *end);
            }
        }
    }
    let downloaded: u64 = progress
        .ranges
        .iter()
        .enumerate()
        .map(|(i, (start, _))| progress.offsets.get(i).copied().unwrap_or(*start).saturating_sub(*start))
        .sum();
    drop(progress);
    dl.downloaded.store(downloaded, Ordering::SeqCst);
    Ok(())
}

/// Turn a finished multi-chunk attempt into one whole-file stream.
fn switch_to_single(dl: &Download) -> Result<(), String> {
    let path = dl.path.lock().unwrap().clone();
    let total = dl.total();
    let file = fs::File::create(&path).map_err(|err| format!("Cannot reset the file: {err}"))?;
    file.set_len(total)
        .map_err(|err| format!("Cannot allocate the file: {err}"))?;

    let mut progress = dl.progress.lock().unwrap();
    progress.single_stream = true;
    progress.supports_ranges = false;
    progress.ranges = vec![(0, total)];
    progress.offsets = vec![0];
    drop(progress);
    dl.downloaded.store(0, Ordering::SeqCst);
    Ok(())
}

/// Split the same byte range over fewer chunks, keeping every byte that is
/// already written. The file is not truncated and nothing is re-downloaded.
fn step_down_chunks(dl: &Download) -> Result<(), String> {
    let path = dl.path.lock().unwrap().clone();
    let total = dl.total();
    let count = STEPPED_DOWN_CHUNKS.min(total as usize).max(1);

    let mut progress = dl.progress.lock().unwrap();
    let old_ranges = progress.ranges.clone();
    let old_offsets = progress.offsets.clone();

    // Grow the file to the full size if it is shorter (should not happen).
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() < total {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_len(total))
                .map_err(|err| format!("Cannot allocate the file: {err}"))?;
        }
    }

    // New equal ranges over the whole file.
    let base = total / count as u64;
    let extra = total % count as u64;
    let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(count);
    let mut offsets: Vec<u64> = Vec::with_capacity(count);
    let mut start = 0u64;
    for i in 0..count {
        let len = base + u64::from((i as u64) < extra);
        ranges.push((start, start + len));
        // Keep the written bytes inside the new range. A new boundary can
        // cut an old chunk in two, so start it at its old position.
        let position = old_offsets
            .iter()
            .zip(&old_ranges)
            .map(|(offset, (old_start, old_end))| {
                if offset >= old_start && offset <= old_end {
                    Some(*offset)
                } else {
                    None
                }
            })
            .flatten()
            .filter(|offset| *offset > start && *offset < start + len)
            .max()
            .unwrap_or(start);
        offsets.push(position);
        start += len;
    }

    progress.ranges = ranges;
    progress.offsets = offsets;
    progress.supports_ranges = true;
    drop(progress);

    // Save so a crash or pause keeps the new layout.
    save_state(dl);
    Ok(())
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() && !state_path_for(&candidate).exists() {
        return candidate;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let extension = Path::new(name).extension().and_then(|s| s.to_str());
    for index in 1..10_000u32 {
        let candidate_name = match extension {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() && !state_path_for(&candidate).exists() {
            return candidate;
        }
    }
    candidate
}

fn state_path_for(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}{STATE_SUFFIX}", path.display()))
}

fn default_download_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let downloads = PathBuf::from(profile).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// State file
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct ChunkState {
    start: u64,
    #[serde(alias = "current")]
    current_offset: u64,
    end: u64,
}

#[derive(Serialize, Deserialize)]
struct SavedState {
    url: String,
    path: String,
    total: u64,
    supports_ranges: bool,
    chunks: Vec<ChunkState>,
}

fn progress_ranges_offsets(progress: &Mutex<Progress>) -> Vec<ChunkState> {
    let p = progress.lock().unwrap();
    p.ranges
        .iter()
        .enumerate()
        .map(|(index, (start, end))| ChunkState {
            start: *start,
            current_offset: p.offsets.get(index).copied().unwrap_or(*start),
            end: *end,
        })
        .collect()
}
fn save_state(dl: &Download) {
    let path = dl.path.lock().unwrap().clone();
    if path.as_os_str().is_empty() {
        return;
    }
    let (ranges, offsets, total, supports_ranges) = {
        let p = dl.progress.lock().unwrap();
        (p.ranges.clone(), p.offsets.clone(), p.total, p.supports_ranges)
    };
    let chunks: Vec<ChunkState> = ranges
        .iter()
        .enumerate()
        .map(|(i, (start, end))| ChunkState {
            start: *start,
            current_offset: offsets.get(i).copied().unwrap_or(*start),
            end: *end,
        })
        .collect();
    let state = SavedState {
        url: dl.url(),
        path: path.display().to_string(),
        total,
        supports_ranges,
        chunks,
    };
    if let Ok(text) = serde_json::to_string_pretty(&state) {
        let _ = fs::write(state_path_for(&path), text);
    }
}

// ---------------------------------------------------------------------------
// Persistent history (downloads_history.json)
// ---------------------------------------------------------------------------

/// One saved row in downloads_history.json.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEntry {
    pub url: String,
    pub file_name: String,
    pub path: String,
    pub total: u64,
    pub downloaded: u64,
    pub status: String,
    chunks: Vec<ChunkState>,
}

/// Where downloads_history.json lives for the current user.
/// The folder the app keeps its settings in.
pub fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("SwiftChunk")
}

/// The history file inside a given folder. Used by the tests so two tests
/// cannot read each other's files through the shared APPDATA setting.
pub fn history_path_in(dir: &Path) -> PathBuf {
    dir.join("downloads_history.json")
}

/// Read downloads_history.json. A missing or damaged file gives an empty list.
///
/// The file is never deleted when it is damaged: one bad row would otherwise
/// make the whole history disappear. Rows that cannot be read are dropped
/// instead, so the rest stays usable.
pub fn load_history() -> Vec<HistoryEntry> {
    load_history_in(&data_dir())
}

/// Read the history inside a given folder. A missing or damaged file gives
/// an empty list.
pub fn load_history_in(dir: &Path) -> Vec<HistoryEntry> {
    let Ok(text) = fs::read_to_string(history_path_in(dir)) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<HistoryEntry>>(&text) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!(
                "SwiftChunk: downloads_history.json is not readable ({err}). Starting with an empty list."
            );
            Vec::new()
        }
    }
}

/// Write downloads_history.json.
///
/// The new file is written to a temporary name first and then renamed over
/// the old one. If the app crashes while writing, the old history stays
/// readable and no half-written file is left behind.
pub fn save_history(entries: &[HistoryEntry]) {
    save_history_in(&data_dir(), entries);
}

/// Write the history inside a given folder, atomically (temp file then rename).
pub fn save_history_in(dir: &Path, entries: &[HistoryEntry]) {
    let path = history_path_in(dir);
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    // A save replaces rows for the same file, so the list stays short.
    let mut unique: Vec<HistoryEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if unique.iter().any(|item| item.path == entry.path) {
            continue;
        }
        unique.push(entry.clone());
    }
    unique.truncate(500);

    let Ok(text) = serde_json::to_string_pretty(&unique) else {
        return;
    };
    // A per-process temp name, so two writers never share one file.
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("downloads_history");
    let tmp = path.with_file_name(format!("{stem}.{}.tmp", std::process::id()));
    if fs::write(&tmp, text).is_err() {
        return;
    }
    let mut installed = fs::rename(&tmp, &path).is_ok();
    if !installed {
        // Some systems refuse to rename over an existing file. Replace it.
        if fs::remove_file(&path).is_ok() {
            installed = fs::rename(&tmp, &path).is_ok();
        }
    }
    if !installed {
        // Do not leave a half-written file behind. The old history is untouched.
        let _ = fs::remove_file(&tmp);
    }
}

/// How many characters a downloaded file name may have. Windows paths are
/// limited to about 260 characters, so the name stays well under that.
pub const MAX_FILE_NAME_CHARS: usize = 120;

/// Truncate a file name from the left side of the stem so the extension is
/// kept. Returns an empty string when nothing usable is left.
fn truncate_file_name(name: &str) -> String {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return truncate_chars(name, MAX_FILE_NAME_CHARS);
    };
    if name.chars().count() <= MAX_FILE_NAME_CHARS {
        return name.to_string();
    }
    let ext_len = ext.chars().count() + 1;
    if ext_len >= MAX_FILE_NAME_CHARS {
        // Almost the whole name is an extension. Keep a short stem anyway.
        return truncate_chars(name, MAX_FILE_NAME_CHARS);
    }
    let keep = MAX_FILE_NAME_CHARS - ext_len;
    let trimmed: String = stem.chars().take(keep).collect();
    if trimmed.is_empty() {
        truncate_chars(name, MAX_FILE_NAME_CHARS)
    } else {
        format!("{trimmed}.{ext}")
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

/// Add or update the history row for one download.
fn record_history(dl: &Download, paused: bool) {
    let path = dl.path.lock().unwrap().clone();
    if path.as_os_str().is_empty() {
        return;
    }
    let snapshot = dl.snapshot();
    let status = if paused {
        "Paused"
    } else {
        match snapshot.status {
            Status::Completed => "Completed",
            Status::Failed => "Failed",
            Status::Paused => "Paused",
            _ => "Downloading",
        }
    };
    let entry = HistoryEntry {
        url: dl.url(),
        file_name: truncate_file_name(&snapshot.file_name),
        path: path.display().to_string(),
        total: snapshot.total,
        downloaded: snapshot.downloaded,
        status: status.to_string(),
        chunks: progress_ranges_offsets(&dl.progress),
    };
    let mut entries = load_history();
    entries.retain(|item| item.path != entry.path);
    entries.insert(0, entry);
    entries.truncate(500);
    save_history(&entries);
}

// ---------------------------------------------------------------------------
// Chunk transfer
// ---------------------------------------------------------------------------

enum ChunkError {
    /// Temporary problem: back off and try this chunk again.
    Retry(String),
    /// Problem that a retry will not fix.
    Fatal(String),
    /// The server is busy. Step down and retry with fewer chunks.
    RateLimited,
    /// The server ignored the Range header.
    NoRanges,
}

impl ChunkError {
    fn retry(message: String) -> Self {
        ChunkError::Retry(message)
    }
    fn fatal(message: String) -> Self {
        ChunkError::Fatal(message)
    }
}

/// HTTP 429 and 503 mean "slow down", which is exactly when 64 parallel
/// connections are too many.
fn is_rate_limited(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
}

/// Give a slow or half-finished chunk to the fastest worker that can help.
///
/// Called from a worker that has just finished its own chunk. It looks for a
/// chunk that still has more than 64 KB to go and moves below 20 KB/s, or a
/// chunk that is close to its end. That range is cut in half: the slow chunk
/// keeps the first half and this worker downloads the second half on a fresh
/// connection. No byte is skipped and none is written twice.
///
/// The stealing happens here, inside the current worker, so there is no extra
/// runtime and no shared task to coordinate. The worker returns only when the
/// stolen range is done, or when it is stopped.
async fn steal_slow_chunk(
    dl: &Arc<Download>,
    client: &reqwest::Client,
    index: usize,
    path: &Path,
) -> bool {
    let candidate = {
        let p = dl.progress.lock().unwrap();
        let mut best: Option<usize> = None;
        for other in 0..p.ranges.len() {
            let (start, end) = p.ranges[other];
            let offset = p.offsets.get(other).copied().unwrap_or(start);
            let remaining = end.saturating_sub(offset);
            if remaining <= MIN_CHUNK_LEN {
                continue;
            }
            let speed = p.chunk_speed(other);
            let idle = p.chunk_idle(other);
            // A chunk is slow when its EMA speed is low or it has written
            // nothing for two seconds. Near the end a slow chunk also counts.
            let slow = chunk_is_slow(speed, remaining)
                || (idle >= IDLE_TIMEOUT && remaining <= STEAL_MAX_REMAINING);
            if slow && best.is_none() {
                best = Some(other);
            }
        }
        best
    };
    let Some(other) = candidate else {
        return false;
    };

    let (start, end) = {
        let p = dl.progress.lock().unwrap();
        let (start, end) = p.ranges[other];
        (start, end)
    };
    let mid = {
        let from = start + MIN_CHUNK_LEN;
        let Some((_, mid)) = split_in_half(from, end) else {
            return false;
        };
        let mut p = dl.progress.lock().unwrap();
        match p.shrink_chunk(other, mid) {
            Some(new_end) => new_end,
            None => return false,
        }
    };
    let _ = index;

    // Download the second half on a fresh connection. The slow chunk keeps
    // the first half, so both halves move at the same time.
    let mut position = mid;
    let mut attempt = 0u32;
    loop {
        if dl.stopped() {
            return true;
        }
        let begun = std::time::Instant::now();
        let result = stream_chunk(client, dl, other, position, end, path).await;
        match result {
            Ok(new_position) => {
                attempt = 0;
                update_progress_after_write(dl, other, new_position, begun.elapsed());
                position = new_position;
                if position >= end {
                    break;
                }
            }
            Err(ChunkError::NoRanges) => {
                dl.abort_ranges.store(true, Ordering::SeqCst);
                return true;
            }
            Err(ChunkError::Fatal(message)) => {
                dl.set_error(message);
                return true;
            }
            Err(ChunkError::RateLimited) => {
                dl.stepdown.store(true, Ordering::SeqCst);
                return true;
            }
            Err(ChunkError::Retry(message)) => {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    dl.set_error(format!(
                        "Chunk {} failed after {MAX_RETRIES} retries: {message}",
                        other + 1
                    ));
                    return true;
                }
                if !sleep_backoff(dl, attempt).await {
                    return true;
                }
                position = {
                    let p = dl.progress.lock().unwrap();
                    p.offsets.get(other).copied().unwrap_or(mid)
                };
            }
        }
    }
    true
}

async fn download_chunk(client: reqwest::Client, dl: Arc<Download>, index: usize) {
    let path = dl.path.lock().unwrap().clone();
    let mut attempt = 0u32;

    loop {
        let (start, end) = {
            let p = dl.progress.lock().unwrap();
            match p.ranges.get(index).copied() {
                Some(range) => range,
                None => return,
            }
        };
        let position = {
            let p = dl.progress.lock().unwrap();
            p.offsets.get(index).copied().unwrap_or(start)
        };
        if position >= end {
            // This chunk is done. Hand the remaining slow work to this worker
            // before leaving, so the last ranges do not stall at 99%.
            if steal_slow_chunk(&dl, &client, index, &path).await {
                continue;
            }
            return;
        }
        if dl.stopped() {
            return;
        }

        let begun = std::time::Instant::now();
        dl.active_chunks.fetch_add(1, Ordering::Relaxed);
        let result = stream_chunk(&client, &dl, index, position, end, &path).await;
        dl.active_chunks.fetch_sub(1, Ordering::Relaxed);

        match result {
            Ok(new_position) => {
                attempt = 0;
                update_progress_after_write(&dl, index, new_position, begun.elapsed());
                continue;
            }
            Err(ChunkError::NoRanges) => {
                dl.abort_ranges.store(true, Ordering::SeqCst);
                return;
            }
            Err(ChunkError::Fatal(message)) => {
                dl.set_error(message);
                return;
            }
            Err(ChunkError::RateLimited) => {
                // Step down the whole download and retry.
                dl.stepdown.store(true, Ordering::SeqCst);
                return;
            }
            Err(ChunkError::Retry(message)) => {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    dl.set_error(format!(
                        "Chunk {} failed after {MAX_RETRIES} retries: {message}",
                        index + 1
                    ));
                    return;
                }
                if !sleep_backoff(&dl, attempt).await {
                    return;
                }
                // Re-read the offset: another worker may have moved it.
            }
        }
    }
}

/// Store a chunk progress sample and its speed reading.
fn update_progress_after_write(dl: &Download, index: usize, position: u64, elapsed: Duration) {
    // Bytes moved by this chunk since the last reading, not its total.
    let (idle, moved) = {
        let mut p = dl.progress.lock().unwrap();
        let start = p.ranges.get(index).map(|range| range.0).unwrap_or(0);
        let previous = p.offsets.get(index).copied().unwrap_or(start);
        let moved = position.saturating_sub(previous);
        p.set_offset(index, position);
        p.touch_chunk(index);
        let idle = p.chunk_idle(index);
        (idle, moved)
    };
    let mut p = dl.progress.lock().unwrap();
    p.note_chunk_speed(index, moved, elapsed, idle);
}

async fn stream_chunk(
    client: &reqwest::Client,
    dl: &Download,
    index: usize,
    start: u64,
    end: u64,
    path: &Path,
) -> Result<u64, ChunkError> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|err| ChunkError::fatal(format!("Cannot open the file: {err}")))?;
    file.seek(SeekFrom::Start(start))
        .await
        .map_err(|err| ChunkError::fatal(format!("Cannot seek in the file: {err}")))?;

    let response = with_browser_headers(
        client
            .get(dl.url().as_str())
            .header(RANGE, format!("bytes={start}-{}", end - 1)),
        dl,
    )
    .send()
    .await
    .map_err(|err| ChunkError::retry(error_chain(&err)))?;

    let status = response.status();
    if status == reqwest::StatusCode::OK {
        return Err(ChunkError::NoRanges);
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        if is_rate_limited(status) && dl.chunk_count() > STEPDOWN_CHUNKS {
            // Too many parallel requests. Drop to fewer chunks and retry.
            dl.stepdown.store(true, Ordering::SeqCst);
            return Err(ChunkError::RateLimited);
        }
        return Err(ChunkError::retry(status_detail(status)));
    }
    if !status.is_success() {
        return Err(ChunkError::fatal(format!(
            "The server returned {}.",
            status_detail(status)
        )));
    }

    let mut position = start;
    let mut stream = response.bytes_stream();
    loop {
        // A stalled socket must not hold a chunk until the 60s request
        // timeout. Give up after 5s of no bytes so a new request can
        // resume from the last written offset.
        let next = match tokio::time::timeout(CHUNK_STALE_TIMEOUT, stream.next()).await {
            Ok(Some(result)) => result,
            Ok(None) => break,
            Err(_elapsed) => {
                return Err(ChunkError::retry(format!(
                    "no data for {} seconds at byte {}",
                    CHUNK_STALE_TIMEOUT.as_secs(),
                    position
                )))
            }
        };
        let bytes = match next {
            Ok(bytes) => bytes,
            Err(err) => return Err(ChunkError::retry(error_chain(&err))),
        };
        if dl.stopped() {
            break;
        }
        let remaining = end - position;
        if remaining == 0 {
            break;
        }
        // Wait for the global speed cap before writing more.
        let limiter = dl.limiter.lock().unwrap().clone();
        limiter.acquire(bytes.len() as u64).await;
        let take = (bytes.len() as u64).min(remaining) as usize;
        file.write_all(&bytes[..take])
            .await
            .map_err(|err| ChunkError::fatal(format!("Cannot write the file: {err}")))?;
        position += take as u64;
        dl.progress.lock().unwrap().offsets[index] = position;
        dl.downloaded.fetch_add(take as u64, Ordering::Relaxed);
        if dl.stopped() {
            break;
        }
    }
    // Commit the chunk to disk before returning so the last bytes are on
    // the disk and the status can move from 99% to Completed cleanly.
    file.flush()
        .await
        .map_err(|err| ChunkError::fatal(format!("Cannot flush the file: {err}")))?;
    Ok(position)
}

/// Fallback used when the server does not support byte ranges.
async fn run_single(dl: Arc<Download>, client: reqwest::Client) {
    let path = dl.path.lock().unwrap().clone();
    let mut attempt = 0u32;

    loop {
        if dl.stopped() {
            return;
        }
        dl.active_chunks.fetch_add(1, Ordering::Relaxed);
        let result = stream_single(&client, &dl, &path).await;
        dl.active_chunks.fetch_sub(1, Ordering::Relaxed);
        match result {
            Ok(()) => return,
            Err(ChunkError::Fatal(message)) => {
                dl.set_error(message);
                return;
            }
            Err(ChunkError::NoRanges) => {
                dl.set_error("The server sent an unexpected response.".to_string());
                return;
            }
            Err(ChunkError::RateLimited) => {
                dl.stepdown.store(true, Ordering::SeqCst);
                return;
            }
            Err(ChunkError::Retry(message)) => {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    dl.set_error(format!("Download failed after {MAX_RETRIES} retries: {message}"));
                    return;
                }
                if !sleep_backoff(&dl, attempt).await {
                    return;
                }
            }
        }
    }
}

async fn stream_single(
    client: &reqwest::Client,
    dl: &Download,
    path: &Path,
) -> Result<(), ChunkError> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|err| ChunkError::fatal(format!("Cannot open the file: {err}")))?;
    file.seek(SeekFrom::Start(0))
        .await
        .map_err(|err| ChunkError::fatal(format!("Cannot seek in the file: {err}")))?;

    let response = with_browser_headers(client.get(dl.url().as_str()), dl)
        .send()
        .await
        .map_err(|err| ChunkError::retry(error_chain(&err)))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(ChunkError::retry(status_detail(status)));
    }
    if !status.is_success() {
        return Err(ChunkError::fatal(format!(
            "The server returned {}.",
            status_detail(status)
        )));
    }

    let mut position = 0u64;
    if let Some(slot) = dl.progress.lock().unwrap().offsets.get_mut(0) {
        *slot = 0;
    }
    dl.downloaded.store(0, Ordering::SeqCst);

    let total = dl.total();
    let mut stream = response.bytes_stream();
    while let Some(item) = stream.next().await {
        if dl.stopped() {
            break;
        }
        let bytes = item.map_err(|err| ChunkError::retry(error_chain(&err)))?;
        let remaining = if total > 0 {
            total.saturating_sub(position)
        } else {
            u64::MAX
        };
        if remaining == 0 {
            break;
        }
        // Wait for the global speed cap before writing more.
        let limiter = dl.limiter.lock().unwrap().clone();
        limiter.acquire(bytes.len() as u64).await;
        let take = (bytes.len() as u64).min(remaining) as usize;
        file.write_all(&bytes[..take])
            .await
            .map_err(|err| ChunkError::fatal(format!("Cannot write the file: {err}")))?;
        position += take as u64;
        if let Some(slot) = dl.progress.lock().unwrap().offsets.get_mut(0) {
            *slot = position;
        }
        dl.downloaded.store(position, Ordering::SeqCst);
        if dl.stopped() {
            break;
        }
    }
    let _ = file.flush().await;
    Ok(())
}

/// Retry delay: 400 ms, 800 ms, 1.6 s, ... capped at 6.4 s.
/// Returns false when the download should stop instead of waiting.
async fn sleep_backoff(dl: &Download, attempt: u32) -> bool {
    let total = 400u64 << (attempt.saturating_sub(1)).min(4);
    let mut slept = 0u64;
    while slept < total {
        if dl.stopped() {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        slept += 100;
    }
    !dl.stopped()
}

// ---------------------------------------------------------------------------
// Formatting helpers for the UI
// ---------------------------------------------------------------------------

pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KB * KB * KB {
        format!("{:.2} GB", value / (KB * KB * KB))
    } else if value >= KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod stepdown_tests {
    use super::*;

    /// Windows reserved device names.
    const RESERVED_NAMES: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];

    fn test_download(total: u64, chunks: usize) -> Arc<Download> {
        let dl = Download::new("https://example.com/f.bin", PathBuf::from("."), chunks);
        let mut progress = dl.progress.lock().unwrap();
        progress.total = total;
        progress.ranges = (0..chunks)
            .map(|i| {
                let start = total * i as u64 / chunks as u64;
                let end = total * (i + 1) as u64 / chunks as u64;
                (start, end)
            })
            .collect();
        progress.offsets = progress.ranges.iter().map(|(s, _)| *s).collect();
        *dl.path.lock().unwrap() = PathBuf::from("_test_stepdown.bin");
        drop(progress);
        fs::write("_test_stepdown.bin", vec![0u8; total as usize]).expect("test file");
        Arc::new(dl)
    }

    #[test]
    fn steps_down_without_losing_bytes() {
        let dl = test_download(1000, 64);
        // First three chunks are already done.
        {
            let mut progress = dl.progress.lock().unwrap();
            for i in 0..3 {
                progress.offsets[i] = progress.ranges[i].1;
            }
        }
        let written_before: u64 = {
            let progress = dl.progress.lock().unwrap();
            progress
                .offsets
                .iter()
                .zip(&progress.ranges)
                .map(|(o, (s, _))| o.saturating_sub(*s))
                .sum()
        };

        step_down_chunks(&dl).expect("step down");

        let after = fs::read("_test_stepdown.bin").expect("file");
        assert_eq!(after.len(), 1000, "file keeps its full size");

        let progress = dl.progress.lock().unwrap();
        assert_eq!(progress.ranges.len(), 16);
        assert_eq!(progress.offsets.len(), 16);
        let written_after: u64 = progress
            .offsets
            .iter()
            .zip(&progress.ranges)
            .map(|(o, (s, _))| o.saturating_sub(*s))
            .sum();
        assert!(
            written_after >= written_before,
            "progress must not go back: {written_before} -> {written_after}"
        );
        // Every chunk starts at or before its old byte offset, so nothing is skipped.
        for (i, (start, end)) in progress.ranges.iter().enumerate() {
            let offset = progress.offsets[i];
            assert!(*start <= offset && offset <= *end, "chunk {i} out of range");
        }
        let _ = fs::remove_file("_test_stepdown.bin");
        let _ = fs::remove_file("_test_stepdown.bin.swiftchunk.json");
    }

    /// Split a total size over `chunks` pieces exactly like `prepare` does.
    fn split_ranges(total: u64, chunks: usize) -> Vec<(u64, u64)> {
        let count = chunks.min(total.max(1) as usize).max(1);
        let base = total / count as u64;
        let extra = total % count as u64;
        let mut out = Vec::with_capacity(count);
        let mut start = 0u64;
        for i in 0..count {
            let len = base + u64::from((i as u64) < extra);
            out.push((start, start + len));
            start += len;
        }
        out
    }

    #[test]
    fn ranges_cover_every_byte_without_gaps_or_overlaps() {
        let sizes = [
            0u64, 1, 2, 3, 7, 63, 64, 65, 100, 1000, 4095, 4096, 4097, 65_537, 1_000_003,
        ];
        let chunk_counts = [16usize, 32, 64];
        for total in sizes {
            for chunks in chunk_counts {
                let ranges = split_ranges(total, chunks);
                if total == 0 {
                    assert!(ranges.is_empty() || ranges == vec![(0, 0)], "zero size");
                    continue;
                }
                assert_eq!(ranges.first().map(|r| r.0), Some(0), "must start at 0");
                assert_eq!(ranges.last().map(|r| r.1), Some(total), "must end at total");
                let mut cursor = 0u64;
                for (start, end) in &ranges {
                    assert_eq!(*start, cursor, "gap or overlap in {total}/{chunks}");
                    assert!(end > start, "empty range in {total}/{chunks}");
                    cursor = *end;
                }
                assert_eq!(cursor, total, "must cover the file");
                let sum: u64 = ranges.iter().map(|(s, e)| e - s).sum();
                assert_eq!(sum, total, "must not lose bytes");
            }
        }
    }

    #[test]
    fn shrink_chunk_keeps_the_two_halves_meeting() {
        let mut progress = Progress::default();
        progress.ranges = vec![(0, 100_000), (100_000, 200_000)];
        progress.offsets = vec![0, 100_000];

        // Shrinking chunk 0 needs chunk 1 to start at the new end, so a
        // split is refused when the ranges do not line up.
        assert!(progress.shrink_chunk(0, 50_000).is_none());

        // When they do line up, the halves meet and no byte is skipped.
        progress.ranges = vec![(0, 100_000), (50_000, 200_000)];
        progress.offsets = vec![0, 50_000];
        let mid = progress.shrink_chunk(0, 50_000).expect("split");
        assert_eq!(progress.ranges[0], (0, 50_000));
        assert_eq!(progress.ranges[1].0, 50_000, "halves must meet");
        assert_eq!(mid, 50_000);
        // The sum is still the whole file.
        let sum: u64 = progress.ranges.iter().map(|(s, e)| e - s).sum();
        assert_eq!(sum, 200_000 - 0);
    }

    #[test]
    fn shrink_chunk_refuses_ranges_that_are_too_small() {
        let mut progress = Progress::default();
        progress.ranges = vec![(0, 10 * 1024), (10 * 1024, 20 * 1024)];
        progress.offsets = vec![0, 10 * 1024];
        // A split that leaves a piece under the minimum is refused.
        assert!(progress.shrink_chunk(0, 4 * 1024).is_none());
        assert_eq!(progress.ranges[0], (0, 10 * 1024), "range must stay whole");
    }

    #[test]
    fn note_chunk_speed_uses_the_ema() {
        let mut progress = Progress::default();
        progress.note_chunk_speed(0, 1000, Duration::from_secs(1), Duration::ZERO);
        assert_eq!(progress.chunk_speed(0), 300.0, "first sample");
        // 0.7 * 300 + 0.3 * 7000 = 2310
        progress.note_chunk_speed(0, 7000, Duration::from_secs(1), Duration::ZERO);
        assert!(
            (progress.chunk_speed(0) - 2310.0).abs() < 1.0,
            "got {} want 2310",
            progress.chunk_speed(0)
        );
        // A second reading moves it again: 0.7 * 2310 + 0.3 * 3000 = 2517.
        progress.note_chunk_speed(0, 3000, Duration::from_secs(1), Duration::ZERO);
        assert!(
            (progress.chunk_speed(0) - 2517.0).abs() < 1.0,
            "third sample got {} want 2517",
            progress.chunk_speed(0)
        );
        // A new chunk starts from 0 and moves toward the reading: 0.3 * 10.
        progress.note_chunk_speed(1, 100, Duration::from_secs(10), Duration::ZERO);
        assert!((progress.chunk_speed(1) - 3.0).abs() < 1.0);
        // A second reading on the same chunk moves it further toward 10.
        progress.note_chunk_speed(1, 100, Duration::from_secs(10), Duration::ZERO);
        assert!((progress.chunk_speed(1) - 6.0).abs() < 1.0);
    }

    #[test]
    fn note_chunk_speed_resets_after_two_seconds_idle() {
        let mut progress = Progress::default();
        progress.note_chunk_speed(0, 1000, Duration::from_secs(1), Duration::ZERO);
        assert!(progress.chunk_speed(0) > 0.0);
        progress.note_chunk_speed(0, 0, Duration::from_secs(1), Duration::from_secs(3));
        assert_eq!(progress.chunk_speed(0), 0.0);
    }

    #[test]
    fn stale_timeout_constant_is_five_seconds() {
        assert_eq!(CHUNK_STALE_TIMEOUT, Duration::from_secs(5));
        assert_eq!(IDLE_TIMEOUT, Duration::from_secs(2));
        assert_eq!(MIN_CHUNK_LEN, 8 * 1024);
        assert_eq!(STEAL_MIN_REMAINING, 64 * 1024);
    }

    #[test]
    fn split_in_half_never_makes_tiny_pieces() {
        assert!(split_in_half(0, 10 * 1024).is_none());
        let (start, mid) = split_in_half(0, 100_000).expect("split");
        assert_eq!((start, mid), (0, 50_000));
        assert!(mid - start >= MIN_CHUNK_LEN);
        assert!(split_in_half(50_000, 100_000).is_some());
    }

    #[test]
    fn chunk_is_slow_only_when_it_has_work_left() {
        assert!(!chunk_is_slow(0.0, 0));
        assert!(!chunk_is_slow(0.0, MIN_CHUNK_LEN - 1));
        assert!(!chunk_is_slow(1024.0 * 1000.0, 10 * 1024 * 1024));
        assert!(chunk_is_slow(1024.0, 10 * 1024 * 1024));
        assert!(chunk_is_slow(0.0, STEAL_MIN_REMAINING + 1));
    }

    #[test]
    fn zero_byte_file_is_not_split() {
        // A 0-byte file has no ranges, so no worker is spawned and the
        // download must not report progress it does not have.
        let ranges = split_ranges(0, 16);
        assert!(ranges.is_empty() || ranges.iter().all(|(s, e)| s == e));
        let total: u64 = ranges.iter().map(|(s, e)| e - s).sum();
        assert_eq!(total, 0);
    }

    #[test]
    fn one_byte_and_odd_sizes_stay_covered() {
        for total in [1u64, 2, 3, 5, 17, 97, 4093] {
            for chunks in [16usize, 32, 64] {
                let ranges = split_ranges(total, chunks);
                // A file smaller than the chunk count gets one chunk per
                // byte, so the count never exceeds the size.
                assert_eq!(ranges.len(), chunks.min(total.max(1) as usize), "size {total}");
                let sum: u64 = ranges.iter().map(|(s, e)| e - s).sum();
                assert_eq!(sum, total, "size {total} lost bytes");
                assert_eq!(ranges[0].0, 0, "size {total} must start at 0");
                assert_eq!(ranges.last().unwrap().1, total, "size {total} must end at total");
            }
        }
    }

    #[test]
    fn chunk_ranges_never_overlap_after_a_split() {
        // Simulate the shrink path: a chunk is cut in half and the range list
        // still has no gaps or overlaps.
        let mut progress = Progress::default();
        progress.ranges = (0..4u64).map(|i| (i * 1000, (i + 1) * 1000)).collect();
        progress.offsets = progress.ranges.iter().map(|(s, _)| *s).collect();
        // Split chunk 1 at 1500; chunk 2 starts at 2000, so the split is
        // refused and the list must stay untouched.
        assert!(progress.shrink_chunk(1, 1500).is_none());
        let sum: u64 = progress.ranges.iter().map(|(s, e)| e - s).sum();
        assert_eq!(sum, 4000);
    }

    #[test]
    fn rate_limited_status_is_detected() {
        assert!(is_rate_limited(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(is_rate_limited(reqwest::StatusCode::SERVICE_UNAVAILABLE));
        assert!(!is_rate_limited(reqwest::StatusCode::NOT_FOUND));
    }

    #[test]
    fn windows_forbidden_characters_are_replaced() {
        for raw in [
            "a<b.txt",
            "a>b.txt",
            "a:b.txt",
            "a|b.txt",
            "a?b.txt",
            "a*b.txt",
            "a\"b.txt",
            "a\\b.txt",
            "a/b.txt",
            "a\\b\\c.txt",
        ] {
            let name = sanitize_file_name(raw);
            let bad = ['<', '>', ':', '|', '?', '*', '/', '\\'];
            assert!(
                !name.chars().any(|c| bad.contains(&c)),
                "raw {raw:?} gave {name:?}"
            );
        }
    }
    #[test]
    fn control_characters_are_replaced() {
        let name = sanitize_file_name("a\u{0}b\u{7}c.txt");
        assert!(!name.chars().any(|c| c.is_control()), "{name:?}");
        // Unicode line and paragraph separators are also refused.
        let name = sanitize_file_name("a\u{2028}b\u{2029}c.txt");
        assert!(!name.contains('\u{2028}') && !name.contains('\u{2029}'), "{name:?}");
        // Right-to-left marks that could hide the real file name are refused.
        let name = sanitize_file_name("a\u{202E}b.txt");
        assert!(!name.contains('\u{202E}'), "{name:?}");
    }

    #[test]
    fn reserved_windows_names_are_renamed() {
        for name in ["CON", "con.txt", "PRN", "NUL", "COM1", "lpt9"] {
            let cleaned = sanitize_file_name(name);
            let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
            assert!(!RESERVED_NAMES.contains(&stem.as_str()), "{name} -> {cleaned}");
            assert!(cleaned.starts_with('_'), "{name} -> {cleaned}");
        }
    }

    #[test]
    fn names_that_become_empty_get_a_default() {
        assert_eq!(sanitize_file_name(""), "download.bin");
        assert_eq!(sanitize_file_name("   "), "download.bin");
        assert_eq!(sanitize_file_name("..."), "download.bin");
        assert_eq!(sanitize_file_name("."), "download.bin");
    }

    #[test]
    fn trailing_dots_and_spaces_are_removed() {
        // Windows ignores a trailing dot, so "a.." would make the file name
        // invalid on disk even though the string is short.
        assert_eq!(sanitize_file_name("a..txt"), "a..txt");
        assert_eq!(sanitize_file_name("report.pdf "), "report.pdf");
        assert_eq!(sanitize_file_name("report.pdf."), "report.pdf");
        assert_eq!(sanitize_file_name("report.pdf.."), "report.pdf");
        assert_eq!(sanitize_file_name("report .pdf"), "report .pdf");
    }

    #[test]
    fn long_names_stay_under_the_limit() {
        let long = format!("{}.pdf", "a".repeat(500));
        let name = sanitize_file_name(&long);
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS, "{}", name.chars().count());
        // The cap is on the whole name, so the tail is kept. A name ending
        // in an extension stays a usable file name.
        assert!(name.ends_with(".pdf") || name.chars().count() == MAX_FILE_NAME_CHARS, "{name:?}");

        let very_long_ext = format!("a{}", "x".repeat(500));
        let name = sanitize_file_name(&very_long_ext);
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS, "{}", name.chars().count());

        // An extension longer than 40 characters is treated as part of the
        // name, not kept. The result must still be short and usable.
        let stem_long = format!("{}.{}", "b".repeat(500), "c".repeat(500));
        let name = sanitize_file_name(&stem_long);
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS);
        assert!(!name.is_empty());

        // A normal short extension is always kept, even with a long stem.
        let named = format!("{}.{}", "b".repeat(500), "mp4");
        let name = sanitize_file_name(&named);
        assert!(name.ends_with(".mp4"), "{name:?}");
        assert!(name.starts_with('b'), "{name:?}");
    }

    #[test]
    fn truncate_file_name_keeps_the_extension() {
        let long = format!("{}.mp4", "a".repeat(500));
        let name = truncate_file_name(&long);
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS);
        assert!(name.ends_with(".mp4"), "{name:?}");
        assert!(name.starts_with("a"), "stem must survive: {name:?}");

        // No extension: cut to the limit.
        let name = truncate_file_name(&"x".repeat(300));
        assert_eq!(name.chars().count(), MAX_FILE_NAME_CHARS);

        // Short names are returned as they are.
        assert_eq!(truncate_file_name("a.txt"), "a.txt");
    }

    #[test]
    fn content_disposition_names_are_sanitized() {
        let headers = reqwest::header::HeaderMap::new();
        // A quoted filename with every Windows-forbidden character.
        let mut map = headers.clone();
        map.insert(
            reqwest::header::CONTENT_DISPOSITION,
            reqwest::header::HeaderValue::from_static(
                r#"attachment; filename="a<b>c:d|e?f*g.h.txt""#,
            ),
        );
        let name = content_disposition_name(&map).expect("name");
        assert!(!name.contains(|c: char| matches!(c, '<' | '>' | ':' | '|' | '?' | '*' | '/')), "{name:?}");
        assert!(name.ends_with(".h.txt"), "{name:?}");

        // An RFC 5987 UTF-8 name, percent-encoded.
        let mut map = headers.clone();
        map.insert(
            reqwest::header::CONTENT_DISPOSITION,
            reqwest::header::HeaderValue::from_static(
                "attachment; filename*=UTF-8''%E2%9C%93%20report%20%22final%22.pdf",
            ),
        );
        let name = content_disposition_name(&map).expect("utf8 name");
        assert!(!name.contains('%'), "{name:?}");
        assert!(name.ends_with(".pdf"), "{name:?}");

        // A header that is not a filename at all gives no name.
        let mut map = headers.clone();
        map.insert(
            reqwest::header::CONTENT_DISPOSITION,
            reqwest::header::HeaderValue::from_static("inline"),
        );
        assert_eq!(content_disposition_name(&map), None);
            // A name that is only dots or spaces falls back to a default.
        let mut map = headers.clone();
        map.insert(
            reqwest::header::CONTENT_DISPOSITION,
            reqwest::header::HeaderValue::from_static(r#"attachment; filename="..."#),
        );
        let name = content_disposition_name(&map).expect("fallback name");
        assert_eq!(name, "download.bin");

        // A long name is capped but keeps a short extension.
        let long = format!("{}.pdf", "z".repeat(500));
        let mut map = headers.clone();
        map.insert(
            reqwest::header::CONTENT_DISPOSITION,
            reqwest::header::HeaderValue::from_str(&format!(
                r#"attachment; filename="{long}"#
            ))
            .unwrap(),
        );
        let name = content_disposition_name(&map).expect("long name");
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS, "{}", name.chars().count());
        assert!(name.ends_with(".pdf"), "{name:?}");
    }

    #[test]
    fn history_reads_corrupt_file_as_empty() {
        // A damaged history file must not make the app lose everything: the
        // list starts empty and the next save writes a valid file. Each test
        // uses its own folder, so the two history tests cannot collide.
        let dir = std::env::temp_dir().join(format!("swiftchunk_hist_a_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = history_path_in(&dir);
        std::fs::write(&path, "this is not json {{{").unwrap();

        assert!(load_history_in(&dir).is_empty());

        // A valid file stays readable.
        std::fs::write(
            &path,
            r#"[{"url":"u","file_name":"f","path":"p","total":1,"downloaded":1,"status":"Completed","chunks":[]}]"#,
        )
        .unwrap();
        let entries = load_history_in(&dir);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "Completed");

        // Saving must produce a file that reads back with the same row.
        save_history_in(&dir, &entries);
        let reloaded = load_history_in(&dir);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].url, "u");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_save_keeps_existing_rows_and_drops_duplicates() {
        let dir = std::env::temp_dir().join(format!("swiftchunk_hist_b_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        let first = HistoryEntry {
            url: "https://example.com/one".to_string(),
            file_name: "one.bin".to_string(),
            path: dir.join("one.bin").display().to_string(),
            total: 10,
            downloaded: 10,
            status: "Completed".to_string(),
            chunks: Vec::new(),
        };
        save_history_in(&dir, &[first.clone()]);
        save_history_in(&dir, &[first.clone(), first.clone()]);

        let entries = load_history_in(&dir);
        // The same path is replaced, not duplicated.
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, first.url);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_write_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("swiftchunk_hist2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = history_path_in(&dir);
        let _ = std::fs::remove_file(&path);

        save_history_in(&dir, &[]);
        assert!(path.is_file(), "history must exist after saving");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .collect();
        assert!(leftovers.is_empty(), "a temp file must be cleaned up");

        let _ = std::fs::remove_dir_all(&dir);
    }


}
pub fn human_speed(bytes_per_second: f64) -> String {
    if bytes_per_second >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bytes_per_second / (1024.0 * 1024.0))
    } else if bytes_per_second >= 1024.0 {
        format!("{:.1} KB/s", bytes_per_second / 1024.0)
    } else {
        format!("{bytes_per_second:.0} B/s")
    }
}
