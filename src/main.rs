#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod downloader;
mod video_grabber;
mod bridge;

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use downloader::{
    human_size, human_speed, Download, Downloader, Snapshot, Status, CHUNK_OPTIONS, DEFAULT_CHUNKS,
};
mod scheduler;
use scheduler::{AfterQueue, Action as SchedulerAction, QueueView, Schedule, Scheduler};
use video_grabber::{Quality, VideoJob, CookieSource};
mod tray;

/// Colors for one theme. Classic is the silver/white IDM look.
#[derive(Clone, Copy)]
struct Palette {
    panel: egui::Color32,
    surface: egui::Color32,
    stripe: egui::Color32,
    header: egui::Color32,
    border: egui::Color32,
    text: egui::Color32,
    muted: egui::Color32,
    accent: egui::Color32,
    accent_soft: egui::Color32,
    bar_bg: egui::Color32,
    bar_border: egui::Color32,
    bar_fill: egui::Color32,
    bar_complete: egui::Color32,
    bar_divider: egui::Color32,
    green: egui::Color32,
    red: egui::Color32,
    selection: egui::Color32,
    button: egui::Color32,
    button_hover: egui::Color32,
}

const TABLE_MIN_WIDTH: f32 = 1000.0;

/// Speed limit choices in bytes per second (0 means unlimited).
const SPEED_LIMIT_OPTIONS: [f64; 7] = [
    0.0,
    128.0 * 1024.0,
    256.0 * 1024.0,
    512.0 * 1024.0,
    1024.0 * 1024.0,
    5.0 * 1024.0 * 1024.0,
    10.0 * 1024.0 * 1024.0,
];

fn speed_limit_text(rate: f64) -> String {
    if rate <= 0.0 || !rate.is_finite() {
        "Unlimited".to_string()
    } else if rate >= 1024.0 * 1024.0 {
        format!("{:.0} MB/s", rate / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", rate / 1024.0)
    }
}

impl Palette {
    fn classic() -> Self {
        let c = egui::Color32::from_rgb;
        Self {
            panel: c(0xf0, 0xf0, 0xf0),
            surface: c(0xff, 0xff, 0xff),
            stripe: c(0xf7, 0xf8, 0xfa),
            header: c(0xe4, 0xe7, 0xec),
            border: c(0xb9, 0xc0, 0xca),
            text: c(0x1a, 0x1a, 0x1a),
            muted: c(0x5f, 0x68, 0x73),
            accent: c(0x16, 0x67, 0xc8),
            accent_soft: c(0xcf, 0xe3, 0xfb),
            bar_bg: c(0xdb, 0xe3, 0xee),
            bar_border: c(0x94, 0xa3, 0xb8),
            bar_fill: c(0x02, 0x84, 0xc7),
            bar_complete: c(0x16, 0xa3, 0x4a),
            bar_divider: egui::Color32::from_black_alpha(75),
            green: c(0x1a, 0x7f, 0x4b),
            red: c(0xc0, 0x27, 0x2d),
            selection: c(0xcf, 0xe3, 0xfb),
            button: c(0xe8, 0xea, 0xed),
            button_hover: c(0xd8, 0xdd, 0xe5),
        }
    }

    fn dark() -> Self {
        let c = egui::Color32::from_rgb;
        Self {
            panel: c(0x1b, 0x1e, 0x24),
            surface: c(0x20, 0x24, 0x2b),
            stripe: c(0x25, 0x2a, 0x32),
            header: c(0x2b, 0x31, 0x3a),
            border: c(0x3a, 0x41, 0x50),
            text: c(0xe7, 0xeb, 0xf2),
            muted: c(0x98, 0xa2, 0xb3),
            accent: c(0x4a, 0x9e, 0xff),
            accent_soft: c(0x24, 0x40, 0x5f),
            bar_bg: c(0x1b, 0x22, 0x30),
            bar_border: c(0x33, 0x41, 0x55),
            bar_fill: c(0x25, 0x63, 0xeb),
            bar_complete: c(0x16, 0xa3, 0x4a),
            bar_divider: egui::Color32::from_white_alpha(40),
            green: c(0x3a, 0xd0, 0x7d),
            red: c(0xff, 0x6b, 0x6b),
            selection: c(0x2b, 0x4a, 0x72),
            button: c(0x26, 0x2b, 0x34),
            button_hover: c(0x33, 0x3a, 0x46),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeChoice {
    Classic,
    Dark,
    System,
}

impl ThemeChoice {
    fn label(self) -> &'static str {
        match self {
            ThemeChoice::Classic => "Classic Light",
            ThemeChoice::Dark => "Dark Mode",
            ThemeChoice::System => "System",
        }
    }
}

/// Apply the palette to all egui widgets.
fn apply_visuals(ctx: &egui::Context, p: &Palette, dark: bool) {
    ctx.set_theme(if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    });

    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.dark_mode = dark;
    visuals.panel_fill = p.panel;
    visuals.window_fill = p.panel;
    visuals.extreme_bg_color = p.surface;
    visuals.faint_bg_color = p.stripe;
    visuals.text_edit_bg_color = Some(p.surface);
    visuals.override_text_color = Some(p.text);
    visuals.weak_text_color = Some(p.muted);
    visuals.hyperlink_color = p.accent;
    visuals.window_stroke = egui::Stroke::new(1.0, p.border);
    visuals.window_corner_radius = 6.into();
    visuals.selection.bg_fill = p.selection;
    visuals.selection.stroke = egui::Stroke::new(1.0, p.accent);
    visuals.slider_trailing_fill = true;

    let corners = egui::CornerRadius::from(4);
    let w = &mut visuals.widgets;
    w.noninteractive.bg_fill = p.panel;
    w.noninteractive.weak_bg_fill = p.panel;
    w.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.muted);
    w.noninteractive.corner_radius = corners;

    w.inactive.bg_fill = p.button;
    w.inactive.weak_bg_fill = p.button;
    w.inactive.bg_stroke = egui::Stroke::new(1.0, p.border);
    w.inactive.fg_stroke = egui::Stroke::new(1.0, p.text);
    w.inactive.corner_radius = corners;

    w.hovered.bg_fill = p.button_hover;
    w.hovered.weak_bg_fill = p.button_hover;
    w.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    w.hovered.fg_stroke = egui::Stroke::new(1.0, p.text);
    w.hovered.corner_radius = corners;

    w.active.bg_fill = p.accent_soft;
    w.active.weak_bg_fill = p.accent_soft;
    w.active.bg_stroke = egui::Stroke::new(1.0, p.accent);
    w.active.fg_stroke = egui::Stroke::new(1.0, p.text);
    w.active.corner_radius = corners;

    w.open.bg_fill = p.button_hover;
    w.open.weak_bg_fill = p.button_hover;
    w.open.bg_stroke = egui::Stroke::new(1.0, p.border);
    w.open.corner_radius = corners;

    ctx.set_visuals(visuals);
}

// ---------------------------------------------------------------------------
// Windows helpers
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn hidden_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// Open a file with its default program.
fn open_file(path: &Path) {
    let display = path.display().to_string();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = hidden_command("cmd")
            .raw_arg(format!("/C start \"\" \"{display}\""))
            .spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = Command::new(opener).arg(&display).spawn();
    }
}

/// Open a folder in the file manager, with the file selected when given one.
fn open_folder(path: &Path, select_file: bool) {
    let display = path.display().to_string();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let argument = if select_file {
            format!("/select,\"{display}\"")
        } else {
            format!("\"{display}\"")
        };
        let _ = hidden_command("explorer").raw_arg(argument).spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = select_file;
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = Command::new(opener).arg(&display).spawn();
    }
}

fn clipboard_text() -> Option<String> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    let text = clipboard.get_text().ok()?;
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn pick_folder(start: &Path) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Choose the download folder")
        .set_directory(start)
        .pick_folder()
}

// ---------------------------------------------------------------------------
// Drawn icons (no image files)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Icon {
    Add,
    Play,
    Pause,
    StopAll,
    Delete,
    Folder,
    All,
    Video,
    Music,
    Doc,
    Program,
    Check,
    Clock,
}

