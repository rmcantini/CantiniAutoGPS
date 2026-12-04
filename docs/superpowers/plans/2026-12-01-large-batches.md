# Large Batches Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make CantiniAutoGPS tag 1,000+ photos quickly with a responsive UI, snapping unmatched photos to the closest track point within a limit.

**Architecture:** Rust reads capture times natively (ExifTool only as fallback), parses GPX once and computes every position itself, and a pool of `-stay_open` ExifTool processes only writes GPS tags, one `-execute` per photo. The egui UI receives batched results by index and gains progress/ETA, filters and a snap-limit setting.

**Tech Stack:** Rust 2021, eframe/egui 0.29, `kamadak-exif` 0.6 (new, pure Rust), std threads (no rayon), bundled ExifTool.

**Spec:** `docs/superpowers/specs/2026-12-01-large-batches-design.md`

## Global Constraints

- Only new dependency: `kamadak-exif = "0.6"`. No XML, async or thread-pool crates.
- Blend between track points only when they are ≤ **300 s** apart (`BLEND_GAP_SECS = 300`).
- Snap limit default **2 h** (7200 s), adjustable in the UI, persisted as `snap_secs`; 0 disables snapping.
- ExifTool pool size `min(4, available_parallelism)`; native read threads `min(8, available_parallelism)`.
- Native reader reads at most **1 MiB** (`PREFIX_BYTES = 1 << 20`) of a TIFF-based raw, 256 KiB of a JPEG.
- Never block the UI thread on file I/O or ExifTool (folder expansion, GPX parsing, scans, tagging all off-thread).
- Log keeps problems only, capped at **500** lines.
- Must keep building on macOS, Windows and Linux (CI in `.github/workflows/build.yml`).
- `cargo test` and `cargo clippy -- -D warnings` pass after every task.

## Review Focus

1. A photo whose GPS IFD lies beyond the 1 MiB prefix, with "Replace existing GPS" off, must be treated as already having GPS, never overwritten → Task 3 test `gps_pointer_beyond_prefix_counts_as_has_gps`.
2. Paths with spaces and non-ASCII characters (`São Paulo/foto 1.tif`) must round-trip through the stay_open pipe → Task 2 test `session_handles_unicode_paths`.
3. Photo far outside every track, and snap limit 0, must give No match → Task 1 tests `beyond_limit_is_no_match`, `zero_limit_disables_snapping`.
4. Dropping the same folder twice (second drop while the first is still reading) must not duplicate rows → Task 4 test `new_paths_skips_known_and_repeated`.
5. One unreadable/corrupt file mid-batch must be Failed with ExifTool's message while the rest still tag → Task 5 test `corrupt_file_fails_alone`.

---

### Task 1: Track model and position math

**Files:**
- Create: `src/track.rs`
- Modify: `src/tagger.rs` (remove `gpx_range`, `gpx_range_from_text` and their test; keep `parse_iso_datetime`)
- Modify: `src/main.rs` (`mod track;`; `GpxEntry` holds `track::Track`)

**Interfaces:**
- Consumes: `tagger::parse_iso_datetime(&str) -> Option<i64>`
- Produces:
  - `pub struct Point { pub t: i64, pub lat: f64, pub lon: f64, pub ele: Option<f64> }`
  - `pub struct Track { points: Vec<Point> }` (sorted by `t`, duplicates by `t` removed)
  - `pub fn parse_gpx(text: &str) -> Track` — `<trkpt lat=".." lon="..">` (also `<rtept>`), optional `<ele>`, required `<time>`; points without time skipped; attributes in either order, single or double quotes
  - `pub fn load_gpx(path: &Path) -> Option<Track>` (None if unreadable or no timed points)
  - `impl Track { pub fn merge(tracks: &[&Track]) -> Track; pub fn range(&self) -> Option<(i64, i64)>; pub fn len(&self) -> usize; pub fn locate(&self, utc: i64, snap_secs: i64) -> Placement }`
  - `pub enum Placement { Exact(Point), Approximate { point: Point, off_secs: i64 }, NoMatch }`
  - `pub const BLEND_GAP_SECS: i64 = 300;`

- [ ] **Step 1: Write failing tests in `src/track.rs`**

