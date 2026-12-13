//! Face identity matching, clustering, and permanent false-positive feedback.
//!
//! Respects:
//!   - `face_rejections(face_id, person_id)`: never re-assigns a face to a rejected person
//!   - `image_faces.not_a_face = 1`: excluded from matching, clustering, and counts
//!   - `image_faces.locked = 1`: manually confirmed/assigned, never moved by reclustering
//!   - `people.ignored = 1`: background/stranger cluster hidden from matching

use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};

use crate::db::{CaptionFix, Db, FaceRow, decode_embedding, encode_embedding, fix_caption_names, normalize_person};

/// Minimum cosine similarity to assign a face to a known (named) person's centroid.
pub const MATCH_THRESHOLD: f32 = 0.46;
/// Minimum cosine similarity between two unassigned faces to cluster them together.
pub const CLUSTER_THRESHOLD: f32 = 0.56;
/// Minimum faces required before creating a new `person_NN` cluster (prevents crowd spam).
pub const MIN_CLUSTER_SIZE: usize = 3;

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (&x, &y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom > 1e-8 { dot / denom } else { 0.0 }
}

pub fn normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

pub fn centroid(vectors: &[(&[f32], f32)]) -> Option<Vec<f32>> {
    let dim = vectors.first()?.0.len();
    if dim == 0 {
        return None;
    }
    let mut sum = vec![0.0f32; dim];
    for &(vec, weight) in vectors {
        if vec.len() == dim {
            for (s, &v) in sum.iter_mut().zip(vec) {
                *s += v * weight;
            }
        }
    }
    normalize(&mut sum);
    Some(sum)
}

