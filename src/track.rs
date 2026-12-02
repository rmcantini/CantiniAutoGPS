//! GPS tracks: reading GPX files and finding where you were at a given moment.

#![allow(dead_code)] // TEMP: wired into the app in Task 6, then removed

use std::path::Path;

/// Track points closer together than this are blended; across longer gaps a photo snaps
/// to the nearest real point instead of a straight line between the two ends.
pub const BLEND_GAP_SECS: i64 = 300;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// UTC, seconds since epoch.
    pub t: i64,
    pub lat: f64,
    pub lon: f64,
    pub ele: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    points: Vec<Point>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
    Exact(Point),
    /// The nearest track point, `off_secs` away from the photo's time.
    Approximate { point: Point, off_secs: i64 },
    NoMatch,
}

/// Reads `<trkpt>` and `<rtept>` points that have a `<time>`. A small hand-written scan keeps
/// the app free of an XML dependency; GPX files from devices and apps are simple enough.
pub fn parse_gpx(text: &str) -> Track {
    let mut points = Vec::new();
    let mut rest = text;
    while let Some(start) = ["<trkpt", "<rtept"].iter().filter_map(|tag| rest.find(tag)).min() {
        rest = &rest[start + 6..];
        let Some(tag_end) = rest.find('>') else { break };
        let attrs = &rest[..tag_end];
        let self_closing = attrs.ends_with('/');
        let body_end = if self_closing {
            0
        } else {
            ["</trkpt>", "</rtept>"].iter().filter_map(|t| rest.find(t)).min().unwrap_or(rest.len())
        };
        let body = if self_closing { "" } else { &rest[tag_end..body_end.max(tag_end)] };
        let lat = attr(attrs, "lat").and_then(|v| v.parse::<f64>().ok());
        let lon = attr(attrs, "lon").and_then(|v| v.parse::<f64>().ok());
        let t = element(body, "time").and_then(crate::tagger::parse_iso_datetime);
        if let (Some(lat), Some(lon), Some(t)) = (lat, lon, t) {
            let ele = element(body, "ele").and_then(|v| v.trim().parse::<f64>().ok());
            points.push(Point { t, lat, lon, ele });
        }
        rest = &rest[body_end.max(tag_end)..];
    }
    Track::from_points(points)
}

/// Value of `name="..."` or `name='...'` inside a tag's attribute text.
fn attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let mut search = attrs;
    loop {
        let i = search.find(name)?;
        let before_ok = i == 0 || search.as_bytes()[i - 1].is_ascii_whitespace();
        let after = search[i + name.len()..].trim_start();
        if before_ok {
            if let Some(after_eq) = after.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                let quote = after_eq.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let value = &after_eq[1..];
                    return value.find(quote).map(|end| &value[..end]);
                }
            }
        }
        search = &search[i + name.len()..];
    }
}

fn element<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&format!("</{name}>"))?;
    Some(&body[start..start + end])
}

pub fn load_gpx(path: &Path) -> Option<Track> {
    let track = parse_gpx(&std::fs::read_to_string(path).ok()?);
    (track.len() > 0).then_some(track)
}

impl Track {
    fn from_points(mut points: Vec<Point>) -> Track {
        points.sort_by_key(|p| p.t);
        points.dedup_by_key(|p| p.t);
        Track { points }
    }

    pub fn merge(tracks: &[&Track]) -> Track {
        Track::from_points(tracks.iter().flat_map(|t| t.points.iter().copied()).collect())
    }

