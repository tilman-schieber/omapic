//! Pure-Rust EXIF GPS reader (JPEG, WebP, TIFF) + offline reverse geocoding
//! via `reverse_geocoder` (embedded GeoNames cities database, zero network).

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use reverse_geocoder::ReverseGeocoder;

#[derive(Debug, Clone, PartialEq)]
pub struct GeoInfo {
    pub lat: f64,
    pub lon: f64,
    pub location: String,
}

fn geocoder() -> &'static ReverseGeocoder {
    static GEO: OnceLock<ReverseGeocoder> = OnceLock::new();
    GEO.get_or_init(ReverseGeocoder::new)
}

/// Read EXIF GPS coordinates from `path` and offline reverse-geocode them to
/// `"City, Region, Country"` (or `"City, Country"`). Returns `None` if the
/// image has no valid GPS EXIF data.
pub fn extract_location(path: &Path) -> Option<GeoInfo> {
    let (lat, lon) = read_gps(path)?;
    let location = reverse_geocode(lat, lon);
    Some(GeoInfo { lat, lon, location })
}

pub fn reverse_geocode(lat: f64, lon: f64) -> String {
    let res = geocoder().search((lat, lon));
    let rec = res.record;
    let city = rec.name.trim();
    let region = rec.admin1.trim();
    let country = country_name(rec.cc.trim());

    let mut parts: Vec<&str> = Vec::new();
    if !city.is_empty() {
        parts.push(city);
    }
    if !region.is_empty() && !region.eq_ignore_ascii_case(city) && !region.chars().all(|c| c.is_ascii_digit()) {
        parts.push(region);
    }
    if !country.is_empty() && !country.eq_ignore_ascii_case(city) {
        parts.push(country);
    }
    parts.join(", ")
}

/// Extract `(latitude, longitude)` in decimal degrees from JPEG, WebP, or TIFF EXIF.
pub fn read_gps(path: &Path) -> Option<(f64, f64)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mut head = Vec::new();
    File::open(path).ok()?.take(256 * 1024).read_to_end(&mut head).ok()?;

    let tiff = match ext.as_str() {
        "jpg" | "jpeg" => find_jpeg_exif(&head)?,
        "webp" => find_webp_exif(&head)?,
        "tif" | "tiff" => head.as_slice(),
        _ => return None,
    };
    let (lat, lon) = parse_tiff_gps(tiff)?;
    // Reject invalid coordinates and Null Island (0, 0) placeholders from broken cameras.
    if !lat.is_finite()
        || !lon.is_finite()
        || lat.abs() > 90.0
        || lon.abs() > 180.0
        || (lat.abs() < 1e-5 && lon.abs() < 1e-5)
    {
        return None;
    }
    Some((lat, lon))
}

/// Extract photo capture timestamp (Unix seconds):
/// 1. EXIF `DateTimeOriginal` (0x9003), `DateTimeDigitized` (0x9004), or `DateTime` (0x0132)
/// 2. Filename timestamp (`YYYYMMDD_HHMMSS`, `YYYYMMDD`, `YYYY-MM-DD`, `YYYY_MM_DD`)
/// 3. `None` (caller falls back to `mtime` or folder year)
pub fn extract_taken_at(path: &Path) -> Option<i64> {
    if let Some(ts) = read_exif_taken_at(path) {
        return Some(ts);
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if let Some(ts) = parse_filename_timestamp(name) {
            return Some(ts);
        }
    }
    None
}

/// If a file has neither EXIF nor filename date and its filesystem `mtime` is in a
/// different year from an explicit `/YYYY/` parent folder, anchor it in that folder year
/// so copied/restored old scans don't pollute recent years like `2026`.
pub fn resolve_taken_at(path: &Path, mtime: Option<i64>) -> Option<i64> {
    if let Some(ts) = extract_taken_at(path) {
        return Some(ts);
    }
    if let Some(folder_year) = folder_year_from_path(path) {
        let mtime_year = mtime.map(unix_year);
        if mtime_year != Some(folder_year) {
            return Some(civil_to_unix(folder_year, 1, 1, 12, 0, 0));
        }
    }
    mtime
}

