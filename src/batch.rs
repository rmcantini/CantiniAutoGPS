//! Runs scans and tagging across several threads: native reads on up to
//! [`read_workers`] threads, ExifTool work on up to [`tool_workers`] long-running sessions.


use crate::exif_read::read_native;
use crate::exiftool::{ExifTool, Reply, Session};
use crate::tagger::{parse_scan_output, write_args, write_outcome, Options, Outcome, PhotoInfo, TagJob};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

fn cores() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2)
}

/// ExifTool processes at once. Writing a DNG rewrites the whole file, so beyond this the
/// processes mostly compete for the disk.
pub fn tool_workers() -> usize {
    cores().min(4)
}

/// Threads for native reads (small reads, mostly waiting on the disk).
pub fn read_workers() -> usize {
    cores().min(8)
}

/// Hands `items` out to `threads` threads, each with its own state from `init`, until all
/// are done or `cancel` is set (work already started finishes).
fn run_pool<T: Sync, S>(
    items: &[T],
    threads: usize,
    cancel: &AtomicBool,
    init: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &T) + Sync,
) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(items.len()) {
            scope.spawn(|| {
                let mut state = init();
                while !cancel.load(Ordering::Relaxed) {
                    let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                    work(&mut state, item);
                }
            });
        }
    });
}

/// Runs one command on this thread's session, starting it if needed. After an error the
/// session is dropped, so the next command starts a fresh ExifTool.
fn exec(tool: &ExifTool, slot: &mut Option<Session>, args: &[OsString]) -> std::io::Result<Reply> {
    if slot.is_none() {
        *slot = Some(tool.session()?);
    }
    let result = slot.as_mut().expect("session just started").exec(args);
    if matches!(&result, Err(e) if e.kind() != std::io::ErrorKind::InvalidInput) {
        *slot = None;
    }
    result
}

/// Reads every photo, calling `on_each` exactly once per path (unless cancelled).
pub fn scan(
    tool: Option<&ExifTool>,
    paths: &[PathBuf],
    cancel: &AtomicBool,
    on_each: impl Fn(PhotoInfo) + Sync,
) {
    let leftovers = Mutex::new(Vec::new());
    run_pool(paths, read_workers(), cancel, || (), |_, path| match read_native(path) {
        Some(info) => on_each(info),
        None => leftovers.lock().unwrap().push(path.clone()),
    });
    let leftovers = leftovers.into_inner().unwrap();
    let blank = |path: &PathBuf| PhotoInfo { path: path.clone(), ..Default::default() };
    let Some(tool) = tool else {
        leftovers.iter().for_each(|p| on_each(blank(p)));
        return;
    };
    run_pool(&leftovers, tool_workers(), cancel, || None, |session, path| {
        let mut args: Vec<OsString> = ["-T", "-f", "-DateTimeOriginal", "-OffsetTimeOriginal", "-GPSLatitude"]
            .iter()
            .map(OsString::from)
            .collect();
        args.push(path.into());
        on_each(match exec(tool, session, &args) {
            Ok(r) => parse_scan_output(std::slice::from_ref(path), &r.stdout).remove(0),
            Err(_) => blank(path),
        });
    });
}

