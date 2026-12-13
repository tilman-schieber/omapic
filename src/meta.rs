//! Read-only AI metadata loader backed by an external SQLite index.
//!
//! omapic never writes to this database — an external AI tagging service
//! populates it (WAL mode recommended) with captions, tags, and faces.
//! If the database file does not exist, omapic runs identically without it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gtk::gdk;
use gtk::gdk_pixbuf::{Colorspace, InterpType, Pixbuf};
use gtk::prelude::*;
use rusqlite::{Connection, OpenFlags, params_from_iter};

use crate::cli::{self, natural_cmp};
use crate::query::Query;
use crate::{quick, thumbs};

/// Tags and faces with confidence strictly below this threshold are ignored.
/// Rows with `NULL` confidence are treated as `1.0` (always shown).
pub const MIN_CONFIDENCE: f64 = 0.5;

/// A detected face bounding box in normalized `[0.0, 1.0]` image coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceBox {
    pub id: i64,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub person: Option<String>,
}

/// One face crop sample belonging to a person/cluster.
#[derive(Debug, Clone)]
pub struct FaceSample {
    pub path: PathBuf,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// A named person or unnamed `person_NN` cluster with its clearest face samples.
#[derive(Debug, Clone)]
pub struct PersonCluster {
    pub name: String,
    pub unnamed: bool,
    pub photo_count: usize,
    pub samples: Vec<FaceSample>,
    /// Closest already-named person by ArcFace centroid cosine similarity (unnamed clusters only).
    pub suggested: Option<(String, f32)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImageMeta {
    /// Recognised people (lowercase, deduplicated, sorted).
    pub people: Vec<String>,
    /// Tags / themes (lowercase, deduplicated, sorted).
    pub tags: Vec<String>,
    /// Short AI textual description (original casing for display).
    pub caption: String,
    /// Lowercased caption for fast query matching.
    pub caption_lower: String,
    /// Reverse-geocoded EXIF location (e.g. "Munich, Bavaria, Germany").
    pub location: String,
    /// Lowercased location for fast query matching.
    pub location_lower: String,
    /// File modification timestamp from SQLite (Unix seconds), for disk-free sorting.
    pub mtime: Option<i64>,
    /// Total detected faces (including unnamed faces) above `MIN_CONFIDENCE`.
    pub face_count: usize,
    /// Detected face boxes (when stored with coordinates by `omapicd`).
    pub faces: Vec<FaceBox>,
    /// GPS position `(lat, lon)` in degrees, when known.
    pub coords: Option<(f64, f64)>,
}

impl ImageMeta {
    /// Compact one-line summary for tests.
    #[cfg(test)]
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.caption.is_empty() {
            parts.push(self.caption.clone());
        }
        let mut chips: Vec<String> = self.people.iter().map(|p| format!("@{p}")).collect();
        if self.face_count > self.people.len() {
            let extra = self.face_count - self.people.len();
            if self.people.is_empty() {
                chips.push(format!("{} {}", extra, if extra == 1 { "face" } else { "faces" }));
            } else {
                chips.push(format!("+{extra} {}", if extra == 1 { "face" } else { "faces" }));
            }
        }
        chips.extend(self.tags.iter().map(|t| format!("#{t}")));
        if !chips.is_empty() {
            parts.push(chips.join("  "));
        }
        parts.join("  ·  ")
    }
}

/// A `@person` or `#tag` suggestion with its live occurrence count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facet {
    pub sigil: char,
    pub name: String,
    pub count: usize,
    pub from_selected: bool,
}