```rust
// fixture: points at t=0 (0,0), t=60 (0,1), t=3660 (1,1)  [60 s gap, then 3600 s gap]
#[test] fn parses_trkpt_with_ele_and_reordered_attrs()  // lon before lat, single quotes, <ele>12.5</ele> -> ele Some(12.5); trkpt without <time> skipped
#[test] fn exact_on_point()            // locate(60, 7200) == Exact(lat 0, lon 1)
#[test] fn blends_inside_short_gap()   // locate(30, 7200) == Exact(lon 0.5 ± 1e-9)
#[test] fn long_gap_snaps_to_nearest() // locate(1000, 7200) == Approximate{ point lon 1 lat 0, off_secs 940 }
#[test] fn before_start_snaps_to_first()// locate(-600, 7200) == Approximate{ point t 0, off_secs 600 }
#[test] fn beyond_limit_is_no_match()  // locate(3660 + 7201, 7200) == NoMatch
#[test] fn zero_limit_disables_snapping()// locate(1000, 0) == NoMatch; locate(30, 0) still Exact
#[test] fn merge_sorts_and_ranges()    // merge of two tracks -> range() == (min, max), len == sum minus duplicate t
```

- [ ] **Step 2: Run `cargo test track::` — expect compile failure (module missing).**

- [ ] **Step 3: Implement `src/track.rs`** — hand-written scan over the text (find `<trkpt`/`<rtept`, read attributes up to `>`, then `<ele>`/`<time>` before the closing tag). `locate`: `partition_point(|p| p.t <= utc)`; equal time → Exact; neighbours both present and `next.t - prev.t <= BLEND_GAP_SECS` → Exact(linear interpolation of lat/lon/ele); else nearest neighbour by `|dt|`, Approximate if `dt <= snap_secs`, otherwise NoMatch. Replace `GpxEntry.range` with `GpxEntry.track: Track` (range via `track.range()`); GPX loading in `add_paths` stays where it is for now (moved off-thread in Task 6).

- [ ] **Step 4: Run `cargo test` — all pass, `cargo clippy -- -D warnings` clean.**

- [ ] **Step 5: Commit** `git commit -m "Add GPX track model with blend/snap position lookup"`

---

### Task 2: ExifTool module with stay_open session

**Files:**
- Create: `src/exiftool.rs` (move `ExifTool`, `find_exiftool`, `bundled_script` and its test from `tagger.rs`; delete `ExifTool::run` and `argfile_contents` + its test)
- Create: `src/testutil.rs` (`#[cfg(test)]`)
- Modify: `src/main.rs`, `src/tagger.rs` (imports)

**Interfaces:**
- Produces:
  - `pub struct Session` — child started as `<cmd> -stay_open True -@ - -common_args -charset filename=utf8`, piped stdin/stdout/stderr, a monotonic command counter
  - `impl ExifTool { pub fn session(&self) -> std::io::Result<Session> }`
  - `pub struct Reply { pub stdout: String, pub stderr: String }`
  - `impl Session { pub fn exec(&mut self, args: &[OsString]) -> std::io::Result<Reply>; }` — writes one arg per line, then `-echo4\n{readyN}\n-execute{N}\n`; reads stdout up to the `{readyN}` line and stderr up to the `{readyN}` line
  - `impl Drop for Session` — writes `-stay_open\nFalse\n`, waits for the child (kill after 2 s)
  - `testutil::tiny_tiff(path: &Path)` — writes a valid 1×1 8-bit grayscale uncompressed little-endian TIFF (IFD0: ImageWidth, ImageLength, BitsPerSample, Compression=1, PhotometricInterpretation=1, StripOffsets, RowsPerStrip, StripByteCounts)
  - `testutil::tool() -> ExifTool` (`find_exiftool().expect(..)`), `testutil::tempdir() -> PathBuf` (unique dir under `std::env::temp_dir()`)

- [ ] **Step 1: Write failing tests in `src/exiftool.rs`**

```rust
#[test] fn session_runs_several_commands()   // 3 × exec(["-ver"]) on one session -> each stdout.trim() parses as f64
#[test] fn session_writes_and_reads_tag()    // tiny_tiff; exec(["-DateTimeOriginal=2024:05:01 12:30:00","-overwrite_original",p]) stdout contains "1 image files updated"; exec(["-s3","-DateTimeOriginal",p]).stdout.trim() == "2024:05:01 12:30:00"
#[test] fn session_handles_unicode_paths()   // same as above for "<tmp>/São Paulo/foto 1.tif"
#[test] fn session_reports_errors_on_stderr()// exec(["-s3","-DateTimeOriginal","<tmp>/missing.tif"]).stderr contains "File not found"; next exec(["-ver"]) still works
```

