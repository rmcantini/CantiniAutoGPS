//! Reads capture time, time zone and existing GPS straight from the photo file, without
//! starting ExifTool. Only the start of large raw files is read.


use crate::tagger::{parse_exif_datetime, parse_offset, PhotoInfo};
use exif::{Context, Exif, In, Tag, Value};
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

/// How much of a TIFF-based raw (DNG, NEF, ARW, CR2, TIFF) is read.
pub const PREFIX_BYTES: usize = 1 << 20;
/// How much of a JPEG is read; its EXIF block is at the very start.
pub const JPEG_PREFIX_BYTES: usize = 256 << 10;

/// `None` means "couldn't tell": the caller asks ExifTool instead.
/// Returns `Some` only when `DateTimeOriginal` was found. `has_gps` means real coordinates;
/// an empty GPS block (only `GPSVersionID`, as many cameras write without a fix) is not one.
pub fn read_native(path: &Path) -> Option<PhotoInfo> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mut reader = exif::Reader::new();
    reader.continue_on_error(true);
    let (exif, gps_pointer) = match ext.as_str() {
        "dng" | "tif" | "tiff" | "nef" | "arw" | "cr2" => {
            let buf = read_prefix(path, PREFIX_BYTES)?;
            let pointer = ifd0_has_gps_pointer(&buf);
            (accept(reader.read_raw(buf))?, pointer)
        }
        "jpg" | "jpeg" => {
            let buf = read_prefix(path, JPEG_PREFIX_BYTES)?;
            (accept(reader.read_from_container(&mut Cursor::new(buf)))?, false)
        }
        "heic" => {
            let mut file = BufReader::new(File::open(path).ok()?);
            (accept(reader.read_from_container(&mut file))?, false)
        }
        _ => return None,
    };
    let local_time = ascii(&exif, Tag::DateTimeOriginal).and_then(|s| parse_exif_datetime(&s))?;
    let offset = ascii(&exif, Tag::OffsetTimeOriginal).filter(|o| parse_offset(o).is_some());
    let gps_fields = exif.fields().any(|f| f.tag.context() == Context::Gps);
    if gps_pointer && !gps_fields {
        return None; // a GPS block we couldn't read: let ExifTool decide
    }
    let has_gps = [Tag::GPSLatitude, Tag::GPSLongitude].iter().any(|&t| exif.get_field(t, In::PRIMARY).is_some());
    Some(PhotoInfo { path: path.to_path_buf(), local_time: Some(local_time), offset, has_gps })
}

