# Large batches (1,000+ photos) — design

## Why

Tagging ~600 DNGs made the app look frozen. It must handle 1,000+ photos per run, stay
responsive, finish as fast as the hardware allows, and stay a light app. Photos with no exact
track match should still get the closest location we have, within a limit.

## Goals

- Smooth UI with 1,000+ photos: no work on the UI thread beyond drawing.
- Fastest possible end-to-end time; the disk, not the app, should be the bottleneck.
- Snap photos without an exact match to the closest track point, within an adjustable limit,
  and flag them as approximate.
- A UI built for big lists: real progress, filters, and a jump to problem photos.

## Non-goals

- Writing metadata without ExifTool.
- Thumbnails, maps, or previews.
- Changing supported formats.

## Anti-goals (failure even if it "works")

- Damaging or losing an original photo.
- Silently placing a photo far from where it was taken (snapped photos must be visible as such).
- Making the app noticeably heavier (big dependencies, high memory use).

## Approaches considered

1. **Chosen — the app reads times and computes positions; ExifTool only writes.** A small
   pure-Rust EXIF reader gets capture times from the start of each file, the app parses each
   GPX once and computes every position (including snapping), and a pool of long-running
   ExifTool processes writes coordinates in parallel. Fastest, and the only option that gives
   exact control over snapping.
2. Keep ExifTool for reading and geotagging, but with persistent processes. Less code, but
   reading stays in Perl, GPX is re-parsed per photo, and ExifTool blends across long gaps
   instead of using the nearest real point.
3. Drop ExifTool and write metadata natively. Lightest, but writing into raw formats ourselves
   risks damaging originals. Rejected.

## Design

### Reading photos (scan)

- Runs on background threads, one file per task, with "Reading N of M" progress.
- Native reader (`kamadak-exif`, pure Rust, small) for DNG, JPEG, TIFF, HEIC, NEF, ARW, CR2,
  ORF, RW2. Read only a bounded prefix of the file (e.g. first 512 KB), never the whole raw.
- Extracts `DateTimeOriginal`, `OffsetTimeOriginal`, and whether GPS is present.
- Anything the native reader can't handle (CR3, RAF, unusual layouts) falls back to the
  ExifTool pool, one photo per command, so results can never misalign.
- Expanding dropped folders and de-duplicating (HashSet of paths) also runs off the UI thread.

### Track and position math

- Each GPX is parsed once into sorted `(utc_time, lat, lon, ele)` points; multiple tracks merge.
- For each photo (UTC = camera time − time zone + clock correction), binary-search the track:
  - Between two points no more than **5 minutes** apart → linear blend (exact).
  - Otherwise → the nearest real point, if it is within the **snap limit** (default 2 h,
    adjustable in the UI, remembered between runs) → marked **Approximate**.
  - Beyond the limit → No match.
- The coverage preview ("N of M photos fall within the track") uses the same math, so it
  predicts exact / approximate / no match before tagging.

### Writing (tag)

- A pool of ExifTool processes started with `-stay_open True -@ -`, one command per photo with
  `-execute`, so each photo gets its own result. Pool size: `min(4, CPU cores)`; DNG writes
  rewrite the whole file, so more processes than that mostly fight over the disk.
- Each command writes explicit tags (`GPSLatitude/Ref`, `GPSLongitude/Ref`, `GPSAltitude/Ref`
  when known, `GPSDateStamp`, `GPSTimeStamp`), plus `-overwrite_original` when backups are off.
- Photos that already have GPS (when "Replace" is off), have no capture time, or have no match
  are settled without calling ExifTool at all.
- Windows: same pool, with `-charset filename=utf8` for non-ASCII paths.
- Cancel stops handing out new photos immediately; photos already in progress finish (no
  half-written files), then the processes are closed cleanly.

### UI

- Progress bar with "N of M", photos per second and time left; also for reading.
- Photo list grows to fill the free space in the window (virtualised rows, as now).
- Filter buttons with counts: All · Tagged · Approximate · No match · Failed · Already had GPS ·
  No capture time.
- The final summary is clickable and opens the matching filter.
- "Snap to closest point within [2 h]" setting in Time and options.
- Log stores problems only, capped (e.g. last 500 lines); per-photo status lives in the list.
- Results are applied by index (no list searches per message); messages are drained in
  batches per frame and repaints are throttled.

## Left to the builder

- Exact prefix size and fallback rules for the native reader.
- Repaint throttle interval and log cap.
- How the pool recovers if one ExifTool process dies (restart it, mark that photo Failed).
- Tests: position math (blend, snap, limit, multiple tracks), native reader on sample files,
  ExifTool pool on a few real files (tagged, backup on/off, replace on/off).