/// Resolve the SQLite index path: CLI `--db`, then `OMAPIC_DB`, then
/// `$XDG_DATA_HOME/omapic/index.db` (`~/.local/share/omapic/index.db`).
pub fn resolve_db_path(cli_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = cli_override {
        return Some(crate::fsops::expand(&p.display().to_string()));
    }
    if let Some(env) = std::env::var_os("OMAPIC_DB").filter(|v| !v.is_empty()) {
        return Some(crate::fsops::expand(&env.to_string_lossy()));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    Some(data.join("omapic/index.db"))
}

fn open_readonly(db_path: &Path) -> Option<Connection> {
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    Some(conn)
}

/// Fast O(1) check whether `db_path` exists and contains at least one indexed image.
pub fn has_indexed_images(db_path: &Path) -> bool {
    let Some(conn) = open_readonly(db_path) else {
        return false;
    };
    conn.query_row("SELECT 1 FROM images LIMIT 1", [], |r| r.get::<_, i64>(0)).is_ok()
}

/// Load metadata for `paths` from `db_path`. Blocking.
/// Automatically switches to a 3-query full-table scan for large sessions (>2000 paths).
pub fn load_for_paths(db_path: &Path, paths: &[PathBuf]) -> HashMap<PathBuf, ImageMeta> {
    if paths.is_empty() {
        return HashMap::new();
    }
    if paths.len() > 2000 {
        let wanted: std::collections::HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        if let Ok(entries) = load_library(db_path) {
            let mut out = HashMap::with_capacity(wanted.len().min(entries.len()));
            for (path, meta) in entries {
                if wanted.contains(path.as_path()) {
                    out.insert(path, meta);
                }
            }
            return out;
        }
        return HashMap::new();
    }
    let mut out = HashMap::new();
    let Some(conn) = open_readonly(db_path) else {
        return out;
    };

    let has_loc = has_column(&conn, "images", "location");
    let has_mtime = has_column(&conn, "images", "mtime");
    let has_taken = has_column(&conn, "images", "taken_at");
    const CHUNK: usize = 400;
    for chunk in paths.chunks(CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let loc_expr = if has_loc { "COALESCE(location, '')" } else { "''" };
        let geo_expr = if has_column(&conn, "images", "lat") { "lat, lon" } else { "NULL, NULL" };
        let time_expr = match (has_taken, has_mtime) {
            (true, true) => "COALESCE(taken_at, mtime)",
            (true, false) => "taken_at",
            (false, true) => "mtime",
            (false, false) => "NULL",
        };
        let sql = format!(
            "SELECT id, path, COALESCE(caption, ''), {loc_expr}, {time_expr}, {geo_expr} FROM images WHERE path IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else { return out };
        let path_strs: Vec<String> = chunk.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let Ok(rows) = stmt.query_map(params_from_iter(path_strs.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, Option<f64>>(6)?,
            ))
        }) else {
            return out;
        };

        let mut id_to_path: HashMap<i64, PathBuf> = HashMap::new();
        for row in rows.flatten() {
            let (id, path_str, caption, location, mtime, lat, lon) = row;
            let coords = lat.zip(lon);
            let path = PathBuf::from(path_str);
            let caption_lower = caption.to_lowercase();
            let location_lower = location.to_lowercase();
            out.insert(
                path.clone(),
                ImageMeta { caption, caption_lower, location, location_lower, mtime, coords, ..ImageMeta::default() },
            );
            id_to_path.insert(id, path);
        }
        if id_to_path.is_empty() {
            continue;
        }
        fill_tags_and_faces(&conn, &id_to_path, &mut out);
    }

    finalize_map(&mut out);
    out
}

fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else { return false };
    stmt.query_map([], |r| r.get::<_, String>(1))
        .ok()
        .is_some_and(|rows| rows.flatten().any(|name| name == col))
}

