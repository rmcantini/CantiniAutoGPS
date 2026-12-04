//! Tagging rules: which photos to tag, what to write, and how to read ExifTool's answers.
//! No UI code lives here.

use crate::track::{Placement, Point, Track};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const PHOTO_EXTS: &[&str] = &[
    "dng", "jpg", "jpeg", "tif", "tiff", "heic", "cr2", "cr3", "arw", "nef", "orf", "raf", "rw2",
];

fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn is_photo(path: &Path) -> bool {
    has_ext(path, PHOTO_EXTS)
}

pub fn is_gpx(path: &Path) -> bool {
    has_ext(path, &["gpx"])
}

/// Replaces folders with the files inside them (recursively); plain files pass through.
pub fn expand_dirs(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                children.sort();
                out.extend(expand_dirs(children));
            }
        } else {
            out.push(p);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// Camera clock offset from UTC, e.g. "-03:00".
    pub tz: String,
    /// Seconds added to every photo time (positive if the camera clock runs behind).
    pub drift_secs: i64,
    pub keep_backup: bool,
    pub replace_existing_gps: bool,
    /// Photos without an exact match use the nearest track point within this many seconds.
    pub snap_secs: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Tagged,
    /// Tagged with the nearest track point, `off_secs` away from the photo's time.
    Approximate { off_secs: i64 },
    AlreadyHasGps,
    NoCaptureTime,
    NoMatch(String),
    Failed(String),
}

/// One photo that will be written.
#[derive(Clone, Debug, PartialEq)]
pub struct TagJob {
    /// Position in the photo list the job was planned from.
    pub index: usize,
    pub path: PathBuf,
    /// The photo's time in UTC (seconds since epoch).
    pub utc: i64,
    pub point: Point,
    /// `Some(off_secs)` when snapped to the nearest point.
    pub approximate: Option<i64>,
}

/// Splits photos into jobs for ExifTool and outcomes that are settled without it.
pub fn plan(photos: &[PhotoInfo], track: &Track, opts: &Options) -> (Vec<TagJob>, Vec<(usize, Outcome)>) {
    let tz = parse_offset(&opts.tz).unwrap_or(0);
    let mut jobs = Vec::new();
    let mut settled = Vec::new();
    for (index, photo) in photos.iter().enumerate() {
        let Some(local) = photo.local_time else {
            settled.push((index, Outcome::NoCaptureTime));
            continue;
        };
        if photo.has_gps && !opts.replace_existing_gps {
            settled.push((index, Outcome::AlreadyHasGps));
            continue;
        }
        let utc = local - tz + opts.drift_secs;
        let (point, approximate) = match track.locate(utc, opts.snap_secs) {
            Placement::Exact(p) => (p, None),
            Placement::Approximate { point, off_secs } => (point, Some(off_secs)),
            Placement::NoMatch => {
                let why = if opts.snap_secs > 0 {
                    format!("No track point within {}", human_duration(opts.snap_secs))
                } else {
                    "No track point at this time".to_string()
                };
                settled.push((index, Outcome::NoMatch(why)));
                continue;
            }
        };
        jobs.push(TagJob { index, path: photo.path.clone(), utc, point, approximate });
    }
    (jobs, settled)
}

