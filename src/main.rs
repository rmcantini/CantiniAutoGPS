// Release builds on Windows are GUI programs: no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod batch;
mod exif_read;
mod exiftool;
mod tagger;
#[cfg(test)]
mod testutil;
mod track;

use eframe::egui::{self, Color32, RichText};
use rfd::FileDialog;
use exiftool::ExifTool;
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tagger::{Options, Outcome, PhotoInfo};
use track::{Placement, Track};

const ROW_HEIGHT: f32 = 24.0;

/// winit's Wayland backend can't receive files dragged in from other apps, while its X11
/// backend can. So when XWayland is available we use it; `CANTINI_WAYLAND=1` keeps native
/// Wayland (drag and drop then won't work, but the Add buttons still do).
#[cfg(target_os = "linux")]
fn prefer_x11_for_drag_and_drop() {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if set("DISPLAY") && (set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET")) && !set("CANTINI_WAYLAND") {
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
    }
}

fn main() -> eframe::Result<()> {
    #[cfg(target_os = "linux")]
    prefer_x11_for_drag_and_drop(); // must run before the window system is initialised

    if std::env::args().any(|a| a == "--check-exiftool") {
        match exiftool::find_exiftool() {
            Some(t) => println!("{}", t.describe()),
            None => println!("ExifTool not found"),
        }
        return Ok(());
    }
    let icon = image::load_from_memory(include_bytes!("../icons/512x512.png"))
        .expect("Failed to load icon")
        .to_rgba8();
    let (width, height) = icon.dimensions();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([720.0, 740.0])
            .with_min_inner_size([600.0, 560.0])
            .with_title("CantiniAutoGPS")
            .with_app_id("cantini-autogps") // matches the Linux .desktop file
            .with_drag_and_drop(true)
            .with_icon(egui::IconData {
                rgba: icon.into_raw(),
                width,
                height,
            }),
        ..Default::default()
    };

    eframe::run_native(
        "CantiniAutoGPS",
        options,
        Box::new(|cc| Ok(Box::new(GeoTagApp::new(cc)))),
    )
}

// ------------------------------------------------------------------ styling

fn accent(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(10, 132, 255) // systemBlue (dark)
    } else {
        Color32::from_rgb(0, 122, 255) // systemBlue (light)
    }
}

fn setup_style(ctx: &egui::Context) {
    // Use the system font (San Francisco on macOS, Segoe UI on Windows) when available; egui's defaults remain as fallback.
    let mut fonts = egui::FontDefinitions::default();
    let system_font = ["/System/Library/Fonts/SFNS.ttf", r"C:\Windows\Fonts\segoeui.ttf"]
        .iter()
        .find_map(|p| std::fs::read(p).ok());
    if let Some(bytes) = system_font {
        fonts
            .font_data
            .insert("sf".into(), egui::FontData::from_owned(bytes));
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .insert(0, "sf".into());
    }
    ctx.set_fonts(fonts);

    for (theme, dark) in [(egui::Theme::Light, false), (egui::Theme::Dark, true)] {
        ctx.style_mut_of(theme, |style| {
            use egui::{FontFamily::Proportional, FontId, TextStyle};
            style.text_styles = [
                (TextStyle::Heading, FontId::new(20.0, Proportional)),
                (TextStyle::Body, FontId::new(13.0, Proportional)),
                (TextStyle::Button, FontId::new(13.0, Proportional)),
                (TextStyle::Small, FontId::new(11.0, Proportional)),
                (TextStyle::Monospace, FontId::new(12.0, egui::FontFamily::Monospace)),
            ]
            .into();
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 5.0);
            style.spacing.interact_size.y = 24.0;

            let v = &mut style.visuals;
            v.panel_fill = if dark {
                Color32::from_rgb(30, 30, 30)
            } else {
                Color32::from_rgb(246, 246, 246)
            };
            v.selection.bg_fill = accent(dark);
            v.hyperlink_color = accent(dark);
            let r = egui::Rounding::same(6.0);
            v.widgets.noninteractive.rounding = r;
            v.widgets.inactive.rounding = r;
            v.widgets.hovered.rounding = r;
            v.widgets.active.rounding = r;
            v.widgets.open.rounding = r;
            v.window_rounding = egui::Rounding::same(10.0);
        });
    }
}

fn secondary(text: impl Into<String>) -> RichText {
    RichText::new(text).small().weak()
}