fn read_exif_taken_at(path: &Path) -> Option<i64> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mut head = Vec::new();
    File::open(path).ok()?.take(128 * 1024).read_to_end(&mut head).ok()?;
    let tiff = match ext.as_str() {
        "jpg" | "jpeg" => find_jpeg_exif(&head)?,
        "webp" => find_webp_exif(&head)?,
        "tif" | "tiff" => head.as_slice(),
        _ => return None,
    };
    parse_tiff_taken_at(tiff)
}

fn parse_tiff_taken_at(tiff: &[u8]) -> Option<i64> {
    let le = match tiff.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = tiff.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = tiff.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    let ascii_at = |entry: usize| -> Option<&str> {
        let typ = u16_at(entry + 2)?;
        let cnt = u32_at(entry + 4)? as usize;
        if typ != 2 || cnt < 19 || cnt > 64 {
            return None;
        }
        let off = u32_at(entry + 8)? as usize;
        let slice = tiff.get(off..off + cnt)?;
        std::str::from_utf8(slice).ok()
    };

    let ifd0 = u32_at(4)? as usize;
    let count0 = u16_at(ifd0)? as usize;
    let mut exif_ifd = None;
    let mut dt0: Option<i64> = None;
    for n in 0..count0 {
        let entry = ifd0 + 2 + n * 12;
        match u16_at(entry)? {
            0x8769 => exif_ifd = Some(u32_at(entry + 8)? as usize),
            0x0132 => {
                if let Some(s) = ascii_at(entry) {
                    dt0 = parse_exif_datetime(s);
                }
            }
            _ => {}
        }
    }
    if let Some(exif) = exif_ifd {
        let count = u16_at(exif)? as usize;
        let mut orig: Option<i64> = None;
        let mut dig: Option<i64> = None;
        for n in 0..count {
            let entry = exif + 2 + n * 12;
            match u16_at(entry)? {
                0x9003 => orig = ascii_at(entry).and_then(parse_exif_datetime),
                0x9004 => dig = ascii_at(entry).and_then(parse_exif_datetime),
                _ => {}
            }
        }
        if let Some(ts) = orig.or(dig) {
            return Some(ts);
        }
    }
    dt0
}

/// Camera identity from EXIF (empty strings when absent).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CameraInfo {
    pub make: String,
    pub model: String,
    pub lens: String,
}

/// Read EXIF `Make` (0x010F), `Model` (0x0110) and `LensModel` (0xA434) from the file header.
pub fn read_camera(path: &Path) -> CameraInfo {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mut head = Vec::new();
    let Ok(file) = File::open(path) else { return CameraInfo::default() };
    if file.take(128 * 1024).read_to_end(&mut head).is_err() {
        return CameraInfo::default();
    }
    let tiff = match ext.as_str() {
        "jpg" | "jpeg" => find_jpeg_exif(&head),
        "webp" => find_webp_exif(&head),
        "tif" | "tiff" => Some(head.as_slice()),
        _ => None,
    };
    tiff.map(parse_tiff_camera).unwrap_or_default()
}

fn parse_tiff_camera(tiff: &[u8]) -> CameraInfo {
    let le = match tiff.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return CameraInfo::default(),
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = tiff.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = tiff.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    // ASCII value of an IFD entry: inline when it fits in 4 bytes, else at the stored offset.
    let ascii_at = |entry: usize| -> Option<String> {
        if u16_at(entry + 2)? != 2 {
            return None;
        }
        let cnt = u32_at(entry + 4)? as usize;
        if cnt == 0 || cnt > 256 {
            return None;
        }
        let slice = if cnt <= 4 { tiff.get(entry + 8..entry + 8 + cnt)? } else { tiff.get(u32_at(entry + 8)? as usize..)?.get(..cnt)? };
        let s = String::from_utf8_lossy(slice);
        Some(s.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string())
    };
    let mut info = CameraInfo::default();
    let mut exif_ifd = None;
    let Some(ifd0) = u32_at(4).map(|o| o as usize) else { return info };
    let count0 = u16_at(ifd0).unwrap_or(0) as usize;
    for n in 0..count0 {
        let entry = ifd0 + 2 + n * 12;
        match u16_at(entry) {
            Some(0x010F) => info.make = ascii_at(entry).unwrap_or_default(),
            Some(0x0110) => info.model = ascii_at(entry).unwrap_or_default(),
            Some(0x8769) => exif_ifd = u32_at(entry + 8).map(|o| o as usize),
            None => break,
            _ => {}
        }
    }
    if let Some(exif) = exif_ifd {
        let count = u16_at(exif).unwrap_or(0) as usize;
        for n in 0..count {
            let entry = exif + 2 + n * 12;
            match u16_at(entry) {
                Some(0xA434) => info.lens = ascii_at(entry).unwrap_or_default(),
                None => break,
                _ => {}
            }
        }
    }
    info
}

