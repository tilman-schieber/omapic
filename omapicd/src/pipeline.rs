//! Two-stage indexing pipeline (batch `scan` and continuous `watch`).
//!
//! Stage 1 (fast ONNX): SCRFD face detection + ArcFace embeddings + SigLIP tags + clustering.
//! Stage 2 (rich VLM):  Ollama or Claude vision model captions + open-ended tags.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use image::DynamicImage;
use notify::{EventKind, RecursiveMode, Watcher};

use crate::cluster;
use crate::db::{Db, STAGE_FAST_DONE, STAGE_VLM_DONE, expand_tilde};
use crate::faces::FacePipeline;
use crate::geo;
use crate::models::ModelPaths;
use crate::rules::{self, RuleSet};
use crate::siglip::SiglipTagger;
use crate::vlm::{Backend, VlmClient, VlmContext};

const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "tif", "tiff", "bmp"];

pub struct RunOptions {
    pub fast_only: bool,
    pub retag_vlm: bool,
    pub use_cuda: bool,
    pub prune: bool,
    pub ollama_url: Option<String>,
    pub vlm_model: Option<String>,
    pub backend: Backend,
    /// Parallel Stage 2 requests (default depends on backend).
    pub jobs: Option<usize>,
}

pub fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub fn collect_images(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let abs = expand_tilde(root);
        if abs.is_file() && is_supported_image(&abs) {
            if seen.insert(abs.clone()) {
                out.push(abs);
            }
            continue;
        }
        let mut stack = vec![abs];
        while let Some(dir) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else { continue };
            let mut subdirs = Vec::new();
            let mut files = Vec::new();
            for entry in read.flatten() {
                let hidden = entry.file_name().to_string_lossy().starts_with('.');
                let path = entry.path();
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() && !hidden => subdirs.push(path),
                    Ok(ft) if !ft.is_dir() && is_supported_image(&path) && path.is_file() => files.push(path),
                    _ => {}
                }
            }
            files.sort();
            for f in files {
                if seen.insert(f.clone()) {
                    out.push(f);
                }
            }
            subdirs.sort();
            subdirs.reverse();
            stack.extend(subdirs);
        }
    }
    out
}

/// Decode an image and apply its JPEG EXIF orientation so detected face boxes
/// match the upright image displayed in omapic.
pub fn load_upright(path: &Path) -> Result<DynamicImage, String> {
    let img = image::open(path).map_err(|e| format!("decode {}: {e}", path.display()))?;
    let orientation = read_jpeg_orientation(path).unwrap_or(1);
    Ok(match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    })
}