/// Draw one icon inside `rect` with the painter.
fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: Icon, color: egui::Color32) {
    let w = rect.width().max(1.0);
    let stroke = egui::Stroke::new((w * 0.11).max(1.3), color);
    let at = |x: f32, y: f32| rect.lerp_inside(egui::vec2(x, y));

    match icon {
        Icon::Add => {
            painter.line_segment([at(0.5, 0.14), at(0.5, 0.86)], stroke);
            painter.line_segment([at(0.14, 0.5), at(0.86, 0.5)], stroke);
        }
        Icon::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![at(0.28, 0.12), at(0.88, 0.5), at(0.28, 0.88)],
                color,
                egui::Stroke::NONE,
            ));
        }
        Icon::Pause => {
            painter.rect_filled(egui::Rect::from_min_max(at(0.24, 0.16), at(0.44, 0.84)), 1, color);
            painter.rect_filled(egui::Rect::from_min_max(at(0.56, 0.16), at(0.76, 0.84)), 1, color);
        }
        Icon::StopAll => {
            painter.rect_filled(
                egui::Rect::from_min_max(at(0.1, 0.1), at(0.52, 0.52)),
                2,
                color,
            );
            painter.rect_filled(
                egui::Rect::from_min_max(at(0.38, 0.38), at(0.9, 0.9)),
                2,
                color,
            );
        }
        Icon::Delete => {
            painter.line_segment([at(0.14, 0.26), at(0.86, 0.26)], stroke);
            painter.line_segment([at(0.36, 0.26), at(0.36, 0.13)], stroke);
            painter.line_segment([at(0.64, 0.26), at(0.64, 0.13)], stroke);
            painter.line_segment([at(0.36, 0.13), at(0.64, 0.13)], stroke);
            painter.line_segment([at(0.24, 0.32), at(0.32, 0.88)], stroke);
            painter.line_segment([at(0.76, 0.32), at(0.68, 0.88)], stroke);
            painter.line_segment([at(0.32, 0.88), at(0.68, 0.88)], stroke);
        }
        Icon::Folder => {
            painter.rect_filled(
                egui::Rect::from_min_max(at(0.05, 0.3), at(0.95, 0.85)),
                2,
                color,
            );
            painter.rect_filled(
                egui::Rect::from_min_max(at(0.05, 0.18), at(0.45, 0.34)),
                2,
                color,
            );
        }
        Icon::All => {
            let size = w * 0.26;
            for (x, y) in [
                (0.1, 0.1),
                (0.55, 0.1),
                (0.1, 0.55),
                (0.55, 0.55),
            ] {
                painter.rect_filled(
                    egui::Rect::from_min_size(at(x, y), egui::vec2(size, size)),
                    1,
                    color,
                );
            }
        }
        Icon::Video => {
            painter.rect_stroke(
                egui::Rect::from_min_max(at(0.06, 0.18), at(0.94, 0.82)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([at(0.3, 0.18), at(0.3, 0.82)], stroke);
            painter.line_segment([at(0.7, 0.18), at(0.7, 0.82)], stroke);
        }
        Icon::Music => {
            painter.circle_filled(at(0.34, 0.72), w * 0.14, color);
            painter.line_segment([at(0.46, 0.72), at(0.46, 0.16)], stroke);
            painter.line_segment([at(0.46, 0.16), at(0.82, 0.26)], stroke);
        }
        Icon::Doc => {
            painter.rect_stroke(
                egui::Rect::from_min_max(at(0.2, 0.1), at(0.8, 0.9)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
            for y in [0.34, 0.5, 0.66] {
                painter.line_segment([at(0.32, y), at(0.68, y)], stroke);
            }
        }
        Icon::Program => {
            painter.rect_stroke(
                egui::Rect::from_min_max(at(0.1, 0.16), at(0.9, 0.84)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.rect_filled(
                egui::Rect::from_min_max(at(0.1, 0.16), at(0.9, 0.3)),
                2,
                color,
            );
        }
        Icon::Check => {
            painter.line_segment([at(0.16, 0.52), at(0.4, 0.76)], stroke);
            painter.line_segment([at(0.4, 0.76), at(0.84, 0.26)], stroke);
        }
        Icon::Clock => {
            painter.circle_stroke(rect.center(), w * 0.4, stroke);
            painter.line_segment([rect.center(), at(0.5, 0.24)], stroke);
            painter.line_segment([rect.center(), at(0.72, 0.5)], stroke);
        }
    }
}

/// Large toolbar button: icon over a small label.
fn toolbar_button(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    let size = egui::vec2(62.0, 54.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let painter = ui.painter().clone();

    if enabled && response.hovered() {
        painter.rect_filled(rect, 4, p.button_hover);
        painter.rect_stroke(rect, 4, egui::Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let icon_color = if enabled { p.accent } else { p.muted.gamma_multiply(0.6) };
    let label_color = if enabled { p.text } else { p.muted.gamma_multiply(0.8) };
    let icon_rect = egui::Rect::from_center_size(
        rect.center() - egui::vec2(0.0, 9.0),
        egui::vec2(22.0, 22.0),
    );
    paint_icon(&painter, icon_rect, icon, icon_color);
    painter.text(
        rect.center() + egui::vec2(0.0, 17.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(11.0),
        label_color,
    );
    response.on_hover_text(label)
}

/// Small square icon button for table rows.
fn small_icon(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    icon: Icon,
    p: &Palette,
    tip: &str,
    enabled: bool,
) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, id, sense);
    let painter = ui.painter().clone();
    let color = if enabled { p.text } else { p.muted };
    if enabled && response.hovered() {
        painter.rect_filled(rect, 3, p.button_hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_icon(&painter, rect.shrink(4.0), icon, color);
    let response = response.on_hover_text(tip);
    enabled && response.clicked()
}

/// One row of the category tree.
fn tree_item(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    count: usize,
    selected: bool,
    p: &Palette,
    indent: f32,
) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::click());
    let painter = ui.painter().clone();

    if selected {
        painter.rect_filled(rect, 4, p.selection);
    } else if response.hovered() {
        painter.rect_filled(rect, 4, p.button_hover);
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + indent + 6.0, rect.center().y - 8.0),
        egui::vec2(16.0, 16.0),
    );
    paint_icon(&painter, icon_rect, icon, if selected { p.accent } else { p.muted });
    painter.text(
        egui::pos2(icon_rect.right() + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.0),
        if selected { p.accent } else { p.text },
    );
    painter.text(
        egui::pos2(rect.right() - 6.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        count.to_string(),
        egui::FontId::proportional(11.0),
        p.muted,
    );
    response.clicked()
}

// ---------------------------------------------------------------------------
// Jobs (direct downloads and video grabs)
// ---------------------------------------------------------------------------

/// One item in the list: either a chunked download or a video grab.
#[derive(Clone)]
enum JobRef {
    Direct(Arc<Download>),
    Video(Arc<VideoJob>),
}

impl JobRef {
    fn snapshot(&self) -> Snapshot {
        match self {
            JobRef::Direct(dl) => dl.snapshot(),
            JobRef::Video(job) => job.snapshot(),
        }
    }

    /// Stable identity, so a clicked row can be found again.
    fn key(&self) -> usize {
        match self {
            JobRef::Direct(dl) => Arc::as_ptr(dl) as usize,
            JobRef::Video(job) => Arc::as_ptr(job) as usize,
        }
    }

    fn same(&self, other: &JobRef) -> bool {
        self.key() == other.key()
    }

    fn dir(&self) -> PathBuf {
        match self {
            JobRef::Direct(dl) => dl.dir.clone(),
            JobRef::Video(job) => job.dir.clone(),
        }
    }

    fn path(&self) -> PathBuf {
        match self {
            JobRef::Direct(dl) => dl.path.lock().unwrap().clone(),
            JobRef::Video(job) => job.output_path(),
        }
    }

    fn url_string(&self) -> String {
        match self {
            JobRef::Direct(dl) => dl.url(),
            JobRef::Video(job) => job.url.clone(),
        }
    }

    fn pause(&self) {
        match self {
            JobRef::Direct(dl) => dl.request_pause(),
            JobRef::Video(job) => video_grabber::pause(job),
        }
    }

    fn resume(&self, downloader: &Downloader) {
        match self {
            JobRef::Direct(dl) => downloader.resume(dl.clone()),
            JobRef::Video(job) => video_grabber::resume(job.clone()),
        }
    }

    fn remove(&self, downloader: &Downloader) {
        if let JobRef::Direct(dl) = self {
            downloader.remove(dl);
        } else if let JobRef::Video(job) = self {
            video_grabber::pause(job);
        }
    }
}

// ---------------------------------------------------------------------------
// App data
// ---------------------------------------------------------------------------

/// One download plus a live speed reading.
struct Row {
    job: JobRef,
    /// True while this download waits for the scheduler to start it.
    queued: bool,
    sampled_at: Instant,
    sampled_bytes: u64,
    last_sample_total: u64,
    /// Smoothed speed in bytes per second. Moves toward the reading from
    /// the last sample, so it does not jump between 0 and something fast.
    speed: f64,
    last_status: Option<Status>,
}

impl Row {
    fn new(job: JobRef) -> Self {
        let status = job.snapshot().status;
        Self {
            job,
            queued: false,
            sampled_at: Instant::now(),
            sampled_bytes: 0,
            last_sample_total: 0,
            speed: 0.0,
            last_status: Some(status),
        }
    }

    /// Read the smoothed transfer rate.
    ///
    /// Every 500 ms the bytes added since the last sample give a raw reading.
    /// The reading is mixed into a moving average (0.7 old / 0.3 new), so a
    /// packet that arrives between two UI frames moves the number a little.
    /// The average drops to 0 only after two seconds with no bytes at all,
    /// so a slow download does not flicker to 0 KB/s.
    fn tick(&mut self, snapshot: &Snapshot) {
        let now = Instant::now();
        let elapsed = now - self.sampled_at;

        if matches!(
            snapshot.status,
            Status::Paused | Status::Completed | Status::Failed
        ) {
            self.speed = 0.0;
            self.sampled_at = now;
            self.sampled_bytes = snapshot.downloaded;
            self.last_sample_total = snapshot.downloaded;
            return;
        }

        if elapsed >= Duration::from_millis(500) {
            let delta = snapshot.downloaded.saturating_sub(self.sampled_bytes) as f64;
            let instant = delta / elapsed.as_secs_f64();
            self.sampled_at = now;
            self.sampled_bytes = snapshot.downloaded;
            self.last_sample_total = snapshot.downloaded;

            let quiet = snapshot.total > 0
                && snapshot.total.saturating_sub(snapshot.downloaded) == 0;
            if quiet {
                // Finished: the average goes to zero with the bytes.
                self.speed = 0.0;
                return;
            }
            self.speed = 0.7 * self.speed + 0.3 * instant;
        }

        // Two seconds with no bytes at all means the download is stuck or
        // very slow, so the reading falls back to zero.
        if snapshot.total > 0 && snapshot.downloaded == self.last_sample_total {
            if now - self.sampled_at >= Duration::from_secs(2) {
                self.speed = 0.0;
            }
        }
    }
}

/// A row ready to draw: data copied this frame.
struct DisplayRow {
    job: JobRef,
    snapshot: Snapshot,
    speed: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Unfinished,
    Finished,
    Video,
    Music,
    Documents,
    Programs,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortColumn {
    Name,
    Size,
    Status,
    Progress,
    Speed,
}

#[derive(Default)]
struct Counts {
    all: usize,
    unfinished: usize,
    finished: usize,
    video: usize,
    music: usize,
    documents: usize,
    programs: usize,
    other: usize,
}

impl Counts {
    fn add(&mut self, snapshot: &Snapshot) {
        self.all += 1;
        match snapshot.status {
            Status::Completed => self.finished += 1,
            Status::Failed => self.unfinished += 1,
            _ => self.unfinished += 1,
        }
        match kind_of(&snapshot.file_name) {
            Filter::Video => self.video += 1,
            Filter::Music => self.music += 1,
            Filter::Documents => self.documents += 1,
            Filter::Programs => self.programs += 1,
            _ => self.other += 1,
        }
    }
}

/// Which category a file belongs to, from its extension.
fn kind_of(name: &str) -> Filter {
    let extension = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    };
    match extension.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "flv" | "m4v" | "ts" | "mpg" | "mpeg" | "wmv" => {
            Filter::Video
        }
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wma" => Filter::Music,
        "pdf" | "doc" | "docx" | "txt" | "rtf" | "epub" | "xls" | "xlsx" | "ppt" | "pptx"
        | "csv" => Filter::Documents,
        "exe" | "msi" | "zip" | "7z" | "rar" | "iso" | "apk" | "dmg" | "tar" | "gz" => {
            Filter::Programs
        }
        _ => Filter::Other,
    }
}

fn matches_filter(filter: Filter, snapshot: &Snapshot) -> bool {
    match filter {
        Filter::All => true,
        Filter::Unfinished => snapshot.status != Status::Completed,
        Filter::Finished => snapshot.status == Status::Completed,
        other => kind_of(&snapshot.file_name) == other,
    }
}

fn status_rank(status: Status) -> u8 {
    match status {
        Status::Downloading => 0,
        Status::Checking => 1,
        Status::Paused => 2,
        Status::Failed => 3,
        Status::Completed => 4,
    }
}

/// 3725 -> "1:02:05".
fn duration_text(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn time_left(snapshot: &Snapshot, speed: f64) -> String {
    if snapshot.total == 0 || speed < 1.0 {
        return "--".to_string();
    }
    let remaining = snapshot.total.saturating_sub(snapshot.downloaded) as f64;
    let secs = (remaining / speed) as u64;
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Default)]
struct RowEvents {
    select: bool,
    open_popup: bool,
    pause: bool,
    resume: bool,
    remove: bool,
    open_file: bool,
    open_folder: bool,
}

enum Action {
    Select(JobRef),
    OpenPopup(JobRef),
    Pause(JobRef),
    Resume(JobRef),
    PauseAll,
    Remove(JobRef),
    OpenFile(JobRef),
    OpenFolder(JobRef),
    OpenSaveFolder,
    ChooseFolder,
    ClearCompleted,
    /// Send an HTML link to the video extractor.
    GrabVideo(String),
}

// ---------------------------------------------------------------------------
// Table drawing
// ---------------------------------------------------------------------------

/// The IDM bar: each split chunk fills inside its own slot, side by side.
fn paint_chunk_bar(painter: &egui::Painter, rect: egui::Rect, snapshot: &Snapshot, p: &Palette) {
    // Solid track with a crisp 1px outer border.
    painter.rect_filled(rect, 2, p.bar_bg);
    painter.rect_stroke(
        rect,
        2,
        egui::Stroke::new(1.0, p.bar_border),
        egui::StrokeKind::Inside,
    );

    let inner = rect.shrink(1.0);
    if inner.width() <= 1.0 || inner.height() <= 1.0 {
        return;
    }

    let fraction = if snapshot.total > 0 {
        snapshot.fraction()
    } else {
        0.0
    };
    // Completed: one clean emerald fill with crisp centered text.
    if snapshot.status == Status::Completed || fraction >= 1.0 {
        painter.rect_filled(inner, 0, p.bar_complete);
        painter.text(
            inner.center(),
            egui::Align2::CENTER_CENTER,
            "100%",
            egui::FontId::proportional(10.0),
            egui::Color32::WHITE,
        );
        return;
    }

    let count = snapshot.ranges.len().max(1);
    let slot_w = inner.width() / count as f32;
    let clip = painter.with_clip_rect(inner);

    // Fill each chunk in its own slot (0..=1 of that slot).
    for index in 0..count {
        let slot_left = inner.left() + slot_w * index as f32;
        let ratio = if let Some((start, end)) = snapshot.ranges.get(index) {
            let length = end.saturating_sub(*start).max(1);
            let done = snapshot
                .offsets
                .get(index)
                .copied()
                .unwrap_or(*start)
                .saturating_sub(*start);
            (done as f32 / length as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if ratio <= 0.0 {
            continue;
        }
        let filled = egui::Rect::from_min_max(
            egui::pos2(slot_left, inner.top()),
            egui::pos2(slot_left + slot_w * ratio, inner.bottom()),
        );
        clip.rect_filled(filled, 0, p.bar_fill);
    }

    // A crisp 1px divider at every chunk boundary while downloading.
    for index in 1..count {
        let x = inner.left() + slot_w * index as f32;
        clip.line_segment(
            [egui::pos2(x, inner.top()), egui::pos2(x, inner.bottom())],
            egui::Stroke::new(1.0, p.bar_divider),
        );
    }
}

fn column_widths(width: f32) -> [f32; 7] {
    let fixed = 104.0 + 196.0 + 156.0 + 78.0 + 74.0 + 88.0;
    let name = (width - fixed).max(160.0);
    [name, 104.0, 196.0, 156.0, 78.0, 74.0, 88.0]
}

fn table_row(
    ui: &mut egui::Ui,
    index: usize,
    row: &DisplayRow,
    selected: bool,
    p: &Palette,
    width: f32,
) -> RowEvents {
    let height = 32.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let snapshot = &row.snapshot;
    let painter = ui.painter().clone();

    if selected {
        painter.rect_filled(rect, 0, p.selection);
    } else if index % 2 == 1 {
        painter.rect_filled(rect, 0, p.stripe);
    }
    if response.hovered() && !selected {
        painter.rect_filled(rect, 0, p.button_hover.gamma_multiply(0.5));
    }
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        egui::Stroke::new(1.0, p.border.gamma_multiply(0.4)),
    );

    let widths = column_widths(width);
    let mut x = rect.left();
    let mut cells = [egui::Rect::NOTHING; 7];
    for (i, w) in widths.iter().enumerate() {
        cells[i] = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(*w, height));
        x += w;
    }

    // File name.
    let name = if snapshot.file_name.is_empty() {
        "Resolving file name\u{2026}".to_string()
    } else {
        snapshot.file_name.clone()
    };
    let name_rect = cells[0];
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(name_rect.left() + 14.0, name_rect.center().y),
        egui::vec2(15.0, 15.0),
    );
    paint_icon(&painter, icon_rect, kind_icon(&name), p.accent);
    let clip = egui::Rect::from_min_max(
        egui::pos2(name_rect.left() + 27.0, name_rect.top()),
        egui::pos2(name_rect.right() - 6.0, name_rect.bottom()),
    );
    painter.with_clip_rect(clip).text(
        egui::pos2(clip.left(), name_rect.center().y),
        egui::Align2::LEFT_CENTER,
        &name,
        egui::FontId::proportional(13.0),
        p.text,
    );

    // Size.
    let size = if snapshot.total > 0 {
        format!(
            "{} / {}",
            human_size(snapshot.downloaded),
            human_size(snapshot.total)
        )
    } else {
        human_size(snapshot.downloaded)
    };
    painter.text(
        cells[1].left_center() + egui::vec2(6.0, 0.0),
        egui::Align2::LEFT_CENTER,
        size,
        egui::FontId::proportional(12.0),
        p.muted,
    );

    // Status.
    let (status_text, status_color) = match snapshot.status {
        Status::Completed => ("Completed".to_string(), p.green),
        Status::Paused => (
            snapshot
                .note
                .clone()
                .unwrap_or_else(|| "Paused".to_string()),
            p.muted,
        ),
        Status::Failed => (
            format!(
                "Error: {}",
                snapshot
                    .error
                    .as_deref()
                    .unwrap_or("the download stopped.")
            ),
            p.red,
        ),
        _ => (snapshot.stage_text(), p.accent),
    };
    let status_clip = egui::Rect::from_min_max(
        egui::pos2(cells[2].left() + 6.0, cells[2].top()),
        egui::pos2(cells[2].right() - 6.0, cells[2].bottom()),
    );
    // Full error tooltip on the Status cell when there is an error.
    let hover_id = egui::Id::unique(format!("status-hover-{index}"));
    let status_hover = ui.interact(status_clip, hover_id, egui::Sense::hover());
    let tooltip_text = if snapshot.status == Status::Failed {
        dl_status_line(snapshot)
    } else {
        status_text.clone()
    };
    status_hover.on_hover_text(tooltip_text);
    painter.with_clip_rect(status_clip).text(
        egui::pos2(status_clip.left(), cells[2].center().y),
        egui::Align2::LEFT_CENTER,
        &status_text,
        egui::FontId::proportional(12.0),
        status_color,
    );

    // Progress bar.
    let bar = egui::Rect::from_min_max(
        egui::pos2(cells[3].left() + 6.0, cells[3].center().y - 7.0),
        egui::pos2(cells[3].right() - 6.0, cells[3].center().y + 7.0),
    );
    paint_chunk_bar(&painter, bar, snapshot, p);
    if snapshot.total > 0 && snapshot.status != Status::Completed {
        let percent = snapshot.fraction();
        // Small dark pill: white text stays sharp on any fill.
        let galley = painter.layout_no_wrap(
            format!("{:.0}%", percent * 100.0),
            egui::FontId::proportional(10.0),
            egui::Color32::WHITE,
        );
        let pill = egui::Rect::from_center_size(
            bar.center(),
            galley.size() + egui::vec2(8.0, 2.0),
        );
        painter.rect_filled(pill, 4, egui::Color32::from_black_alpha(165));
        painter.galley(
            pill.center() - galley.size() * 0.5,
            galley,
            egui::Color32::WHITE,
        );
    }

    // Speed and time left.
    painter.text(
        egui::pos2(cells[4].right() - 6.0, cells[4].center().y),
        egui::Align2::RIGHT_CENTER,
        if snapshot.status == Status::Completed || snapshot.status == Status::Failed {
            String::new()
        } else {
            human_speed(row.speed)
        },
        egui::FontId::proportional(12.0),
        p.text,
    );
    painter.text(
        cells[5].center(),
        egui::Align2::CENTER_CENTER,
        time_left(snapshot, row.speed),
        egui::FontId::proportional(12.0),
        p.muted,
    );

    // Row buttons.
    let mut events = RowEvents::default();
    let mut items: Vec<(Icon, &str, usize)> = Vec::new();
    match snapshot.status {
        Status::Completed => {
            items.push((Icon::Folder, "Show in folder", 0));
            items.push((Icon::Delete, "Remove from the list", 1));
        }
        Status::Paused | Status::Failed => {
            items.push((Icon::Play, "Resume", 0));
            items.push((Icon::Folder, "Open the download folder", 1));
            items.push((Icon::Delete, "Remove", 2));
        }
        _ => {
            items.push((Icon::Pause, "Pause", 0));
            items.push((Icon::Folder, "Open the download folder", 1));
            items.push((Icon::Delete, "Remove", 2));
        }
    }
    let count = items.len() as f32;
    let total = count * 22.0 + (count - 1.0) * 2.0;
    let mut ax = cells[6].right() - 4.0 - total;
    let ay = rect.top() + (height - 22.0) / 2.0;
    for (icon, tip, slot) in items {
        let icon_rect =
            egui::Rect::from_min_size(egui::pos2(ax, ay), egui::vec2(22.0, 22.0));
        let clicked = small_icon(
            ui,
            egui::Id::unique(("row_action", index, slot)),
            icon_rect,
            icon,
            p,
            tip,
            true,
        );
        if clicked {
            match icon {
                Icon::Play => events.resume = true,
                Icon::Pause => events.pause = true,
                Icon::Folder => events.open_folder = true,
                Icon::Delete => events.remove = true,
                _ => {}
            }
        }
        ax += 24.0;
    }

    let response = response.on_hover_text(format!("{}\n{}", name, dl_status_line(snapshot)));
    if response.clicked() {
        events.select = true;
    }
    if response.double_clicked() {
        events.open_popup = true;
    }
    events
}

fn dl_status_line(snapshot: &Snapshot) -> String {
    match snapshot.status {
        Status::Failed => format!(
            "Error: {}",
            snapshot.error.as_deref().unwrap_or("the download stopped.")
        ),
        _ => snapshot.stage_text(),
    }
}

fn kind_icon(name: &str) -> Icon {
    match kind_of(name) {
        Filter::Video => Icon::Video,
        Filter::Music => Icon::Music,
        Filter::Documents => Icon::Doc,
        Filter::Programs => Icon::Program,
        _ => Icon::Doc,
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

/// Which engine file we download now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EngineKind {
    YtDlp,
    Ffmpeg,
}

/// What to do once an engine file is in place.
enum PendingAfter {
    Probe(String),
    Download(Arc<VideoJob>, Quality),
}

struct SwiftchunkApp {
    downloader: Downloader,
    rows: Vec<Row>,
    target_dir: String,
    chunks: usize,
    url_input: String,
    focus_url: bool,
    show_add: bool,
    add_as_video: bool,
    theme: ThemeChoice,
    applied_theme: ThemeChoice,
    dark: bool,
    palette: Palette,
    filter: Filter,
    sort: SortColumn,
    ascending: bool,
    selected: Option<JobRef>,
    popup: Option<JobRef>,
    // Scheduler state.
    schedule: Schedule,
    scheduler: Scheduler,
    show_scheduler: bool,
    // Video grabber state.
    video_probe: Option<Arc<VideoJob>>,
    video_quality: Quality,
    video_cookie: CookieSource,
    show_video: bool,
    prompt_ytdlp: bool,
    prompt_ffmpeg: bool,
    engine_job: Option<Arc<Download>>,
    pending_engine: Option<EngineKind>,
    pending_after: Option<PendingAfter>,
    notice: Option<String>,
    bridge_address: std::net::SocketAddr,
    bridge_queue: Arc<Mutex<Vec<bridge::DownloadRequest>>>,
}

impl Default for SwiftchunkApp {
    fn default() -> Self {
        let downloader = Downloader::new();
        let rows = downloader
            .restore_with_history()
            .into_iter()
            .map(|dl| Row::new(JobRef::Direct(dl)))
            .collect();
        let bridge_queue: Arc<Mutex<Vec<bridge::DownloadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let bridge_addr = bridge::start_bridge(bridge_queue.clone());
        Self {
            target_dir: downloader.dir.display().to_string(),
            downloader,
            rows,
            chunks: DEFAULT_CHUNKS,
            url_input: String::new(),
            focus_url: false,
            show_add: false,
            add_as_video: false,
            theme: ThemeChoice::Classic,
            applied_theme: ThemeChoice::System,
            dark: false,
            palette: Palette::classic(),
            filter: Filter::All,
            sort: SortColumn::Name,
            ascending: true,
            selected: None,
            popup: None,
            schedule: Schedule::default(),
            scheduler: Scheduler::new(Schedule::default()),
            show_scheduler: false,
            video_probe: None,
            video_quality: Quality::Video720,
            video_cookie: CookieSource::None,
            show_video: false,
            prompt_ytdlp: false,
            prompt_ffmpeg: false,
            engine_job: None,
            pending_engine: None,
            pending_after: None,
            notice: None,
            bridge_address: bridge_addr,
            bridge_queue,
        }
    }
}

impl SwiftchunkApp {
    /// Handle downloads and videos sent by the browser extension.
    fn drain_bridge_requests(&mut self) {
        let requests: Vec<bridge::DownloadRequest> = {
            let mut queue = self.bridge_queue.lock().unwrap();
            queue.drain(..).collect()
        };
        for req in requests {
            let url = req.url.trim().to_string();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                continue;
            }
            if req.is_video || video_grabber::is_video_site(&url) {
                self.begin_video(url);
            } else {
                let dl = self.downloader.start_with_headers(
                    &url,
                    DEFAULT_CHUNKS,
                    &req.filename,
                    &req.referrer,
                    &req.cookies,
                );
                let row = Row::new(JobRef::Direct(dl.clone()));
                self.selected = Some(JobRef::Direct(dl));
                if !self.rows.iter().any(|r| r.job.same(&row.job)) {
                    self.rows.push(row);
                }
            }
        }
    }

    fn add_download(&mut self, queue: bool) -> bool {
        let url = self.url_input.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return false;
        }
        if queue && (self.add_as_video || video_grabber::is_video_site(&url)) {
            self.notice = Some(
                "Video pages cannot be queued yet. Use Start Download.".to_string(),
            );
            return false;
        }
        self.url_input.clear();
        // Prevent duplicate rows: do not add a URL that is already in the list.
        if self.rows.iter().any(|row| row.job.url_string() == url) {
            if let Some(existing) = self
                .rows
                .iter()
                .find(|row| row.job.url_string() == url)
                .map(|row| row.job.clone())
            {
                self.selected = Some(existing);
            }
            return true;
        }
        if !queue && (self.add_as_video || video_grabber::is_video_site(&url)) {
            self.begin_video(url);
            return true;
        }
        let dl = if queue {
            self.downloader.queue(&url, self.chunks)
        } else {
            self.downloader.start(&url, self.chunks)
        };
        self.selected = Some(JobRef::Direct(dl.clone()));
        let mut row = Row::new(JobRef::Direct(dl));
        row.queued = queue;
        self.rows.push(row);
        true
    }

    /// Run the scheduler clock. Called on every UI tick (about 4 times a
    /// second), so the schedule works without mouse or keyboard input.
    fn tick_scheduler(&mut self) {
        let now = chrono::Local::now();
        let queued = self.rows.iter().filter(|row| row.queued).count();
        let running = self
            .rows
            .iter()
            .filter(|row| {
                matches!(
                    row.job.snapshot().status,
                    Status::Checking | Status::Downloading
                )
            })
            .count();
        let view = QueueView { queued, running };
        match self.scheduler.tick(&now, &view) {
            SchedulerAction::Idle => {}
            SchedulerAction::StartQueue { n } => {
                let mut started = 0usize;
                let mut select: Option<JobRef> = None;
                for row in &mut self.rows {
                    if started >= n {
                        break;
                    }
                    if !row.queued {
                        continue;
                    }
                    if let JobRef::Direct(dl) = &row.job {
                        self.downloader.resume(dl.clone());
                        row.queued = false;
                        if select.is_none() {
                            select = Some(row.job.clone());
                        }
                        started += 1;
                    }
                }
                if let Some(job) = select {
                    self.selected = Some(job);
                }
                if started > 0 {
                    self.notice = None;
                }
            }
            SchedulerAction::PauseAll => {
                for row in &self.rows {
                    if matches!(
                        row.job.snapshot().status,
                        Status::Checking | Status::Downloading
                    ) {
                        row.job.pause();
                    }
                }
            }
            SchedulerAction::Finish => {
                let command = self.scheduler.finish_command().map(|c| c.to_string());
                run_finish_command(command.as_deref());
                self.notice = Some("Schedule finished.".to_string());
            }
        }
    }

    // -- video grabber ------------------------------------------------------

    /// Start the video flow. The engine comes first, when it is missing.
    fn begin_video(&mut self, url: String) {
        self.show_add = false;
        self.notice = None;
        if !video_grabber::ytdlp_ready() {
            // Ask first, then download yt-dlp.exe. The probe step fetches the
            // other engines in its own background thread.
            self.pending_after = Some(PendingAfter::Probe(url));
            self.prompt_ytdlp = true;
            return;
        }
        self.start_video_probe(url);
    }

    fn start_video_probe(&mut self, url: String) {
        let job = Arc::new(VideoJob::new(url, PathBuf::from(&self.target_dir)));
        video_grabber::start_probe(job.clone());
        self.video_quality = Quality::Video720;
        self.video_probe = Some(job);
        self.show_video = true;
    }

    /// Download yt-dlp.exe or the FFmpeg zip with our own chunk engine.
    fn download_engine(&mut self, kind: EngineKind) {
        let dir = video_grabber::engines_dir();
        let _ = std::fs::create_dir_all(&dir);
        let url = match kind {
            EngineKind::YtDlp => video_grabber::YTDLP_URL,
            EngineKind::Ffmpeg => video_grabber::FFMPEG_ZIP_URL,
        };
        // Internal engine files use 8 connections so the CDN does not
        // rate-limit or drop the setup download.
        let dl = self.downloader.start_in(url, 8, dir);
        self.engine_job = Some(dl.clone());
        self.pending_engine = Some(kind);
        self.rows.push(Row::new(JobRef::Direct(dl)));
    }

    /// Watch the engine download and take the next step when it is done.
    fn poll_engine(&mut self) {
        let Some(dl) = self.engine_job.clone() else {
            return;
        };
        let snapshot = dl.snapshot();
        match snapshot.status {
            Status::Completed => {
                let path = dl.path.lock().unwrap().clone();
                self.engine_job = None;
                let kind = self.pending_engine.take();
                // The engine file is not a user download: take its row away.
                let key = JobRef::Direct(dl.clone()).key();
                self.rows.retain(|row| row.job.key() != key);
                match kind {
                    Some(EngineKind::YtDlp) => {
                        let target = video_grabber::ytdlp_path();
                        if path != target && path.is_file() {
                            let _ = std::fs::remove_file(&target);
                            let _ = std::fs::rename(&path, &target);
                        }
                        match self.pending_after.take() {
                            Some(PendingAfter::Probe(url)) => self.start_video_probe(url),
                            Some(PendingAfter::Download(job, quality)) => {
                                self.start_video_job(job, quality)
                            }
                            None => {}
                        }
                    }
                    Some(EngineKind::Ffmpeg) => {
                        let extracted = video_grabber::extract_ffmpeg(&path);
                        let _ = std::fs::remove_file(&path);
                        match extracted {
                            Ok(_) => match self.pending_after.take() {
                                Some(PendingAfter::Download(job, quality)) => {
                                    self.start_video_job(job, quality)
                                }
                                Some(PendingAfter::Probe(url)) => self.start_video_probe(url),
                                None => {}
                            },
                            Err(err) => {
                                self.notice = Some(err);
                                self.pending_after = None;
                            }
                        }
                    }
                    None => {}
                }
            }
            Status::Failed => {
                if let Some(err) = snapshot.error {
                    self.notice = Some(format!("Engine download failed: {err}"));
                }
                self.engine_job = None;
                self.pending_engine = None;
                self.pending_after = None;
            }
            _ => {}
        }
    }

    /// Start the real transfer after the quality is known and FFmpeg is ready.
    fn request_video_job(&mut self, job: Arc<VideoJob>, quality: Quality) {
        self.show_video = false;
        if !video_grabber::ffmpeg_ready() {
            self.pending_after = Some(PendingAfter::Download(job, quality));
            self.prompt_ffmpeg = true;
            return;
        }
        job.set_force_single_mp4(false);
        self.start_video_job(job, quality);
    }

    fn start_video_job(&mut self, job: Arc<VideoJob>, quality: Quality) {
        self.show_video = false;
        self.video_probe = None;
        job.set_quality(quality);
        // Only add the row once, when the user clicks Start Download.
        let cookie = job.cookie_source.lock().unwrap().clone();
        video_grabber::start_download(job.clone(), quality, cookie);
        self.selected = Some(JobRef::Video(job.clone()));
        let new_ref = JobRef::Video(job.clone());
        if !self.rows.iter().any(|r| r.job.same(&new_ref)) {
            self.rows.push(Row::new(new_ref));
        }
    }

    fn set_target_dir(&mut self, dir: PathBuf) {
        let _ = std::fs::create_dir_all(&dir);
        self.target_dir = dir.display().to_string();
        self.downloader.dir = dir;
    }

    // -- top toolbar --------------------------------------------------------

    fn toolbar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let p = self.palette;
        ui.spacing_mut().item_spacing = egui::vec2(2.0, 2.0);
        ui.horizontal(|ui| {
            if toolbar_button(ui, Icon::Add, "Add URL", true, &p).clicked() {
                self.show_add = true;
                self.focus_url = true;
                self.url_input.clear();
                self.add_as_video = false;
            }

            let snap = self.selected.as_ref().map(|dl| dl.snapshot());
            let can_resume = snap
                .as_ref()
                .is_some_and(|s| matches!(s.status, Status::Paused | Status::Failed));
            let can_stop = snap
                .as_ref()
                .is_some_and(|s| matches!(s.status, Status::Downloading | Status::Checking));
            let has_selection = self.selected.is_some();
            let any_active = self.rows.iter().any(|row| {
                matches!(
                    row.job.snapshot().status,
                    Status::Downloading | Status::Checking
                )
            });
            let any_completed = self
                .rows
                .iter()
                .any(|row| row.job.snapshot().status == Status::Completed);

            if toolbar_button(ui, Icon::Play, "Resume", can_resume, &p).clicked() {
                if let Some(dl) = &self.selected {
                    actions.push(Action::Resume(dl.clone()));
                }
            }
            if toolbar_button(ui, Icon::Pause, "Stop", can_stop, &p).clicked() {
                if let Some(dl) = &self.selected {
                    actions.push(Action::Pause(dl.clone()));
                }
            }
            if toolbar_button(ui, Icon::StopAll, "Stop All", any_active, &p).clicked() {
                actions.push(Action::PauseAll);
            }
            if toolbar_button(ui, Icon::Delete, "Delete", has_selection, &p).clicked() {
                if let Some(dl) = &self.selected {
                    actions.push(Action::Remove(dl.clone()));
                }
            }
            if toolbar_button(ui, Icon::Folder, "Open Folder", true, &p).clicked() {
                actions.push(Action::OpenSaveFolder);
            }

            ui.add_space(8.0);
            ui.separator();
            if ui
                .add_enabled(any_completed, egui::Button::new("Clear Completed"))
                .clicked()
            {
                actions.push(Action::ClearCompleted);
            }
            if ui.button("Scheduler\u{2026}").clicked() {
                self.show_scheduler = true;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button(format!("Theme: {}", self.theme.label()), |ui| {
                    if ui
                        .selectable_label(self.theme == ThemeChoice::Classic, "Classic Light")
                        .clicked() {
                        self.theme = ThemeChoice::Classic;
                    }
                    if ui
                        .selectable_label(self.theme == ThemeChoice::Dark, "Dark Mode")
                        .clicked() {
                        self.theme = ThemeChoice::Dark;
                    }
                    if ui
                        .selectable_label(self.theme == ThemeChoice::System, "System")
                        .clicked() {
                        self.theme = ThemeChoice::System;
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new("The theme changes at once.")
                            .size(11.0)
                            .color(p.muted),
                    );
                });

                let current_limit = self.downloader.limiter().limit();
                let mut chosen_limit: Option<f64> = None;
                ui.menu_button(
                    format!("Speed Limit: {}", speed_limit_text(current_limit)),
                    |ui| {
                        for option in SPEED_LIMIT_OPTIONS {
                            let active = (option <= 0.0 && !current_limit.is_finite())
                                || (option > 0.0 && (current_limit - option).abs() < 1.0);
                            if ui
                                .selectable_label(active, speed_limit_text(option))
                                .clicked()
                            {
                                chosen_limit = Some(option);
                            }
                        }
                    },
                );
                if let Some(limit) = chosen_limit {
                    self.downloader.set_speed_limit(limit);
                }
            });
        });
    }


    // -- left category tree -------------------------------------------------

    fn category_tree(&mut self, ui: &mut egui::Ui, counts: &Counts) {
        let p = self.palette;
        ui.spacing_mut().item_spacing = egui::vec2(2.0, 2.0);
        ui.label(
            egui::RichText::new("Downloads")
                .strong()
                .size(13.0)
                .color(p.text),
        );
        ui.add_space(4.0);

        let main_items = [
            (Filter::All, Icon::All, "All Downloads", counts.all),
            (
                Filter::Unfinished,
                Icon::Clock,
                "Unfinished",
                counts.unfinished,
            ),
            (Filter::Finished, Icon::Check, "Finished", counts.finished),
        ];
        for (filter, icon, label, count) in main_items {
            if tree_item(ui, icon, label, count, self.filter == filter, &p, 2.0) {
                self.filter = filter;
            }
        }

        ui.add_space(12.0);
        ui.label(
            egui::RichText::new("Categories")
                .strong()
                .size(13.0)
                .color(p.text),
        );
        ui.add_space(4.0);

        let categories = [
            (Filter::Video, Icon::Video, "Video", counts.video),
            (Filter::Music, Icon::Music, "Music", counts.music),
            (Filter::Documents, Icon::Doc, "Documents", counts.documents),
            (Filter::Programs, Icon::Program, "Programs", counts.programs),
            (Filter::Other, Icon::Doc, "Other", counts.other),
        ];
        for (filter, icon, label, count) in categories {
            if tree_item(ui, icon, label, count, self.filter == filter, &p, 14.0) {
                self.filter = filter;
            }
        }
    }

    // -- table --------------------------------------------------------------

    fn table_header(&mut self, ui: &mut egui::Ui, width: f32) {
        let p = self.palette;
        let height = 26.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0, p.header);
        painter.line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            egui::Stroke::new(1.0, p.border),
        );

        let widths = column_widths(width);
        let headers: [(&str, Option<SortColumn>); 7] = [
            ("File Name", Some(SortColumn::Name)),
            ("Size", Some(SortColumn::Size)),
            ("Status", Some(SortColumn::Status)),
            ("Progress", Some(SortColumn::Progress)),
            ("Speed", Some(SortColumn::Speed)),
            ("Time Left", None),
            ("", None),
        ];

        let mut x = rect.left();
        for (index, (label, column)) in headers.iter().enumerate() {
            let cell =
                egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(widths[index], height));
            x += widths[index];
            let Some(column) = column else {
                continue;
            };
            let response = ui.interact(
                cell,
                egui::Id::unique(("table_header", index)),
                egui::Sense::click(),
            );
            if response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let arrow = if self.sort == *column {
                if self.ascending {
                    " \u{25b2}"
                } else {
                    " \u{25bc}"
                }
            } else {
                ""
            };
            painter.text(
                cell.left_center() + egui::vec2(6.0, 0.0),
                egui::Align2::LEFT_CENTER,
                format!("{label}{arrow}"),
                egui::FontId::proportional(12.0),
                if self.sort == *column { p.accent } else { p.text },
            );
            if response.clicked() {
                if self.sort == *column {
                    self.ascending = !self.ascending;
                } else {
                    self.sort = *column;
                    self.ascending = true;
                }
            }
        }
    }

    fn show_table(&mut self, ui: &mut egui::Ui, display: &[DisplayRow], actions: &mut Vec<Action>) {
        let p = self.palette;
        if display.is_empty() {
            ui.add_space(70.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new("No downloads in this category")
                        .size(15.0)
                        .color(p.muted),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Click Add URL to start a download.")
                        .size(12.0)
                        .color(p.muted),
                );
            });
            return;
        }

        let width = (ui.available_width() - 14.0).max(TABLE_MIN_WIDTH);
        self.table_header(ui, width);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(width);
                for (index, row) in display.iter().enumerate() {
                    let selected = self
                        .selected
                        .as_ref()
                        .is_some_and(|job| job.same(&row.job));
                    let events = table_row(ui, index, row, selected, &p, width);
                    if events.select {
                        actions.push(Action::Select(row.job.clone()));
                    }
                    if events.open_popup {
                        actions.push(Action::OpenPopup(row.job.clone()));
                    }
                    if events.pause {
                        actions.push(Action::Pause(row.job.clone()));
                    }
                    if events.resume {
                        actions.push(Action::Resume(row.job.clone()));
                    }
                    if events.remove {
                        actions.push(Action::Remove(row.job.clone()));
                    }
                    if events.open_file {
                        actions.push(Action::OpenFile(row.job.clone()));
                    }
                    if events.open_folder {
                        actions.push(Action::OpenFolder(row.job.clone()));
                    }
                }
            });
    }

    // -- progress popup -----------------------------------------------------

    fn show_popup(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(dl) = self.popup.clone() else {
            return;
        };
        let snapshot = dl.snapshot();
        let p = self.palette;
        let sampled = self
            .rows
            .iter()
            .find(|row| row.job.same(&dl))
            .map(|row| row.speed)
            .unwrap_or(0.0);
        let (speed, left) = match &dl {
            JobRef::Video(job) => {
                let eta = job.eta();
                let left = if eta.is_empty() {
                    "--".to_string()
                } else {
                    eta
                };
                (job.speed() as f64, left)
            }
            JobRef::Direct(_) => (sampled, time_left(&snapshot, sampled)),
        };

        let mut open = true;
        let mut close = false;
        egui::Window::new("SwiftChunk - Download Progress")
            .id(egui::Id::unique("progress_popup"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                ui.label(
                    egui::RichText::new(if snapshot.file_name.is_empty() {
                        "Resolving file name\u{2026}"
                    } else {
                        &snapshot.file_name
                    })
                    .strong()
                    .size(14.0),
                );
                ui.add_space(2.0);
                let color = match snapshot.status {
                    Status::Completed => p.green,
                    Status::Failed => p.red,
                    Status::Paused => p.muted,
                    _ => p.accent,
                };
                ui.label(
                    egui::RichText::new(dl_status_line(&snapshot))
                        .color(color)
                        .size(12.0),
                );
                ui.add_space(8.0);

                let bar = egui::Rect::from_min_size(
                    ui.cursor().min,
                    egui::vec2(ui.available_width(), 26.0),
                );
                ui.allocate_rect(bar, egui::Sense::hover());
                paint_chunk_bar(ui.painter(), bar, &snapshot, &p);
                if snapshot.total > 0 && snapshot.status != Status::Completed {
                    ui.painter().text(
                        bar.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{:.1}%", snapshot.fraction() * 100.0),
                        egui::FontId::proportional(12.0),
                        egui::Color32::WHITE,
                    );
                }
                ui.add_space(8.0);

                let size_text = if snapshot.total > 0 {
                    format!(
                        "{} of {}",
                        human_size(snapshot.downloaded),
                        human_size(snapshot.total)
                    )
                } else {
                    human_size(snapshot.downloaded)
                };
                egui::Grid::new("popup_details")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Downloaded:").color(p.muted).size(12.0));
                        ui.label(egui::RichText::new(size_text).size(12.0));
                        ui.end_row();
                        ui.label(egui::RichText::new("Speed:").color(p.muted).size(12.0));
                        ui.label(egui::RichText::new(human_speed(speed)).size(12.0));
                        ui.end_row();
                        ui.label(egui::RichText::new("Time left:").color(p.muted).size(12.0));
                        ui.label(egui::RichText::new(left).size(12.0));
                        ui.end_row();
                        ui.label(egui::RichText::new("Chunks:").color(p.muted).size(12.0));
                        ui.label(
                            egui::RichText::new(if snapshot.single_stream {
                                "1 stream (no resume support)".to_string()
                            } else {
                                format!("{}", snapshot.ranges.len().max(1))
                            })
                            .size(12.0),
                        );
                        ui.end_row();
                        ui.label(egui::RichText::new("Saved to:").color(p.muted).size(12.0));
                        ui.label(
                            egui::RichText::new(dl.dir().display().to_string())
                                .size(12.0)
                                .color(p.muted),
                        );
                        ui.end_row();
                        if let JobRef::Video(job) = &dl {
                            ui.label(egui::RichText::new("Format:").color(p.muted).size(12.0));
                            ui.label(
                                egui::RichText::new(job.quality().label()).size(12.0),
                            );
                            ui.end_row();
                        }
                    });

                // A web page came back instead of a file: offer the extractor.
                let html_error = snapshot
                    .error
                    .as_deref()
                    .is_some_and(|message| message.contains("HTML webpage"));
                if html_error {
                    ui.add_space(6.0);
                    if ui
                        .add(egui::Button::new("Download as Video (yt-dlp)"))
                        .clicked()
                    {
                        actions.push(Action::GrabVideo(dl.url_string()));
                        close = true;
                    }
                }

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    match snapshot.status {
                        Status::Paused | Status::Failed => {
                            if ui.button("Resume").clicked() {
                                actions.push(Action::Resume(dl.clone()));
                            }
                        }
                        Status::Downloading | Status::Checking => {
                            if ui.button("Pause").clicked() {
                                actions.push(Action::Pause(dl.clone()));
                            }
                        }
                        _ => {}
                    }
                    if ui.button("Open Folder").clicked() {
                        actions.push(Action::OpenFolder(dl.clone()));
                    }
                    if snapshot.status == Status::Completed && ui.button("Open File").clicked() {
                        actions.push(Action::OpenFile(dl.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if !open || close {
            self.popup = None;
        }
    }

    // -- video dialogs ------------------------------------------------------

    fn show_video_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_video {
            return;
        }
        let Some(job) = self.video_probe.clone() else {
            self.show_video = false;
            return;
        };
        let p = self.palette;
        let state = job.probe_state();
        let title = if job.title().is_empty() {
            job.url.clone()
        } else {
            job.title()
        };
        let duration = job
            .duration()
            .map(duration_text)
            .unwrap_or_else(|| "unknown".to_string());
        let heights = job.heights();
        let heights_text = heights
            .iter()
            .map(|height| format!("{height}p"))
            .collect::<Vec<_>>()
            .join(", ");
        let note = job.note();
        let has_ffmpeg = video_grabber::ffmpeg_ready();
        let combined = job.has_combined();
        // A choice needs FFmpeg when it merges streams, or when the page has
        // only separate streams and the quality must merge them.
        let missing = |quality: Quality| {
            (quality.needs_ffmpeg()
                || (!combined && matches!(quality, Quality::Video720 | Quality::Video480)))
                && !has_ffmpeg
        };

        let mut open = true;
        let mut close = false;
        let mut start = false;
        let mut quality = self.video_quality;
        egui::Window::new("Download video")
            .id(egui::Id::unique("video_dialog"))
            .collapsible(false)
            .resizable(false)
            .default_width(540.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(520.0);
                match state {
                    video_grabber::ProbeState::Ready => {
                        ui.label(egui::RichText::new(&title).strong().size(14.0));
                        ui.label(
                            egui::RichText::new(format!("Duration: {duration}"))
                                .size(12.0)
                                .color(p.muted),
                        );
                        ui.label(
                            egui::RichText::new(if heights_text.is_empty() {
                                "Available: every format the page offers".to_string()
                            } else {
                                format!("Video quality found: {heights_text}")
                            })
                            .size(11.0)
                            .color(p.muted),
                        );
                        ui.add_space(8.0);
                        // Cookie source selector
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Cookies:")
                                    .size(12.0)
                                    .color(p.muted),
                            );
                            ui.label(
                                egui::RichText::new(self.video_cookie.label())
                                    .size(12.0),
                            );
                            if ui.button("Choose cookies.txt\u{2026}").clicked() {
                                if let Some(file) = rfd::FileDialog::new()
                                    .set_title("Choose an exported cookies.txt file")
                                    .add_filter("cookies.txt", &["txt"])
                                    .pick_file()
                                {
                                    self.video_cookie = CookieSource::File(file);
                                }
                            }
                            if !matches!(self.video_cookie, CookieSource::None)
                                && ui.button("Clear").clicked()
                            {
                                self.video_cookie = CookieSource::None;
                            }
                        });
                    }
                    video_grabber::ProbeState::Failed => {
                        ui.label(egui::RichText::new(&note).color(p.red).size(12.0));
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(&note).size(12.0));
                        });
                    }
                }

                // Keep the quality presets and the Start Download button usable
                // even when the probe failed or is still loading.
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Quality / Format:")
                            .size(12.0)
                            .color(p.muted),
                    );
                    egui::ComboBox::from_id_salt("video_quality")
                        .width(320.0)
                        .selected_text(quality.label())
                        .show_ui(ui, |ui| {
                            for option in Quality::ALL {
                                let mut label = option.label().to_string();
                                if missing(option) {
                                    label.push_str(" - FFmpeg needed");
                                }
                                ui.selectable_value(&mut quality, option, label);
                            }
                        });
                });
                if missing(quality) {
                    ui.label(
                        egui::RichText::new(
                            "This choice needs FFmpeg.exe (~85 MB). It is downloaded one time.",
                        )
                        .size(11.0)
                        .color(p.muted),
                    );
                } else if state == video_grabber::ProbeState::Ready && !combined {
                    ui.label(
                        egui::RichText::new(
                            "This page has separate video and audio streams. Pick a quality that merges them.",
                        )
                        .size(11.0)
                        .color(p.muted),
                    );
                }

                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            true,
                            egui::Button::new(
                                egui::RichText::new("Start Download")
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(p.accent),
                        )
                        .clicked()
                    {
                        start = true;
                        // Apply the selected cookie source from the UI setting
                        if let Some(job) = self.video_probe.clone() {
                            job.set_quality(quality);
                            *job.cookie_source.lock().unwrap() = self.video_cookie.clone();
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });

        self.video_quality = quality;
        if start {
            self.request_video_job(job, quality);
        } else if close || !open {
            self.show_video = false;
            self.video_probe = None;
        }
    }

    /// Ask before a big one-time engine download.
    fn show_engine_prompts(&mut self, ctx: &egui::Context) {
        let p = self.palette;
        if self.prompt_ytdlp {
            let mut open = true;
            let mut yes = false;
            let mut no = false;
            egui::Window::new("Video Extractor")
                .id(egui::Id::unique("prompt_ytdlp"))
                .collapsible(false)
                .resizable(false)
                .default_width(480.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Video Extractor (yt-dlp.exe, {}) is required for video pages. Download once now?",
                            video_grabber::YTDLP_SIZE
                        ))
                        .size(13.0),
                    );
                    ui.label(
                        egui::RichText::new(
                            "It is saved to the engines folder next to SwiftChunk.exe.",
                        )
                        .size(11.0)
                        .color(p.muted),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Download now")
                                        .color(egui::Color32::WHITE),
                                )
                                .fill(p.accent),
                            )
                            .clicked()
                        {
                            yes = true;
                        }
                        if ui.button("Not now").clicked() {
                            no = true;
                        }
                    });
                });
            if yes {
                self.prompt_ytdlp = false;
                self.download_engine(EngineKind::YtDlp);
            } else if no || !open {
                self.prompt_ytdlp = false;
                self.pending_after = None;
            }
        }

        if self.prompt_ffmpeg {
            let mut open = true;
            let mut yes = false;
            let mut no = false;
            egui::Window::new("FFmpeg")
                .id(egui::Id::unique("prompt_ffmpeg"))
                .collapsible(false)
                .resizable(false)
                .default_width(480.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "FFmpeg (ffmpeg.exe, ~{}) is required to merge high-definition video and audio into a single MP4 file. Download it once now?",
                            video_grabber::FFMPEG_SIZE
                        ))
                        .size(13.0),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Download FFmpeg & Merge (Recommended)")
                                        .color(egui::Color32::WHITE),
                                )
                                .fill(p.accent),
                            )
                            .clicked()
                        {
                            yes = true;
                        }
                        if ui
                            .button("Skip (Download Single-Stream MP4 Only)")
                            .clicked()
                        {
                            no = true;
                        }
                    });
                });
            if yes {
                self.prompt_ffmpeg = false;
                if let Some(PendingAfter::Download(job, _)) = &self.pending_after {
                    job.set_force_single_mp4(false);
                }
                self.download_engine(EngineKind::Ffmpeg);
            } else if no || !open {
                self.prompt_ffmpeg = false;
                match self.pending_after.take() {
                    Some(PendingAfter::Download(job, quality)) => {
                        job.set_force_single_mp4(true);
                        self.start_video_job(job, quality);
                    }
                    Some(PendingAfter::Probe(url)) => {
                        self.video_probe = None;
                        self.show_video = true;
                        let _ = url;
                    }
                    None => {
                        if self.video_probe.is_some() {
                            self.show_video = true;
                        }
                    }
                }
            }
        }
    }

    // -- add URL dialog -----------------------------------------------------

    fn show_add_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.show_add {
            return;
        }
        let p = self.palette;
        let mut open = true;
        let mut start = false;
        let mut start_queued = false;
        egui::Window::new("Add new download")
            .id(egui::Id::unique("add_download"))
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                ui.label(egui::RichText::new("File URL:").size(12.0).color(p.muted));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.url_input)
                        .id_salt("url_input")
                        .hint_text("https://example.com/file.zip")
                        .desired_width(f32::INFINITY),
                );
                if self.focus_url {
                    edit.request_focus();
                    self.focus_url = false;
                }
                ui.horizontal(|ui| {
                    if ui.button("Paste").clicked() {
                        if let Some(text) = clipboard_text() {
                            self.url_input = text;
                            self.focus_url = true;
                        }
                    }
                    ui.label(
                        egui::RichText::new("Ctrl+V also works. Press Enter to start.")
                            .size(11.0)
                            .color(p.muted),
                    );
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Save to:").size(12.0).color(p.muted));
                    ui.label(egui::RichText::new(&self.target_dir).size(12.0));
                    if ui.button("Change\u{2026}").clicked() {
                        actions.push(Action::ChooseFolder);
                    }
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Connections:").size(12.0).color(p.muted));
                    for option in CHUNK_OPTIONS {
                        ui.selectable_value(&mut self.chunks, option, option.to_string());
                    }
                });
                ui.add_space(6.0);
                ui.checkbox(
                    &mut self.add_as_video,
                    "Download as Video (yt-dlp)",
                );
                ui.label(
                    egui::RichText::new(
                        "Video pages (YouTube, TikTok, and more) are detected automatically.",
                    )
                    .size(11.0)
                    .color(p.muted),
                );
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .add(egui::Button::new(
                            egui::RichText::new("Start Download").color(egui::Color32::WHITE),
                        )
                        .fill(p.accent))
                        .clicked()
                        || (enter && edit.has_focus())
                    {
                        start = true;
                    }
                    if ui.button("Download Later (Queue)").clicked() {
                        start_queued = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.show_add = false;
                    }
                });
            });

        if start && self.add_download(false) {
            self.show_add = false;
        }
        if start_queued && self.add_download(true) {
            self.show_add = false;
        }
        if !open {
            self.show_add = false;
        }
    }

    // -- scheduler dialog ---------------------------------------------------

    fn show_scheduler_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_scheduler {
            return;
        }
        let p = self.palette;
        let mut open = true;
        let mut close = false;
        egui::Window::new("Scheduler")
            .id(egui::Id::unique("scheduler_dialog"))
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.checkbox(&mut self.schedule.enabled, "Enable Schedule");
                ui.label(
                    egui::RichText::new(
                        "Queued downloads start at this time. Use Download Later (Queue) in the Add dialog.",
                    )
                    .size(11.0)
                    .color(p.muted),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Start at:").size(12.0).color(p.muted));
                    ui.add(
                        egui::DragValue::new(&mut self.schedule.start_hour)
                            .range(0..=23)
                            .speed(0.2),
                    );
                    ui.label(":");
                    ui.add(
                        egui::DragValue::new(&mut self.schedule.start_minute)
                            .range(0..=59)
                            .speed(0.2),
                    );
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.schedule.has_stop, "Stop at:");
                    ui.add_enabled(
                        self.schedule.has_stop,
                        egui::DragValue::new(&mut self.schedule.stop_hour)
                            .range(0..=23)
                            .speed(0.2),
                    );
                    ui.label(":");
                    ui.add_enabled(
                        self.schedule.has_stop,
                        egui::DragValue::new(&mut self.schedule.stop_minute)
                            .range(0..=59)
                            .speed(0.2),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Max downloads at once:")
                            .size(12.0)
                            .color(p.muted),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.schedule.max_simultaneous)
                            .range(1..=64),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("When queue finishes:")
                            .size(12.0)
                            .color(p.muted),
                    );
                    egui::ComboBox::from_id_salt("after_queue")
                        .selected_text(self.schedule.after_queue.label())
                        .show_ui(ui, |ui| {
                            for option in AfterQueue::ALL {
                                ui.selectable_value(
                                    &mut self.schedule.after_queue,
                                    option,
                                    option.label(),
                                );
                            }
                        });
                });
                if self.schedule.after_queue == AfterQueue::Shutdown {
                    ui.label(
                        egui::RichText::new("Shutdown PC runs 30 seconds after the queue ends.")
                            .size(11.0)
                            .color(p.muted),
                    );
                }
                ui.add_space(10.0);
                ui.separator();
                if ui.button("Close").clicked() {
                    close = true;
                }
            });
        if !open || close {
            self.show_scheduler = false;
        }
        if self.schedule != *self.scheduler.schedule() {
            self.scheduler.set_schedule(self.schedule.clone());
        }
    }
}