fn parse_exif_datetime(s: &str) -> Option<i64> {
    let s = s.trim_matches('\0').trim();
    if s.len() < 19 {
        return None;
    }
    let y: i32 = s.get(0..4)?.parse().ok()?;
    let m: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let hh: u32 = s.get(11..13)?.parse().ok()?;
    let mm: u32 = s.get(14..16)?.parse().ok()?;
    let ss: u32 = s.get(17..19)?.parse().ok()?;
    valid_datetime(y, m, d, hh, mm, ss)
}

fn parse_filename_timestamp(name: &str) -> Option<i64> {
    let b = name.as_bytes();
    let is_sep = |c: u8| !c.is_ascii_digit();
    for i in 0..b.len() {
        if i > 0 && !is_sep(b[i - 1]) {
            continue;
        }
        if i + 4 > b.len() || !b[i..i + 4].iter().all(u8::is_ascii_digit) {
            continue;
        }
        let y: i32 = name[i..i + 4].parse().ok()?;
        if !(1900..=2099).contains(&y) {
            continue;
        }
        // `YYYYMMDD_HHMMSS` or `YYYYMMDD-HHMMSS` or `YYYYMMDD`
        if i + 8 <= b.len()
            && b[i + 4..i + 8].iter().all(u8::is_ascii_digit)
            && (i + 8 == b.len() || is_sep(b[i + 8]))
        {
            let m: u32 = name[i + 4..i + 6].parse().ok()?;
            let d: u32 = name[i + 6..i + 8].parse().ok()?;
            if i + 15 <= b.len()
                && matches!(b[i + 8], b'_' | b'-' | b' ' | b'T' | b't')
                && b[i + 9..i + 15].iter().all(u8::is_ascii_digit)
                && (i + 15 == b.len() || is_sep(b[i + 15]))
            {
                let hh: u32 = name[i + 9..i + 11].parse().ok()?;
                let mm: u32 = name[i + 11..i + 13].parse().ok()?;
                let ss: u32 = name[i + 13..i + 15].parse().ok()?;
                if let Some(ts) = valid_datetime(y, m, d, hh, mm, ss) {
                    return Some(ts);
                }
            }
            if let Some(ts) = valid_datetime(y, m, d, 12, 0, 0) {
                return Some(ts);
            }
        }
        // `YYYY-MM-DD` / `YYYY_MM_DD` (with optional ` HH-MM-SS`)
        if i + 10 <= b.len()
            && matches!(b[i + 4], b'-' | b'_' | b'.')
            && b[i + 5..i + 7].iter().all(u8::is_ascii_digit)
            && b[i + 7] == b[i + 4]
            && b[i + 8..i + 10].iter().all(u8::is_ascii_digit)
            && (i + 10 == b.len() || is_sep(b[i + 10]))
        {
            let m: u32 = name[i + 5..i + 7].parse().ok()?;
            let d: u32 = name[i + 8..i + 10].parse().ok()?;
            if i + 19 <= b.len()
                && matches!(b[i + 10], b'_' | b'-' | b' ' | b'T' | b't')
                && b[i + 11..i + 13].iter().all(u8::is_ascii_digit)
                && matches!(b[i + 13], b'-' | b':' | b'.' | b'_')
                && b[i + 14..i + 16].iter().all(u8::is_ascii_digit)
                && b[i + 16] == b[i + 13]
                && b[i + 17..i + 19].iter().all(u8::is_ascii_digit)
            {
                let hh: u32 = name[i + 11..i + 13].parse().ok()?;
                let mm: u32 = name[i + 14..i + 16].parse().ok()?;
                let ss: u32 = name[i + 17..i + 19].parse().ok()?;
                if let Some(ts) = valid_datetime(y, m, d, hh, mm, ss) {
                    return Some(ts);
                }
            }
            if let Some(ts) = valid_datetime(y, m, d, 12, 0, 0) {
                return Some(ts);
            }
        }
    }
    None
}