/// A grouped section: heading above a rounded container, as in macOS settings panes.
fn section<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.label(RichText::new(title).strong());
    let dark = ui.visuals().dark_mode;
    egui::Frame::none()
        .fill(if dark { Color32::from_rgb(44, 44, 46) } else { Color32::WHITE })
        .stroke(egui::Stroke::new(0.5_f32, ui.visuals().widgets.noninteractive.bg_stroke.color))
        .rounding(10.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

// ---------------------------------------------------------------------- app

/// Workers ask for a repaint at most this often, so thousands of results don't mean
/// thousands of frames.
const REPAINT_EVERY: Duration = Duration::from_millis(100);
const LOG_CAP: usize = 500;

enum Msg {
    /// Folders expanded and GPX files read (off the UI thread).
    Added { tracks: Vec<GpxEntry>, photos: Vec<PathBuf>, log: Vec<String>, cancel: Arc<AtomicBool> },
    Scanned(PhotoInfo),
    ScanDone,
    Result(usize, Outcome),
    Finished { cancelled: bool },
}

struct PhotoRow {
    info: PhotoInfo,
    outcome: Option<Outcome>,
}

struct GpxEntry {
    path: PathBuf,
    track: Track,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Reading,
    Tagging,
}

struct Progress {
    phase: Phase,
    done: usize,
    total: usize,
    started: Instant,
}

impl Progress {
    fn new(phase: Phase, total: usize) -> Self {
        Progress { phase, done: 0, total, started: Instant::now() }
    }

    /// Photos per second after `elapsed`.
    fn rate_at(&self, elapsed: Duration) -> f64 {
        self.done as f64 / elapsed.as_secs_f64().max(1e-9)
    }

    /// Time left at the current rate; `None` until there is a rate.
    fn eta_at(&self, elapsed: Duration) -> Option<Duration> {
        let rate = self.rate_at(elapsed);
        (self.done > 0 && rate > 0.0)
            .then(|| Duration::from_secs_f64(self.total.saturating_sub(self.done) as f64 / rate))
    }

    fn text(&self) -> String {
        let elapsed = self.started.elapsed();
        let mut s = format!("{} of {}", self.done, self.total);
        if let Some(eta) = self.eta_at(elapsed).filter(|_| elapsed.as_secs_f64() > 1.0) {
            s.push_str(&format!(
                " · {:.1}/s · about {} left",
                self.rate_at(elapsed),
                tagger::human_duration(eta.as_secs() as i64 + 1)
            ));
        }
        s
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Tagged,
    Approximate,
    NoMatch,
    Failed,
    HasGps,
    NoTime,
}

impl Filter {
    const ALL: [Filter; 7] = [
        Filter::All,
        Filter::Tagged,
        Filter::Approximate,
        Filter::NoMatch,
        Filter::Failed,
        Filter::HasGps,
        Filter::NoTime,
    ];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Tagged => "Tagged",
            Filter::Approximate => "Approximate",
            Filter::NoMatch => "No match",
            Filter::Failed => "Failed",
            Filter::HasGps => "Already had GPS",
            Filter::NoTime => "No capture time",
        }
    }

    fn matches(self, row: &PhotoRow) -> bool {
        let o = row.outcome.as_ref();
        match self {
            Filter::All => true,
            Filter::Tagged => o == Some(&Outcome::Tagged),
            Filter::Approximate => matches!(o, Some(Outcome::Approximate { .. })),
            Filter::NoMatch => matches!(o, Some(Outcome::NoMatch(_))),
            Filter::Failed => matches!(o, Some(Outcome::Failed(_))),
            Filter::HasGps => match o {
                Some(o) => *o == Outcome::AlreadyHasGps,
                None => row.info.has_gps && row.info.local_time.is_some(),
            },
            Filter::NoTime => match o {
                Some(o) => *o == Outcome::NoCaptureTime,
                None => row.info.local_time.is_none(),
            },
        }
    }
}

/// Problems only, newest last, at most [`LOG_CAP`] lines.
#[derive(Default)]
struct Log {
    lines: VecDeque<String>,
}

impl Log {
    fn push(&mut self, line: String) {
        if self.lines.len() == LOG_CAP {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }
}

impl PhotoRow {
    /// Records a tagging result; a photo that now has a location counts as having GPS, so a
    /// second run with "Replace" off leaves it alone.
    fn apply(&mut self, outcome: Outcome) {
        if matches!(outcome, Outcome::Tagged | Outcome::Approximate { .. }) {
            self.info.has_gps = true;
        }
        self.outcome = Some(outcome);
    }
}

/// One cancel flag per add request: Cancel stops every read in progress, and a later add
/// gets a fresh flag even if an earlier read hasn't finished yet.
#[derive(Default)]
struct ScanCancels {
    flags: Vec<Arc<AtomicBool>>,
}

impl ScanCancels {
    fn new_flag(&mut self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.flags.push(flag.clone());
        flag
    }