fn fill_tags_and_faces(conn: &Connection, id_to_path: &HashMap<i64, PathBuf>, out: &mut HashMap<PathBuf, ImageMeta>) {
    let ids: Vec<i64> = id_to_path.keys().copied().collect();
    let placeholders = vec!["?"; ids.len()].join(",");

    let tag_sql = format!(
        "SELECT it.image_id, t.name \
         FROM image_tags it \
         JOIN tags t ON t.id = it.tag_id \
         WHERE it.image_id IN ({placeholders}) AND COALESCE(it.confidence, 1.0) >= {MIN_CONFIDENCE}"
    );
    if let Ok(mut stmt) = conn.prepare(&tag_sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(ids.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }) {
            for (img_id, name) in rows.flatten() {
                if let Some(path) = id_to_path.get(&img_id) {
                    if let Some(meta) = out.get_mut(path) {
                        let norm = name.trim().to_lowercase();
                        if !norm.is_empty() {
                            meta.tags.push(norm);
                        }
                    }
                }
            }
        }
    }

    let not_face_filter = if has_column(conn, "image_faces", "not_a_face") {
        "AND COALESCE(f.not_a_face, 0) = 0"
    } else {
        ""
    };
    let ignored_expr = if has_column(conn, "people", "ignored") {
        "CASE WHEN COALESCE(p.ignored, 0) = 0 THEN p.name ELSE NULL END"
    } else {
        "p.name"
    };
    let face_sql = format!(
        "SELECT f.id, f.image_id, {ignored_expr}, f.x, f.y, f.w, f.h \
         FROM image_faces f \
         LEFT JOIN people p ON p.id = f.person_id \
         WHERE f.image_id IN ({placeholders}) \
           AND COALESCE(f.confidence, 1.0) >= {MIN_CONFIDENCE} \
           {not_face_filter}"
    );
    if let Ok(mut stmt) = conn.prepare(&face_sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<f64>>(3)?,
                row.get::<_, Option<f64>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, Option<f64>>(6)?,
            ))
        }) {
            for (face_id, img_id, person, x, y, w, h) in rows.flatten() {
                if let Some(path) = id_to_path.get(&img_id) {
                    if let Some(meta) = out.get_mut(path) {
                        meta.face_count += 1;
                        let norm = person.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
                        if let Some(ref name) = norm {
                            meta.people.push(name.clone());
                        }
                        if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                            if w > 0.0 && h > 0.0 {
                                meta.faces.push(FaceBox {
                                    id: face_id,
                                    x: x as f32,
                                    y: y as f32,
                                    w: w as f32,
                                    h: h as f32,
                                    person: norm,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

fn finalize_map(out: &mut HashMap<PathBuf, ImageMeta>) {
    for meta in out.values_mut() {
        meta.people.sort();
        meta.people.dedup();
        meta.tags.sort();
        meta.tags.dedup();
    }
}

/// Load the entire indexed library in 3 single SQLite scans, ordered newest-first.
/// Does not touch the filesystem (`stat`) so 30k–100k libraries load in ~150–300 ms.
pub fn load_library(db_path: &Path) -> Result<Vec<(PathBuf, ImageMeta)>, String> {
    let conn = open_readonly(db_path)
        .ok_or_else(|| format!("no AI index database at {}", cli::short_path(db_path)))?;

    let mut entries: Vec<(PathBuf, ImageMeta)> = Vec::new();
    let mut id_to_idx: HashMap<i64, usize> = HashMap::new();

    {
        let loc_expr = if has_column(&conn, "images", "location") { "COALESCE(location, '')" } else { "''" };
        let has_mtime = has_column(&conn, "images", "mtime");
        let has_taken = has_column(&conn, "images", "taken_at");
        let geo_expr = if has_column(&conn, "images", "lat") { "lat, lon" } else { "NULL, NULL" };
        let time_expr = match (has_taken, has_mtime) {
            (true, true) => "COALESCE(taken_at, mtime)",
            (true, false) => "taken_at",
            (false, true) => "mtime",
            (false, false) => "NULL",
        };
        let order_sql = if has_taken || has_mtime {
            format!("ORDER BY COALESCE({time_expr}, 0) DESC, path DESC")
        } else {
            "ORDER BY path DESC".to_string()
        };
        let sql = format!("SELECT id, path, COALESCE(caption, ''), {loc_expr}, {time_expr}, {geo_expr} FROM images {order_sql}");
        let mut stmt = conn.prepare(&sql).map_err(|e| format!("cannot read index: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, Option<f64>>(6)?,
                ))
            })
            .map_err(|e| format!("cannot query index: {e}"))?;
        for row in rows.flatten() {
            let (id, path_str, caption, location, mtime, lat, lon) = row;
            let coords = lat.zip(lon);
            let path = PathBuf::from(path_str);
            let caption_lower = caption.to_lowercase();
            let location_lower = location.to_lowercase();
            let idx = entries.len();
            entries.push((
                path,
                ImageMeta { caption, caption_lower, location, location_lower, mtime, coords, ..ImageMeta::default() },
            ));
            id_to_idx.insert(id, idx);
        }
    }

    if !id_to_idx.is_empty() {
        let tag_sql = format!(
            "SELECT it.image_id, t.name \
             FROM image_tags it \
             JOIN tags t ON t.id = it.tag_id \
             WHERE COALESCE(it.confidence, 1.0) >= {MIN_CONFIDENCE}"
        );
        if let Ok(mut stmt) = conn.prepare(&tag_sql) {
            if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))) {
                for (img_id, name) in rows.flatten() {
                    if let Some(&idx) = id_to_idx.get(&img_id) {
                        let norm = name.trim().to_lowercase();
                        if !norm.is_empty() {
                            entries[idx].1.tags.push(norm);
                        }
                    }
                }
            }
        }
        let not_face_filter = if has_column(&conn, "image_faces", "not_a_face") {
            "AND COALESCE(f.not_a_face, 0) = 0"
        } else {
            ""
        };
        let ignored_expr = if has_column(&conn, "people", "ignored") {
            "CASE WHEN COALESCE(p.ignored, 0) = 0 THEN p.name ELSE NULL END"
        } else {
            "p.name"
        };
        let face_sql = format!(
            "SELECT f.id, f.image_id, {ignored_expr}, f.x, f.y, f.w, f.h \
             FROM image_faces f \
             LEFT JOIN people p ON p.id = f.person_id \
             WHERE COALESCE(f.confidence, 1.0) >= {MIN_CONFIDENCE} {not_face_filter}"
        );
        if let Ok(mut stmt) = conn.prepare(&face_sql) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, Option<f64>>(6)?,
                ))
            }) {
                for (face_id, img_id, person, x, y, w, h) in rows.flatten() {
                    if let Some(&idx) = id_to_idx.get(&img_id) {
                        let meta = &mut entries[idx].1;
                        meta.face_count += 1;
                        let norm = person.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
                        if let Some(ref name) = norm {
                            meta.people.push(name.clone());
                        }
                        if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                            if w > 0.0 && h > 0.0 {
                                meta.faces.push(FaceBox {
                                    id: face_id,
                                    x: x as f32,
                                    y: y as f32,
                                    w: w as f32,
                                    h: h as f32,
                                    person: norm,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    for (_, meta) in &mut entries {
        meta.people.sort();
        meta.people.dedup();
        meta.tags.sort();
        meta.tags.dedup();
    }
    Ok(entries)
}

/// Search the entire indexed library, returning matching `(path, meta)` newest-first.
pub fn search_library_with_meta(db_path: &Path, query: &Query) -> Result<Vec<(PathBuf, ImageMeta)>, String> {
    let entries = load_library(db_path)?;
    if query.is_empty() {
        return Ok(entries);
    }
    Ok(entries.into_iter().filter(|(path, meta)| query.matches(path, Some(meta))).collect())
}

/// Search the entire indexed SQLite library for images matching `query`. Blocking.
#[cfg_attr(not(test), allow(dead_code))]
pub fn search_library(db_path: &Path, query: &Query) -> Result<Vec<PathBuf>, String> {
    let entries = search_library_with_meta(db_path, query)?;
    let mut matched: Vec<PathBuf> = entries.into_iter().map(|(p, _)| p).collect();
    matched.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    Ok(matched)
}

/// Top people and tags across the entire SQLite index, for library-search autocomplete.
pub fn library_facets(db_path: &Path) -> Vec<Facet> {
    let Some(conn) = open_readonly(db_path) else {
        return Vec::new();
    };
    let mut facets = Vec::new();
    let not_face_filter = if has_column(&conn, "image_faces", "not_a_face") {
        "AND COALESCE(f.not_a_face, 0) = 0"
    } else {
        ""
    };
    let ignored_filter = if has_column(&conn, "people", "ignored") {
        "AND COALESCE(p.ignored, 0) = 0"
    } else {
        ""
    };
    let people_sql = format!(
        "SELECT p.name, COUNT(DISTINCT f.image_id) as c \
         FROM image_faces f JOIN people p ON p.id = f.person_id \
         WHERE COALESCE(f.confidence, 1.0) >= {MIN_CONFIDENCE} {not_face_filter} {ignored_filter} \
         GROUP BY p.id ORDER BY c DESC, p.name ASC LIMIT 100"
    );
    if let Ok(mut stmt) = conn.prepare(&people_sql) {
        if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))) {
            for (name, count) in rows.flatten() {
                facets.push(Facet { sigil: '@', name: name.to_lowercase(), count, from_selected: false });
            }
        }
    }
    let tags_sql = format!(
        "SELECT t.name, COUNT(DISTINCT it.image_id) as c \
         FROM image_tags it JOIN tags t ON t.id = it.tag_id \
         WHERE COALESCE(it.confidence, 1.0) >= {MIN_CONFIDENCE} \
         GROUP BY t.id ORDER BY c DESC, t.name ASC LIMIT 200"
    );
    if let Ok(mut stmt) = conn.prepare(&tags_sql) {
        if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))) {
            for (name, count) in rows.flatten() {
                facets.push(Facet { sigil: '#', name: name.to_lowercase(), count, from_selected: false });
            }
        }
    }
    if has_column(&conn, "images", "location") {
        let mut loc_counts: HashMap<String, usize> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT location FROM images WHERE location IS NOT NULL AND location != ''") {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                for loc in rows.flatten() {
                    let mut seen_parts = std::collections::HashSet::new();
                    for part in loc.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
                        if seen_parts.insert(part.clone()) {
                            *loc_counts.entry(part).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        for (name, count) in loc_counts {
            facets.push(Facet { sigil: 'L', name, count, from_selected: false });
        }
    }
    facets.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.sigil.cmp(&b.sigil)).then_with(|| a.name.cmp(&b.name)));
    facets
}