fn folder_year_from_path(path: &Path) -> Option<i32> {
    let mut parent = path.parent();
    while let Some(p) = parent {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(y) = name.parse::<i32>() {
                    if (1900..=2099).contains(&y) {
                        return Some(y);
                    }
                }
            }
        }
        parent = p.parent();
    }
    None
}

fn valid_datetime(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> Option<i64> {
    if !(1900..=2099).contains(&y) || !(1..=12).contains(&m) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    let max_d = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    if !(1..=max_d).contains(&d) {
        return None;
    }
    Some(civil_to_unix(y, m, d, hh, mm, ss))
}

fn civil_to_unix(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (i64::from(m) + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(hh) * 3_600 + i64::from(mm) * 60 + i64::from(ss)
}

/// Split a naive local-time Unix timestamp into `(year, month, day, weekday 0=Mon)`.
fn unix_civil(ts: i64) -> (i32, u32, u32, u32) {
    let days = ts.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    // 1970-01-01 was a Thursday (index 3 with Monday = 0).
    let wd = (days + 3).rem_euclid(7) as u32;
    (y, m, d, wd)
}

/// Human-readable capture time for the VLM prompt, e.g.
/// `Saturday 2026-12-05, 16:09 local time (late afternoon, winter)`.
/// `with_time = false` when only the day is trustworthy.
pub fn describe_taken_at(ts: i64, with_time: bool) -> String {
    const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    let (y, m, d, wd) = unix_civil(ts);
    let season = match m {
        12 | 1 | 2 => "winter",
        3..=5 => "spring",
        6..=8 => "summer",
        _ => "autumn",
    };
    let date = format!("{} {y:04}-{m:02}-{d:02}", WEEKDAYS[wd as usize]);
    if !with_time {
        return format!("{date} ({season})");
    }
    let secs = ts.rem_euclid(86_400);
    let (hh, mm) = (secs / 3600, (secs % 3600) / 60);
    let part = match hh {
        5..=7 => "early morning",
        8..=10 => "morning",
        11..=13 => "midday",
        14..=15 => "afternoon",
        16..=17 => "late afternoon",
        18..=20 => "evening",
        21..=23 => "night",
        _ => "late night",
    };
    format!("{date}, {hh:02}:{mm:02} local time ({part}, {season})")
}

fn unix_year(ts: i64) -> i32 {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2)) as i32
}

fn find_jpeg_exif(data: &[u8]) -> Option<&[u8]> {
    if data.get(..2) != Some(&[0xff, 0xd8]) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xff {
            break;
        }
        let marker = data[i + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > data.len() {
            break;
        }
        if marker == 0xe1 && data.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            return Some(&data[i + 10..i + 2 + seg_len]);
        }
        i += 2 + seg_len;
    }
    None
}

fn find_webp_exif(data: &[u8]) -> Option<&[u8]> {
    if data.get(..4) != Some(b"RIFF") || data.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let mut i = 12;
    while i + 8 <= data.len() {
        let fourcc = &data[i..i + 4];
        let size = u32::from_le_bytes([data[i + 4], data[i + 5], data[i + 6], data[i + 7]]) as usize;
        let payload = data.get(i + 8..i + 8 + size)?;
        if fourcc == b"EXIF" {
            return Some(payload.strip_prefix(b"Exif\0\0").unwrap_or(payload));
        }
        i += 8 + size + (size & 1);
    }
    None
}

