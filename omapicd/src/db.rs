//! SQLite storage for omapicd (WAL mode, compatible with omapic's read-only loader).
//!
//! Includes permanent user-feedback tables (`face_rejections`, `tag_rejections`,
//! `image_faces.not_a_face`, `image_faces.locked`, `people.ignored`) so flagging
//! false positives sticks across re-scans and reclustering.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

pub const STAGE_PENDING: i64 = 0;
pub const STAGE_FAST_DONE: i64 = 1;
pub const STAGE_VLM_DONE: i64 = 2;

pub struct Db {
    pub conn: Connection,
}

#[derive(Debug, Clone)]
pub struct FaceRow {
    pub id: i64,
    pub image_id: i64,
    pub person_id: Option<i64>,
    pub embedding: Vec<f32>,
    pub locked: bool,
    pub not_a_face: bool,
}

#[derive(Debug, Clone)]
pub struct PersonRow {
    pub name: String,
    pub ignored: bool,
    pub count: usize,
    pub sample_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DetectedFace {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub confidence: f32,
    pub embedding: Vec<f32>,
}

#[derive(Debug, Default)]
pub struct DbStatus {
    pub total_images: usize,
    pub stage1_done: usize,
    pub stage2_done: usize,
    pub total_faces: usize,
    pub named_people: usize,
    pub unnamed_clusters: usize,
    pub total_tags: usize,
    pub geotagged: usize,
    pub rejections: usize,
}

pub fn default_db_path(override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return expand_tilde(p);
    }
    if let Some(env) = std::env::var_os("OMAPIC_DB").filter(|v| !v.is_empty()) {
        return expand_tilde(Path::new(&env));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    data.join("omapic/index.db")
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let expanded = match s.strip_prefix('~') {
        Some("") => home,
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => path.to_path_buf(),
    };
    std::path::absolute(&expanded).unwrap_or(expanded)
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Fast fingerprint: SHA-256 of (file size + first 64 KiB + last 64 KiB).
/// Used to detect moved/renamed files so tags, faces, and rejections travel with them.
pub fn quick_hash(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buf = vec![0u8; 65536];
    let n = file.read(&mut buf).ok()?;
    hasher.update(&buf[..n]);
    if len > 65536 {
        let _ = file.seek(SeekFrom::End(-(len.min(65536) as i64)));
        let n = file.read(&mut buf).ok()?;
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn encode_embedding(emb: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(emb.len() * 4);
    for &v in emb {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

pub fn decode_embedding(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create db dir: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open db {}: {e}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| format!("db pragmas: {e}"))?;
        let db = Db { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS images (
                     id          INTEGER PRIMARY KEY,
                     path        TEXT NOT NULL UNIQUE,
                     mtime       INTEGER,
                     taken_at    INTEGER,
                     size        INTEGER,
                     quick_hash  TEXT,
                     caption     TEXT,
                     lat         REAL,
                     lon         REAL,
                     location    TEXT,
                     stage       INTEGER NOT NULL DEFAULT 0,
                     indexed_at  INTEGER
                 );

                 CREATE TABLE IF NOT EXISTS tags (
                     id   INTEGER PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE
                 );

                 CREATE TABLE IF NOT EXISTS image_tags (
                     image_id   INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
                     tag_id     INTEGER NOT NULL REFERENCES tags(id)   ON DELETE CASCADE,
                     confidence REAL DEFAULT 1.0,
                     source     TEXT NOT NULL DEFAULT 'siglip',
                     PRIMARY KEY (image_id, tag_id)
                 );

                 CREATE TABLE IF NOT EXISTS tag_rejections (
                     image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
                     tag_id   INTEGER NOT NULL REFERENCES tags(id)   ON DELETE CASCADE,
                     PRIMARY KEY (image_id, tag_id)
                 );

                 CREATE TABLE IF NOT EXISTS people (
                     id       INTEGER PRIMARY KEY,
                     name     TEXT NOT NULL UNIQUE,
                     centroid BLOB,
                     ignored  INTEGER NOT NULL DEFAULT 0
                 );

                 CREATE TABLE IF NOT EXISTS image_faces (
                     id         INTEGER PRIMARY KEY,
                     image_id   INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
                     person_id  INTEGER REFERENCES people(id) ON DELETE SET NULL,
                     x REAL, y REAL, w REAL, h REAL,
                     confidence REAL DEFAULT 1.0,
                     embedding  BLOB,
                     locked     INTEGER NOT NULL DEFAULT 0,
                     not_a_face INTEGER NOT NULL DEFAULT 0
                 );

                 CREATE TABLE IF NOT EXISTS face_rejections (
                     face_id   INTEGER NOT NULL REFERENCES image_faces(id) ON DELETE CASCADE,
                     person_id INTEGER NOT NULL REFERENCES people(id)      ON DELETE CASCADE,
                     PRIMARY KEY (face_id, person_id)
                 );

                 CREATE INDEX IF NOT EXISTS idx_images_path      ON images(path);
                 CREATE INDEX IF NOT EXISTS idx_images_hash      ON images(quick_hash);
                 CREATE INDEX IF NOT EXISTS idx_images_stage     ON images(stage);
                 CREATE INDEX IF NOT EXISTS idx_image_tags_tag   ON image_tags(tag_id, image_id);
                 CREATE INDEX IF NOT EXISTS idx_image_faces_img  ON image_faces(image_id);
                 CREATE INDEX IF NOT EXISTS idx_image_faces_pers ON image_faces(person_id, image_id);",
            )
            .map_err(|e| format!("db migrate: {e}"))?;

        // Idempotent column upgrades in case a minimal DB was created earlier.
        let additions = [
            "ALTER TABLE images ADD COLUMN taken_at INTEGER",
            "ALTER TABLE images ADD COLUMN quick_hash TEXT",
            "ALTER TABLE images ADD COLUMN lat REAL",
            "ALTER TABLE images ADD COLUMN lon REAL",
            "ALTER TABLE images ADD COLUMN location TEXT",
            "ALTER TABLE images ADD COLUMN stage INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE image_tags ADD COLUMN source TEXT NOT NULL DEFAULT 'siglip'",
            "ALTER TABLE people ADD COLUMN centroid BLOB",
            "ALTER TABLE people ADD COLUMN ignored INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE image_faces ADD COLUMN embedding BLOB",
            "ALTER TABLE image_faces ADD COLUMN locked INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE image_faces ADD COLUMN not_a_face INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE images ADD COLUMN caption_edited INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE images ADD COLUMN colorfulness REAL",
        ];
        for sql in additions {
            let _ = self.conn.execute(sql, []);
        }
        Ok(())
    }

    /// Ensure an image row exists for `path`. Detects unchanged files (skipping
    /// re-indexing) and moved files (re-attaching the existing row by `quick_hash`).
    /// Returns `(image_id, current_stage)`.
    pub fn register_image(&self, path: &Path) -> Result<(i64, i64), String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        let size = meta.len() as i64;
        let path_str = path.to_string_lossy().into_owned();

        if let Some((id, old_mtime, old_size, stage)) = self
            .conn
            .query_row(
                "SELECT id, COALESCE(mtime, -1), COALESCE(size, -1), stage FROM images WHERE path = ?1",
                [&path_str],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
        {
            if old_mtime == mtime && old_size == size {
                return Ok((id, stage));
            }
            // File was modified in place: reset stage so it gets re-analyzed.
            let hash = quick_hash(path);
            self.conn
                .execute(
                    "UPDATE images SET mtime = ?1, size = ?2, quick_hash = ?3, location = NULL, stage = 0 WHERE id = ?4",
                    params![mtime, size, hash, id],
                )
                .map_err(|e| e.to_string())?;
            return Ok((id, STAGE_PENDING));
        }

        // Not at this path yet: check if it was moved from another path that no longer exists!
        let hash = quick_hash(path);
        if let Some(ref h) = hash {
            let mut stmt = self
                .conn
                .prepare("SELECT id, path, stage FROM images WHERE quick_hash = ?1 AND size = ?2")
                .map_err(|e| e.to_string())?;
            let candidates: Vec<(i64, String, i64)> = stmt
                .query_map(params![h, size], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| e.to_string())?
                .flatten()
                .collect();
            for (old_id, old_path, stage) in candidates {
                if !Path::new(&old_path).exists() {
                    self.conn
                        .execute(
                            "UPDATE images SET path = ?1, mtime = ?2 WHERE id = ?3",
                            params![path_str, mtime, old_id],
                        )
                        .map_err(|e| e.to_string())?;
                    return Ok((old_id, stage));
                }
            }
        }

        self.conn
            .execute(
                "INSERT INTO images (path, mtime, size, quick_hash, stage, indexed_at) VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                params![path_str, mtime, size, hash, now_secs()],
            )
            .map_err(|e| e.to_string())?;
        Ok((self.conn.last_insert_rowid(), STAGE_PENDING))
    }

    /// Store Stage 1 results (faces + SigLIP tags) for `image_id`, preserving
    /// any locked faces, not-a-face flags, and rejected tags.
    pub fn save_stage1(
        &mut self,
        image_id: i64,
        faces: &[DetectedFace],
        tags: &[(String, f32)],
    ) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;

        // Only replace faces if none are manually locked or marked not-a-face.
        let has_feedback: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM image_faces f \
                 LEFT JOIN face_rejections r ON r.face_id = f.id \
                 WHERE f.image_id = ?1 AND (f.locked = 1 OR f.not_a_face = 1 OR r.face_id IS NOT NULL)",
                [image_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_feedback == 0 {
            tx.execute("DELETE FROM image_faces WHERE image_id = ?1", [image_id])
                .map_err(|e| e.to_string())?;
            let mut insert_face = tx
                .prepare(
                    "INSERT INTO image_faces (image_id, x, y, w, h, confidence, embedding) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| e.to_string())?;
            for f in faces {
                insert_face
                    .execute(params![
                        image_id,
                        f.x as f64,
                        f.y as f64,
                        f.w as f64,
                        f.h as f64,
                        f.confidence as f64,
                        encode_embedding(&f.embedding),
                    ])
                    .map_err(|e| e.to_string())?;
            }
        }

        // Replace siglip-sourced tags while respecting permanent tag rejections.
        tx.execute("DELETE FROM image_tags WHERE image_id = ?1 AND source = 'siglip'", [image_id])
            .map_err(|e| e.to_string())?;
        let rejected = rejected_tag_ids(&tx, image_id);
        for (name, conf) in tags {
            let norm = name.trim().to_lowercase();
            if norm.is_empty() {
                continue;
            }
            let tag_id = ensure_tag(&tx, &norm)?;
            if rejected.contains(&tag_id) {
                continue;
            }
            tx.execute(
                "INSERT INTO image_tags (image_id, tag_id, confidence, source) VALUES (?1, ?2, ?3, 'siglip') \
                 ON CONFLICT(image_id, tag_id) DO UPDATE SET confidence = MAX(confidence, excluded.confidence)",
                params![image_id, tag_id, *conf as f64],
            )
            .map_err(|e| e.to_string())?;
        }

        tx.execute(
            "UPDATE images SET stage = MAX(stage, ?1), indexed_at = ?2 WHERE id = ?3",
            params![STAGE_FAST_DONE, now_secs(), image_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Store Stage 2 VLM results (caption + open-ended tags), respecting rejected tags.
    /// A hand-edited caption (`caption_edited = 1`) is kept; only the tags are refreshed.
    pub fn save_stage2(&mut self, image_id: i64, caption: &str, tags: &[(String, f32)]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM image_tags WHERE image_id = ?1 AND source = 'vlm'", [image_id])
            .map_err(|e| e.to_string())?;
        let rejected = rejected_tag_ids(&tx, image_id);
        for (name, conf) in tags {
            let norm = name.trim().to_lowercase();
            if norm.is_empty() {
                continue;
            }
            let tag_id = ensure_tag(&tx, &norm)?;
            if rejected.contains(&tag_id) {
                continue;
            }
            tx.execute(
                "INSERT INTO image_tags (image_id, tag_id, confidence, source) VALUES (?1, ?2, ?3, 'vlm') \
                 ON CONFLICT(image_id, tag_id) DO UPDATE SET confidence = MAX(confidence, excluded.confidence), \
                 source = CASE WHEN source = 'rule' THEN source ELSE 'vlm' END",
                params![image_id, tag_id, *conf as f64],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE images SET caption = CASE WHEN caption_edited = 1 THEN caption ELSE ?1 END, \
             stage = ?2, indexed_at = ?3 WHERE id = ?4",
            params![caption.trim(), STAGE_VLM_DONE, now_secs(), image_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Store EXIF GPS & reverse-geocoded location (or empty string if no GPS EXIF).
    pub fn save_location(&self, image_id: i64, lat: Option<f64>, lon: Option<f64>, location: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE images SET lat = ?1, lon = ?2, location = ?3 WHERE id = ?4",
                params![lat, lon, location, image_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_taken_at(&self, image_id: i64, taken_at: Option<i64>) -> Result<(), String> {
        self.conn
            .execute("UPDATE images SET taken_at = ?1 WHERE id = ?2", params![taken_at, image_id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Images whose `taken_at` hasn't been populated yet (`taken_at IS NULL`).
    pub fn images_needing_taken_at(&self) -> Result<Vec<(i64, PathBuf, Option<i64>)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, mtime FROM images WHERE taken_at IS NULL")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?), r.get::<_, Option<i64>>(2)?))
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    /// Images whose EXIF GPS hasn't been checked yet (`location IS NULL`).
    pub fn images_needing_location(&self) -> Result<Vec<(i64, PathBuf)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path FROM images WHERE location IS NULL")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?))))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    /// Remove rows whose files no longer exist on disk.
    pub fn prune_missing(&self) -> Result<usize, String> {
        let mut stmt = self.conn.prepare("SELECT id, path FROM images").map_err(|e| e.to_string())?;
        let missing: Vec<i64> = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?
            .flatten()
            .filter(|(_, p)| !Path::new(p).exists())
            .map(|(id, _)| id)
            .collect();
        drop(stmt);
        for id in &missing {
            self.conn.execute("DELETE FROM images WHERE id = ?1", [id]).map_err(|e| e.to_string())?;
        }
        Ok(missing.len())
    }

    /// Store the pixel colorfulness measured for rule tags (`#bw`).
    pub fn save_colorfulness(&self, image_id: i64, value: f32) -> Result<(), String> {
        self.conn
            .execute("UPDATE images SET colorfulness = ?1 WHERE id = ?2", params![value as f64, image_id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `(id, path, colorfulness)` of every indexed image, for `omapicd rules apply`.
    pub fn images_for_rules(&self) -> Result<Vec<(i64, PathBuf, Option<f32>)>, String> {
        let mut stmt = self.conn.prepare("SELECT id, path, colorfulness FROM images ORDER BY id").map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?), r.get::<_, Option<f64>>(2)?.map(|v| v as f32)))
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    /// Replace one image's rule tags (`source = 'rule'`), respecting permanent tag rejections.
    pub fn save_rule_tags(&mut self, image_id: i64, tags: &[String]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM image_tags WHERE image_id = ?1 AND source = 'rule'", [image_id])
            .map_err(|e| e.to_string())?;
        let rejected = rejected_tag_ids(&tx, image_id);
        for tag in tags {
            let tag_id = ensure_tag(&tx, tag)?;
            if rejected.contains(&tag_id) {
                continue;
            }
            tx.execute(
                "INSERT INTO image_tags (image_id, tag_id, confidence, source) VALUES (?1, ?2, 1.0, 'rule') \
                 ON CONFLICT(image_id, tag_id) DO UPDATE SET confidence = 1.0, source = 'rule'",
                params![image_id, tag_id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Replace the caption of `path` by hand; Stage 2 re-runs will keep it.
    pub fn set_caption(&self, path: &Path, caption: &str) -> Result<(), String> {
        let abs = expand_tilde(path);
        let n = self
            .conn
            .execute(
                "UPDATE images SET caption = ?1, caption_edited = 1 WHERE path = ?2",
                params![caption.trim(), abs.to_string_lossy()],
            )
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("{} is not in the index", abs.display()));
        }
        Ok(())
    }

    /// Drop the hand-edited flag so the next Stage 2 run (`scan --retag-vlm`) rewrites the caption.
    pub fn reset_captions(&mut self, paths: &[PathBuf]) -> Result<usize, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let mut n = 0usize;
        {
            let mut stmt = tx
                .prepare("UPDATE images SET caption_edited = 0 WHERE path = ?1 AND caption_edited = 1")
                .map_err(|e| e.to_string())?;
            for path in paths {
                n += stmt.execute([expand_tilde(path).to_string_lossy()]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(n)
    }

    /// Delete specific image rows by path (e.g. after trashing in `omapic`).
    /// Foreign keys (`ON DELETE CASCADE`) automatically clean up tags, faces, and rejections.
    pub fn delete_paths(&mut self, paths: &[PathBuf]) -> Result<usize, String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx.prepare("DELETE FROM images WHERE path = ?1").map_err(|e| e.to_string())?;
            for path in paths {
                let abs = expand_tilde(path);
                let s = abs.to_string_lossy().into_owned();
                deleted += stmt.execute([&s]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(deleted)
    }

    pub fn image_ids_for_paths(&self, paths: &[PathBuf]) -> Result<Vec<i64>, String> {
        let mut out = Vec::new();
        let mut stmt = self.conn.prepare("SELECT id FROM images WHERE path = ?1").map_err(|e| e.to_string())?;
        for path in paths {
            let abs = expand_tilde(path);
            let s = abs.to_string_lossy().into_owned();
            if let Some(id) = stmt.query_row([&s], |r| r.get::<_, i64>(0)).optional().map_err(|e| e.to_string())? {
                out.push(id);
            }
        }
        Ok(out)
    }

    pub fn load_faces_for_clustering(&self) -> Result<Vec<FaceRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, image_id, person_id, embedding, locked, not_a_face \
                 FROM image_faces WHERE embedding IS NOT NULL",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                let blob: Vec<u8> = r.get(3)?;
                Ok(FaceRow {
                    id: r.get(0)?,
                    image_id: r.get(1)?,
                    person_id: r.get(2)?,
                    embedding: decode_embedding(&blob),
                    locked: r.get::<_, i64>(4)? != 0,
                    not_a_face: r.get::<_, i64>(5)? != 0,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    pub fn load_face_rejections(&self) -> Result<HashMap<i64, HashSet<i64>>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT face_id, person_id FROM face_rejections")
            .map_err(|e| e.to_string())?;
        let mut map: HashMap<i64, HashSet<i64>> = HashMap::new();
        for (face_id, person_id) in stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| e.to_string())?
            .flatten()
        {
            map.entry(face_id).or_default().insert(person_id);
        }
        Ok(map)
    }

    pub fn list_people(&self) -> Result<Vec<PersonRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT p.id, p.name, p.ignored, COUNT(DISTINCT f.image_id) AS cnt, MIN(i.path) \
                 FROM people p \
                 LEFT JOIN image_faces f ON f.person_id = p.id AND f.not_a_face = 0 \
                 LEFT JOIN images i ON i.id = f.image_id \
                 GROUP BY p.id \
                 ORDER BY p.ignored ASC, cnt DESC, p.name ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PersonRow {
                    name: r.get(1)?,
                    ignored: r.get::<_, i64>(2)? != 0,
                    count: r.get::<_, usize>(3)?,
                    sample_path: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    pub fn find_person_id(&self, name: &str) -> Result<Option<i64>, String> {
        let norm = normalize_person(name);
        self.conn
            .query_row("SELECT id FROM people WHERE name = ?1", [&norm], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())
    }

    pub fn ensure_person(&self, name: &str) -> Result<i64, String> {
        let norm = normalize_person(name);
        if norm.is_empty() {
            return Err("person name cannot be empty".into());
        }
        self.conn
            .execute("INSERT OR IGNORE INTO people (name) VALUES (?1)", [&norm])
            .map_err(|e| e.to_string())?;
        self.conn
            .query_row("SELECT id FROM people WHERE name = ?1", [&norm], |r| r.get(0))
            .map_err(|e| e.to_string())
    }

    /// Permanently reject a tag on `paths` so it is removed now and never re-added.
    pub fn reject_tag(&mut self, tag_name: &str, paths: &[PathBuf]) -> Result<usize, String> {
        let norm = tag_name.trim().trim_start_matches('#').to_lowercase();
        let image_ids = self.image_ids_for_paths(paths)?;
        if image_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let tag_id = ensure_tag(&tx, &norm)?;
        let mut count = 0;
        for image_id in image_ids {
            tx.execute(
                "INSERT OR IGNORE INTO tag_rejections (image_id, tag_id) VALUES (?1, ?2)",
                params![image_id, tag_id],
            )
            .map_err(|e| e.to_string())?;
            let removed = tx
                .execute("DELETE FROM image_tags WHERE image_id = ?1 AND tag_id = ?2", params![image_id, tag_id])
                .map_err(|e| e.to_string())?;
            count += removed;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(count)
    }

    pub fn status(&self) -> Result<DbStatus, String> {
        let q = |sql: &str| -> usize { self.conn.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap_or(0) };
        Ok(DbStatus {
            total_images: q("SELECT COUNT(*) FROM images"),
            stage1_done: q("SELECT COUNT(*) FROM images WHERE stage >= 1"),
            stage2_done: q("SELECT COUNT(*) FROM images WHERE stage >= 2"),
            total_faces: q("SELECT COUNT(*) FROM image_faces WHERE not_a_face = 0"),
            named_people: q("SELECT COUNT(*) FROM people WHERE ignored = 0 AND name NOT LIKE 'person_%'"),
            unnamed_clusters: q("SELECT COUNT(*) FROM people WHERE ignored = 0 AND name LIKE 'person_%'"),
            total_tags: q("SELECT COUNT(DISTINCT tag_id) FROM image_tags"),
            geotagged: q("SELECT COUNT(*) FROM images WHERE location IS NOT NULL AND location != ''"),
            rejections: q("SELECT COUNT(*) FROM face_rejections") + q("SELECT COUNT(*) FROM tag_rejections"),
        })
    }

    /// Return images needing Stage 2 (VLM captioning).
    pub fn pending_stage2(&self, limit: usize) -> Result<Vec<(i64, PathBuf)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path FROM images WHERE stage < ?1 ORDER BY indexed_at DESC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![STAGE_VLM_DONE, limit as i64], |r| {
                Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?)))
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        Ok(rows)
    }

    /// Build context metadata (`location`, `date`, and named recognized people) for Stage 2 VLM.
    pub fn load_vlm_context(&self, image_id: i64, path: &Path) -> crate::vlm::VlmContext {
        let location: String = self
            .conn
            .query_row("SELECT COALESCE(location, '') FROM images WHERE id = ?1", [image_id], |r| r.get(0))
            .unwrap_or_default();

        // Only pass named people when the scene isn't a dense crowd (<= MAX_CONTEXT_FACES detected faces).
        let total_faces: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM image_faces WHERE image_id = ?1 AND not_a_face = 0",
                [image_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut people = Vec::new();
        if total_faces > 0 && total_faces <= MAX_CONTEXT_FACES {
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT p.name, COALESCE(f.x, 0.5) + COALESCE(f.w, 0.0) * 0.5 AS cx \
                 FROM image_faces f \
                 JOIN people p ON p.id = f.person_id \
                 WHERE f.image_id = ?1 \
                   AND f.not_a_face = 0 \
                   AND p.ignored = 0 \
                   AND p.name NOT LIKE 'person_%' \
                 ORDER BY cx ASC",
            ) {
                if let Ok(rows) = stmt.query_map([image_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))) {
                    let mut seen = HashSet::new();
                    for (raw_name, cx) in rows.flatten() {
                        if seen.insert(raw_name.clone()) {
                            let pos = if cx < 0.35 {
                                "left"
                            } else if cx > 0.65 {
                                "right"
                            } else {
                                "center"
                            };
                            people.push((format_display_person(&raw_name), pos));
                        }
                    }
                }
            }
        }

        // EXIF / filename timestamps carry a trustworthy time of day; a bare filename date does not.
        let date = match crate::geo::extract_taken_at(path) {
            Some(ts) => crate::geo::describe_taken_at(ts, true),
            None => date_from_path(path).unwrap_or_default(),
        };
        crate::vlm::VlmContext { location, date, people }
    }
}

/// Result of keeping a caption in step with a face that changed person.
#[derive(Debug, PartialEq)]
pub enum CaptionFix {
    /// The caption doesn't mention the old person.
    NotMentioned,
    /// Old name replaced by the new one.
    Updated { from: String, to: String },
    /// The caption names the old person but can't be fixed automatically (no new name, or both already named).
    StillMentions(String),
}

impl CaptionFix {
    /// Suffix for omapicd's one-line status messages (empty when nothing to report).
    pub fn note(&self) -> String {
        match self {
            CaptionFix::NotMentioned => String::new(),
            CaptionFix::Updated { from, to } => format!(" · caption updated ({from} → {to})"),
            CaptionFix::StillMentions(name) => format!(" · caption still mentions {name} (press e in omapic to edit)"),
        }
    }
}

/// After a face on `image_id` moved away from `old_slug` (to `new_slug`, or to nobody),
/// replace the old display name in the caption. Unnamed `person_NN` clusters are never in captions.
pub fn fix_caption_names(conn: &Connection, image_id: i64, old_slug: &str, new_slug: Option<&str>) -> Result<CaptionFix, String> {
    if old_slug.starts_with("person_") || Some(old_slug) == new_slug {
        return Ok(CaptionFix::NotMentioned);
    }
    let caption: String = conn
        .query_row("SELECT COALESCE(caption, '') FROM images WHERE id = ?1", [image_id], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let from = format_display_person(old_slug);
    if replace_word(&caption, &from, &from).is_none() {
        return Ok(CaptionFix::NotMentioned);
    }
    let Some(to) = new_slug.filter(|s| !s.starts_with("person_")).map(format_display_person) else {
        return Ok(CaptionFix::StillMentions(from));
    };
    if replace_word(&caption, &to, &to).is_some() {
        // "Jonas and Leonel …" with Jonas → Leonel would read "Leonel and Leonel"; leave it to the user.
        return Ok(CaptionFix::StillMentions(from));
    }
    let new_caption = replace_word(&caption, &from, &to).unwrap_or(caption);
    conn.execute("UPDATE images SET caption = ?1 WHERE id = ?2", params![new_caption, image_id])
        .map_err(|e| e.to_string())?;
    Ok(CaptionFix::Updated { from, to })
}

/// Replace whole-word occurrences of `from` with `to`; `None` if `from` doesn't occur as a word.
fn replace_word(text: &str, from: &str, to: &str) -> Option<String> {
    if from.is_empty() {
        return None;
    }
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut found = false;
    while let Some(pos) = rest.find(from) {
        let before = if pos > 0 { rest[..pos].chars().last() } else { out.chars().last() };
        let after = rest[pos + from.len()..].chars().next();
        out.push_str(&rest[..pos]);
        if is_word(before) || is_word(after) {
            out.push_str(from);
        } else {
            out.push_str(to);
            found = true;
        }
        rest = &rest[pos + from.len()..];
    }
    out.push_str(rest);
    found.then_some(out)
}

/// Format stored person slug (`alex_wadouh` -> `Alex Wadouh`, `jonas` -> `Jonas`).
fn format_display_person(slug: &str) -> String {
    slug.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extract `YYYY-MM-DD` from a `YYYYMMDD_...` filename prefix when available.
/// Max detected faces for which recognized names are still passed to the VLM.
const MAX_CONTEXT_FACES: i64 = 8;

fn date_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let b = name.as_bytes();
    if b.len() >= 8 && b[..8].iter().all(|c| c.is_ascii_digit()) {
        let y = &name[0..4];
        let m = &name[4..6];
        let d = &name[6..8];
        if (1970..=2100).contains(&y.parse::<u32>().ok()?)
            && (1..=12).contains(&m.parse::<u32>().ok()?)
            && (1..=31).contains(&d.parse::<u32>().ok()?)
        {
            return Some(format!("{y}-{m}-{d}"));
        }
    }
    None
}

pub fn normalize_person(name: &str) -> String {
    name.trim().trim_start_matches('@').to_lowercase()
}

fn ensure_tag(tx: &Connection, norm: &str) -> Result<i64, String> {
    tx.execute("INSERT OR IGNORE INTO tags (name) VALUES (?1)", [norm])
        .map_err(|e| e.to_string())?;
    tx.query_row("SELECT id FROM tags WHERE name = ?1", [norm], |r| r.get(0))
        .map_err(|e| e.to_string())
}

fn rejected_tag_ids(tx: &Connection, image_id: i64) -> HashSet<i64> {
    let Ok(mut stmt) = tx.prepare("SELECT tag_id FROM tag_rejections WHERE image_id = ?1") else {
        return HashSet::new();
    };
    stmt.query_map([image_id], |r| r.get::<_, i64>(0))
        .ok()
        .map(|it| it.flatten().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edited_caption_survives_stage2_rerun() {
        let dir = std::env::temp_dir().join(format!("omapicd-caption-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Db::open(&dir.join("index.db")).unwrap();
        let p = dir.join("img.jpg");
        std::fs::write(&p, "data").unwrap();
        let (id, _) = db.register_image(&p).unwrap();
        let caption = |db: &Db| -> String {
            db.conn.query_row("SELECT caption FROM images WHERE id = ?1", [id], |r| r.get(0)).unwrap()
        };

        db.save_stage2(id, "AI caption", &[("beach".into(), 0.9)]).unwrap();
        db.set_caption(&p, "  My own words  ").unwrap();
        assert_eq!(caption(&db), "My own words");

        db.save_stage2(id, "New AI caption", &[("sunset".into(), 0.9)]).unwrap();
        assert_eq!(caption(&db), "My own words");

        assert_eq!(db.reset_captions(&[p.clone()]).unwrap(), 1);
        db.save_stage2(id, "New AI caption", &[]).unwrap();
        assert_eq!(caption(&db), "New AI caption");

        assert!(db.set_caption(&dir.join("missing.jpg"), "x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaces_whole_words_only() {
        assert_eq!(replace_word("Jonas laughing", "Jonas", "Leonel").as_deref(), Some("Leonel laughing"));
        assert_eq!(replace_word("Jonas's bike, Jonas.", "Jonas", "Mia").as_deref(), Some("Mia's bike, Mia."));
        assert_eq!(replace_word("Jonasson runs", "Jonas", "Mia"), None);
        assert_eq!(replace_word("Big Jonas Bucher", "Bucher", "Mia").as_deref(), Some("Big Jonas Mia"));
    }

    #[test]
    fn caption_follows_face_reassignment() {
        let dir = std::env::temp_dir().join(format!("omapicd-capfix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Db::open(&dir.join("index.db")).unwrap();
        let p = dir.join("img.jpg");
        std::fs::write(&p, "data").unwrap();
        let (id, _) = db.register_image(&p).unwrap();
        db.save_stage2(id, "Jonas laughing beside a red bicycle", &[]).unwrap();

        let fix = fix_caption_names(&db.conn, id, "jonas", Some("leonel")).unwrap();
        assert_eq!(fix, CaptionFix::Updated { from: "Jonas".into(), to: "Leonel".into() });
        assert_eq!(fix_caption_names(&db.conn, id, "jonas", Some("mia")).unwrap(), CaptionFix::NotMentioned);
        assert_eq!(fix_caption_names(&db.conn, id, "leonel", None).unwrap(), CaptionFix::StillMentions("Leonel".into()));
        assert_eq!(fix_caption_names(&db.conn, id, "person_03", Some("mia")).unwrap(), CaptionFix::NotMentioned);

        db.save_stage2(id, "Jonas and Leonel on a hill", &[]).unwrap();
        assert_eq!(fix_caption_names(&db.conn, id, "jonas", Some("leonel")).unwrap(), CaptionFix::StillMentions("Jonas".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