/// Writes every job, calling `on_each(job.index, outcome)` once per job (unless cancelled).
pub fn tag(
    tool: &ExifTool,
    jobs: &[TagJob],
    opts: &Options,
    cancel: &AtomicBool,
    on_each: impl Fn(usize, Outcome) + Sync,
) {
    run_pool(jobs, tool_workers(), cancel, || None, |session, job| {
        let outcome = match exec(tool, session, &write_args(job, opts)) {
            Ok(r) => write_outcome(&r.stdout, &r.stderr, job),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Outcome::Failed(e.to_string()),
            Err(e) => Outcome::Failed(format!("ExifTool stopped: {e}")),
        };
        on_each(job.index, outcome);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tagger::{plan, Options};
    use crate::testutil::{tempdir, tiny_tiff, tool};
    use crate::track::parse_gpx;
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    /// 30 copies of a tiny TIFF taken 2024-05-01 12:01:00; the last 5 renamed to .orf,
    /// which the native reader leaves to ExifTool.
    fn photos() -> Vec<PathBuf> {
        let dir = tempdir();
        let first = dir.join("p00.tif");
        tiny_tiff(&first);
        let args: Vec<OsString> =
            vec!["-DateTimeOriginal=2024:05:01 12:01:00".into(), "-overwrite_original".into(), first.clone().into()];
        assert!(tool().session().unwrap().exec(&args).unwrap().stdout.contains("1 image files updated"));
        (0..30)
            .map(|i| {
                let ext = if i >= 25 { "orf" } else { "tif" };
                let p = dir.join(format!("p{i:02}.{ext}"));
                if p != first {
                    std::fs::copy(&first, &p).unwrap();
                }
                p
            })
            .collect()
    }

    fn opts() -> Options {
        Options {
            tz: "+00:00".into(),
            drift_secs: 0,
            keep_backup: false,
            replace_existing_gps: false,
            snap_secs: 7200,
        }
    }

    fn jobs(paths: &[PathBuf]) -> Vec<TagJob> {
        let track = parse_gpx(
            r#"<trkpt lat="-23.5" lon="-46.6"><time>2024-05-01T12:00:00Z</time></trkpt>
               <trkpt lat="-23.6" lon="-46.7"><time>2024-05-01T12:02:00Z</time></trkpt>"#,
        );
        let infos: Vec<PhotoInfo> = paths
            .iter()
            .map(|p| PhotoInfo {
                path: p.clone(),
                local_time: crate::tagger::parse_exif_datetime("2024:05:01 12:01:00"),
                ..Default::default()
            })
            .collect();
        let (jobs, settled) = plan(&infos, &track, &opts());
        assert!(settled.is_empty());
        jobs
    }

    fn read_tag(path: &Path, tag: &str) -> String {
        let args: Vec<OsString> = vec!["-n".into(), "-s3".into(), tag.into(), path.into()];
        tool().session().unwrap().exec(&args).unwrap().stdout.trim().to_string()
    }

    #[test]
    fn scan_reports_every_path_once() {
        let paths = photos();
        let seen = Mutex::new(Vec::new());
        scan(Some(&tool()), &paths, &AtomicBool::new(false), |i| seen.lock().unwrap().push(i));
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 30);
        let got: HashSet<PathBuf> = seen.iter().map(|i| i.path.clone()).collect();
        assert_eq!(got, paths.iter().cloned().collect());
        assert!(seen.iter().all(|i| i.local_time.is_some()), "{seen:?}");
    }

    #[test]
    fn tag_writes_all() {
        let paths = photos();
        let jobs = jobs(&paths);
        let results = Mutex::new(Vec::new());
        tag(&tool(), &jobs, &opts(), &AtomicBool::new(false), |i, o| results.lock().unwrap().push((i, o)));
        let results = results.into_inner().unwrap();
        assert_eq!(results.len(), 30);
        assert!(results.iter().all(|(_, o)| *o == Outcome::Tagged), "{results:?}");
        let lat: f64 = read_tag(&paths[7], "-GPSLatitude").parse().unwrap();
        assert!((lat - jobs[7].point.lat).abs() < 1e-6, "{lat}"); // signed: S is negative
    }

    #[test]
    fn corrupt_file_fails_alone() {
        let paths = photos();
        std::fs::write(&paths[3], "not an image").unwrap();
        let results = Mutex::new(Vec::new());
        tag(&tool(), &jobs(&paths), &opts(), &AtomicBool::new(false), |i, o| results.lock().unwrap().push((i, o)));
        let results = results.into_inner().unwrap();
        assert_eq!(results.len(), 30);
        for (i, o) in results {
            match (i, o) {
                (3, Outcome::Failed(m)) => assert!(!m.is_empty()),
                (3, o) => panic!("photo 3: {o:?}"),
                (_, o) => assert_eq!(o, Outcome::Tagged),
            }
        }
    }

    #[test]
    fn cancel_stops_early() {
        let paths = photos();
        let cancel = AtomicBool::new(false);
        let count = Mutex::new(0);
        tag(&tool(), &jobs(&paths), &opts(), &cancel, |_, _| {
            *count.lock().unwrap() += 1;
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(*count.lock().unwrap() < 30);
        for p in &paths {
            assert_eq!(read_tag(p, "-DateTimeOriginal"), "2024:05:01 12:01:00", "{}", p.display());
        }
    }

    // Windows doesn't allow line breaks in file names, so there is no such file to create.
    #[cfg(unix)]
    #[test]
    fn newline_in_path_fails_alone_and_touches_nothing_else() {
        let paths = photos();
        let dir = paths[0].parent().unwrap().to_path_buf();
        let odd = dir.join("\nevil.tif");
        std::fs::copy(&paths[0], &odd).unwrap();
        let mut job = jobs(&paths[..1]).remove(0);
        job.path = odd;
        let results = Mutex::new(Vec::new());
        tag(&tool(), &[job], &opts(), &AtomicBool::new(false), |i, o| results.lock().unwrap().push((i, o)));
        let results = results.into_inner().unwrap();
        assert!(matches!(&results[0].1, Outcome::Failed(m) if m.contains("line break")), "{results:?}");
        for p in &paths {
            assert_eq!(read_tag(p, "-GPSLatitude"), "", "{} was written", p.display());
        }
    }

    #[test]
    fn second_run_leaves_tagged_photos_alone() {
        let paths = photos();
        let first = jobs(&paths[..3]);
        tag(&tool(), &first, &opts(), &AtomicBool::new(false), |_, _| {});
        let mut moved = first.clone();
        for j in &mut moved {
            j.point.lat = 10.0;
        }
        let results = Mutex::new(Vec::new());
        tag(&tool(), &moved, &opts(), &AtomicBool::new(false), |i, o| results.lock().unwrap().push((i, o)));
        assert!(results.into_inner().unwrap().iter().all(|(_, o)| *o == Outcome::AlreadyHasGps));
        let lat: f64 = read_tag(&paths[0], "-GPSLatitude").parse().unwrap();
        assert!((lat - first[0].point.lat).abs() < 1e-6, "{lat}");
    }

    #[test]
    fn scan_falls_back_when_gps_block_is_out_of_reach() {
        let p = crate::exif_read::tests::far_gps_file();
        let seen = Mutex::new(Vec::new());
        scan(Some(&tool()), std::slice::from_ref(&p), &AtomicBool::new(false), |i| seen.lock().unwrap().push(i));
        let seen = seen.into_inner().unwrap();
        assert!(seen[0].has_gps && seen[0].local_time.is_some(), "{seen:?}");
    }

    #[test]
    fn worker_counts_are_bounded() {
        assert!((1..=4).contains(&tool_workers()));
        assert!((1..=8).contains(&read_workers()));
    }
}