fn parse_tiff_gps(tiff: &[u8]) -> Option<(f64, f64)> {
    let le = match tiff.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = tiff.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = tiff.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    let rational_at = |o: usize| -> Option<f64> {
        let num = u32_at(o)? as f64;
        let den = u32_at(o + 4)? as f64;
        if den == 0.0 { None } else { Some(num / den) }
    };

    // Locate GPSInfoIFDPointer (tag 0x8825) in IFD0.
    let ifd0 = u32_at(4)? as usize;
    let count0 = u16_at(ifd0)? as usize;
    let mut gps_ifd = None;
    for n in 0..count0 {
        let entry = ifd0 + 2 + n * 12;
        if u16_at(entry) == Some(0x8825) {
            gps_ifd = Some(u32_at(entry + 8)? as usize);
            break;
        }
    }
    let gps_ifd = gps_ifd?;
    let count = u16_at(gps_ifd)? as usize;

    let mut lat_ref: Option<u8> = None;
    let mut lon_ref: Option<u8> = None;
    let mut lat_dms: Option<(f64, f64, f64)> = None;
    let mut lon_dms: Option<(f64, f64, f64)> = None;

    for n in 0..count {
        let entry = gps_ifd + 2 + n * 12;
        let tag = u16_at(entry)?;
        let typ = u16_at(entry + 2)?;
        let cnt = u32_at(entry + 4)?;
        match tag {
            1 if typ == 2 && cnt >= 1 => lat_ref = tiff.get(entry + 8).copied(),
            3 if typ == 2 && cnt >= 1 => lon_ref = tiff.get(entry + 8).copied(),
            2 if typ == 5 && cnt == 3 => {
                let off = u32_at(entry + 8)? as usize;
                lat_dms = Some((rational_at(off)?, rational_at(off + 8)?, rational_at(off + 16)?));
            }
            4 if typ == 5 && cnt == 3 => {
                let off = u32_at(entry + 8)? as usize;
                lon_dms = Some((rational_at(off)?, rational_at(off + 8)?, rational_at(off + 16)?));
            }
            _ => {}
        }
    }

    let (ld, lm, ls) = lat_dms?;
    let (od, om, os) = lon_dms?;
    let mut lat = ld + lm / 60.0 + ls / 3600.0;
    let mut lon = od + om / 60.0 + os / 3600.0;
    if matches!(lat_ref, Some(b'S' | b's')) {
        lat = -lat;
    }
    if matches!(lon_ref, Some(b'W' | b'w')) {
        lon = -lon;
    }
    Some((lat, lon))
}