- [ ] **Step 2: Run `cargo test exiftool::` — expect failure.**
- [ ] **Step 3: Implement the move and `Session`** (keep `CREATE_NO_WINDOW` on Windows via `command()`).
- [ ] **Step 4: `cargo test` + clippy pass.**
- [ ] **Step 5: Commit** `git commit -m "Move ExifTool handling to its own module and add a stay_open session"`

---

### Task 3: Native capture-time reader

**Files:**
- Modify: `Cargo.toml` (add `kamadak-exif = "0.6"`)
- Create: `src/exif_read.rs`

**Interfaces:**
- Consumes: `tagger::PhotoInfo`, `tagger::parse_exif_datetime`, `tagger::parse_offset`; tests use `testutil` + `exiftool::Session`
- Produces: `pub fn read_native(path: &Path) -> Option<PhotoInfo>` — `None` means "use the ExifTool fallback". Returns `Some` only when `DateTimeOriginal` was found.
  - `dng tif tiff nef arw cr2`: read first `PREFIX_BYTES` (1 MiB), `exif::Reader::new().continue_on_error(true).read_raw(buf)`, accepting `Error::PartialResult` contents.
  - `jpg jpeg`: first 256 KiB through `read_from_container(Cursor)`.
  - `heic`: `read_from_container` on a `BufReader<File>` (it seeks).
  - all other extensions (`cr3 raf orf rw2`): `None`.
  - `has_gps` = `GPSLatitude` present **or** `GPSInfoIFDPointer` present in IFD0.

- [ ] **Step 1: Write failing tests** (fixtures: `tiny_tiff` then tags written via a `Session`)

```rust
#[test] fn reads_time_offset_and_no_gps()       // DateTimeOriginal 2024:05:01 12:30:00, OffsetTimeOriginal -03:00 -> local_time == parse_exif_datetime(..), offset Some("-03:00"), has_gps false
#[test] fn detects_existing_gps()               // + GPSLatitude=10, GPSLatitudeRef=N -> has_gps true
#[test] fn missing_capture_time_falls_back()    // plain tiny_tiff -> None
#[test] fn unsupported_extension_falls_back()   // copy of a tagged tiff renamed .cr3 -> None
#[test] fn gps_pointer_beyond_prefix_counts_as_has_gps() // tagged tiff with GPS, then append 2 MiB zero padding and use exiftool to rewrite it so the GPS IFD lands after 1 MiB (e.g. write a 2 MiB `-ImageDescription` first, then GPS); assert read_native(..).unwrap().has_gps
```

- [ ] **Step 2: Run `cargo test exif_read::` — expect failure.**
- [ ] **Step 3: Implement `read_native`.**
- [ ] **Step 4: `cargo test` + clippy pass.**
- [ ] **Step 5: Commit** `git commit -m "Read capture times natively for common formats"`

---

### Task 4: Tagging rules (outcomes, write args, settling, dedupe)

**Files:**
- Modify: `src/tagger.rs` (remove `build_args`, `classify`, `tag_one`, `scan`; keep `parse_scan_output` for the fallback)

**Interfaces:**
- Consumes: `track::{Track, Placement, Point}`
- Produces:
  - `Options` gains `pub snap_secs: i64`
  - `pub enum Outcome { Tagged, Approximate { off_secs: i64 }, AlreadyHasGps, NoCaptureTime, NoMatch(String), Failed(String) }`
  - `pub struct TagJob { pub index: usize, pub path: PathBuf, pub utc: i64, pub point: Point, pub approximate: Option<i64> }`
  - `pub fn plan(photos: &[PhotoInfo], track: &Track, opts: &Options) -> (Vec<TagJob>, Vec<(usize, Outcome)>)` — settles without ExifTool: no time → `NoCaptureTime`; `has_gps && !replace_existing_gps` → `AlreadyHasGps`; `Placement::NoMatch` → `NoMatch("No track point within <limit>")`. `utc = local_time - parse_offset(tz) + drift_secs`.
  - `pub fn write_args(job: &TagJob, opts: &Options) -> Vec<OsString>` — `-GPSLatitude=<abs>`, `-GPSLatitudeRef=N|S`, `-GPSLongitude=<abs>`, `-GPSLongitudeRef=E|W`, if ele: `-GPSAltitude=<abs>` and `-GPSAltitudeRef#=0|1`; `-GPSDateStamp=YYYY:MM:DD`, `-GPSTimeStamp=HH:MM:SS` (UTC of `job.utc`); `-overwrite_original` unless `keep_backup`; path last. Coordinates with 7 decimals.
  - `pub fn write_outcome(reply_stdout: &str, reply_stderr: &str, job: &TagJob) -> Outcome` — `"1 image files updated"` → `Approximate{off_secs}` if `job.approximate` is Some, else `Tagged`; otherwise `Failed(first non-empty stderr/stdout line)`
  - `pub fn new_paths(known: &HashSet<PathBuf>, incoming: Vec<PathBuf>) -> Vec<PathBuf>` — photo files not in `known`, first occurrence only, order kept