    fn cancel_all(&self) {
        self.flags.iter().for_each(|f| f.store(true, Ordering::Relaxed));
    }

    /// Forgets finished requests once nothing is being read.
    fn clear(&mut self) {
        self.flags.clear();
    }
}

/// What the current settings predict for the loaded photos.
struct Coverage {
    exact: usize,
    approximate: usize,
    no_match: usize,
    photo_span: (i64, i64),
    track_span: (i64, i64),
}

type CoverageKey = (String, i64, i64, u64);

struct GeoTagApp {
    exiftool: Option<ExifTool>,
    photos: Vec<PhotoRow>,
    /// Every photo path in the list or being read, to skip duplicates.
    known: HashSet<PathBuf>,
    tracks: Vec<GpxEntry>,
    merged: Track,
    timezones: Vec<String>,
    tz: String,
    tz_auto: bool,
    tz_detected: bool,
    drift_secs: i64,
    keep_backup: bool,
    replace_gps: bool,
    snap_secs: i64,
    last_dir: Option<PathBuf>,

    log: Log,
    /// Add requests still being expanded or read.
    scanning: usize,
    running: bool,
    progress: Option<Progress>,
    /// Set after a run; `true` if it was cancelled.
    summary: Option<bool>,
    cancel: Arc<AtomicBool>,
    scan_cancels: ScanCancels,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    filter: Filter,
    /// Rows shown under the current filter, and per-filter counts; rebuilt when `version` moves.
    visible: Vec<usize>,
    counts: [usize; 7],
    version: u64,
    view_version: u64,
    coverage: Option<(CoverageKey, Option<Coverage>)>,
}

impl GeoTagApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_style(&cc.egui_ctx);
        let get = |k: &str| cc.storage.and_then(|s| s.get_string(k));
        let mut timezones: Vec<String> = (-12..=12).map(|h| format!("{h:+03}:00")).collect();
        timezones[12] = "+00:00".into();
        let tz = get("tz")
            .filter(|t| tagger::parse_offset(t).is_some())
            .unwrap_or_else(|| "+00:00".into());
        if !timezones.contains(&tz) {
            timezones.push(tz.clone());
        }
        let (tx, rx) = channel();
        let exiftool = exiftool::find_exiftool();
        let mut log = Log::default();
        if exiftool.is_none() {
            log.push("ExifTool was not found.".into());
        }
        Self {
            exiftool,
            photos: Vec::new(),
            known: HashSet::new(),
            tracks: Vec::new(),
            merged: Track::default(),
            timezones,
            tz,
            tz_auto: true,
            tz_detected: false,
            drift_secs: 0,
            keep_backup: get("keep_backup").map(|v| v != "false").unwrap_or(true),
            replace_gps: get("replace_gps").map(|v| v == "true").unwrap_or(false),
            snap_secs: get("snap_secs").and_then(|v| v.parse().ok()).unwrap_or(7200),
            last_dir: get("last_dir").map(PathBuf::from).filter(|p| p.is_dir()),
            log,
            scanning: 0,
            running: false,
            progress: None,
            summary: None,
            cancel: Arc::new(AtomicBool::new(false)),
            scan_cancels: ScanCancels::default(),
            tx,
            rx,
            filter: Filter::All,
            visible: Vec::new(),
            counts: [0; 7],
            version: 1,
            view_version: 0,
            coverage: None,
        }
    }

    /// Expands folders and reads GPX files on a background thread; photos are then read
    /// in parallel by `batch::scan`.
    fn add_paths(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let cancel = self.scan_cancels.new_flag();
        self.scanning += 1;
        self.summary = None;
        let loaded: Vec<PathBuf> = self.tracks.iter().map(|t| t.path.clone()).collect();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        thread::spawn(move || {
            let (gpx, rest): (Vec<_>, Vec<_>) =
                tagger::expand_dirs(paths).into_iter().partition(|p| tagger::is_gpx(p));
            let mut log = Vec::new();
            let mut tracks = Vec::new();
            for g in gpx.into_iter().filter(|g| !loaded.contains(g)) {
                match track::load_gpx(&g) {
                    Some(track) => tracks.push(GpxEntry { path: g, track }),
                    None => log.push(format!("No timestamps found in {}", g.display())),
                }
            }
            let photos = rest.into_iter().filter(|p| tagger::is_photo(p)).collect();
            let _ = tx.send(Msg::Added { tracks, photos, log, cancel });
            ctx.request_repaint();
        });
    }

    fn start_scan(&mut self, ctx: &egui::Context, photos: Vec<PathBuf>, cancel: Arc<AtomicBool>) {
        match &mut self.progress {
            Some(p) if p.phase == Phase::Reading => p.total += photos.len(),
            _ => self.progress = Some(Progress::new(Phase::Reading, photos.len())),
        }
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let tool = self.exiftool.clone();
        thread::spawn(move || {
            batch::scan(tool.as_ref(), &photos, &cancel, |info| {
                let _ = tx.send(Msg::Scanned(info));
                ctx.request_repaint_after(REPAINT_EVERY);
            });
            let _ = tx.send(Msg::ScanDone);
            ctx.request_repaint();
        });
    }

    fn rebuild_track(&mut self) {
        self.merged = Track::merge(&self.tracks.iter().map(|t| &t.track).collect::<Vec<_>>());
        self.version += 1;
    }

    fn handle_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Added { tracks, photos, log, cancel } => {
                    log.into_iter().for_each(|l| self.log.push(l));
                    if !tracks.is_empty() {
                        for t in tracks {
                            if !self.tracks.iter().any(|e| e.path == t.path) {
                                self.tracks.push(t);
                            }
                        }
                        self.rebuild_track();
                    }
                    let photos = tagger::new_paths(&self.known, photos);
                    if photos.is_empty() {
                        self.scan_finished();
                    } else {
                        self.known.extend(photos.iter().cloned());
                        self.start_scan(ctx, photos, cancel);
                    }
                }
                Msg::Scanned(info) => {
                    if let Some(p) = &mut self.progress {
                        p.done += 1;
                    }
                    if self.tz_auto && !self.tz_detected {
                        if let Some(off) = info.offset.clone() {
                            if !self.timezones.contains(&off) {
                                self.timezones.push(off.clone());
                                self.timezones.sort_by_key(|t| tagger::parse_offset(t).unwrap_or(0));
                            }
                            self.tz = off;
                            self.tz_detected = true;
                        }
                    }
                    self.photos.push(PhotoRow { info, outcome: None });
                    self.version += 1;
                }
                Msg::ScanDone => self.scan_finished(),
                Msg::Result(index, outcome) => {
                    if let Some(p) = &mut self.progress {
                        p.done += 1;
                    }
                    if let Some(row) = self.photos.get_mut(index) {
                        if let Outcome::Failed(m) = &outcome {
                            let name = row.info.path.file_name().unwrap_or_default().to_string_lossy();
                            self.log.push(format!("{name}: {m}"));
                        }
                        row.apply(outcome);
                    }
                    self.version += 1;
                }
                Msg::Finished { cancelled } => {
                    self.running = false;
                    self.progress = None;
                    self.summary = Some(cancelled);
                    self.version += 1;
                }
            }
        }
    }

    fn scan_finished(&mut self) {
        self.scanning = self.scanning.saturating_sub(1);
        if self.scanning == 0 {
            self.scan_cancels.clear();
            self.progress = None;
            self.photos.sort_by(|a, b| a.info.path.cmp(&b.info.path));
            // Photos skipped by a cancelled read can be added again.
            self.known = self.photos.iter().map(|r| r.info.path.clone()).collect();
            self.version += 1;
        }
    }

    fn options(&self) -> Options {
        Options {
            tz: self.tz.clone(),
            drift_secs: self.drift_secs,
            keep_backup: self.keep_backup,
            replace_existing_gps: self.replace_gps,
            snap_secs: self.snap_secs,
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Some(exiftool) = self.exiftool.clone() else { return };
        let opts = self.options();
        let infos: Vec<PhotoInfo> = self.photos.iter().map(|r| r.info.clone()).collect();
        let (jobs, settled) = tagger::plan(&infos, &self.merged, &opts);
        for r in &mut self.photos {
            r.outcome = None;
        }
        for (index, outcome) in settled {
            self.photos[index].outcome = Some(outcome);
        }
        self.version += 1;
        self.running = true;
        self.summary = None;
        self.filter = Filter::All;
        self.progress = Some(Progress::new(Phase::Tagging, jobs.len()));
        self.cancel = Arc::new(AtomicBool::new(false));

        let (tx, ctx, cancel) = (self.tx.clone(), ctx.clone(), self.cancel.clone());
        thread::spawn(move || {
            batch::tag(&exiftool, &jobs, &opts, &cancel, |index, outcome| {
                let _ = tx.send(Msg::Result(index, outcome));
                ctx.request_repaint_after(REPAINT_EVERY);
            });
            let _ = tx.send(Msg::Finished { cancelled: cancel.load(Ordering::Relaxed) });
            ctx.request_repaint();
        });
    }

    fn pick(&mut self, ctx: &egui::Context, photos: bool) {
        let mut dlg = FileDialog::new();
        if let Some(d) = &self.last_dir {
            dlg = dlg.set_directory(d);
        }
        dlg = if photos {
            let exts: Vec<String> = tagger::PHOTO_EXTS
                .iter()
                .flat_map(|e| [e.to_string(), e.to_uppercase()])
                .collect();
            dlg.add_filter("Photos", &exts)
        } else {
            dlg.add_filter("GPX tracks", &["gpx", "GPX"])
        };
        if let Some(files) = dlg.pick_files() {
            self.last_dir = files.first().and_then(|f| f.parent()).map(PathBuf::from);
            self.add_paths(ctx, files);
        }
    }

    fn rebuild_view(&mut self) {
        if self.view_version == self.version {
            return;
        }
        self.view_version = self.version;
        self.counts = [0; 7];
        for row in &self.photos {
            for (i, f) in Filter::ALL.iter().enumerate() {
                if f.matches(row) {
                    self.counts[i] += 1;
                }
            }
        }
        let filter = self.filter;
        self.visible = (0..self.photos.len()).filter(|&i| filter.matches(&self.photos[i])).collect();
    }

    fn count(&self, f: Filter) -> usize {
        self.counts[Filter::ALL.iter().position(|x| *x == f).unwrap_or(0)]
    }

    /// Exact / approximate / no-match prediction for the current settings, cached.
    fn coverage(&mut self) -> Option<&Coverage> {
        let key = (self.tz.clone(), self.drift_secs, self.snap_secs, self.version);
        if self.coverage.as_ref().map(|c| &c.0) != Some(&key) {
            self.coverage = Some((key, self.compute_coverage()));
        }
        self.coverage.as_ref().and_then(|c| c.1.as_ref())
    }

    fn compute_coverage(&self) -> Option<Coverage> {
        let offset = tagger::parse_offset(&self.tz)?;
        let track_span = self.merged.range()?;
        let times: Vec<i64> = self.photos.iter().filter_map(|r| r.info.local_time).collect();
        let photo_span = (*times.iter().min()?, *times.iter().max()?);
        let mut c = Coverage { exact: 0, approximate: 0, no_match: 0, photo_span, track_span };
        for t in times {
            match self.merged.locate(t - offset + self.drift_secs, self.snap_secs) {
                Placement::Exact(_) => c.exact += 1,
                Placement::Approximate { .. } => c.approximate += 1,
                Placement::NoMatch => c.no_match += 1,
            }
        }
        Some(c)
    }
}

