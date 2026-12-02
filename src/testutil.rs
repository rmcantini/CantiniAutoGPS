//! Helpers shared by tests.

use crate::exiftool::{find_exiftool, ExifTool};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub fn tool() -> ExifTool {
    find_exiftool().expect("ExifTool is needed for these tests")
}

/// A fresh, empty directory under the system temp dir.
pub fn tempdir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cantini-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes a valid 1×1 8-bit grayscale uncompressed little-endian TIFF.
pub fn tiny_tiff(path: &Path) {
    const DATA_OFFSET: u32 = 8 + 2 + 8 * 12 + 4;
    let entries: [(u16, u16, u32); 8] = [
        (256, 3, 1),           // ImageWidth
        (257, 3, 1),           // ImageLength
        (258, 3, 8),           // BitsPerSample
        (259, 3, 1),           // Compression: none
        (262, 3, 1),           // PhotometricInterpretation: black is zero
        (273, 4, DATA_OFFSET), // StripOffsets
        (278, 3, 1),           // RowsPerStrip
        (279, 4, 1),           // StripByteCounts
    ];
    let mut b: Vec<u8> = b"II*\0".to_vec();
    b.extend(8u32.to_le_bytes());
    b.extend((entries.len() as u16).to_le_bytes());
    for (tag, typ, value) in entries {
        b.extend(tag.to_le_bytes());
        b.extend(typ.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        b.extend(value.to_le_bytes()); // a SHORT sits in the low bytes, little-endian
    }
    b.extend(0u32.to_le_bytes());
    b.push(0x80);
    std::fs::write(path, b).unwrap();
}