/// Compute co-occurring `@person`, `#tag`, and `loc:` facets over a set of images.
/// If `prioritize` is given (e.g. from `t`, "more like selected image"), its
/// people, tags, and locations float to the top.
pub fn compute_facets<'a>(
    metas: impl IntoIterator<Item = Option<&'a ImageMeta>>,
    prioritize: Option<&ImageMeta>,
) -> Vec<Facet> {
    let mut people: HashMap<&'a str, usize> = HashMap::new();
    let mut tags: HashMap<&'a str, usize> = HashMap::new();
    let mut locs: HashMap<&'a str, usize> = HashMap::new();
    let (mut solo, mut duo, mut group, mut nofaces) = (0usize, 0usize, 0usize, 0usize);
    for meta in metas.into_iter().flatten() {
        match meta.face_count {
            0 => nofaces += 1,
            1 => solo += 1,
            2 => duo += 1,
            _ => group += 1,
        }
        for p in &meta.people {
            *people.entry(p.as_str()).or_insert(0) += 1;
        }
        for t in &meta.tags {
            *tags.entry(t.as_str()).or_insert(0) += 1;
        }
        if !meta.location_lower.is_empty() {
            let mut seen = [""; 6];
            let mut seen_len = 0usize;
            for part in meta.location_lower.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !seen[..seen_len].contains(&part) {
                    if seen_len < seen.len() {
                        seen[seen_len] = part;
                        seen_len += 1;
                    }
                    *locs.entry(part).or_insert(0) += 1;
                }
            }
        }
    }
    for (name, count) in [("solo", solo), ("duo", duo), ("group", group), ("nofaces", nofaces)] {
        if count > 0 {
            tags.entry(name).and_modify(|c| *c = (*c).max(count)).or_insert(count);
        }
    }
    let mut out = Vec::with_capacity(people.len() + tags.len() + locs.len());
    for (name, count) in people {
        let from_selected = prioritize.is_some_and(|m| m.people.iter().any(|p| p == name));
        out.push(Facet { sigil: '@', name: name.to_string(), count, from_selected });
    }
    for (name, count) in tags {
        let from_selected = prioritize.is_some_and(|m| m.tags.iter().any(|t| t == name));
        out.push(Facet { sigil: '#', name: name.to_string(), count, from_selected });
    }
    for (name, count) in locs {
        let from_selected = prioritize.is_some_and(|m| m.location_lower.contains(name));
        out.push(Facet { sigil: 'L', name: name.to_string(), count, from_selected });
    }
    out.sort_by(|a, b| {
        b.from_selected
            .cmp(&a.from_selected)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| (a.sigil != '@').cmp(&(b.sigil != '@')))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Load all non-ignored people/clusters with up to 4 sharpest/largest face samples each.
/// Unnamed `person_*` clusters come first (largest count first), then named people.
pub fn load_clusters(db_path: &Path) -> Result<Vec<PersonCluster>, String> {
    let conn = open_readonly(db_path)
        .ok_or_else(|| format!("no AI index database at {}", cli::short_path(db_path)))?;
    let not_face_filter = if has_column(&conn, "image_faces", "not_a_face") {
        "AND COALESCE(f.not_a_face, 0) = 0"
    } else {
        ""
    };
    let ignored_filter = if has_column(&conn, "people", "ignored") {
        "WHERE COALESCE(p.ignored, 0) = 0"
    } else {
        ""
    };

    let has_centroid = has_column(&conn, "people", "centroid");
    let centroid_expr = if has_centroid { "p.centroid" } else { "NULL" };
    let sql = format!(
        "SELECT p.id, p.name, COUNT(DISTINCT f.image_id) AS cnt, {centroid_expr} \
         FROM people p \
         JOIN image_faces f ON f.person_id = p.id \
           AND COALESCE(f.confidence, 1.0) >= {MIN_CONFIDENCE} {not_face_filter} \
         {ignored_filter} \
         GROUP BY p.id \
         HAVING cnt > 0 \
         ORDER BY (p.name LIKE 'person_%') DESC, cnt DESC, p.name ASC"
    );
    let people: Vec<(i64, String, usize, Option<Vec<u8>>)> = {
        let mut stmt = conn.prepare(&sql).map_err(|e| format!("read clusters: {e}"))?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| format!("query clusters: {e}"))?
            .flatten()
            .collect()
    };

    // Pre-decode named people centroids so unnamed clusters can surface their closest match.
    const MIN_SUGGEST_SIM: f32 = 0.35;
    let named_centroids: Vec<(String, Vec<f32>)> = people
        .iter()
        .filter_map(|(_, name, _, blob)| {
            let norm = name.to_lowercase();
            if norm.starts_with("person_") {
                return None;
            }
            let emb = decode_embedding(blob.as_deref()?)?;
            Some((norm, emb))
        })
        .collect();

    let sample_sql = format!(
        "SELECT i.path, f.x, f.y, f.w, f.h \
         FROM image_faces f \
         JOIN images i ON i.id = f.image_id \
         WHERE f.person_id = ?1 \
           AND f.w > 0 AND f.h > 0 \
           AND COALESCE(f.confidence, 1.0) >= {MIN_CONFIDENCE} {not_face_filter} \
         ORDER BY (f.w * f.h * COALESCE(f.confidence, 1.0)) DESC \
         LIMIT 12"
    );
    let mut sample_stmt = conn.prepare(&sample_sql).map_err(|e| format!("sample query: {e}"))?;

    let mut out = Vec::with_capacity(people.len());
    for (pid, name, photo_count, blob) in people {
        let mut samples = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        if let Ok(rows) = sample_stmt.query_map([pid], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                r.get::<_, f64>(1)? as f32,
                r.get::<_, f64>(2)? as f32,
                r.get::<_, f64>(3)? as f32,
                r.get::<_, f64>(4)? as f32,
            ))
        }) {
            for (path, x, y, w, h) in rows.flatten() {
                if samples.len() >= 4 {
                    break;
                }
                if path.is_file() && seen_paths.insert(path.clone()) {
                    samples.push(FaceSample { path, x, y, w, h });
                }
            }
        }
        if !samples.is_empty() {
            let norm = name.to_lowercase();
            let unnamed = norm.starts_with("person_");
            let suggested = if unnamed && !named_centroids.is_empty() {
                blob.as_deref()
                    .and_then(decode_embedding)
                    .and_then(|emb| {
                        named_centroids
                            .iter()
                            .map(|(n, c)| (n, cosine(&emb, c)))
                            .max_by(|a, b| a.1.total_cmp(&b.1))
                            .filter(|(_, sim)| *sim >= MIN_SUGGEST_SIM)
                            .map(|(n, sim)| (n.clone(), sim))
                    })
            } else {
                None
            };
            out.push(PersonCluster { name: norm, unnamed, photo_count, samples, suggested });
        }
    }
    Ok(out)
}