/// ExifTool arguments that write `job`'s position.
pub fn write_args(job: &TagJob, opts: &Options) -> Vec<OsString> {
    let p = job.point;
    let (y, mo, d, h, mi, sec) = civil(job.utc);
    let mut args: Vec<String> = vec![
        format!("-GPSLatitude={:.7}", p.lat.abs()),
        format!("-GPSLatitudeRef={}", if p.lat < 0.0 { "S" } else { "N" }),
        format!("-GPSLongitude={:.7}", p.lon.abs()),
        format!("-GPSLongitudeRef={}", if p.lon < 0.0 { "W" } else { "E" }),
    ];
    if let Some(ele) = p.ele {
        args.push(format!("-GPSAltitude={:.1}", ele.abs()));
        args.push(format!("-GPSAltitudeRef#={}", u8::from(ele < 0.0)));
    }
    args.push(format!("-GPSDateStamp={y:04}:{mo:02}:{d:02}"));
    args.push(format!("-GPSTimeStamp={h:02}:{mi:02}:{sec:02}"));
    if !opts.replace_existing_gps {
        // The scan already skipped these; checking again while writing also covers files
        // tagged earlier in this session or changed since they were read.
        args.push("-if".into());
        args.push("not defined $GPS:GPSLatitude".into());
    }
    if !opts.keep_backup {
        args.push("-overwrite_original".into());
    }
    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    args.push(job.path.clone().into());
    args
}

pub fn write_outcome(stdout: &str, stderr: &str, job: &TagJob) -> Outcome {
    let summary = |text: &str| stdout.lines().any(|l| l.trim() == text);
    if summary("1 files failed condition") {
        return Outcome::AlreadyHasGps;
    }
    if summary("1 image files updated") {
        match job.approximate {
            Some(off_secs) => Outcome::Approximate { off_secs },
            None => Outcome::Tagged,
        }
    } else {
        let msg = first_line(stderr);
        Outcome::Failed(if msg.is_empty() { first_line(stdout) } else { msg })
    }
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains("image files"))
        .unwrap_or("")
        .to_string()
}

/// Photo files from `incoming` that are not in `known`, each once, in order.
pub fn new_paths(known: &HashSet<PathBuf>, incoming: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    incoming
        .into_iter()
        .filter(|p| is_photo(p) && !known.contains(p) && seen.insert(p.clone()))
        .collect()
}

// ---------------------------------------------------------------- scanning

#[derive(Clone, Debug, Default)]
pub struct PhotoInfo {
    pub path: PathBuf,
    /// Capture time as seconds since epoch, treating the camera's local clock as UTC.
    pub local_time: Option<i64>,
    /// `OffsetTimeOriginal`, e.g. "-03:00".
    pub offset: Option<String>,
    pub has_gps: bool,
}