fn country_name(code: &str) -> &str {
    match code {
        "AD" => "Andorra", "AE" => "United Arab Emirates", "AF" => "Afghanistan", "AG" => "Antigua and Barbuda",
        "AL" => "Albania", "AM" => "Armenia", "AO" => "Angola", "AQ" => "Antarctica", "AR" => "Argentina",
        "AT" => "Austria", "AU" => "Australia", "AW" => "Aruba", "AZ" => "Azerbaijan",
        "BA" => "Bosnia and Herzegovina", "BB" => "Barbados", "BD" => "Bangladesh", "BE" => "Belgium",
        "BF" => "Burkina Faso", "BG" => "Bulgaria", "BH" => "Bahrain", "BI" => "Burundi", "BJ" => "Benin",
        "BM" => "Bermuda", "BN" => "Brunei", "BO" => "Bolivia", "BR" => "Brazil", "BS" => "Bahamas",
        "BT" => "Bhutan", "BW" => "Botswana", "BY" => "Belarus", "BZ" => "Belize",
        "CA" => "Canada", "CD" => "DR Congo", "CF" => "Central African Republic", "CG" => "Congo",
        "CH" => "Switzerland", "CI" => "Ivory Coast", "CL" => "Chile", "CM" => "Cameroon", "CN" => "China",
        "CO" => "Colombia", "CR" => "Costa Rica", "CU" => "Cuba", "CV" => "Cape Verde", "CY" => "Cyprus",
        "CZ" => "Czechia", "DE" => "Germany", "DJ" => "Djibouti", "DK" => "Denmark", "DM" => "Dominica",
        "DO" => "Dominican Republic", "DZ" => "Algeria", "EC" => "Ecuador", "EE" => "Estonia", "EG" => "Egypt",
        "ER" => "Eritrea", "ES" => "Spain", "ET" => "Ethiopia", "FI" => "Finland", "FJ" => "Fiji",
        "FO" => "Faroe Islands", "FR" => "France", "GA" => "Gabon", "GB" => "United Kingdom", "GD" => "Grenada",
        "GE" => "Georgia", "GF" => "French Guiana", "GH" => "Ghana", "GI" => "Gibraltar", "GL" => "Greenland",
        "GM" => "Gambia", "GN" => "Guinea", "GP" => "Guadeloupe", "GR" => "Greece", "GT" => "Guatemala",
        "GU" => "Guam", "GW" => "Guinea-Bissau", "GY" => "Guyana", "HK" => "Hong Kong", "HN" => "Honduras",
        "HR" => "Croatia", "HT" => "Haiti", "HU" => "Hungary", "ID" => "Indonesia", "IE" => "Ireland",
        "IL" => "Israel", "IM" => "Isle of Man", "IN" => "India", "IQ" => "Iraq", "IR" => "Iran",
        "IS" => "Iceland", "IT" => "Italy", "JE" => "Jersey", "JM" => "Jamaica", "JO" => "Jordan",
        "JP" => "Japan", "KE" => "Kenya", "KG" => "Kyrgyzstan", "KH" => "Cambodia", "KI" => "Kiribati",
        "KM" => "Comoros", "KN" => "Saint Kitts and Nevis", "KP" => "North Korea", "KR" => "South Korea",
        "KW" => "Kuwait", "KY" => "Cayman Islands", "KZ" => "Kazakhstan", "LA" => "Laos", "LB" => "Lebanon",
        "LC" => "Saint Lucia", "LI" => "Liechtenstein", "LK" => "Sri Lanka", "LR" => "Liberia", "LS" => "Lesotho",
        "LT" => "Lithuania", "LU" => "Luxembourg", "LV" => "Latvia", "LY" => "Libya", "MA" => "Morocco",
        "MC" => "Monaco", "MD" => "Moldova", "ME" => "Montenegro", "MG" => "Madagascar", "MK" => "North Macedonia",
        "ML" => "Mali", "MM" => "Myanmar", "MN" => "Mongolia", "MO" => "Macao", "MQ" => "Martinique",
        "MR" => "Mauritania", "MT" => "Malta", "MU" => "Mauritius", "MV" => "Maldives", "MW" => "Malawi",
        "MX" => "Mexico", "MY" => "Malaysia", "MZ" => "Mozambique", "NA" => "Namibia", "NC" => "New Caledonia",
        "NE" => "Niger", "NG" => "Nigeria", "NI" => "Nicaragua", "NL" => "Netherlands", "NO" => "Norway",
        "NP" => "Nepal", "NZ" => "New Zealand", "OM" => "Oman", "PA" => "Panama", "PE" => "Peru",
        "PF" => "French Polynesia", "PG" => "Papua New Guinea", "PH" => "Philippines", "PK" => "Pakistan",
        "PL" => "Poland", "PR" => "Puerto Rico", "PS" => "Palestine", "PT" => "Portugal", "PY" => "Paraguay",
        "QA" => "Qatar", "RE" => "Reunion", "RO" => "Romania", "RS" => "Serbia", "RU" => "Russia",
        "RW" => "Rwanda", "SA" => "Saudi Arabia", "SB" => "Solomon Islands", "SC" => "Seychelles", "SD" => "Sudan",
        "SE" => "Sweden", "SG" => "Singapore", "SI" => "Slovenia", "SK" => "Slovakia", "SL" => "Sierra Leone",
        "SM" => "San Marino", "SN" => "Senegal", "SO" => "Somalia", "SR" => "Suriname", "SS" => "South Sudan",
        "SV" => "El Salvador", "SY" => "Syria", "SZ" => "Eswatini", "TD" => "Chad", "TG" => "Togo",
        "TH" => "Thailand", "TJ" => "Tajikistan", "TL" => "Timor-Leste", "TM" => "Turkmenistan", "TN" => "Tunisia",
        "TO" => "Tonga", "TR" => "Turkey", "TT" => "Trinidad and Tobago", "TW" => "Taiwan", "TZ" => "Tanzania",
        "UA" => "Ukraine", "UG" => "Uganda", "US" => "United States", "UY" => "Uruguay", "UZ" => "Uzbekistan",
        "VA" => "Vatican City", "VE" => "Venezuela", "VI" => "US Virgin Islands", "VN" => "Vietnam",
        "VU" => "Vanuatu", "WS" => "Samoa", "XK" => "Kosovo", "YE" => "Yemen", "YT" => "Mayotte",
        "ZA" => "South Africa", "ZM" => "Zambia", "ZW" => "Zimbabwe",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_camera_make_model_lens() {
        // Little-endian TIFF: IFD0 {Make (inline "Abc"), Model (offset), ExifIFD} -> Exif {LensModel (offset)}
        let mut t = Vec::new();
        t.extend_from_slice(b"II");
        t.extend_from_slice(&42u16.to_le_bytes());
        t.extend_from_slice(&8u32.to_le_bytes());
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, cnt: u32, val: [u8; 4]| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&cnt.to_le_bytes());
            t.extend_from_slice(&val);
        };
        // IFD0 at 8: 3 entries -> 2 + 36 + 4 = 42 bytes, ends at 50
        t.extend_from_slice(&3u16.to_le_bytes());
        entry(&mut t, 0x010F, 2, 4, *b"Abc\0");
        entry(&mut t, 0x0110, 2, 7, 68u32.to_le_bytes()); // "X-T30\0" at 68
        entry(&mut t, 0x8769, 4, 1, 50u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        // Exif IFD at 50: 1 entry -> ends at 68
        t.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut t, 0xA434, 2, 8, 75u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(b"X-T30\0\0"); // 68..75
        t.extend_from_slice(b"XF35mm\0\0");
        let info = parse_tiff_camera(&t);
        assert_eq!(info, CameraInfo { make: "Abc".into(), model: "X-T30".into(), lens: "XF35mm".into() });
    }

    #[test]
    fn describes_capture_time_for_prompt() {
        let ts = civil_to_unix(2026, 12, 5, 16, 9, 22);
        assert_eq!(describe_taken_at(ts, true), "Saturday 2026-12-05, 16:09 local time (late afternoon, winter)");
        assert_eq!(describe_taken_at(ts, false), "Saturday 2026-12-05 (winter)");
        let ts = civil_to_unix(2024, 2, 29, 6, 30, 0);
        assert_eq!(describe_taken_at(ts, true), "Thursday 2024-02-29, 06:30 local time (early morning, winter)");
    }

    #[test]
    fn reverse_geocodes_known_city() {
        // Munich Marienplatz
        let loc = reverse_geocode(48.1374, 11.5755);
        assert!(loc.contains("Germany"), "got: {loc}");
        assert!(loc.contains("Munich") || loc.contains("München"), "got: {loc}");
    }

    #[test]
    fn parses_synthetic_tiff_gps() {
        // Build a minimal little-endian TIFF with IFD0 -> GPS IFD (48°8'15" N, 11°34'32" E)
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at offset 8
        // IFD0: 1 entry (0x8825 -> GPS IFD at offset 26)
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x8825u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        assert_eq!(tiff.len(), 26);

        // GPS IFD at 26: 4 entries -> ends at 26 + 2 + 4*12 + 4 = 80
        let lat_off = 80u32;
        let lon_off = 104u32;
        tiff.extend_from_slice(&4u16.to_le_bytes());
        // Tag 1: GPSLatitudeRef = 'N'
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&2u32.to_le_bytes());
        tiff.extend_from_slice(b"N\0\0\0");
        // Tag 2: GPSLatitude = 3 rationals at 80
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&5u16.to_le_bytes());
        tiff.extend_from_slice(&3u32.to_le_bytes());
        tiff.extend_from_slice(&lat_off.to_le_bytes());
        // Tag 3: GPSLongitudeRef = 'E'
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&2u32.to_le_bytes());
        tiff.extend_from_slice(b"E\0\0\0");
        // Tag 4: GPSLongitude = 3 rationals at 104
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&5u16.to_le_bytes());
        tiff.extend_from_slice(&3u32.to_le_bytes());
        tiff.extend_from_slice(&lon_off.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), 80);

        // 48° 8' 15"
        for (n, d) in [(48u32, 1u32), (8, 1), (15, 1), (11, 1), (34, 1), (32, 1)] {
            tiff.extend_from_slice(&n.to_le_bytes());
            tiff.extend_from_slice(&d.to_le_bytes());
        }
        let (lat, lon) = parse_tiff_gps(&tiff).unwrap();
        assert!((lat - (48.0 + 8.0 / 60.0 + 15.0 / 3600.0)).abs() < 1e-6);
        assert!((lon - (11.0 + 34.0 / 60.0 + 32.0 / 3600.0)).abs() < 1e-6);
    }

    #[test]
    fn parses_filename_and_folder_dates() {
        let ts = parse_filename_timestamp("20250109_142941_iphone_IMG_0862.jpg").unwrap();
        assert_eq!(unix_year(ts), 2025);
        assert_eq!(ts, civil_to_unix(2025, 1, 9, 14, 29, 41));

        let ts2 = parse_filename_timestamp("2025-05-03 20-10 Seite 1.jpeg").unwrap();
        assert_eq!(unix_year(ts2), 2025);

        let fallback = resolve_taken_at(
            Path::new("/mnt/Data/Bilder/2016/Scan/scan01.jpg"),
            Some(civil_to_unix(2026, 12, 12, 10, 0, 0)),
        )
        .unwrap();
        assert_eq!(unix_year(fallback), 2016);
    }
}