/// Run the post-queue shell command without a console window.
fn run_finish_command(command: Option<&str>) {
    let Some(command) = command else {
        return;
    };
    let mut parts = command.split_whitespace();
    let Some(program) = parts.next() else {
        return;
    };
    let args: Vec<&str> = parts.collect();
    #[cfg(target_os = "windows")]
    {
        let mut cmd = hidden_command(program);
        cmd.args(&args);
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = Command::new(program).args(&args).spawn();
    }
}

impl eframe::App for SwiftchunkApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Wake up regularly so browser bridge requests are handled even when
        // the window has no mouse or keyboard input.
        ctx.request_repaint_after(Duration::from_millis(250));

        // Theme switch takes effect right away.
        let dark = match self.theme {
            ThemeChoice::Classic => false,
            ThemeChoice::Dark => true,
            ThemeChoice::System => ctx.system_theme() == Some(egui::Theme::Dark),
        };
        if dark != self.dark || self.theme != self.applied_theme {
            self.dark = dark;
            self.applied_theme = self.theme;
            self.palette = if dark { Palette::dark() } else { Palette::classic() };
            apply_visuals(&ctx, &self.palette, dark);
        }

        let mut actions: Vec<Action> = Vec::new();
        self.poll_engine();
        self.drain_bridge_requests();
        self.tick_scheduler();

        // Snapshot every download once per frame.
        let mut counts = Counts::default();
        for row in &mut self.rows {
            let snapshot = row.job.snapshot();
            row.tick(&snapshot);
            if row.last_status != Some(snapshot.status) {
                row.last_status = Some(snapshot.status);
                if let JobRef::Direct(dl) = &row.job {
                    if matches!(
                        snapshot.status,
                        Status::Paused | Status::Completed | Status::Failed
                    ) {
                        dl.persist(snapshot.status == Status::Paused);
                    }
                }
            }
            counts.add(&snapshot);
        }

        let mut display: Vec<DisplayRow> = self
            .rows
            .iter()
            .filter_map(|row| {
                let mut snapshot = row.job.snapshot();
                if row.queued {
                    snapshot.status = Status::Paused;
                    snapshot.note = Some("Queued for schedule".to_string());
                }
                if matches_filter(self.filter, &snapshot) {
                    Some(DisplayRow {
                        job: row.job.clone(),
                        snapshot,
                        speed: row.speed,
                    })
                } else {
                    None
                }
            })
            .collect();

        let column = self.sort;
        let ascending = self.ascending;
        display.sort_by(|a, b| {
            let order = match column {
                SortColumn::Name => a
                    .snapshot
                    .file_name
                    .to_lowercase()
                    .cmp(&b.snapshot.file_name.to_lowercase()),
                SortColumn::Size => a.snapshot.total.cmp(&b.snapshot.total),
                SortColumn::Status => {
                    status_rank(a.snapshot.status).cmp(&status_rank(b.snapshot.status))
                }
                SortColumn::Progress => a
                    .snapshot
                    .fraction()
                    .partial_cmp(&b.snapshot.fraction())
                    .unwrap_or(Ordering::Equal),
                SortColumn::Speed => a
                    .speed
                    .partial_cmp(&b.speed)
                    .unwrap_or(Ordering::Equal),
            };
            if ascending {
                order
            } else {
                order.reverse()
            }
        });

        egui::Panel::top("toolbar")
            .frame(
                egui::Frame::new()
                    .fill(self.palette.header)
                    .inner_margin(egui::Margin::symmetric(6, 4)),
            )
            .show(ui, |ui| {
                self.toolbar(ui, &mut actions);
            });

        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(self.palette.header)
                    .inner_margin(egui::Margin::symmetric(10, 5)),
            )
            .show(ui, |ui| {
                let active = self.rows.iter().filter(|row| {
                    matches!(
                        row.job.snapshot().status,
                        Status::Downloading | Status::Checking
                    )
                }).count();
                let total_speed: f64 = self
                    .rows
                    .iter()
                    .filter(|row| {
                        matches!(
                            row.job.snapshot().status,
                            Status::Downloading | Status::Checking
                        )
                    })
                    .map(|row| row.speed)
                    .sum();
                ui.horizontal(|ui| {
                    let p = self.palette;
                    ui.label(
                        egui::RichText::new(format!("{} downloads", self.rows.len()))
                            .size(11.0)
                            .color(p.muted),
                    );
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("{active} active"))
                            .size(11.0)
                            .color(p.muted),
                    );
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("Total speed: {}", human_speed(total_speed)))
                            .size(11.0)
                            .color(p.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("Saving to {}", self.target_dir))
                                .size(11.0)
                                .color(p.muted),
                        );
                        ui.separator();
                        ui.label(
                            egui::RichText::new(format!(
                                "🌐 Browser Bridge: Active (Port {})",
                                self.bridge_address.port()
                            ))
                            .size(11.0)
                            .color(p.green),
                        );
                        if let Some(schedule_text) =
                            self.scheduler.status_text(&chrono::Local::now())
                        {
                            ui.separator();
                            ui.label(
                                egui::RichText::new(schedule_text)
                                    .size(11.0)
                                    .color(p.accent),
                            );
                        }
                        if let Some(notice) = &self.notice {
                            ui.label(
                                egui::RichText::new(notice)
                                    .size(11.0)
                                    .color(p.red),
                            );
                        } else if video_grabber::ytdlp_ready() {
                            let updated = if video_grabber::ffmpeg_ready() {
                                "Video extractor ready (yt-dlp + FFmpeg)"
                            } else {
                                "Video extractor ready (yt-dlp)"
                            };
                            ui.label(egui::RichText::new(updated).size(11.0).color(p.green));
                        }
                    });
                });
            });

        egui::Panel::left("categories")
            .exact_size(196.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(self.palette.surface)
                    .inner_margin(egui::Margin::symmetric(8, 10)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.category_tree(ui, &counts);
                    });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(self.palette.surface)
                    .inner_margin(egui::Margin::symmetric(4, 4)),
            )
            .show(ui, |ui| {
                self.show_table(ui, &display, &mut actions);
            });

        self.show_popup(&ctx, &mut actions);
        self.show_add_dialog(&ctx, &mut actions);
        self.show_video_dialog(&ctx);
        self.show_engine_prompts(&ctx);
        self.show_scheduler_dialog(&ctx);

        // Apply queued actions.
        for action in actions {
            match action {
                Action::Select(job) => self.selected = Some(job),
                Action::OpenPopup(job) => self.popup = Some(job),
                Action::Pause(job) => job.pause(),
                Action::Resume(job) => {
                    for row in &mut self.rows {
                        if row.job.same(&job) {
                            row.queued = false;
                        }
                    }
                    if let JobRef::Direct(dl) = &job {
                        if dl.snapshot().status == Status::Failed {
                            dl.refresh(&self.downloader, &dl.url(), dl.chunk_count());
                        }
                    }
                    job.resume(&self.downloader);
                }
                Action::PauseAll => {
                    for row in &self.rows {
                        row.job.pause();
                    }
                }
                Action::Remove(job) => {
                    if self.selected.as_ref().is_some_and(|s| s.same(&job)) {
                        self.selected = None;
                    }
                    if self.popup.as_ref().is_some_and(|s| s.same(&job)) {
                        self.popup = None;
                    }
                    self.rows.retain(|row| !row.job.same(&job));
                    let path_key = job.path().display().to_string();
                    if !path_key.is_empty() {
                        let mut history = downloader::load_history();
                        history.retain(|entry| entry.path != path_key);
                        downloader::save_history(&history);
                    }
                    job.remove(&self.downloader);
                }
                Action::OpenFile(job) => {
                    let path = job.path();
                    if path.is_file() {
                        open_file(&path);
                    }
                }
                Action::OpenFolder(job) => {
                    let path = job.path();
                    if job.snapshot().status == Status::Completed && path.is_file() {
                        open_folder(&path, true);
                    } else {
                        open_folder(&job.dir(), false);
                    }
                }
                Action::GrabVideo(url) => self.begin_video(url),
                Action::OpenSaveFolder => open_folder(Path::new(&self.target_dir), false),
                Action::ChooseFolder => {
                    let start = PathBuf::from(&self.target_dir);
                    if let Some(dir) = pick_folder(&start) {
                        self.set_target_dir(dir);
                    }
                }
                Action::ClearCompleted => {
                    if let Some(selected) = &self.selected {
                        if selected.snapshot().status == Status::Completed {
                            self.selected = None;
                        }
                    }
                    if let Some(popup) = &self.popup {
                        if popup.snapshot().status == Status::Completed {
                            self.popup = None;
                        }
                    }
                    self.rows
                        .retain(|row| row.job.snapshot().status != Status::Completed);
                    let mut history = downloader::load_history();
                    history.retain(|entry| entry.status != "Completed");
                    downloader::save_history(&history);
                }
            }
        }

        let busy = self.rows.iter().any(|row| {
            matches!(
                row.job.snapshot().status,
                Status::Checking | Status::Downloading
            )
        });
        if busy || self.popup.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1120.0, 680.0])
            .with_min_inner_size([900.0, 480.0])
            .with_title("SwiftChunk"),
        ..Default::default()
    };

    eframe::run_native(
        "SwiftChunk",
        options,
        Box::new(|cc| {
            apply_visuals(&cc.egui_ctx, &Palette::classic(), false);
            let app = SwiftchunkApp::default();
            // Keep yt-dlp current without a console window or a blocked start.
            video_grabber::spawn_auto_update();
            Ok(Box::new(app))
        }),
    )
}
#[cfg(test)]
mod bridge_tests {
    use super::bridge::{start_bridge, start_bridge_on, DownloadRequest};
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::time::Duration;