impl eframe::App for GeoTagApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string("tz", self.tz.clone());
        storage.set_string("keep_backup", self.keep_backup.to_string());
        storage.set_string("replace_gps", self.replace_gps.to_string());
        storage.set_string("snap_secs", self.snap_secs.to_string());
        if let Some(d) = &self.last_dir {
            storage.set_string("last_dir", d.to_string_lossy().into_owned());
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_messages(ctx);
        self.rebuild_view();

        // Drag and drop
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() && !self.running {
            self.add_paths(ctx, dropped);
        }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let dark = ctx.style().visuals.dark_mode;
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("drop_overlay"),
            ));
            let rect = ctx.screen_rect().shrink(6.0);
            painter.rect(
                rect,
                12.0,
                accent(dark).gamma_multiply(0.12),
                egui::Stroke::new(2.0_f32, accent(dark)),
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Drop photos, folders or GPX files",
                egui::FontId::proportional(17.0),
                accent(dark),
            );
        }

        let ready = self.exiftool.is_some()
            && !self.photos.is_empty()
            && !self.tracks.is_empty()
            && self.scanning == 0
            && !self.running;

        // Bottom bar: progress / result on the left, primary action on the right
        egui::TopBottomPanel::bottom("actions")
            .frame(
                egui::Frame::none()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(20.0, 14.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let dark = ui.visuals().dark_mode;
                        if self.running || self.scanning > 0 {
                            if ui.add_sized([110.0, 30.0], egui::Button::new("Cancel")).clicked() {
                                if self.running {
                                    self.cancel.store(true, Ordering::Relaxed);
                                } else {
                                    self.scan_cancels.cancel_all();
                                }
                            }
                        } else {
                            let btn = egui::Button::new(
                                RichText::new("Tag Photos").strong().color(Color32::WHITE),
                            )
                            .fill(accent(dark));
                            if ui.add_enabled(ready, btn.min_size(egui::vec2(120.0, 30.0))).clicked() {
                                self.start(ctx);
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if let Some(p) = &self.progress {
                                ui.add(
                                    egui::ProgressBar::new(p.done as f32 / p.total.max(1) as f32)
                                        .desired_width(180.0),
                                );
                                let what = if p.phase == Phase::Reading { "Reading" } else { "Tagging" };
                                ui.label(format!("{what} {}", p.text()));
                            } else if self.scanning > 0 {
                                ui.spinner();
                                ui.label("Opening folders…");
                            } else if let Some(cancelled) = self.summary {
                                self.summary_links(ui, cancelled);
                            }
                        });
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(ctx.style().visuals.panel_fill).inner_margin(20.0))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                    self.content(ui, ctx);
                });
            });
    }
}