    pub fn range(&self) -> Option<(i64, i64)> {
        Some((self.points.first()?.t, self.points.last()?.t))
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// Where the track was at `utc`. Between points at most [`BLEND_GAP_SECS`] apart the
    /// position is blended; otherwise the nearest point is used if it is within `snap_secs`.
    pub fn locate(&self, utc: i64, snap_secs: i64) -> Placement {
        let i = self.points.partition_point(|p| p.t <= utc);
        let prev = i.checked_sub(1).map(|j| self.points[j]);
        let next = self.points.get(i).copied();
        if let Some(p) = prev.filter(|p| p.t == utc) {
            return Placement::Exact(p);
        }
        if let (Some(a), Some(b)) = (prev, next) {
            if b.t - a.t <= BLEND_GAP_SECS {
                let f = (utc - a.t) as f64 / (b.t - a.t) as f64;
                let mix = |x: f64, y: f64| x + (y - x) * f;
                return Placement::Exact(Point {
                    t: utc,
                    lat: mix(a.lat, b.lat),
                    lon: mix(a.lon, b.lon),
                    ele: a.ele.zip(b.ele).map(|(x, y)| mix(x, y)),
                });
            }
        }
        let nearest = [prev, next].into_iter().flatten().min_by_key(|p| (p.t - utc).abs());
        match nearest {
            Some(point) if (point.t - utc).abs() <= snap_secs => {
                Placement::Approximate { point, off_secs: (point.t - utc).abs() }
            }
            _ => Placement::NoMatch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(t: i64, lat: f64, lon: f64) -> Point {
        Point { t, lat, lon, ele: None }
    }

    /// Points at t=0 (0,0), t=60 (0,1), t=3660 (1,1): a 60 s gap, then a 3600 s gap.
    fn fixture() -> Track {
        Track { points: vec![pt(0, 0.0, 0.0), pt(60, 0.0, 1.0), pt(3660, 1.0, 1.0)] }
    }

    #[test]
    fn parses_trkpt_with_ele_and_reordered_attrs() {
        let gpx = r#"<gpx><trk><trkseg>
            <trkpt lon='-46.6' lat='-23.5'><ele>12.5</ele><time>2024-05-01T12:00:00Z</time></trkpt>
            <trkpt lat="1" lon="2"></trkpt>
            <trkpt lat="-23.6" lon="-46.7"><time>2024-05-01T12:01:00Z</time></trkpt>
        </trkseg></trk></gpx>"#;
        let t = parse_gpx(gpx);
        assert_eq!(t.len(), 2);
        let p = t.points[0];
        assert_eq!((p.lat, p.lon, p.ele), (-23.5, -46.6, Some(12.5)));
        assert_eq!(t.points[1].ele, None);
        assert_eq!(t.points[1].t - p.t, 60);
    }

    #[test]
    fn exact_on_point() {
        assert_eq!(fixture().locate(60, 7200), Placement::Exact(pt(60, 0.0, 1.0)));
    }

    #[test]
    fn blends_inside_short_gap() {
        match fixture().locate(30, 7200) {
            Placement::Exact(p) => {
                assert!((p.lon - 0.5).abs() < 1e-9);
                assert_eq!(p.lat, 0.0);
                assert_eq!(p.t, 30);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_gap_snaps_to_nearest() {
        assert_eq!(
            fixture().locate(1000, 7200),
            Placement::Approximate { point: pt(60, 0.0, 1.0), off_secs: 940 }
        );
    }

    #[test]
    fn before_start_snaps_to_first() {
        assert_eq!(
            fixture().locate(-600, 7200),
            Placement::Approximate { point: pt(0, 0.0, 0.0), off_secs: 600 }
        );
    }

    #[test]
    fn beyond_limit_is_no_match() {
        assert_eq!(fixture().locate(3660 + 7201, 7200), Placement::NoMatch);
    }

    #[test]
    fn zero_limit_disables_snapping() {
        assert_eq!(fixture().locate(1000, 0), Placement::NoMatch);
        assert!(matches!(fixture().locate(30, 0), Placement::Exact(_)));
    }

    #[test]
    fn merge_sorts_and_ranges() {
        let a = Track { points: vec![pt(100, 0.0, 0.0), pt(200, 0.0, 0.0)] };
        let b = Track { points: vec![pt(50, 0.0, 0.0), pt(200, 1.0, 1.0)] };
        let m = Track::merge(&[&a, &b]);
        assert_eq!(m.range(), Some((50, 200)));
        assert_eq!(m.len(), 3);
        assert!(m.points.windows(2).all(|w| w[0].t < w[1].t));
    }
}