/// Minimal EXIF orientation tag (0x0112) reader from the first 128 KiB of a JPEG.
fn read_jpeg_orientation(path: &Path) -> Option<u16> {
    let ext = path.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("jpg") && !ext.eq_ignore_ascii_case("jpeg") {
        return None;
    }
    let mut head = Vec::new();
    File::open(path).ok()?.take(128 * 1024).read_to_end(&mut head).ok()?;
    if head.get(..2) != Some(&[0xff, 0xd8]) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= head.len() {
        if head[i] != 0xff {
            break;
        }
        let marker = head[i + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let seg_len = u16::from_be_bytes([head[i + 2], head[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > head.len() {
            break;
        }
        if marker == 0xe1 && head.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            let tiff = &head[i + 10..i + 2 + seg_len];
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
            let ifd = u32_at(4)? as usize;
            let count = u16_at(ifd)? as usize;
            for n in 0..count {
                let entry = ifd + 2 + n * 12;
                if u16_at(entry) == Some(0x0112) {
                    return u16_at(entry + 8);
                }
            }
            return None;
        }
        i += 2 + seg_len;
    }
    None
}

struct Engines {
    faces: Option<FacePipeline>,
    siglip: Option<SiglipTagger>,
    vlm: Option<VlmClient>,
    /// Rule tags from `~/.config/omapic/tag-rules.toml`, applied in Stage 1.
    rules: Option<RuleSet>,
}

impl Engines {
    fn load(models: &ModelPaths, opts: &RunOptions, load_stage1: bool) -> Result<Self, String> {
        let faces = if !load_stage1 {
            None
        } else if models.has_faces() {
            eprintln!("Loading SCRFD + ArcFace ONNX models…");
            Some(FacePipeline::load(&models.face_det, &models.face_rec, opts.use_cuda)?)
        } else {
            eprintln!("Note: face models missing (run `omapicd models pull` to enable facial recognition)");
            None
        };

        let siglip = if !load_stage1 {
            None
        } else if models.has_siglip() {
            eprintln!("Loading SigLIP 2 ONNX tagger…");
            Some(SiglipTagger::load(models, opts.use_cuda)?)
        } else {
            eprintln!("Note: SigLIP models missing (run `omapicd models pull` to enable fast zero-shot tags)");
            None
        };

        let vlm = if opts.fast_only {
            None
        } else {
            match VlmClient::new(opts.backend, opts.ollama_url.clone(), opts.vlm_model.clone()) {
                Ok(client) => match client.check_available() {
                    Ok(()) => {
                        eprintln!("Stage 2 VLM ready: {} ({})", client.backend_name(), client.model);
                        Some(client)
                    }
                    Err(e) => {
                        eprintln!("Note: Stage 2 VLM disabled ({e})");
                        None
                    }
                },
                Err(e) => {
                    eprintln!("Note: Stage 2 VLM disabled ({e})");
                    None
                }
            }
        };

        if faces.is_none() && siglip.is_none() && vlm.is_none() {
            return Err("no AI models available; run `omapicd models pull`, pull an Ollama vision model, or use --backend claude".into());
        }
        let rules = if load_stage1 {
            match RuleSet::load_or_init() {
                Ok(r) => Some(r),
                Err(e) => {
                    eprintln!("Note: rule tags disabled ({e})");
                    None
                }
            }
        } else {
            None
        };
        Ok(Engines { faces, siglip, vlm, rules })
    }

    /// Free Stage 1 ONNX Runtime sessions before Stage 2 VLM runs so RAM stays low.
    fn release_stage1(&mut self) {
        self.faces = None;
        self.siglip = None;
    }

    fn run_stage1(&mut self, db: &mut Db, image_id: i64, path: &Path) -> Result<(usize, usize), String> {
        let img = load_upright(path)?;
        let faces = match &mut self.faces {
            Some(fp) => fp.analyze(&img)?,
            None => Vec::new(),
        };
        let tags = match &mut self.siglip {
            Some(st) => st.tag(&img)?,
            None => Vec::new(),
        };
        if let Some(g) = geo::extract_location(path) {
            let _ = db.save_location(image_id, Some(g.lat), Some(g.lon), &g.location);
        } else {
            let _ = db.save_location(image_id, None, None, "");
        }
        let mtime = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let _ = db.save_taken_at(image_id, geo::resolve_taken_at(path, mtime));
        db.save_stage1(image_id, &faces, &tags)?;
        if let Some(rule_set) = &self.rules {
            let color = rules::colorfulness(&img);
            let _ = db.save_colorfulness(image_id, color);
            db.save_rule_tags(image_id, &rule_set.tags_for(&rules::facts_for(path, Some(color))))?;
        }
        Ok((faces.len(), tags.len()))
    }

    fn run_stage2(&self, db: &mut Db, image_id: i64, path: &Path) -> Result<bool, String> {
        let Some(vlm) = &self.vlm else { return Ok(false) };
        let img = load_upright(path)?;
        let ctx = db.load_vlm_context(image_id, path);
        let res = vlm.describe(&img, &ctx)?;
        let tags: Vec<(String, f32)> = res.tags.into_iter().map(|t| (t, 0.90)).collect();
        db.save_stage2(image_id, &res.caption, &tags)?;
        Ok(true)
    }
}

/// One-shot scan: Stage 1 across all new/changed images, face clustering, then Stage 2 VLM.
pub fn scan(db: &mut Db, models: &ModelPaths, dirs: &[PathBuf], opts: &RunOptions) -> Result<(), String> {
    if opts.prune {
        let pruned = db.prune_missing()?;
        if pruned > 0 {
            println!("Pruned {pruned} deleted images from index");
        }
    }
    let files = collect_images(dirs);
    if files.is_empty() {
        println!("No supported images found.");
        return Ok(());
    }
    println!("Found {} images across {} path(s)", files.len(), dirs.len());

    let mut need_s1 = Vec::new();
    let mut need_s2 = Vec::new();
    for path in &files {
        match db.register_image(path) {
            Ok((id, stage)) => {
                if stage < STAGE_FAST_DONE {
                    need_s1.push((id, path.clone()));
                }
                if !opts.fast_only && (opts.retag_vlm || stage < STAGE_VLM_DONE) {
                    need_s2.push((id, path.clone()));
                }
            }
            Err(e) => eprintln!("skip {}: {e}", path.display()),
        }
    }

    if need_s1.is_empty() && need_s2.is_empty() {
        let (checked, found) = backfill_locations(db)?;
        if checked > 0 {
            println!("Backfilled EXIF locations: {found}/{checked} geotagged.");
        } else {
            println!("Everything is already up to date.");
        }
        return Ok(());
    }

    let mut engines = Engines::load(models, opts, !need_s1.is_empty())?;

    // Stage 1: fast ONNX pass
    if !need_s1.is_empty() {
        let t0 = Instant::now();
        let total = need_s1.len();
        let mut total_faces = 0usize;
        let mut ok = 0usize;
        println!("Stage 1 (faces + SigLIP tags): {total} images…");
        for (i, (id, path)) in need_s1.iter().enumerate() {
            match engines.run_stage1(db, *id, path) {
                Ok((f, _)) => {
                    total_faces += f;
                    ok += 1;
                }
                Err(e) => eprintln!("\n  ! {}: {e}", path.display()),
            }
            if (i + 1) % 10 == 0 || i + 1 == total {
                let elapsed = t0.elapsed().as_secs_f32().max(0.01);
                eprint!("\r  [{}/{}] {:.1} imgs/s · {} faces", i + 1, total, (i + 1) as f32 / elapsed, total_faces);
            }
        }
        eprintln!();
        let (matched, clusters) = cluster::recluster(db, false)?;
        println!(
            "Stage 1 done: {ok}/{total} indexed in {:.1}s ({total_faces} faces, {matched} matched, {clusters} new clusters)",
            t0.elapsed().as_secs_f32()
        );
    }

    // Release Stage 1 ONNX models before Stage 2 VLM captioning to keep memory footprint tiny.
    engines.release_stage1();

    // Stage 2: VLM captions & open-ended tags
    if let Some(vlm) = engines.vlm.as_ref().filter(|_| !need_s2.is_empty()) {
        let jobs = opts.jobs.unwrap_or_else(|| opts.backend.default_jobs()).max(1);
        run_stage2_parallel(db, vlm, &need_s2, jobs);
    }

    Ok(())
}

/// Caption `items` with `jobs` worker threads; SQLite writes stay on the calling thread.
fn run_stage2_parallel(db: &mut Db, vlm: &VlmClient, items: &[(i64, PathBuf)], jobs: usize) {
    let t0 = Instant::now();
    let total = items.len();
    println!("Stage 2 ({} {} captions & tags, {jobs} parallel): {total} images…", vlm.backend_name(), vlm.model);

    // Context comes from the DB, so build it up front on this thread.
    let contexts: Vec<VlmContext> = items.iter().map(|(id, path)| db.load_vlm_context(*id, path)).collect();
    let next = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<(usize, Result<crate::vlm::VlmResult, String>)>();

    let mut ok = 0usize;
    let mut done = 0usize;
    let mut consecutive_errors = 0usize;
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(total) {
            let tx = tx.clone();
            let (next, abort, contexts) = (&next, &abort, &contexts);
            scope.spawn(move || {
                loop {
                    if abort.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, path)) = items.get(i) else { break };
                    let res = load_upright(path).and_then(|img| vlm.describe(&img, &contexts[i]));
                    if tx.send((i, res)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        for (i, res) in rx {
            let (id, path) = &items[i];
            done += 1;
            match res.and_then(|r| {
                let tags: Vec<(String, f32)> = r.tags.into_iter().map(|t| (t, 0.90)).collect();
                db.save_stage2(*id, &r.caption, &tags)
            }) {
                Ok(()) => {
                    ok += 1;
                    consecutive_errors = 0;
                }
                Err(e) => {
                    eprintln!("\n  ! {}: {e}", path.display());
                    consecutive_errors += 1;
                    if e.starts_with("fatal:") || consecutive_errors >= 25 {
                        eprintln!("  Stage 2 aborted after repeated/fatal errors.");
                        abort.store(true, Ordering::Relaxed);
                    }
                }
            }
            let elapsed = t0.elapsed().as_secs_f32().max(0.01);
            let (tin, tout) = vlm.token_usage();
            let tokens = if tin > 0 { format!(" · {}k in / {}k out tokens", tin / 1000, tout / 1000) } else { String::new() };
            eprint!("\r  [{done}/{total}] {:.2} imgs/s{tokens}   ", done as f32 / elapsed);
        }
    });
    eprintln!();
    println!("Stage 2 done: {ok}/{total} captioned in {:.1}s", t0.elapsed().as_secs_f32());
    let (tin, tout) = vlm.token_usage();
    if tin > 0 {
        println!("Claude usage: {tin} input + {tout} output tokens");
    }
}

/// Daemon mode: initial scan, then watch `dirs` with inotify and process new files + Stage 2 backlog.
pub fn watch(db: &mut Db, models: &ModelPaths, dirs: &[PathBuf], opts: &RunOptions) -> Result<(), String> {
    let abs_dirs: Vec<PathBuf> = dirs.iter().map(|d| expand_tilde(d)).collect();
    let mut engines = Engines::load(models, opts, true)?;

    // Register existing files on startup (fast Stage 1 catch-up first).
    let files = collect_images(&abs_dirs);
    let mut pending_s1 = Vec::new();
    for path in files {
        if let Ok((id, stage)) = db.register_image(&path) {
            if stage < STAGE_FAST_DONE {
                pending_s1.push((id, path));
            }
        }
    }
    if !pending_s1.is_empty() {
        println!("Startup Stage 1 catch-up: {} images…", pending_s1.len());
        for (id, path) in pending_s1 {
            if let Err(e) = engines.run_stage1(db, id, &path) {
                eprintln!("  ! {}: {e}", path.display());
            }
        }
        let _ = cluster::recluster(db, false);
    }

    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                let _ = tx.send(event.paths);
            }
        }
    })
    .map_err(|e| format!("inotify watcher: {e}"))?;

    for dir in &abs_dirs {
        if dir.is_dir() {
            watcher
                .watch(dir, RecursiveMode::Recursive)
                .map_err(|e| format!("watch {}: {e}", dir.display()))?;
            println!("Watching {}", dir.display());
        }
    }

    let mut dirty_cluster = false;
    let mut last_cluster = Instant::now();

    loop {
        match rx.recv_timeout(Duration::from_millis(800)) {
            Ok(paths) => {
                // Coalesce burst events briefly (e.g. copying a shoot into a folder).
                let mut batch: HashSet<PathBuf> = paths.into_iter().collect();
                while let Ok(more) = rx.recv_timeout(Duration::from_millis(250)) {
                    batch.extend(more);
                }
                for path in batch {
                    if !is_supported_image(&path) {
                        continue;
                    }
                    if !path.is_file() {
                        continue;
                    }
                    if let Ok((id, stage)) = db.register_image(&path) {
                        if stage < STAGE_FAST_DONE {
                            match engines.run_stage1(db, id, &path) {
                                Ok((f, t)) => {
                                    println!("+ [stage1] {} ({f} faces, {t} tags)", path.display());
                                    if f > 0 {
                                        dirty_cluster = true;
                                    }
                                }
                                Err(e) => eprintln!("  ! {}: {e}", path.display()),
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if dirty_cluster && last_cluster.elapsed() >= Duration::from_secs(3) {
                    if let Ok((m, c)) = cluster::recluster(db, false) {
                        if m > 0 || c > 0 {
                            println!("  clustered: {m} matched, {c} new clusters");
                        }
                    }
                    dirty_cluster = false;
                    last_cluster = Instant::now();
                } else if engines.vlm.is_some() {
                    // Process one Stage 2 image per idle tick so new inotify events stay snappy.
                    if let Ok(pending) = db.pending_stage2(1) {
                        if let Some((id, path)) = pending.into_iter().next() {
                            if path.is_file() {
                                match engines.run_stage2(db, id, &path) {
                                    Ok(true) => println!("+ [stage2] {}", path.display()),
                                    Ok(false) => {}
                                    Err(e) => eprintln!("  ! [stage2] {}: {e}", path.display()),
                                }
                            } else {
                                let _ = db.prune_missing();
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// `omapicd rules apply`: re-evaluate the tag rules for every indexed image.
/// Reads EXIF headers; decodes pixels only for images whose colorfulness was never measured.
pub fn apply_rules(db: &mut Db, rule_set: &RuleSet, jobs: usize) -> Result<(usize, usize, usize), String> {
    let images: Vec<_> = db.images_for_rules()?.into_iter().filter(|(_, p, _)| p.is_file()).collect();
    let need_pixels = rule_set.needs_colorfulness();
    let to_measure = if need_pixels { images.iter().filter(|(_, _, c)| c.is_none()).count() } else { 0 };
    println!(
        "Applying {} rule(s) from {} to {} images ({to_measure} need a one-time colour check)…",
        rule_set.len(),
        rule_set.source,
        images.len()
    );
    let t0 = Instant::now();
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, Option<f32>, Vec<String>)>();
    let (mut done, mut tagged, mut measured) = (0usize, 0usize, 0usize);
    let mut result = Ok(());
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1).min(images.len().max(1)) {
            let tx = tx.clone();
            let (next, images) = (&next, &images);
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, path, stored)) = images.get(i) else { break };
                    let fresh = match (need_pixels, stored) {
                        (true, None) => load_upright(path).ok().map(|img| rules::colorfulness(&img)),
                        _ => None,
                    };
                    let tags = rule_set.tags_for(&rules::facts_for(path, fresh.or(*stored)));
                    if tx.send((i, fresh, tags)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (i, fresh, tags) in rx {
            let id = images[i].0;
            done += 1;
            if let Some(c) = fresh {
                measured += 1;
                if let Err(e) = db.save_colorfulness(id, c) {
                    result = Err(e);
                }
            }
            if !tags.is_empty() {
                tagged += 1;
            }
            if let Err(e) = db.save_rule_tags(id, &tags) {
                result = Err(e);
            }
            if done % 200 == 0 || done == images.len() {
                let rate = done as f32 / t0.elapsed().as_secs_f32().max(0.01);
                eprint!("\r  [{done}/{}] {rate:.0} imgs/s   ", images.len());
            }
        }
    });
    eprintln!();
    result?;
    Ok((done, tagged, measured))
}

/// Fast EXIF-only pass to populate `lat`, `lon`, and reverse-geocoded `location`
/// for all indexed images that haven't been checked yet.
pub fn backfill_locations(db: &mut Db) -> Result<(usize, usize), String> {
    let pending = db.images_needing_location()?;
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let total = pending.len();
    let mut results = Vec::with_capacity(total);
    let mut found = 0usize;
    for (id, path) in pending {
        if let Some(g) = geo::extract_location(&path) {
            found += 1;
            results.push((id, Some(g.lat), Some(g.lon), g.location));
        } else {
            results.push((id, None, None, String::new()));
        }
    }
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    for (id, lat, lon, location) in results {
        tx.execute(
            "UPDATE images SET lat = ?1, lon = ?2, location = ?3 WHERE id = ?4",
            rusqlite::params![lat, lon, location, id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((total, found))
}

/// Fast pass to populate `taken_at` (EXIF DateTimeOriginal → filename date → folder/mtime)
/// for all indexed images that don't have it yet.
pub fn backfill_dates(db: &mut Db) -> Result<(usize, usize), String> {
    let pending = db.images_needing_taken_at()?;
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let total = pending.len();
    let mut results = Vec::with_capacity(total);
    let mut changed_from_mtime = 0usize;
    for (id, path, mtime) in pending {
        let taken = geo::resolve_taken_at(&path, mtime);
        if taken != mtime {
            changed_from_mtime += 1;
        }
        results.push((id, taken));
    }
    let tx = db.conn.transaction().map_err(|e| e.to_string())?;
    for (id, taken) in results {
        tx.execute("UPDATE images SET taken_at = ?1 WHERE id = ?2", rusqlite::params![taken, id])
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((total, changed_from_mtime))
}