- [ ] **Step 1: Write failing tests**

```rust
#[test] fn plan_settles_without_exiftool()   // 4 photos: no time / has gps (replace off) / far away / in track -> settled: NoCaptureTime, AlreadyHasGps, NoMatch(_); 1 job
#[test] fn plan_replaces_gps_when_asked()    // has gps + replace on -> becomes a job
#[test] fn plan_applies_tz_and_drift()       // local 12:00, tz -03:00, drift +30 -> job.utc == local + 10800 + 30
#[test] fn write_args_southwest_with_altitude() // lat -23.5, lon -46.6, ele -5 -> contains "-GPSLatitude=23.5000000","-GPSLatitudeRef=S","-GPSLongitudeRef=W","-GPSAltitudeRef#=1"; keep_backup true -> no "-overwrite_original"
#[test] fn write_outcome_marks_approximate() // approximate Some(940) + "1 image files updated" -> Approximate{off_secs:940}; "" + "Error: x" -> Failed("Error: x")
#[test] fn new_paths_skips_known_and_repeated() // known {a.dng}; incoming [a.dng, b.dng, b.dng, c.gpx, d.txt] -> [b.dng]
```

- [ ] **Step 2: Run — expect failure.**
- [ ] **Step 3: Implement.** Main still compiles: temporarily adapt `main.rs` call sites minimally (full rewrite is Task 6).
- [ ] **Step 4: `cargo test` + clippy pass.**
- [ ] **Step 5: Commit** `git commit -m "Plan tagging in Rust: settle skips early, write explicit GPS tags"`

---

### Task 5: Parallel scan and tag runners

**Files:**
- Create: `src/batch.rs`

**Interfaces:**
- Consumes: `exif_read::read_native`, `exiftool::{ExifTool, Session}`, `tagger::{PhotoInfo, parse_scan_output, TagJob, write_args, write_outcome, Options, Outcome}`
- Produces:
  - `pub fn tool_workers() -> usize` (`min(4, available_parallelism)`), `pub fn read_workers() -> usize` (`min(8, ..)`)
  - `pub fn scan(tool: Option<&ExifTool>, paths: &[PathBuf], cancel: &AtomicBool, on_each: impl Fn(PhotoInfo) + Sync)` — native pass on `read_workers()` threads (`std::thread::scope`, shared `AtomicUsize` cursor), then the leftovers through `tool_workers()` sessions, one `exec(["-T","-f","-DateTimeOriginal","-OffsetTimeOriginal","-GPSLatitude",path])` each, parsed with `parse_scan_output`. Every path yields exactly one `on_each` call unless cancelled.
  - `pub fn tag(tool: &ExifTool, jobs: &[TagJob], opts: &Options, cancel: &AtomicBool, on_each: impl Fn(usize, Outcome) + Sync)` — `tool_workers()` threads, each owning one `Session`; checks `cancel` before taking the next job; on `exec` I/O error, restarts its session once and marks that job `Failed("ExifTool stopped: …")`.

- [ ] **Step 1: Write failing tests** (fixtures: tagged tiny tiffs in a temp dir; one GPX track covering them)

```rust
#[test] fn scan_reports_every_path_once()  // 30 files incl. 5 renamed .orf (fallback path) -> 30 callbacks, set of paths equal, all local_time Some
#[test] fn tag_writes_all()                // 30 jobs -> 30 Tagged; reading back GPSLatitude via a Session matches job point to 6 decimals
#[test] fn corrupt_file_fails_alone()      // job 3 points to a file containing "not an image" -> that index Failed(non-empty), other 29 Tagged
#[test] fn cancel_stops_early()            // cancel set from within on_each after first result -> callbacks < 30, every file still opens with exiftool -validate without error
```