/// Recompute every person's centroid from their active faces (weighting `locked` faces 2x)
/// and prune empty unnamed `person_NN` clusters.
pub fn recompute_centroids(db: &mut Db) -> Result<(), String> {
    let faces = db.load_faces_for_clustering()?;
    let mut by_person: HashMap<i64, Vec<(&[f32], f32)>> = HashMap::new();
    for face in &faces {
        if face.not_a_face {
            continue;
        }
        if let Some(pid) = face.person_id {
            let weight = if face.locked { 2.0 } else { 1.0 };
            by_person.entry(pid).or_default().push((&face.embedding, weight));
        }
    }
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    let all_people: Vec<(i64, String, bool)> = {
        let mut stmt = tx.prepare("SELECT id, name, ignored FROM people").map_err(|e| e.to_string())?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect()
    };
    for (pid, name, ignored) in all_people {
        if let Some(vecs) = by_person.get(&pid) {
            if let Some(c) = centroid(vecs) {
                tx.execute("UPDATE people SET centroid = ?1 WHERE id = ?2", params![encode_embedding(&c), pid])
                    .map_err(|e| e.to_string())?;
            }
        } else if !ignored && name.starts_with("person_") {
            tx.execute("DELETE FROM people WHERE id = ?1", [pid]).map_err(|e| e.to_string())?;
        } else {
            tx.execute("UPDATE people SET centroid = NULL WHERE id = ?1", [pid])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// Assign unassigned faces to known people (respecting rejections) and cluster
/// remaining unassigned faces into `person_NN` groups.
/// If `full_recluster` is true, unlocked unnamed cluster assignments are rebuilt from scratch.
pub fn recluster(db: &mut Db, full_recluster: bool) -> Result<(usize, usize), String> {
    if full_recluster {
        db.conn
            .execute(
                "UPDATE image_faces SET person_id = NULL \
                 WHERE locked = 0 AND not_a_face = 0 \
                 AND person_id IN (SELECT id FROM people WHERE ignored = 0 AND name LIKE 'person_%')",
                [],
            )
            .map_err(|e| e.to_string())?;
    }
    recompute_centroids(db)?;

    let rejections = db.load_face_rejections()?;
    let faces = db.load_faces_for_clustering()?;

    // Load active people centroids (non-ignored).
    let people_centroids: Vec<(i64, Vec<f32>)> = {
        let mut stmt = db
            .conn
            .prepare("SELECT id, centroid FROM people WHERE ignored = 0 AND centroid IS NOT NULL")
            .map_err(|e| e.to_string())?;
        stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, decode_embedding(&r.get::<_, Vec<u8>>(1)?))))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect()
    };

    // 1. Match unassigned faces against known people centroids.
    let mut matched = 0usize;
    let mut still_unassigned: Vec<&FaceRow> = Vec::new();
    let mut assignments: Vec<(i64, i64)> = Vec::new();

    for face in &faces {
        if face.not_a_face || face.locked || face.person_id.is_some() {
            continue;
        }
        let rejected = rejections.get(&face.id);
        let best = people_centroids
            .iter()
            .filter(|(pid, _)| rejected.is_none_or(|r| !r.contains(pid)))
            .map(|(pid, c)| (*pid, cosine(&face.embedding, c)))
            .filter(|(_, sim)| *sim >= MATCH_THRESHOLD)
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((pid, _)) = best {
            assignments.push((face.id, pid));
            matched += 1;
        } else {
            still_unassigned.push(face);
        }
    }

    if !assignments.is_empty() {
        let tx = db.conn.transaction().map_err(|e| e.to_string())?;
        for (face_id, pid) in assignments {
            tx.execute("UPDATE image_faces SET person_id = ?1 WHERE id = ?2", params![pid, face_id])
                .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    // 2. Cluster remaining unassigned faces via Chinese Whispers on the similarity graph.
    let n = still_unassigned.len();
    let mut new_clusters = 0usize;
    if n >= MIN_CLUSTER_SIZE {
        let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
        for i in 0..n {
            for j in (i + 1)..n {
                // Never link two faces from the exact same image into one person.
                if still_unassigned[i].image_id == still_unassigned[j].image_id {
                    continue;
                }
                let sim = cosine(&still_unassigned[i].embedding, &still_unassigned[j].embedding);
                if sim >= CLUSTER_THRESHOLD {
                    adj[i].push((j, sim));
                    adj[j].push((i, sim));
                }
            }
        }
        let mut labels: Vec<usize> = (0..n).collect();
        for _ in 0..15 {
            let mut changed = false;
            for i in 0..n {
                if adj[i].is_empty() {
                    continue;
                }
                let mut weights: HashMap<usize, f32> = HashMap::new();
                for &(j, sim) in &adj[i] {
                    *weights.entry(labels[j]).or_insert(0.0) += sim;
                }
                if let Some((&best_label, _)) = weights
                    .iter()
                    .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)))
                {
                    if labels[i] != best_label {
                        labels[i] = best_label;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, &label) in labels.iter().enumerate() {
            groups.entry(label).or_default().push(i);
        }

        let mut next_num = next_person_number(db)?;
        let tx = db.conn.transaction().map_err(|e| e.to_string())?;
        for members in groups.values() {
            if members.len() < MIN_CLUSTER_SIZE {
                continue;
            }
            let name = format!("person_{next_num:02}");
            next_num += 1;
            tx.execute("INSERT INTO people (name) VALUES (?1)", [&name])
                .map_err(|e| e.to_string())?;
            let pid = tx.last_insert_rowid();
            for &idx in members {
                tx.execute(
                    "UPDATE image_faces SET person_id = ?1 WHERE id = ?2",
                    params![pid, still_unassigned[idx].id],
                )
                .map_err(|e| e.to_string())?;
            }
            new_clusters += 1;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    recompute_centroids(db)?;
    Ok((matched, new_clusters))
}

fn next_person_number(db: &Db) -> Result<usize, String> {
    let mut stmt = db
        .conn
        .prepare("SELECT name FROM people WHERE name LIKE 'person_%'")
        .map_err(|e| e.to_string())?;
    let max_seen = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|n| n.strip_prefix("person_").and_then(|s| s.parse::<usize>().ok()))
        .max()
        .unwrap_or(0);
    Ok(max_seen + 1)
}

/// Permanently reject `person_name` on all faces currently assigned to them in `paths`.
/// Recomputes the person's centroid and tries to re-match rejected faces to other valid people.
pub fn reject_person(db: &mut Db, person_name: &str, paths: &[PathBuf]) -> Result<usize, String> {
    let Some(person_id) = db.find_person_id(person_name)? else {
        return Err(format!("unknown person: {}", normalize_person(person_name)));
    };
    let image_ids = db.image_ids_for_paths(paths)?;
    if image_ids.is_empty() {
        return Ok(0);
    }
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    let mut rejected = 0usize;
    for image_id in image_ids {
        let face_ids: Vec<i64> = {
            let mut stmt = tx
                .prepare("SELECT id FROM image_faces WHERE image_id = ?1 AND person_id = ?2")
                .map_err(|e| e.to_string())?;
            stmt.query_map(params![image_id, person_id], |r| r.get(0))
                .map_err(|e| e.to_string())?
                .flatten()
                .collect()
        };
        for face_id in face_ids {
            tx.execute(
                "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
                params![face_id, person_id],
            )
            .map_err(|e| e.to_string())?;
            tx.execute("UPDATE image_faces SET person_id = NULL, locked = 0 WHERE id = ?1", [face_id])
                .map_err(|e| e.to_string())?;
            rejected += 1;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    if rejected > 0 {
        // Recompute centroids without the false positives, and let rejected faces
        // match another non-rejected person if applicable.
        recluster(db, false)?;
    }
    Ok(rejected)
}

/// Outcome of `reassign_person`: faces moved, plus how the affected captions were handled.
#[derive(Debug, Default)]
pub struct ReassignReport {
    pub faces: usize,
    pub captions_updated: usize,
    pub captions_to_check: usize,
}

/// Reassign faces from `from_person` (or unassigned faces if `from_person` is None)
/// on `paths` to `to_person`, locking them and recording rejection of `from_person`.
/// Captions naming the previous person are updated to the new name.
pub fn reassign_person(
    db: &mut Db,
    from_person: Option<&str>,
    to_person: &str,
    paths: &[PathBuf],
) -> Result<ReassignReport, String> {
    let to_id = db.ensure_person(to_person)?;
    let from_id = match from_person {
        Some(name) if !name.trim().is_empty() => Some(
            db.find_person_id(name)?
                .ok_or_else(|| format!("unknown person: {}", normalize_person(name)))?,
        ),
        _ => None,
    };
    let image_ids = db.image_ids_for_paths(paths)?;
    if image_ids.is_empty() {
        return Ok(ReassignReport::default());
    }

    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    let mut updated = 0usize;
    let mut previous: Vec<(i64, String)> = Vec::new();
    for image_id in image_ids {
        let face_ids: Vec<i64> = match from_id {
            Some(fid) => {
                let mut stmt = tx
                    .prepare("SELECT id FROM image_faces WHERE image_id = ?1 AND person_id = ?2 AND not_a_face = 0")
                    .map_err(|e| e.to_string())?;
                stmt.query_map(params![image_id, fid], |r| r.get(0))
                    .map_err(|e| e.to_string())?
                    .flatten()
                    .collect()
            }
            None => {
                // Without `from`, only auto-target images that have a single face (unambiguous).
                let mut stmt = tx
                    .prepare("SELECT id FROM image_faces WHERE image_id = ?1 AND not_a_face = 0")
                    .map_err(|e| e.to_string())?;
                let all: Vec<i64> = stmt
                    .query_map([image_id], |r| r.get(0))
                    .map_err(|e| e.to_string())?
                    .flatten()
                    .collect();
                if all.len() == 1 { all } else { Vec::new() }
            }
        };
        for face_id in face_ids {
            let old_name: Option<String> = tx
                .query_row(
                    "SELECT p.name FROM image_faces f JOIN people p ON p.id = f.person_id WHERE f.id = ?1",
                    [face_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(name) = old_name {
                previous.push((image_id, name));
            }
            if let Some(fid) = from_id {
                if fid != to_id {
                    tx.execute(
                        "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
                        params![face_id, fid],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            tx.execute(
                "DELETE FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
                params![face_id, to_id],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE image_faces SET person_id = ?1, locked = 1, not_a_face = 0 WHERE id = ?2",
                params![to_id, face_id],
            )
            .map_err(|e| e.to_string())?;
            updated += 1;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    let mut report = ReassignReport { faces: updated, ..Default::default() };
    let to_norm = normalize_person(to_person);
    for (image_id, old_name) in previous {
        match fix_caption_names(&db.conn, image_id, &old_name, Some(&to_norm))? {
            CaptionFix::Updated { .. } => report.captions_updated += 1,
            CaptionFix::StillMentions(_) => report.captions_to_check += 1,
            CaptionFix::NotMentioned => {}
        }
    }
    if updated > 0 {
        recompute_centroids(db)?;
    }
    Ok(report)
}

/// Permanently mark faces on `paths` (optionally scoped to `person_name`) as non-faces
/// (statues, posters, mannequins, hallucinations).
pub fn mark_not_a_face(db: &mut Db, person_name: Option<&str>, paths: &[PathBuf]) -> Result<usize, String> {
    let person_id = match person_name {
        Some(n) if !n.trim().is_empty() => Some(
            db.find_person_id(n)?
                .ok_or_else(|| format!("unknown person: {}", normalize_person(n)))?,
        ),
        _ => None,
    };
    let image_ids = db.image_ids_for_paths(paths)?;
    if image_ids.is_empty() {
        return Ok(0);
    }
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    let mut marked = 0usize;
    for image_id in image_ids {
        let changed = match person_id {
            Some(pid) => tx
                .execute(
                    "UPDATE image_faces SET not_a_face = 1, person_id = NULL, locked = 1 \
                     WHERE image_id = ?1 AND person_id = ?2",
                    params![image_id, pid],
                )
                .map_err(|e| e.to_string())?,
            None => tx
                .execute(
                    "UPDATE image_faces SET not_a_face = 1, person_id = NULL, locked = 1 \
                     WHERE image_id = ?1 AND not_a_face = 0",
                    [image_id],
                )
                .map_err(|e| e.to_string())?,
        };
        marked += changed;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if marked > 0 {
        recompute_centroids(db)?;
    }
    Ok(marked)
}

/// Rename `old_name` to `new_name`. If `new_name` already exists, merges `old_name`
/// into `new_name` (also migrating rejections and locking the merged identity).
pub fn rename_or_merge(db: &mut Db, old_name: &str, new_name: &str) -> Result<String, String> {
    let old_norm = normalize_person(old_name);
    let new_norm = normalize_person(new_name);
    if old_norm.is_empty() || new_norm.is_empty() {
        return Err("person names cannot be empty".into());
    }
    if old_norm == new_norm {
        return Ok(format!("@{old_norm} unchanged"));
    }
    let Some(old_id) = db.find_person_id(&old_norm)? else {
        return Err(format!("unknown person: {old_norm}"));
    };
    let existing_new: Option<i64> = db
        .conn
        .query_row("SELECT id FROM people WHERE name = ?1", [&new_norm], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;

    let msg = if let Some(new_id) = existing_new {
        let tx = db.conn.transaction().map_err(|e| e.to_string())?;
        // Migrate rejections without violating primary key, then merge faces.
        tx.execute(
            "INSERT OR IGNORE INTO face_rejections (face_id, person_id) \
             SELECT face_id, ?1 FROM face_rejections WHERE person_id = ?2",
            params![new_id, old_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE image_faces SET person_id = ?1 WHERE person_id = ?2",
            params![new_id, old_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM people WHERE id = ?1", [old_id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        format!("merged @{old_norm} → @{new_norm}")
    } else {
        db.conn
            .execute("UPDATE people SET name = ?1, ignored = 0 WHERE id = ?2", params![new_norm, old_id])
            .map_err(|e| e.to_string())?;
        format!("renamed @{old_norm} → @{new_norm}")
    };
    recompute_centroids(db)?;
    Ok(msg)
}

/// Mark a person/cluster as ignored so it disappears from autocomplete & matching.
pub fn ignore_person(db: &mut Db, name: &str, ignored: bool) -> Result<String, String> {
    let norm = normalize_person(name);
    let Some(pid) = db.find_person_id(&norm)? else {
        return Err(format!("unknown person: {norm}"));
    };
    db.conn
        .execute("UPDATE people SET ignored = ?1 WHERE id = ?2", params![i64::from(ignored), pid])
        .map_err(|e| e.to_string())?;
    Ok(if ignored { format!("ignored @{norm}") } else { format!("unignored @{norm}") })
}

/// Assign and lock a single detected face by ID to `to_person` (rejecting any previous person).
pub fn assign_face_by_id(db: &mut Db, face_id: i64, to_person: &str) -> Result<String, String> {
    let norm = normalize_person(to_person);
    if norm.is_empty() {
        return Err("person name cannot be empty".into());
    }
    let to_id = db.ensure_person(&norm)?;
    let (image_id, old_person) = face_owner(db, face_id)?;
    let old_name = person_name(db, old_person);
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    if let Some(old_id) = old_person.filter(|&id| id != to_id) {
        tx.execute(
            "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
            params![face_id, old_id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "DELETE FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
        params![face_id, to_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE image_faces SET person_id = ?1, locked = 1, not_a_face = 0 WHERE id = ?2",
        params![to_id, face_id],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let fix = match &old_name {
        Some(old) => fix_caption_names(&db.conn, image_id, old, Some(&norm))?,
        None => CaptionFix::NotMentioned,
    };
    recompute_centroids(db)?;
    Ok(format!("assigned face → @{norm}{}", fix.note()))
}

/// `(image_id, person_id)` of a detected face.
fn face_owner(db: &Db, face_id: i64) -> Result<(i64, Option<i64>), String> {
    db.conn
        .query_row("SELECT image_id, person_id FROM image_faces WHERE id = ?1", [face_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown face id: {face_id}"))
}

fn person_name(db: &Db, person_id: Option<i64>) -> Option<String> {
    let id = person_id?;
    db.conn.query_row("SELECT name FROM people WHERE id = ?1", [id], |r| r.get(0)).ok()
}

/// Permanently reject a single face from its currently assigned person.
pub fn reject_face_by_id(db: &mut Db, face_id: i64) -> Result<String, String> {
    let (image_id, old_person) = face_owner(db, face_id)?;
    let Some(pid) = old_person else {
        return Ok("face had no assigned person".into());
    };
    let name: String = db
        .conn
        .query_row("SELECT name FROM people WHERE id = ?1", [pid], |r| r.get(0))
        .unwrap_or_else(|_| "person".into());
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
        params![face_id, pid],
    )
    .map_err(|e| e.to_string())?;
    tx.execute("UPDATE image_faces SET person_id = NULL, locked = 0 WHERE id = ?1", [face_id])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let fix = fix_caption_names(&db.conn, image_id, &name, None)?;
    recluster(db, false)?;
    Ok(format!("rejected @{name} on face{}", fix.note()))
}

/// Permanently mark a single detected face ID as not-a-face.
pub fn mark_face_not_a_face_by_id(db: &mut Db, face_id: i64) -> Result<String, String> {
    let (image_id, old_person) = face_owner(db, face_id)?;
    let old_name = person_name(db, old_person);
    let changed = db
        .conn
        .execute(
            "UPDATE image_faces SET not_a_face = 1, person_id = NULL, locked = 1 WHERE id = ?1",
            [face_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("unknown face id: {face_id}"));
    }
    let fix = match &old_name {
        Some(old) => fix_caption_names(&db.conn, image_id, old, None)?,
        None => CaptionFix::NotMentioned,
    };
    recompute_centroids(db)?;
    Ok(format!("marked detection as not-a-face{}", fix.note()))
}

/// Unassign and remove unnamed `person_NN` clusters that appear in fewer than
/// `min_photos` distinct images. Named people, ignored clusters, and locked faces
/// are never touched, and underlying face embeddings stay intact for future clustering.
pub fn prune_small_clusters(db: &mut Db, min_photos: usize) -> Result<usize, String> {
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    let small: Vec<i64> = {
        let mut stmt = tx
            .prepare(
                "SELECT p.id \
                 FROM people p \
                 LEFT JOIN image_faces f ON f.person_id = p.id AND f.not_a_face = 0 \
                 WHERE p.ignored = 0 AND p.name LIKE 'person_%' \
                 GROUP BY p.id \
                 HAVING COUNT(DISTINCT f.image_id) < ?1 \
                    AND COALESCE(SUM(CASE WHEN f.locked = 1 THEN 1 ELSE 0 END), 0) = 0",
            )
            .map_err(|e| e.to_string())?;
        stmt.query_map([min_photos as i64], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect()
    };
    for &pid in &small {
        tx.execute("UPDATE image_faces SET person_id = NULL WHERE person_id = ?1 AND locked = 0", [pid])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM people WHERE id = ?1", [pid]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(small.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DetectedFace;

    fn unit_vec(axis: usize, nudge: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; 8];
        v[axis] = 1.0;
        v[(axis + 1) % 8] = nudge;
        normalize(&mut v);
        v
    }

    #[test]
    fn clustering_rejection_reassignment_and_not_a_face() {
        let dir = std::env::temp_dir().join(format!("omapicd-cluster-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Db::open(&dir.join("index.db")).unwrap();

        let paths: Vec<PathBuf> = (0..4)
            .map(|i| {
                let p = dir.join(format!("img{i}.jpg"));
                std::fs::write(&p, format!("data-{i}")).unwrap();
                p
            })
            .collect();

        // Images 0, 1, 2 have very similar faces; image 3 is a different person.
        let embs = [
            unit_vec(0, 0.05),
            unit_vec(0, 0.08),
            unit_vec(0, 0.12), // we will flag this one as a false positive!
            unit_vec(4, 0.02),
        ];
        for (p, emb) in paths.iter().zip(&embs) {
            let (id, _) = db.register_image(p).unwrap();
            db.save_stage1(
                id,
                &[DetectedFace { x: 0.1, y: 0.1, w: 0.2, h: 0.2, confidence: 0.95, embedding: emb.clone() }],
                &[("portrait".into(), 0.9)],
            )
            .unwrap();
        }

        let (_, new_clusters) = recluster(&mut db, false).unwrap();
        assert_eq!(new_clusters, 1); // images 0, 1, 2 form person_01; image 3 is singleton

        // Rename person_01 -> alice
        let msg = rename_or_merge(&mut db, "person_01", "alice").unwrap();
        assert!(msg.contains("alice"));

        // Flag img2 as NOT @alice
        let count = reject_person(&mut db, "alice", &[paths[2].clone()]).unwrap();
        assert_eq!(count, 1);

        // Even after full recluster, img2 must NEVER be re-assigned to alice!
        recluster(&mut db, true).unwrap();
        let alice_id = db.find_person_id("alice").unwrap().unwrap();
        let img2_person: Option<i64> = db
            .conn
            .query_row(
                "SELECT f.person_id FROM image_faces f JOIN images i ON i.id = f.image_id WHERE i.path = ?1",
                [paths[2].to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(img2_person, Some(alice_id));

        // Reassign img2 directly to bob -> locked
        assert_eq!(reassign_person(&mut db, None, "bob", &[paths[2].clone()]).unwrap().faces, 1);
        let bob_id = db.find_person_id("bob").unwrap().unwrap();
        recluster(&mut db, true).unwrap();
        let img2_person: Option<i64> = db
            .conn
            .query_row(
                "SELECT f.person_id FROM image_faces f JOIN images i ON i.id = f.image_id WHERE i.path = ?1",
                [paths[2].to_string_lossy().as_ref()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(img2_person, Some(bob_id));

        // Mark img3 as not-a-face
        assert_eq!(mark_not_a_face(&mut db, None, &[paths[3].clone()]).unwrap(), 1);
        let status = db.status().unwrap();
        assert_eq!(status.total_faces, 3); // img3 excluded!

        // Reject tag 'portrait' on img0 -> survives re-scan!
        assert_eq!(db.reject_tag("portrait", &[paths[0].clone()]).unwrap(), 1);
        let (id0, _) = db.register_image(&paths[0]).unwrap();
        db.save_stage1(id0, &[], &[("portrait".into(), 0.99), ("sunny".into(), 0.8)]).unwrap();
        let tags0: Vec<String> = {
            let mut stmt = db
                .conn
                .prepare("SELECT t.name FROM image_tags it JOIN tags t ON t.id = it.tag_id WHERE it.image_id = ?1")
                .unwrap();
            stmt.query_map([id0], |r| r.get(0)).unwrap().flatten().collect()
        };
        assert_eq!(tags0, vec!["sunny"]);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