impl GeoTagApp {
    /// "Cancelled · ✓ 580 tagged · ≈ 12 approximate · …" where each count opens that filter.
    fn summary_links(&mut self, ui: &mut egui::Ui, cancelled: bool) {
        ui.spacing_mut().item_spacing.x = 6.0;
        if cancelled {
            ui.label("Cancelled ·");
        }
        let parts = [
            (Filter::Tagged, "tagged"),
            (Filter::Approximate, "approximate"),
            (Filter::HasGps, "already had GPS"),
            (Filter::NoMatch, "no match"),
            (Filter::NoTime, "no capture time"),
            (Filter::Failed, "failed"),
        ];
        let mut first = true;
        for (f, text) in parts {
            let n = self.count(f);
            if n == 0 && f != Filter::Tagged {
                continue;
            }
            if !first {
                ui.label("·");
            }
            first = false;
            if ui.link(format!("{n} {text}")).on_hover_text("Show these photos").clicked() {
                self.filter = f;
                self.view_version = 0;
            }
        }
    }

    fn content(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("Geotag photos from a GPS track");
        ui.label(secondary("Matches each photo's capture time to your GPX track and writes the location."));
        ui.add_space(4.0);

        if self.exiftool.is_none() {
            let dark = ui.visuals().dark_mode;
            egui::Frame::none()
                .fill(Color32::from_rgb(255, 159, 10).gamma_multiply(if dark { 0.25 } else { 0.18 }))
                .rounding(10.0)
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("⚠ ExifTool could not be started").strong());
                    ui.label("The bundled copy needs Perl, and no installed ExifTool was found. Install it, then reopen the app:");
                    ui.monospace("brew install exiftool");
                });
        }

        let busy = self.running;
        ui.add_enabled_ui(!busy, |ui| {
            self.photos_section(ui, ctx);
            ui.add_space(4.0);
            self.tracks_section(ui, ctx);
            ui.add_space(4.0);
            self.options_section(ui);
        });

        ui.add_space(4.0);
        egui::CollapsingHeader::new("Details").default_open(false).show(ui, |ui| {
            let text = match &self.exiftool {
                Some(t) => format!("Using {}\n", t.describe()),
                None => String::new(),
            } + &self.log.lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            egui::ScrollArea::vertical().id_salt("log").max_height(140.0).stick_to_bottom(true).show(
                ui,
                |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut text.as_str())
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY),
                    );
                },
            );
        });
    }

    fn photos_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut remove: Option<usize> = None;
        let list_height = (ctx.screen_rect().height() * 0.4).max(ROW_HEIGHT * 6.0);
        section(ui, "Photos", |ui| {
            ui.horizontal(|ui| {
                if ui.button("Add Photos…").clicked() {
                    self.pick(ctx, true);
                }
                let can_clear = !self.photos.is_empty() && self.scanning == 0;
                if ui.add_enabled(can_clear, egui::Button::new("Clear")).clicked() {
                    self.photos.clear();
                    self.known.clear();
                    self.summary = None;
                    self.filter = Filter::All;
                    self.version += 1;
                }
                ui.label(secondary(match self.photos.len() {
                    0 => String::new(),
                    1 => "1 photo".into(),
                    n => format!("{n} photos"),
                }));
            });
            if self.photos.is_empty() {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.label(secondary("Drop photos or folders here, or choose Add Photos…"));
                    ui.label(secondary("DNG, JPEG, HEIC, TIFF and most RAW formats"));
                });
                ui.add_space(4.0);
                return;
            }
            // Filters with counts; empty ones are hidden unless selected.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for f in Filter::ALL {
                    let n = self.count(f);
                    if n == 0 && f != Filter::All && f != self.filter {
                        continue;
                    }
                    let label = RichText::new(format!("{} {n}", f.label())).small();
                    if ui.selectable_label(self.filter == f, label).clicked() {
                        self.filter = f;
                        self.view_version = 0;
                    }
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("photos")
                .max_height(list_height)
                .auto_shrink([false, true])
                .show_rows(ui, ROW_HEIGHT, self.visible.len(), |ui, range| {
                    for &i in &self.visible[range] {
                        let row = &self.photos[i];
                        ui.horizontal(|ui| {
                            ui.set_height(ROW_HEIGHT - 8.0);
                            ui.label(row.info.path.file_name().unwrap_or_default().to_string_lossy());
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("✕").on_hover_text("Remove from list").clicked() {
                                    remove = Some(i);
                                }
                                status_label(ui, row);
                            });
                        });
                    }
                });
        });
        if let Some(i) = remove {
            let row = self.photos.remove(i);
            self.known.remove(&row.info.path);
            self.summary = None;
            self.version += 1;
        }
    }

    fn tracks_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut remove_track: Option<usize> = None;
        section(ui, "GPS tracks", |ui| {
            ui.horizontal(|ui| {
                if ui.button("Add GPX…").clicked() {
                    self.pick(ctx, false);
                }
                ui.label(secondary("Add several for multi-day trips"));
            });
            if self.tracks.is_empty() {
                ui.label(secondary("No track loaded. Drop a .gpx file here or choose Add GPX…"));
            }
            for (i, t) in self.tracks.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(t.path.file_name().unwrap_or_default().to_string_lossy());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("✕").on_hover_text("Remove from list").clicked() {
                            remove_track = Some(i);
                        }
                        ui.label(secondary(match t.track.range() {
                            Some((lo, hi)) => format!(
                                "{} – {} UTC · {} points",
                                tagger::format_epoch(lo),
                                tagger::format_epoch(hi),
                                t.track.len()
                            ),
                            None => "No timestamps".into(),
                        }));
                    });
                });
            }
        });
        if let Some(i) = remove_track {
            self.tracks.remove(i);
            self.rebuild_track();
        }
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Time and options", |ui| {
            egui::Grid::new("options").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
                ui.label("Camera time zone");
                ui.vertical(|ui| {
                    egui::ComboBox::from_id_salt("tz")
                        .selected_text(format!("UTC{}", self.tz.replace('-', "−")))
                        .show_ui(ui, |ui| {
                            for tz in self.timezones.clone() {
                                let label = format!("UTC{}", tz.replace('-', "−"));
                                if ui.selectable_value(&mut self.tz, tz, label).clicked() {
                                    self.tz_auto = false;
                                    self.tz_detected = false;
                                }
                            }
                        });
                    ui.label(secondary(if self.tz_detected {
                        "Detected from your photos."
                    } else {
                        "The time zone your camera clock was set to when shooting."
                    }));
                });
                ui.end_row();

                ui.label("Clock correction");
                ui.vertical(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.drift_secs)
                            .suffix(" s")
                            .speed(1.0)
                            .range(-86_400..=86_400),
                    );
                    ui.label(secondary(
                        "Seconds added to photo times. Use a positive value if the camera clock ran behind.",
                    ));
                });
                ui.end_row();

                ui.label("Snap to closest point");
                ui.vertical(|ui| {
                    let mut hours = self.snap_secs as f64 / 3600.0;
                    let r = ui.add(
                        egui::DragValue::new(&mut hours)
                            .range(0.0..=48.0)
                            .speed(0.05)
                            .fixed_decimals(1)
                            .suffix(" h"),
                    );
                    if r.changed() {
                        self.snap_secs = (hours * 3600.0).round() as i64;
                    }
                    ui.label(secondary(
                        "Photos without an exact match use the nearest track point within this time and are marked Approximate. 0 = off.",
                    ));
                });
                ui.end_row();

                ui.label("When tagging");
                ui.vertical(|ui| {
                    ui.checkbox(&mut self.keep_backup, "Keep a backup copy of each photo");
                    ui.label(secondary("Saved next to the photo as “name.ext_original”."));
                    ui.checkbox(&mut self.replace_gps, "Replace existing GPS location");
                    ui.label(secondary("Off: photos that already have a location are left alone."));
                });
                ui.end_row();
            });

            let dark = ui.visuals().dark_mode;
            if let Some(c) = self.coverage() {
                ui.separator();
                let total = c.exact + c.approximate + c.no_match;
                let (icon, color) = if c.exact == total {
                    ("✓", if dark { Color32::from_rgb(48, 209, 88) } else { Color32::from_rgb(36, 138, 61) })
                } else if c.no_match == total {
                    ("⚠", if dark { Color32::from_rgb(255, 69, 58) } else { Color32::from_rgb(215, 0, 21) })
                } else {
                    ("⚠", if dark { Color32::from_rgb(255, 159, 10) } else { Color32::from_rgb(201, 52, 0) })
                };
                ui.label(
                    RichText::new(format!(
                        "{icon} {} exact · {} approximate · {} no match",
                        c.exact, c.approximate, c.no_match
                    ))
                    .color(color)
                    .strong(),
                );
                ui.label(secondary(format!(
                    "Photos taken {} – {} (camera time). Track covers {} – {} UTC.",
                    tagger::format_epoch(c.photo_span.0),
                    tagger::format_epoch(c.photo_span.1),
                    tagger::format_epoch(c.track_span.0),
                    tagger::format_epoch(c.track_span.1),
                )));
                if c.exact != total {
                    ui.label(secondary(
                        "If this looks wrong, check the camera time zone and clock correction.",
                    ));
                }
            }
        });
    }
}