pub fn parse_scan_output(paths: &[PathBuf], out: &str) -> Vec<PhotoInfo> {
    let mut lines = out.lines();
    paths
        .iter()
        .map(|path| {
            let line = lines.next().unwrap_or("");
            let mut cols = line.split('\t').map(str::trim);
            let dt = cols.next().unwrap_or("-");
            let off = cols.next().unwrap_or("-");
            let lat = cols.next().unwrap_or("-");
            PhotoInfo {
                path: path.clone(),
                local_time: parse_exif_datetime(dt),
                offset: (off != "-" && parse_offset(off).is_some()).then(|| off.to_string()),
                has_gps: lat != "-" && !lat.is_empty(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------- time helpers

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn to_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 24 || mi > 59 || s > 60 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s)
}

/// "2024:05:01 12:30:00" (anything after the seconds is ignored).
pub fn parse_exif_datetime(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    to_epoch(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)
}

/// "-03:00" -> -10800.
pub fn parse_offset(s: &str) -> Option<i64> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (h, m) = s.get(1..)?.split_once(':')?;
    Some(sign * (h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60))
}

/// "2024-05-01T12:30:00Z" or with a "+hh:mm" offset or fractional seconds.
pub fn parse_iso_datetime(s: &str) -> Option<i64> {
    let s = s.trim();
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let base = to_epoch(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)?;
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        rest = frac.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let off = if rest.is_empty() || rest == "Z" { 0 } else { parse_offset(rest)? };
    Some(base - off)
}

/// "45 s", "15 min", "2 h", "1 h 30 min".
pub fn human_duration(secs: i64) -> String {
    let secs = secs.abs();
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    match (h, m) {
        (0, 0) => format!("{secs} s"),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

pub fn format_epoch(t: i64) -> String {
    let (y, m, d, h, mi, _) = civil(t);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

/// (year, month, day, hour, minute, second) for epoch seconds.
fn civil(t: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    // civil_from_days
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_and_iso_times_agree() {
        let a = parse_exif_datetime("2024:05:01 12:30:00").unwrap();
        let b = parse_iso_datetime("2024-05-01T12:30:00Z").unwrap();
        assert_eq!(a, b);
        assert_eq!(parse_iso_datetime("2024-05-01T09:30:00.250-03:00").unwrap(), b);
        assert_eq!(parse_exif_datetime("-"), None);
    }

    #[test]
    fn epoch_round_trip() {
        let t = parse_exif_datetime("2024:02:29 23:59:00").unwrap();
        assert_eq!(format_epoch(t), "2024-02-29 23:59");
        assert_eq!(parse_exif_datetime("1970:01:01 00:00:00"), Some(0));
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_offset("-03:00"), Some(-10800));
        assert_eq!(parse_offset("+05:30"), Some(19800));
        assert_eq!(parse_offset("UTC"), None);
    }

    // ---- planning and writing

    /// Track at 2024-05-01 12:00–12:02 UTC near São Paulo.
    fn track() -> Track {
        crate::track::parse_gpx(
            r#"<trkpt lat="-23.5" lon="-46.6"><ele>-5</ele><time>2024-05-01T12:00:00Z</time></trkpt>
               <trkpt lat="-23.5" lon="-46.6"><ele>-5</ele><time>2024-05-01T12:02:00Z</time></trkpt>"#,
        )
    }

    fn opts() -> Options {
        Options {
            tz: "+00:00".into(),
            drift_secs: 0,
            keep_backup: true,
            replace_existing_gps: false,
            snap_secs: 7200,
        }
    }

    fn photo(time: Option<&str>, has_gps: bool) -> PhotoInfo {
        PhotoInfo {
            path: PathBuf::from("p.dng"),
            local_time: time.and_then(parse_exif_datetime),
            offset: None,
            has_gps,
        }
    }

    fn job_at(utc: i64, approximate: Option<i64>) -> TagJob {
        TagJob {
            index: 0,
            path: "p.dng".into(),
            utc,
            point: crate::track::Point { t: utc, lat: -23.5, lon: -46.6, ele: Some(-5.0) },
            approximate,
        }
    }

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn plan_settles_without_exiftool() {
        let photos = [
            photo(None, false),
            photo(Some("2024:05:01 12:01:00"), true),
            photo(Some("2024:05:03 12:00:00"), false),
            photo(Some("2024:05:01 12:01:00"), false),
        ];
        let (jobs, settled) = plan(&photos, &track(), &opts());
        assert_eq!(settled[0], (0, Outcome::NoCaptureTime));
        assert_eq!(settled[1], (1, Outcome::AlreadyHasGps));
        assert!(matches!(settled[2], (2, Outcome::NoMatch(_))));
        assert_eq!(settled.len(), 3);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].index, jobs[0].approximate), (3, None));
    }

    #[test]
    fn plan_replaces_gps_when_asked() {
        let o = Options { replace_existing_gps: true, ..opts() };
        let (jobs, settled) = plan(&[photo(Some("2024:05:01 12:01:00"), true)], &track(), &o);
        assert_eq!((jobs.len(), settled.len()), (1, 0));
    }

    #[test]
    fn plan_applies_tz_and_drift() {
        let o = Options { tz: "-03:00".into(), drift_secs: 30, ..opts() };
        let p = photo(Some("2024:05:01 09:01:00"), false);
        let (jobs, _) = plan(std::slice::from_ref(&p), &track(), &o);
        assert_eq!(jobs[0].utc, p.local_time.unwrap() + 10800 + 30);
    }

    #[test]
    fn plan_marks_snapped_photos() {
        let (jobs, _) = plan(&[photo(Some("2024:05:01 12:30:00"), false)], &track(), &opts());
        assert_eq!(jobs[0].approximate, Some(28 * 60));
    }

    #[test]
    fn write_args_southwest_with_altitude() {
        let utc = parse_exif_datetime("2024:05:01 12:01:02").unwrap();
        let args = strings(write_args(&job_at(utc, None), &opts()));
        for a in [
            "-GPSLatitude=23.5000000",
            "-GPSLatitudeRef=S",
            "-GPSLongitude=46.6000000",
            "-GPSLongitudeRef=W",
            "-GPSAltitude=5.0",
            "-GPSAltitudeRef#=1",
            "-GPSDateStamp=2024:05:01",
            "-GPSTimeStamp=12:01:02",
        ] {
            assert!(args.contains(&a.to_string()), "missing {a} in {args:?}");
        }
        assert!(!args.contains(&"-overwrite_original".to_string()));
        assert_eq!(args.last().unwrap(), "p.dng");
        let no_backup = Options { keep_backup: false, ..opts() };
        assert!(strings(write_args(&job_at(utc, None), &no_backup)).contains(&"-overwrite_original".into()));
    }

    #[test]
    fn write_outcome_marks_approximate() {
        let updated = "    1 image files updated\n";
        assert_eq!(write_outcome(updated, "", &job_at(0, Some(940))), Outcome::Approximate { off_secs: 940 });
        assert_eq!(write_outcome(updated, "", &job_at(0, None)), Outcome::Tagged);
        assert_eq!(
            write_outcome("    0 image files updated\n", "Error: x\n", &job_at(0, None)),
            Outcome::Failed("Error: x".into())
        );
    }

    #[test]
    fn write_outcome_needs_exactly_one_update() {
        let o = write_outcome("   11 image files updated\n", "", &job_at(0, None));
        assert!(matches!(o, Outcome::Failed(_)), "{o:?}");
    }

    #[test]
    fn failed_condition_means_already_has_gps() {
        let out = "    0 image files updated\n    1 files failed condition\n";
        assert_eq!(write_outcome(out, "", &job_at(0, None)), Outcome::AlreadyHasGps);
    }

    #[test]
    fn write_args_guard_existing_gps_unless_replacing() {
        let args = strings(write_args(&job_at(0, None), &opts()));
        let i = args.iter().position(|a| a == "-if").expect("guard when Replace is off");
        assert_eq!(args[i + 1], "not defined $GPS:GPSLatitude");
        let replace = Options { replace_existing_gps: true, ..opts() };
        assert!(!strings(write_args(&job_at(0, None), &replace)).contains(&"-if".to_string()));
    }

    #[test]
    fn new_paths_skips_known_and_repeated() {
        let known: HashSet<PathBuf> = [PathBuf::from("a.dng")].into();
        let incoming = ["a.dng", "b.dng", "b.dng", "c.gpx", "d.txt"].map(PathBuf::from).to_vec();
        assert_eq!(new_paths(&known, incoming), vec![PathBuf::from("b.dng")]);
    }

    #[test]
    fn human_durations() {
        assert_eq!(human_duration(45), "45 s");
        assert_eq!(human_duration(15 * 60 + 20), "15 min");
        assert_eq!(human_duration(7200), "2 h");
        assert_eq!(human_duration(5400), "1 h 30 min");
    }

    #[test]
    fn parses_scan_rows() {
        let paths = vec![PathBuf::from("a.dng"), PathBuf::from("b.dng")];
        let out = "2024:05:01 12:30:00\t-03:00\t-\n-\t-\t12 deg 1' 2.00\" S\n";
        let info = parse_scan_output(&paths, out);
        assert_eq!(info[0].offset.as_deref(), Some("-03:00"));
        assert!(!info[0].has_gps);
        assert!(info[1].local_time.is_none() && info[1].has_gps);
    }
}