fn read_prefix(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(limit.min(64 << 10));
    File::open(path).ok()?.take(limit as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Keeps whatever was readable: a cut-off file still yields the fields before the cut.
fn accept(result: Result<Exif, exif::Error>) -> Option<Exif> {
    match result {
        Ok(exif) => Some(exif),
        Err(exif::Error::PartialResult(partial)) => Some(partial.into_inner().0),
        Err(_) => None,
    }
}

fn ascii(exif: &Exif, tag: Tag) -> Option<String> {
    match &exif.get_field(tag, In::PRIMARY)?.value {
        Value::Ascii(v) => v.first().map(|b| String::from_utf8_lossy(b).trim().to_string()),
        _ => None,
    }
}

/// Whether IFD0 links to a GPS block. The EXIF library drops pointer entries while parsing,
/// and the block itself may lie past the part we read; then ExifTool has to look.
fn ifd0_has_gps_pointer(buf: &[u8]) -> bool {
    let le = match buf.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return false,
    };
    let u16_at = |i: usize| {
        let b: [u8; 2] = buf.get(i..i + 2)?.try_into().ok()?;
        Some(if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    };
    let u32_at = |i: usize| {
        let b: [u8; 4] = buf.get(i..i + 4)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    let Some(ifd) = u32_at(4).map(|o| o as usize) else { return false };
    let Some(count) = u16_at(ifd) else { return false };
    (0..count as usize).any(|i| u16_at(ifd + 2 + i * 12) == Some(0x8825))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tagger::parse_exif_datetime;
    use crate::testutil::{tempdir, tiny_tiff, tool};
    use std::ffi::OsString;
    use std::path::PathBuf;

    /// A tiny TIFF with the given ExifTool assignments written into it.
    fn tagged(name: &str, assignments: &[&str]) -> PathBuf {
        let path = tempdir().join(name);
        tiny_tiff(&path);
        if !assignments.is_empty() {
            let mut args: Vec<OsString> = assignments.iter().map(OsString::from).collect();
            args.push("-overwrite_original".into());
            args.push(path.clone().into());
            let r = tool().session().unwrap().exec(&args).unwrap();
            assert!(r.stdout.contains("1 image files updated"), "{r:?}");
        }
        path
    }

    const TIME: &str = "-DateTimeOriginal=2024:05:01 12:30:00";

    #[test]
    fn reads_time_offset_and_no_gps() {
        let p = tagged("a.tif", &[TIME, "-OffsetTimeOriginal=-03:00"]);
        let info = read_native(&p).expect("native read");
        assert_eq!(info.local_time, parse_exif_datetime("2024:05:01 12:30:00"));
        assert_eq!(info.offset.as_deref(), Some("-03:00"));
        assert!(!info.has_gps);
        assert_eq!(info.path, p);
    }

    #[test]
    fn detects_existing_gps() {
        let p = tagged("a.tif", &[TIME, "-GPSLatitude=10", "-GPSLatitudeRef=N"]);
        assert!(read_native(&p).unwrap().has_gps);
    }

    #[test]
    fn missing_capture_time_falls_back() {
        assert!(read_native(&tagged("a.tif", &[])).is_none());
    }

    #[test]
    fn unsupported_extension_falls_back() {
        let p = tagged("a.tif", &[TIME]);
        let renamed = p.with_extension("cr3");
        std::fs::rename(&p, &renamed).unwrap();
        assert!(read_native(&renamed).is_none());
    }

    /// Hand-built TIFF with its GPS block 2 MiB in, past the part we read.
    pub(crate) fn far_gps_file() -> PathBuf {
        // Hand-built little-endian TIFF: IFD0 links to an Exif block right after it (with the
        // capture time) and to a GPS block 2 MiB into the file, past the part we read.
        let gps_at: u32 = 2 << 20;
        let le16 = |v: u16| v.to_le_bytes();
        let le32 = |v: u32| v.to_le_bytes();
        let entry = |tag: u16, typ: u16, count: u32, value: [u8; 4]| {
            [&le16(tag)[..], &le16(typ), &le32(count), &value].concat()
        };
        let mut b: Vec<u8> = b"II*\0".to_vec();
        b.extend(le32(8));
        b.extend(le16(2)); // IFD0 at 8
        b.extend(entry(0x8769, 4, 1, le32(38))); // ExifIFDPointer
        b.extend(entry(0x8825, 4, 1, le32(gps_at))); // GPSInfoIFDPointer
        b.extend(le32(0));
        b.extend(le16(1)); // Exif IFD at 38
        b.extend(entry(0x9003, 2, 20, le32(56))); // DateTimeOriginal
        b.extend(le32(0));
        b.extend(b"2024:05:01 12:30:00\0"); // at 56
        b.resize(gps_at as usize, 0);
        b.extend(le16(2)); // GPS IFD
        b.extend(entry(1, 2, 2, *b"N\0\0\0")); // GPSLatitudeRef
        b.extend(entry(2, 5, 3, le32(gps_at + 2 + 2 * 12 + 4))); // GPSLatitude
        b.extend(le32(0));
        for (n, d) in [(10u32, 1u32), (0, 1), (0, 1)] {
            b.extend(le32(n));
            b.extend(le32(d));
        }
        let p = tempdir().join("far_gps.dng");
        std::fs::write(&p, b).unwrap();
        p
    }

    #[test]
    fn gps_block_out_of_reach_falls_back() {
        // IFD0 links to GPS, but we can't see what's in it: let ExifTool decide.
        assert!(read_native(&far_gps_file()).is_none());
    }

    #[test]
    fn empty_gps_block_is_not_a_location() {
        let p = tagged("a.tif", &[TIME, "-GPSVersionID=2.3.0.0"]);
        assert!(!read_native(&p).unwrap().has_gps);
    }

}