fn status_label(ui: &mut egui::Ui, row: &PhotoRow) {
    let dark = ui.visuals().dark_mode;
    let green = if dark { Color32::from_rgb(48, 209, 88) } else { Color32::from_rgb(36, 138, 61) };
    let orange = if dark { Color32::from_rgb(255, 159, 10) } else { Color32::from_rgb(201, 52, 0) };
    let red = if dark { Color32::from_rgb(255, 69, 58) } else { Color32::from_rgb(215, 0, 21) };
    let (text, color, tip): (&str, Option<Color32>, String) = match &row.outcome {
        Some(Outcome::Tagged) => ("✓ Tagged", Some(green), String::new()),
        Some(Outcome::Approximate { off_secs }) => (
            "≈ Approximate",
            Some(orange),
            format!("Nearest track point is {} away", tagger::human_duration(*off_secs)),
        ),
        Some(Outcome::NoCaptureTime) => ("No capture time", Some(orange), String::new()),
        Some(Outcome::AlreadyHasGps) => ("Already has GPS", None, "Left unchanged".into()),
        Some(Outcome::NoMatch(m)) => ("⚠ No matching track point", Some(orange), m.clone()),
        Some(Outcome::Failed(m)) => ("⚠ Failed", Some(red), m.clone()),
        None if row.info.local_time.is_none() => ("No capture time", Some(orange), String::new()),
        None if row.info.has_gps => ("Has GPS", None, String::new()),
        None => ("", None, String::new()),
    };
    if text.is_empty() {
        return;
    }
    let mut label = secondary(text);
    if let Some(c) = color {
        label = label.color(c);
    }
    let r = ui.label(label);
    if !tip.is_empty() {
        r.on_hover_text(tip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(outcome: Option<Outcome>) -> PhotoRow {
        PhotoRow { info: PhotoInfo { local_time: Some(0), ..Default::default() }, outcome }
    }

    #[test]
    fn eta_from_rate() {
        let p = Progress { phase: Phase::Tagging, done: 100, total: 1000, started: Instant::now() };
        let t = Duration::from_secs(50);
        assert_eq!(p.rate_at(t), 2.0);
        assert_eq!(p.eta_at(t), Some(Duration::from_secs(450)));
        let none_yet = Progress { done: 0, ..p };
        assert_eq!(none_yet.eta_at(t), None);
    }

    #[test]
    fn filter_matches_outcomes() {
        let approx = row(Some(Outcome::Approximate { off_secs: 60 }));
        for f in Filter::ALL {
            assert_eq!(f.matches(&approx), matches!(f, Filter::All | Filter::Approximate), "{f:?}");
        }
        let untagged_with_gps = PhotoRow {
            info: PhotoInfo { local_time: Some(0), has_gps: true, ..Default::default() },
            outcome: None,
        };
        assert!(Filter::HasGps.matches(&untagged_with_gps));
        assert!(Filter::NoTime.matches(&row(Some(Outcome::NoCaptureTime))));
        assert!(Filter::NoTime.matches(&PhotoRow { info: PhotoInfo::default(), outcome: None }));
    }

    #[test]
    fn tagged_rows_count_as_having_gps() {
        for o in [Outcome::Tagged, Outcome::Approximate { off_secs: 5 }] {
            let mut r = row(None);
            r.apply(o.clone());
            assert!(r.info.has_gps, "{o:?}");
            assert_eq!(r.outcome, Some(o));
        }
        let mut r = row(None);
        r.apply(Outcome::Failed("x".into()));
        assert!(!r.info.has_gps);
    }

    #[test]
    fn cancel_does_not_affect_later_adds() {
        let mut c = ScanCancels::default();
        let first = c.new_flag();
        c.cancel_all();
        let second = c.new_flag();
        assert!(first.load(Ordering::Relaxed));
        assert!(!second.load(Ordering::Relaxed));
        c.cancel_all();
        assert!(second.load(Ordering::Relaxed));
    }

    #[test]
    fn log_is_capped() {
        let mut log = Log::default();
        for i in 0..600 {
            log.push(format!("line {i}"));
        }
        assert_eq!(log.lines.len(), 500);
        assert_eq!(log.lines[0], "line 100");
    }
}