- [ ] **Step 2: Run — expect failure.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test` + clippy pass; run `cargo test --release batch:: -- --nocapture` and note the time for 30 files.**
- [ ] **Step 5: Commit** `git commit -m "Run scans and tagging in parallel over persistent ExifTool sessions"`

---

### Task 6: UI for large batches

**Files:**
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: everything above.
- Produces (app-internal):
  - `enum Msg { Added { tracks: Vec<GpxEntry>, photos: Vec<PathBuf>, log: Vec<String> }, Scanned(PhotoInfo), ScanDone, Result(usize, Outcome), Finished { cancelled: bool } }`
  - `enum Filter { All, Tagged, Approximate, NoMatch, Failed, HasGps, NoTime }` with `fn matches(&self, row: &PhotoRow) -> bool`
  - `struct Progress { phase: Phase /* Reading | Tagging */, done: usize, total: usize, started: Instant }` with `fn rate(&self) -> f64` and `fn eta(&self) -> Option<Duration>`
  - `known: HashSet<PathBuf>`, `visible: Vec<usize>` (rebuilt only when filter/rows/outcomes change), `log: VecDeque<String>` (cap 500), `snap_secs: i64` persisted as `"snap_secs"`, cached coverage keyed on `(tz, drift, snap_secs, photos.len(), tracks.len(), outcomes_version)`

Behaviour:
- `add_paths`: spawn a thread doing `expand_dirs`, `load_gpx` and the photo-extension filter → `Msg::Added`; on the UI thread `new_paths(&known, ..)`, insert into `known`, then spawn `batch::scan` sending `Msg::Scanned` per photo and `Msg::ScanDone`; sort rows once on `ScanDone`. Workers call `ctx.request_repaint_after(Duration::from_millis(100))`, `Finished`/`ScanDone` call `request_repaint()`.
- `start`: `tagger::plan` on the merged track; settled outcomes applied immediately; `batch::tag` for jobs; `Msg::Result(index, ..)` writes `photos[index]` directly.
- Bottom bar while busy: progress bar, `"{done} of {total} · {rate:.1}/s · about {eta} left"` (e.g. "about 3 min left"); Reading phase uses the same bar.
- Photos section: filter buttons with counts (counts computed from one pass per change), list height = remaining space (min 6 rows), status label adds `"≈ Approximate"` (orange, tooltip "Nearest track point is {off} away") and `"No capture time"`.
- Summary after a run: each count is a link that sets the filter.
- Time and options: new row "Snap to closest point" → `DragValue` in hours (0–48, step 0.5, suffix " h", "0 = off"), with secondary text "Photos without an exact match use the nearest track point within this time and are marked Approximate."; coverage line shows "N exact · M approximate · K no match".
- Log: only problems, cap 500; "Details" stays collapsed by default.

- [ ] **Step 1: Write failing tests** for the pure pieces in `main.rs`

```rust
#[test] fn eta_from_rate()          // done 100 of 1000 after 50 s -> rate 2.0, eta 450 s
#[test] fn filter_matches_outcomes()// Approximate row matches Filter::Approximate only (and All)
#[test] fn log_is_capped()          // push 600 lines -> len 500, first is line 100
```

- [ ] **Step 2: Run — expect failure.**
- [ ] **Step 3: Implement the UI changes.**
- [ ] **Step 4: `cargo test` + clippy pass.**
- [ ] **Step 5: Manual check** — script in the scratchpad creates 1,000 tagged tiny TIFFs plus a GPX, `cargo run --release`, add the folder: window keeps responding while reading and tagging, progress/ETA move, Cancel stops within a second, filters and summary links work, dropping the folder again adds nothing. Record total time.
- [ ] **Step 6: Commit** `git commit -m "Rework the UI for large batches: progress, filters, snap limit"`

---

### Task 7: Docs and version

**Files:**
- Modify: `README.md` (snap feature, large batches), `Cargo.toml` (`version` and `package.metadata.bundle.version` → `1.2.0`), `THIRD_PARTY_LICENSES.md` (kamadak-exif, BSD-2-Clause)

- [ ] **Step 1: Update the three files.**
- [ ] **Step 2: `cargo build --release` passes.**
- [ ] **Step 3: Commit** `git commit -m "Release 1.2.0: large batches and snap to nearest track point"`