fn decode_embedding(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut v: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= 1e-6 {
        return None;
    }
    for x in &mut v {
        *x /= norm;
    }
    Some(v)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Decode `path` and return a padded square face crop scaled to `size x size`. Blocking.
pub fn crop_face_texture(path: &Path, x: f32, y: f32, w: f32, h: f32, size: i32) -> Option<gdk::Texture> {
    // Decode at enough resolution that even small group-photo faces stay crisp.
    let target_edge = if w.min(h) < 0.06 { 2400 } else { 1400 };
    let texture = thumbs::decode(path, target_edge, 0)?;
    let (tw, th) = (texture.width(), texture.height());
    if tw <= 0 || th <= 0 {
        return None;
    }

    let mut downloader = gdk::TextureDownloader::new(&texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let pixbuf = Pixbuf::from_bytes(&bytes, Colorspace::Rgb, true, 8, tw, th, stride as i32);

    // Build a generous padded square around the face center (45% margin for hair/chin context).
    let cx = (x + w * 0.5) * tw as f32;
    let cy = (y + h * 0.5) * th as f32;
    let side = ((w * tw as f32).max(h * th as f32) * 1.9).max(32.0).min(tw.min(th) as f32);
    let left = (cx - side * 0.5).clamp(0.0, (tw as f32 - side).max(0.0)).round() as i32;
    let top = (cy - side * 0.5).clamp(0.0, (th as f32 - side).max(0.0)).round() as i32;
    let cw = (side.round() as i32).clamp(1, tw - left);
    let ch = (side.round() as i32).clamp(1, th - top);

    let sub = pixbuf.new_subpixbuf(left, top, cw, ch);
    let scaled = sub.scale_simple(size, size, InterpType::Bilinear)?;
    Some(quick::texture_from_pixbuf(&scaled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_sample_db(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let db = dir.join("index.db");
        let img1 = dir.join("a.jpg");
        let img2 = dir.join("b.jpg");
        std::fs::write(&img1, b"x").unwrap();
        std::fs::write(&img2, b"y").unwrap();

        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE images (
                 id INTEGER PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE,
                 mtime INTEGER,
                 size INTEGER,
                 caption TEXT,
                 indexed_at INTEGER
             );
             CREATE TABLE tags (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE
             );
             CREATE TABLE image_tags (
                 image_id INTEGER NOT NULL,
                 tag_id INTEGER NOT NULL,
                 confidence REAL DEFAULT 1.0,
                 PRIMARY KEY (image_id, tag_id)
             );
             CREATE TABLE people (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE
             );
             CREATE TABLE image_faces (
                 id INTEGER PRIMARY KEY,
                 image_id INTEGER NOT NULL,
                 person_id INTEGER,
                 x REAL, y REAL, w REAL, h REAL,
                 confidence REAL DEFAULT 1.0
             );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO images (id, path, caption) VALUES (1, ?1, 'Alice on a sunny beach'), (2, ?2, 'Mountain snow')",
            [img1.to_string_lossy().as_ref(), img2.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO tags (id, name) VALUES (1, 'beach'), (2, 'noisy'), (3, 'snow');
             INSERT INTO image_tags (image_id, tag_id, confidence) VALUES
               (1, 1, 0.92),
               (1, 2, 0.25),
               (2, 3, NULL);
             INSERT INTO people (id, name) VALUES (1, 'Alice'), (2, 'Bob');
             INSERT INTO image_faces (image_id, person_id, confidence) VALUES
               (1, 1, 0.95),
               (1, NULL, 0.80),
               (1, 2, 0.30);",
        )
        .unwrap();

        (db, img1, img2)
    }

    #[test]
    fn loads_metadata_respecting_confidence_and_searches_library() {
        let dir = std::env::temp_dir().join(format!("omapic-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (db, img1, img2) = create_sample_db(&dir);
        let loaded = load_for_paths(&db, &[img1.clone(), img2.clone()]);
        assert_eq!(loaded.len(), 2);

        let m1 = &loaded[&img1];
        assert_eq!(m1.tags, vec!["beach"]); // 'noisy' (0.25) filtered out
        assert_eq!(m1.people, vec!["alice"]); // 'Bob' (0.30) filtered out
        assert_eq!(m1.face_count, 2); // Alice + 1 unnamed face above threshold
        assert_eq!(m1.summary_line(), "Alice on a sunny beach  ·  @alice  +1 face  #beach");

        let m2 = &loaded[&img2];
        assert_eq!(m2.tags, vec!["snow"]); // NULL confidence defaults to 1.0
        assert_eq!(m2.face_count, 0);

        let found = search_library(&db, &Query::parse("@alice #beach")).unwrap();
        assert_eq!(found, vec![img1.clone()]);
        let found = search_library(&db, &Query::parse("@alice | #snow")).unwrap();
        assert_eq!(found, vec![img1.clone(), img2.clone()]);

        let facets = library_facets(&db);
        assert!(facets.iter().any(|f| f.sigil == '@' && f.name == "alice" && f.count == 1));
        assert!(facets.iter().any(|f| f.sigil == '#' && f.name == "beach" && f.count == 1));
        assert!(!facets.iter().any(|f| f.name == "noisy"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