    /// A port that nothing is listening on right now.
    fn free_port() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind temp");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);
        addr
    }

    fn connect(addr: std::net::SocketAddr) -> std::net::TcpStream {
        let stream = std::net::TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        stream
    }

    fn request(addr: std::net::SocketAddr, raw: &str) -> String {
        let mut stream = connect(addr);
        stream.write_all(raw.as_bytes()).expect("write");
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn second_bridge_on_the_same_port_does_not_panic() {
        // Bind the port once, then start a second bridge on it. It must return
        // the same address instead of panicking.
        let queue: Arc<std::sync::Mutex<Vec<DownloadRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let port = free_port();
        let _first = start_bridge_on(queue.clone(), port);
        let second = start_bridge_on(queue.clone(), port);
        assert_eq!(second, port);

        // The first bridge still answers, so the browser gets a response.
        let text = request(port, "GET /ping HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(text.contains("200"), "{text}");
        assert!(text.contains("SwiftChunk"), "{text}");
    }

    #[test]
    fn download_request_is_queued() {
        let queue: Arc<std::sync::Mutex<Vec<DownloadRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = start_bridge_on(queue.clone(), free_port());
        let body = r#"{"url":"https://example.com/f.bin","filename":"f.bin"}"#;
        let raw = format!(
            "POST /download HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let text = request(addr, &raw);
        assert!(text.contains("received"), "{text}");
        let queued = queue.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].url, "https://example.com/f.bin");
    }

    #[test]
    fn bad_json_gets_an_error_response() {
        let queue: Arc<std::sync::Mutex<Vec<DownloadRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = start_bridge_on(queue.clone(), free_port());
        let body = "not json";
        let raw = format!(
            "POST /download HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let text = request(addr, &raw);
        assert!(text.contains("invalid json"), "{text}");
        assert!(queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn unknown_path_gets_404() {
        let queue: Arc<std::sync::Mutex<Vec<DownloadRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = start_bridge_on(queue.clone(), free_port());
        let text = request(addr, "GET /nope HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(text.contains("404"), "{text}");
    }

    #[test]
    fn the_default_bridge_binds_16800() {
        // The app entry point uses this. A second call must not panic.
        let queue: Arc<std::sync::Mutex<Vec<DownloadRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let first = start_bridge(queue.clone());
        assert_eq!(first.to_string(), "127.0.0.1:16800");
        let second = start_bridge(queue.clone());
        assert_eq!(second, first);
    }
}

#[cfg(test)]
mod e2e_tests {
    use super::downloader::Downloader;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// A tiny HTTP server that serves one file and counts requests.
    struct Server {
        url: String,
        dir: PathBuf,
        handle: thread::JoinHandle<()>,
        requests: Arc<AtomicU64>,
    }

    impl Server {
        fn start(name: &str, body: Vec<u8>) -> Self {
            let dir = std::env::temp_dir().join(format!("swiftchunk_e2e_{}_{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let path = dir.join("file.bin");
            std::fs::write(&path, &body).expect("write body");
            let size = body.len() as u64;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let requests = Arc::new(AtomicU64::new(0));
            let counter = requests.clone();
            let dir_for_thread = dir.clone();

            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut buf = [0u8; 1024];
                    if stream.read(&mut buf).is_err() {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&buf);
                    counter.fetch_add(1, Ordering::SeqCst);

                    let range = text
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|line| line.split_once('='))
                        .map(|(_, value)| value.trim().to_string());

                    let (status, headers, payload): (&str, String, Vec<u8>) = match range {
                        Some(spec) => {
                            let (start, end) = spec.split_once('-').unwrap_or(("0", ""));
                            let start: u64 = start.parse().unwrap_or(0);
                            let end: u64 = if end.is_empty() {
                                size - 1
                            } else {
                                end.parse().unwrap_or(size - 1)
                            };
                            if start >= size {
                                (
                                    "416",
                                    format!("Content-Range: bytes */{size}\r\nContent-Length: 0\r\n"),
                                    Vec::new(),
                                )
                            } else {
                                let data = std::fs::read(&dir_for_thread.join("file.bin"))
                                    .unwrap_or_else(|_| Vec::new());
                                let end = end.min(size - 1);
                                let mut chunk = Vec::new();
                                chunk.extend_from_slice(&data[start as usize..=end as usize]);
                                (
                                    "206",
                                    format!(
                                        "Content-Range: bytes {start}-{end}/{size}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n",
                                        chunk.len()
                                    ),
                                    chunk,
                                )
                            }
                        }
                        None => (
                            "200",
                            format!(
                                "Accept-Ranges: bytes\r\nContent-Length: {size}\r\nContent-Type: application/octet-stream\r\n"
                            ),
                            body.clone(),
                        ),
                    };

                    let head = format!("HTTP/1.1 {status} OK\r\n{headers}Connection: close\r\n\r\n");
                    let mut response = head.into_bytes();
                    response.extend_from_slice(&payload);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                }
            });

            Self {
                url: format!("http://{addr}/file.bin"),
                dir,
                handle,
                requests,
            }
        }

        fn requests(&self) -> u64 {
            self.requests.load(Ordering::SeqCst)
        }
    }

    fn wait_done(dl: &Arc<super::downloader::Download>, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            let snapshot = dl.snapshot();
            if !matches!(
                snapshot.status,
                super::downloader::Status::Checking | super::downloader::Status::Downloading
            ) {
                // Completed or Failed: either way the download settled.
                return snapshot.status == super::downloader::Status::Completed;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn downloads_odd_sizes_with_sixteen_chunks() {
        for size in [1u64, 2, 3, 7, 63, 65, 1000, 4093, 65537] {
            let body: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let server = Server::start(&format!("size{size}"), body.clone());
            let downloader = Downloader::new();
            let dl = downloader.start(&server.url, 16);
            assert!(
                wait_done(&dl, Duration::from_secs(30)),
                "size {size} did not finish"
            );
            let snapshot = dl.snapshot();
            assert_eq!(snapshot.status, super::downloader::Status::Completed, "size {size}");
            assert_eq!(snapshot.total, size, "size {size} total");
            assert_eq!(snapshot.downloaded, size, "size {size} downloaded");

            // The bytes on disk must match the bytes served, in order.
            let path = dl.path.lock().unwrap().clone();
            assert!(path.is_file(), "size {size}: file missing");
            let on_disk = std::fs::read(&path).expect("read file");
            assert_eq!(on_disk.len() as u64, size, "size {size} length");
            assert_eq!(on_disk, body, "size {size} content differs");

            // Each chunk is a separate request, so a 16-chunk download
            // must ask the server more than once.
            assert!(server.requests() > 1, "size {size}: no ranged requests");
            let _ = std::fs::remove_dir_all(&server.dir);
        }
    }

    #[test]
    fn a_zero_byte_server_is_reported_as_a_failure() {
        let server = Server::start("zero", Vec::new());
        let downloader = Downloader::new();
        let dl = downloader.start(&server.url, 16);
        // A 0-byte server must fail the download instead of hanging.
        let start = std::time::Instant::now();
        loop {
            let snapshot = dl.snapshot();
            if !matches!(
                snapshot.status,
                super::downloader::Status::Checking | super::downloader::Status::Downloading
            ) {
                assert_eq!(
                    snapshot.status,
                    super::downloader::Status::Failed,
                    "zero-byte download must fail, got {:?}",
                    snapshot.status
                );
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "zero-byte download took too long"
                );
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "zero-byte download did not settle"
            );
            thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&server.dir);
        // The server thread exits when its listener is dropped, which happens
        // when the test ends, so it does not need a join here.
        drop(server.handle);
    }
}
