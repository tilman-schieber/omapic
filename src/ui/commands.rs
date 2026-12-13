//! Palette commands. Each is a linear conversation: ask, plan, confirm, run.
//! Filesystem work happens in `fsops`/`montage`, off the main thread.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::prelude::GtkWindowExt;

use super::palette::FilterSnapshot;
use super::people::{ClusterAction, FaceAction};
use super::{App, Source};
use crate::cli::file_name;
use crate::fsops::{self, Op};
use crate::meta::{self, FaceBox};
use crate::montage::{self, ContactSheet};
use crate::query::Query;
use crate::theme::Theme;
use crate::{history, shell};

#[derive(Clone, Copy)]
enum Command {
    OpenLibrary,
    Open,
    Add,
    SearchLibrary,
    FilterFromPhoto,
    NamePeople,
    Transfer(Op),
    Rename,
    ExportJpeg,
    CopyImageSized,
    CopyAllPaths,
    ContactSheet,
    SaveRotations,
    Shell,
    TrashSelected,
    Trash,
    RejectPerson,
    ReassignPerson,
    RenamePerson,
    NotAFace,
    RejectTag,
    EditCaption,
    WorldMap,
    FixFaces,
    ToggleAdvance,
    ToggleNames,
    CycleSort,
    ReverseSort,
    ToggleManualSort,
    OpenFolder,
    Unbin,
    Help,
    Manual,
}

const COMMANDS: &[(&str, Command)] = &[
    ("Open entire indexed library (Ctrl+L)", Command::OpenLibrary),
    ("Open folder… (Ctrl+O)", Command::Open),
    ("Add folder to what is shown… (Ctrl+Shift+O)", Command::Add),
    ("Search indexed library… (new session)", Command::SearchLibrary),
    ("Filter from selected photo's tags", Command::FilterFromPhoto),
    ("Name people (face clusters)… (p)", Command::NamePeople),
    ("Export workspace as resized JPEGs… (Ctrl+E)", Command::ExportJpeg),
    ("Copy image to clipboard (choose size)…", Command::CopyImageSized),
    ("Copy all shown file paths to clipboard", Command::CopyAllPaths),
    ("Move workspace to folder…", Command::Transfer(Op::Move)),
    ("Copy workspace to folder…", Command::Transfer(Op::Copy)),
    ("Symlink workspace into folder…", Command::Transfer(Op::Symlink)),
    ("Hard-link workspace into folder…", Command::Transfer(Op::Hardlink)),
    ("Rename files in workspace according to current order…", Command::Rename),
    ("Create contact sheet…", Command::ContactSheet),
    ("Save rotations to files…", Command::SaveRotations),
    ("Run shell command on workspace…", Command::Shell),
    ("Move selected image(s) to trash… (Del)", Command::TrashSelected),
    ("Move workspace to trash…", Command::Trash),
    ("Reject person from workspace… (false positive)", Command::RejectPerson),
    ("Reassign person in workspace…", Command::ReassignPerson),
    ("Rename / merge person…", Command::RenamePerson),
    ("Mark faces in workspace as not a face…", Command::NotAFace),
    ("Reject AI tag from workspace…", Command::RejectTag),
    ("Edit caption of selected photo… (e)", Command::EditCaption),
    ("Fix faces in selected photo… (f)", Command::FixFaces),
    ("World map of shown photos (g)", Command::WorldMap),
    ("Toggle auto-advance on bin/mark", Command::ToggleAdvance),
    ("Toggle filenames under thumbnails", Command::ToggleNames),
    ("Cycle sort order (name / date / size…)", Command::CycleSort),
    ("Reverse sort order", Command::ReverseSort),
    ("Toggle manual order (Alt+←/→ or drag)", Command::ToggleManualSort),
    ("Open containing folder", Command::OpenFolder),
    ("Remove selected image from workspace", Command::Unbin),
    ("Keyboard shortcuts (F1 / ?)", Command::Help),
    ("Open full manual (browser)", Command::Manual),
];

pub fn titles() -> Vec<&'static str> {
    COMMANDS.iter().map(|(title, _)| *title).collect()
}

pub async fn run(app: Rc<App>, index: usize) {
    if let Some(&(_, command)) = COMMANDS.get(index) {
        execute(app, command).await;
    }
}

/// `Ctrl+L`: open the entire indexed library newest-first.
pub async fn run_open_library(app: Rc<App>) {
    execute(app, Command::OpenLibrary).await;
}

/// Startup auto-open of the entire indexed library (falls back to `Ctrl+O` if empty).
pub async fn run_open_library_initial(app: Rc<App>) {
    match open_library(&app, false).await {
        Ok(Some(msg)) => app.say(&msg, false),
        Ok(None) => {}
        Err(_) => {
            execute(app, Command::Open).await;
        }
    }
}

/// `Ctrl+O`, and what an empty window starts with when no index exists.
pub async fn run_open(app: Rc<App>) {
    execute(app, Command::Open).await;
}

/// `Ctrl+Shift+O`.
pub async fn run_add(app: Rc<App>) {
    execute(app, Command::Add).await;
}

/// `Ctrl+E`: export currently shown images as resized JPEGs.
pub async fn run_export_jpeg(app: Rc<App>) {
    execute(app, Command::ExportJpeg).await;
}

/// `Del`: move the selected image (or active range) to desktop trash after confirmation.
pub async fn run_trash_selected(app: Rc<App>) {
    execute(app, Command::TrashSelected).await;
}

/// `[` / `]`: jump to previous / next sibling directory containing images.
pub async fn step_sibling(app: Rc<App>, forward: bool) {
    let result = sibling(&app, forward).await;
    match result {
        Ok(Some(done)) => app.say(&done, false),
        Ok(None) => {}
        Err(problem) => app.say(&problem, true),
    }
}

/// `/` / `Ctrl+F` / `=`: live boolean filter over the active view with facet autocomplete.
pub async fn run_filter(app: Rc<App>, seed_from_selected: bool) {
    let previous = app.session.borrow().filter().clone();
    let seed_id = if seed_from_selected { app.session.borrow().selected() } else { None };
    let base_view = app.base_view_name();
    let source_label = app.source().short_label();
    let base_count = app.session.borrow().active_base_count();
    let weak = Rc::downgrade(&app);
    let chosen = app
        .palette
        .ask_filter(&previous.raw, move |text| {
            let query = Query::parse(text);
            let Some(app) = weak.upgrade() else {
                return FilterSnapshot { title: String::new(), facets: Vec::new() };
            };
            let (matched, facets) = {
                let mut session = app.session.borrow_mut();
                session.set_filter_and_facets(query, seed_id)
            };
            app.sync();
            let prefix = if seed_from_selected { "Filter (selected photo's tags first)" } else { "Filter" };
            let scope = if base_view == "all images" {
                source_label.clone()
            } else {
                format!("{source_label} › {base_view}")
            };
            FilterSnapshot {
                title: format!("{prefix} {scope} — {matched} / {base_count}"),
                facets,
            }
        })
        .await;
    match chosen {
        Some(text) => {
            let query = Query::parse(&text);
            app.session.borrow_mut().set_filter(query);
            app.sync();
        }
        None => {
            app.session.borrow_mut().set_filter(previous);
            app.sync();
        }
    }
}

/// `Ctrl+Shift+F`: search across the entire indexed SQLite library and open matches.
pub async fn run_library_search(app: Rc<App>) {
    execute(app, Command::SearchLibrary).await;
}

/// `p` / `P`: rapid face-crop people naming overlay (4 clear face crops per cluster).
pub async fn run_name_people(app: Rc<App>) {
    execute(app, Command::NamePeople).await;
}

/// `e`: edit the AI caption of the selected photo.
pub async fn run_edit_caption(app: Rc<App>) {
    execute(app, Command::EditCaption).await;
}

/// `f`: step through the selected photo's faces with the keyboard.
pub async fn run_fix_faces(app: Rc<App>) {
    execute(app, Command::FixFaces).await;
}

/// Clicking a face box in the preview when `b` is active: assign, reject, or mark not-a-face.
pub async fn run_edit_face(app: Rc<App>, path: PathBuf, face: FaceBox) {
    let named = load_named_people(&app).await;
    let note = caption_note(&caption_of(&app, &path), &face);
    let action = app.people.ask_single_face(path, &face, named, None, note).await;
    app.people.close();
    let Some(result) = apply_face_action(&app, &face, action).await else { return };
    match result {
        Ok(msg) => {
            app.load_metadata();
            app.say(&msg, false);
        }
        Err(err) => app.say(&err, true),
    }
}

/// Run the omapicd command for a single-face decision; `None` when nothing was changed.
async fn apply_face_action(app: &Rc<App>, face: &FaceBox, action: FaceAction) -> Option<Result<String, String>> {
    let args: Vec<String> = match action {
        FaceAction::Assign(to) if face.person.as_deref() == Some(to.as_str()) => return None,
        FaceAction::Assign(to) => vec!["people".into(), "assign-face".into(), face.id.to_string(), to],
        FaceAction::Reject => vec!["people".into(), "reject-face".into(), face.id.to_string()],
        FaceAction::NotAFace => vec!["people".into(), "not-a-face-id".into(), face.id.to_string()],
        FaceAction::Next | FaceAction::Prev | FaceAction::Close => return None,
    };
    Some(run_omapicd(app, args).await)
}

/// `jonas_bucher` → `Jonas Bucher`, the way omapicd writes names into captions.
fn display_person(slug: &str) -> String {
    slug.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn caption_of(app: &Rc<App>, path: &Path) -> String {
    let session = app.session.borrow();
    session
        .images()
        .iter()
        .find(|e| e.path == path)
        .and_then(|e| e.meta.as_ref())
        .map(|m| m.caption.clone())
        .unwrap_or_default()
}

/// Tell the user up front when changing this face will rewrite the caption.
fn caption_note(caption: &str, face: &FaceBox) -> Option<String> {
    let person = face.person.as_deref().filter(|p| !p.starts_with("person_"))?;
    let name = display_person(person);
    mentions_word(caption, &name).then(|| format!("the caption mentions {name}: reassigning updates it to the new name"))
}

/// Whole-word match (so "Jonas" doesn't match "Jonasson").
fn mentions_word(text: &str, word: &str) -> bool {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    text.match_indices(word)
        .any(|(i, _)| !is_word(text[..i].chars().last()) && !is_word(text[i + word.len()..].chars().next()))
}

/// Other photos on screen that still show `person` (for the "same mistake elsewhere?" hint).
fn others_with_person(app: &Rc<App>, path: &Path, person: &str) -> usize {
    let session = app.session.borrow();
    app.visible_files()
        .iter()
        .filter(|(_, p)| p != path)
        .filter(|(id, _)| session.image(*id).meta.as_ref().is_some_and(|m| m.people.iter().any(|x| x == person)))
        .count()
}

/// `f`: walk the selected photo's faces left to right; each decision is saved immediately.
async fn fix_faces(app: &Rc<App>) -> Outcome {
    let (id, path) = {
        let session = app.session.borrow();
        let Some(id) = session.selected() else { return Err("no photo selected".into()) };
        (id, session.image(id).path.clone())
    };
    if app.db_path().is_none() {
        return Err("no index database; faces come from omapicd".into());
    }
    let faces_of = |app: &Rc<App>| -> Vec<FaceBox> {
        let session = app.session.borrow();
        let mut faces = session.image(id).meta.as_ref().map(|m| m.faces.clone()).unwrap_or_default();
        faces.sort_by(|a, b| (a.x + a.w / 2.0).total_cmp(&(b.x + b.w / 2.0)));
        faces
    };
    if faces_of(app).is_empty() {
        return Err("no faces detected in this photo".into());
    }

    let boxes_were_on = app.preview.faces_shown();
    app.preview.set_show_faces(true);
    let named = load_named_people(app).await;
    let mut idx = 0usize;
    let mut changes = 0usize;
    let mut last_msg = None;
    loop {
        let faces = faces_of(app);
        if faces.is_empty() || idx >= faces.len() {
            break;
        }
        let face = faces[idx].clone();
        app.preview.set_focus_face(Some(face.id));
        let note = caption_note(&caption_of(app, &path), &face);
        let action = app.people.ask_single_face(path.clone(), &face, named.clone(), Some((idx, faces.len())), note).await;
        let advance = match &action {
            FaceAction::Close => break,
            FaceAction::Prev => {
                idx = idx.checked_sub(1).unwrap_or(faces.len() - 1);
                continue;
            }
            FaceAction::Next => true,
            FaceAction::NotAFace => false, // the box disappears, the next face slides into this slot
            FaceAction::Assign(_) | FaceAction::Reject => true,
        };
        let old_person = face.person.clone();
        let reassigned_from = match &action {
            FaceAction::Assign(to) => old_person.filter(|p| p != to && !p.starts_with("person_")),
            _ => None,
        };
        if let Some(result) = apply_face_action(app, &face, action).await {
            let mut msg = result?;
            changes += 1;
            app.reload_metadata().await;
            if let Some(old) = reassigned_from {
                let n = others_with_person(app, &path, &old);
                if n > 0 {
                    msg.push_str(&format!(
                        " · @{old} is in {n} other shown photo(s): Ctrl+K › Reassign person in workspace fixes a series"
                    ));
                }
            }
            app.say(&msg, false);
            last_msg = Some(msg);
        }
        if advance {
            idx += 1;
        }
    }
    app.people.close();
    app.preview.set_focus_face(None);
    app.preview.set_show_faces(boxes_were_on);
    Ok(match (changes, last_msg) {
        (0, _) => Some("faces unchanged".into()),
        (1, Some(msg)) => Some(msg),
        (n, _) => Some(format!("{n} face change(s) saved")),
    })
}

async fn load_named_people(app: &Rc<App>) -> Vec<String> {
    let Some(db) = app.db_path().cloned() else { return Vec::new() };
    gio::spawn_blocking(move || {
        meta::library_facets(&db)
            .into_iter()
            .filter(|f| f.sigil == '@' && !f.name.starts_with("person_"))
            .map(|f| f.name)
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// `q`: confirm before discarding organizing work (skipped in `--print` pipelines).
pub async fn confirm_quit(app: Rc<App>) {
    if let Some(lost) = app.session.borrow().work_summary() {
        let question = format!("Quit and discard the current session ({lost})?");
        if app.palette.ask_yes_no(&question, false).await != Some(true) {
            return;
        }
    }
    app.window.close();
}

async fn execute(app: Rc<App>, command: Command) {
    let result = match command {
        Command::OpenLibrary => open_library(&app, true).await,
        Command::Open => open(&app).await,
        Command::Add => add(&app).await,
        Command::SearchLibrary => search_library(&app).await,
        Command::FilterFromPhoto => {
            run_filter(app.clone(), true).await;
            Ok(None)
        }
        Command::NamePeople => name_people(&app).await,
        Command::EditCaption => edit_caption(&app).await,
        Command::FixFaces => fix_faces(&app).await,
        Command::WorldMap => {
            app.toggle_map();
            Ok(None)
        }
        Command::Shell => shell(&app).await,
        Command::Transfer(op) => transfer(&app, op).await,
        Command::Rename => rename(&app).await,
        Command::ContactSheet => contact_sheet(&app).await,
        Command::SaveRotations => save_rotations(&app).await,
        Command::TrashSelected => trash_selected(&app).await,
        Command::Trash => trash(&app).await,
        Command::RejectPerson => reject_person(&app).await,
        Command::ReassignPerson => reassign_person(&app).await,
        Command::RenamePerson => rename_person(&app).await,
        Command::NotAFace => not_a_face(&app).await,
        Command::RejectTag => reject_tag(&app).await,
        Command::CopyImageSized => copy_image_sized(&app).await,
        Command::CopyAllPaths => {
            app.yank(true);
            Ok(None)
        }
        Command::ExportJpeg => export_jpeg(&app).await,
        Command::ToggleAdvance => {
            app.toggle_advance();
            Ok(None)
        }
        Command::ToggleNames => {
            app.toggle_names();
            Ok(None)
        }
        Command::CycleSort => {
            app.cycle_sort_key();
            Ok(None)
        }
        Command::ReverseSort => {
            app.toggle_sort_reverse();
            Ok(None)
        }
        Command::ToggleManualSort => {
            app.toggle_sort();
            Ok(None)
        }
        Command::OpenFolder => open_folder(&app),
        Command::Unbin => {
            app.assign(None);
            Ok(None)
        }
        Command::Help => {
            app.palette.open_help();
            Ok(None)
        }
        Command::Manual => open_manual(&app),
    };
    match result {
        Ok(Some(done)) => app.say(&done, false),
        Ok(None) => {}
        Err(problem) => app.say(&problem, true),
    }
}

/// The first lines of a plan, for the confirmation prompt.
fn preview(plan: &fsops::Plan) -> String {
    const SHOWN: usize = 5;
    let mut lines: Vec<String> = plan
        .steps
        .iter()
        .take(SHOWN)
        .map(|step| format!("{}  →  {}", file_name(&step.src), file_name(&step.dst)))
        .collect();
    if plan.steps.len() > SHOWN {
        lines.push(format!("… and {} more", plan.steps.len() - SHOWN));
    }
    lines.join("\n")
}

/// `Ok(None)` = cancelled or nothing to report.
type Outcome = Result<Option<String>, String>;

fn default_dir(files: &[(usize, PathBuf)]) -> String {
    let dir = files.first().and_then(|(_, p)| p.parent()).unwrap_or(Path::new("/"));
    format!("{}/", dir.display().to_string().trim_end_matches('/'))
}

fn default_export_dir(app: &Rc<App>, files: &[(usize, PathBuf)]) -> String {
    if app.source().is_library_backed() {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let downloads = home.join("Downloads");
            if downloads.is_dir() {
                return format!("{}/", downloads.display().to_string().trim_end_matches('/'));
            }
        }
    }
    default_dir(files)
}

fn size_presets() -> Vec<(String, String)> {
    vec![
        ("1200".into(), "small · ~150 KB".into()),
        ("1600".into(), "web / chat · ~250 KB (default)".into()),
        ("2048".into(), "large · ~400 KB".into()),
        ("full".into(), "original resolution".into()),
    ]
}

fn parse_max_edge(raw: &str, default_px: i32) -> Result<i32, String> {
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return Ok(default_px);
    }
    if matches!(trimmed.as_str(), "full" | "orig" | "original" | "0") {
        return Ok(i32::MAX);
    }
    let digits = trimmed.trim_end_matches("px").trim();
    digits
        .parse::<i32>()
        .ok()
        .filter(|&n| (64..=16384).contains(&n))
        .ok_or_else(|| "max edge: 64–16384 px, or 'full'".into())
}

async fn copy_image_sized(app: &Rc<App>) -> Outcome {
    if app.session.borrow().selected().is_none() {
        return Err("no image selected".into());
    }
    let title = format!(
        "Copy {} to clipboard — max edge in px",
        app.selected_name().unwrap_or_else(|| "image".into())
    );
    let detail = "Ctrl+C copies at 1600px (~250 KB) · blank = 1600";
    let Some(answer) = app.palette.ask_choice(&title, detail, size_presets()).await else {
        return Ok(None);
    };
    let max_edge = parse_max_edge(&answer, super::CLIPBOARD_MAX_EDGE)?;
    app.copy_image_resized(max_edge);
    Ok(None)
}

async fn export_jpeg(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let title = format!("Export {} ({} images) as resized JPEGs — folder", app.view_name(), files.len());
    let initial = default_export_dir(app, &files);
    let Some(choice) = app.palette.ask_dir(&title, &initial, app.recent_dirs(), false).await else {
        return Ok(None);
    };
    let answer = choice.path;
    if answer.trim().is_empty() {
        return Ok(None);
    }
    let dest = fsops::expand(&answer);
    if dest.exists() && !dest.is_dir() {
        return Err(format!("not a folder: {}", dest.display()));
    }

    let size_title = format!("Export {} ({} images) — max edge in px", app.view_name(), files.len());
    let detail = "JPEG quality 88 · EXIF & pending rotations applied · blank = 1600";
    let Some(size_answer) = app.palette.ask_choice(&size_title, detail, size_presets()).await else {
        return Ok(None);
    };
    let max_edge = parse_max_edge(&size_answer, super::CLIPBOARD_MAX_EDGE)?;

    let mut prefix = false;
    if app.session.borrow().manual_sort() {
        let question = "Keep the manual order with numeric prefixes (001_name.jpg)?";
        let Some(answer) = app.palette.ask_yes_no(question, true).await else { return Ok(None) };
        prefix = answer;
    }

    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let plan = fsops::plan_export_jpeg(&paths, &dest, prefix)?;
    let size_label = if max_edge == i32::MAX {
        "full size".to_string()
    } else {
        format!("max {max_edge}px")
    };
    let created = if dest.is_dir() { "" } else { " (will be created)" };
    let question = format!(
        "Export {} JPEGs ({size_label}) to {}{created}?",
        paths.len(),
        dest.display()
    );
    if app.palette.confirm(&question, &preview(&plan), false).await != Some(true) {
        return Ok(None);
    }

    let jobs: Vec<(PathBuf, PathBuf, u8)> = {
        let session = app.session.borrow();
        plan.steps
            .into_iter()
            .zip(files.iter())
            .map(|(step, &(id, _))| (step.src, step.dst, session.image(id).rotation))
            .collect()
    };
    let total = jobs.len();
    let dest_clone = dest.clone();
    app.say(&format!("exporting {total} JPEGs…"), false);
    let (done, bytes, error) = gio::spawn_blocking(move || {
        if let Err(e) = std::fs::create_dir_all(&dest_clone) {
            return (0usize, 0u64, Some(format!("{}: {e}", dest_clone.display())));
        }
        let mut done = 0usize;
        let mut bytes = 0u64;
        for (src, dst, turns) in jobs {
            match crate::thumbs::export_jpeg(&src, &dst, max_edge, turns, super::EXPORT_JPEG_QUALITY) {
                Ok(n) => {
                    done += 1;
                    bytes += n;
                }
                Err(e) => return (done, bytes, Some(e)),
            }
        }
        (done, bytes, None)
    })
    .await
    .map_err(|_| "JPEG export crashed".to_string())?;

    let size_str = super::format_bytes(bytes);
    match error {
        Some(err) => Err(format!("exported {done} of {total} ({size_str}), then stopped: {err}")),
        None => Ok(Some(format!(
            "exported {done} JPEGs ({size_str}) → {}",
            crate::cli::short_path(&dest)
        ))),
    }
}

async fn transfer(app: &Rc<App>, op: Op) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let (verb, done) = match op {
        Op::Move => ("Move", "moved"),
        Op::Symlink => ("Symlink", "symlinked"),
        Op::Hardlink => ("Hard-link", "hard-linked"),
        _ => ("Copy", "copied"),
    };
    let title = format!("{verb} {} ({} files) to folder", app.view_name(), files.len());
    let Some(choice) = app.palette.ask_dir(&title, &default_dir(&files), app.recent_dirs(), false).await else {
        return Ok(None);
    };
    let answer = choice.path;
    if answer.trim().is_empty() {
        return Ok(None);
    }
    let dest = fsops::expand(&answer);
    if dest.exists() && !dest.is_dir() {
        return Err(format!("not a folder: {}", dest.display()));
    }

    let mut prefix = false;
    if app.session.borrow().manual_sort() {
        let question = "Keep the manual order with numeric prefixes (001_name.jpg)?";
        let Some(answer) = app.palette.ask_yes_no(question, true).await else { return Ok(None) };
        prefix = answer;
    }

    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let plan = fsops::plan(op, &paths, &dest, prefix)?;
    let created = if dest.is_dir() { "" } else { " (will be created)" };
    let question = format!("{verb} {} files to {}{created}?", paths.len(), dest.display());
    if app.palette.confirm(&question, &preview(&plan), false).await != Some(true) {
        return Ok(None);
    }
    finish(app, plan, &files, done).await
}

async fn rename(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let plan = fsops::plan(Op::Rename, &paths, Path::new(""), true)?;
    let example = plan.steps[0].dst.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let order = if app.session.borrow().manual_sort() { "manual" } else { "natural" };
    let question = format!(
        "Rename {} files of {} in place, in {order} order ({example}, …)?",
        paths.len(),
        app.view_name()
    );
    if app.palette.confirm(&question, &preview(&plan), false).await != Some(true) {
        return Ok(None);
    }
    finish(app, plan, &files, "renamed").await
}

/// Run a checked plan and teach the session where the files went.
async fn finish(app: &Rc<App>, plan: fsops::Plan, files: &[(usize, PathBuf)], done: &str) -> Outcome {
    app.say("working…", false);
    let (plan, outcome) = gio::spawn_blocking(move || {
        let outcome = fsops::execute(&plan);
        (plan, outcome)
    })
    .await
    .map_err(|_| "file operation crashed".to_string())?;

    if matches!(plan.op, Op::Move | Op::Rename) {
        let mut session = app.session.borrow_mut();
        for &i in &outcome.done {
            session.set_path(files[i].0, plan.steps[i].dst.clone());
        }
        drop(session);
        app.refresh_names();
    }
    app.sync();
    let count = outcome.done.len();
    match outcome.error {
        Some(error) => Err(format!("{done} {count} of {}, then stopped: {error}", files.len())),
        None => {
            let place = plan.steps[0].dst.parent().map(|p| p.display().to_string()).unwrap_or_default();
            Ok(Some(format!("{done} {count} files → {place}")))
        }
    }
}

/// Write the pending rotations of the shown images into their files.
async fn save_rotations(app: &Rc<App>) -> Outcome {
    let jobs: Vec<(usize, PathBuf, u8)> = {
        let session = app.session.borrow();
        let turned = |id: usize| Some(session.image(id).rotation).filter(|&r| r != 0);
        app.visible_files().into_iter().filter_map(|(id, path)| Some((id, path, turned(id)?))).collect()
    };
    if jobs.is_empty() {
        return Err(format!("no unsaved rotations in {} (r / R rotate)", app.view_name()));
    }
    let question = format!(
        "Write the rotation of {} JPEGs in {} to the files (EXIF orientation, lossless)?",
        jobs.len(),
        app.view_name()
    );
    if app.palette.ask_yes_no(&question, false).await != Some(true) {
        return Ok(None);
    }
    let results = gio::spawn_blocking(move || {
        jobs.into_iter().map(|(id, path, turns)| (id, fsops::save_rotation(&path, turns))).collect::<Vec<_>>()
    })
    .await
    .map_err(|_| "rotation crashed".to_string())?;

    let saved: Vec<usize> = results.iter().filter(|(_, r)| r.is_ok()).map(|(id, _)| *id).collect();
    app.rotations_saved(&saved);
    match results.into_iter().find_map(|(_, r)| r.err()) {
        Some(problem) => Err(format!("saved {}, but {problem}", saved.len())),
        None => Ok(Some(format!("rotation of {} files saved", saved.len()))),
    }
}

/// Load the entire indexed library (newest-first, single off-thread SQLite read).
async fn open_library(app: &Rc<App>, confirm_discard: bool) -> Outcome {
    let Some(db) = app.db_path().cloned() else {
        return Err("no AI index database configured".into());
    };
    if !db.is_file() {
        return Err(format!("no AI index database at {}", crate::cli::short_path(&db)));
    }
    if confirm_discard {
        if let Some(lost) = app.session.borrow().work_summary() {
            let question = format!("Discard the current session ({lost})?");
            if app.palette.ask_yes_no(&question, false).await != Some(true) {
                return Ok(None);
            }
        }
    }
    app.say("loading library…", false);
    let entries = gio::spawn_blocking(move || meta::load_library(&db))
        .await
        .map_err(|_| "library load crashed".to_string())??;
    if entries.is_empty() {
        return Err("indexed library is empty (run `omapicd scan`)".into());
    }
    let count = app.open_with_meta(entries, Source::Library);
    Ok(Some(format!("{count} images in library (newest first · / to filter)")))
}

/// A new session in the same window: a folder, or an image to open its folder at.
async fn open(app: &Rc<App>) -> Outcome {
    let title = "Open folder (or image) — starts a new session";
    let Some(choice) = app.palette.ask_dir(title, &app.current_folder(), app.recent_dirs(), true).await else {
        return Ok(None);
    };
    let (typed, suffix_recursive) = crate::cli::split_recursive(&choice.path);
    let mut recursive = choice.recursive || suffix_recursive;
    let path = fsops::expand(typed);
    if !path.exists() {
        return Err(format!("no such folder: {}", path.display()));
    }
    if recursive {
        app.say("looking through subfolders…", false);
    }
    let arg = path.display().to_string();
    let mut input = gio::spawn_blocking(move || crate::cli::resolve(&[arg], recursive))
        .await
        .map_err(|_| "folder scan crashed".to_string())?;
    if input.paths.is_empty() && !recursive && path.is_dir() {
        let check = path.clone();
        let has_nested = gio::spawn_blocking(move || crate::cli::has_images_recursive(&check))
            .await
            .unwrap_or(false);
        if has_nested {
            let question = format!("No images directly in {}. Include subfolders?", crate::cli::short_path(&path));
            if app.palette.ask_yes_no(&question, true).await == Some(true) {
                recursive = true;
                app.say("looking through subfolders…", false);
                let arg = path.display().to_string();
                input = gio::spawn_blocking(move || crate::cli::resolve(&[arg], true))
                    .await
                    .map_err(|_| "folder scan crashed".to_string())?;
            } else {
                return Ok(None);
            }
        }
    }
    if input.paths.is_empty() {
        return Err(format!("no images in {}", path.display())); // and the session stays
    }
    let lost = app.session.borrow().work_summary();
    if let Some(lost) = lost {
        let question = format!("Discard the current session ({lost})?");
        if app.palette.ask_yes_no(&question, false).await != Some(true) {
            return Ok(None);
        }
    }
    let source = match &input.dir {
        Some(dir) => Source::Folder { path: dir.clone(), recursive },
        None => Source::Files,
    };
    let count = app.open(input, source);
    let suffix = if recursive { " (with subfolders)" } else { "" };
    Ok(Some(format!("{count} images · {}{suffix}", crate::cli::short_path(&path))))
}

/// Step to the previous or next sibling directory that contains images.
async fn sibling(app: &Rc<App>, forward: bool) -> Outcome {
    let current = app.current_dir();
    let Some(parent) = current.parent().map(PathBuf::from) else {
        return Err("already at filesystem root".into());
    };
    let current_clone = current.clone();
    let target = gio::spawn_blocking(move || {
        let siblings = crate::cli::list_subdirs(&parent, false);
        let len = siblings.len();
        if len <= 1 {
            return None;
        }
        let pos = siblings.iter().position(|d| d == &current_clone).unwrap_or(0);
        for step in 1..len {
            let idx = if forward { (pos + step) % len } else { (pos + len - step) % len };
            let candidate = &siblings[idx];
            let paths = crate::cli::scan_dir(candidate);
            if !paths.is_empty() {
                return Some((candidate.clone(), paths, idx + 1, len));
            }
        }
        None
    })
    .await
    .map_err(|_| "folder scan crashed".to_string())?;

    let Some((dir, paths, index, total)) = target else {
        return Err("no other sibling folders with images".into());
    };
    if let Some(lost) = app.session.borrow().work_summary() {
        let question = format!("Discard the current session ({lost})?");
        if app.palette.ask_yes_no(&question, false).await != Some(true) {
            return Ok(None);
        }
    }
    let count = app.open(
        crate::cli::Input { paths, select: None, dir: Some(dir.clone()) },
        Source::Folder { path: dir.clone(), recursive: false },
    );
    Ok(Some(format!("{count} images · {} ({index}/{total})", crate::cli::file_name(&dir))))
}

/// Search across the entire SQLite AI index and open matches as a new session.
async fn search_library(app: &Rc<App>) -> Outcome {
    let Some(db) = app.db_path().cloned() else {
        return Err("no AI index database configured".into());
    };
    if !db.is_file() {
        return Err(format!("no AI index database at {}", crate::cli::short_path(&db)));
    }
    let db_for_facets = db.clone();
    let facets = gio::spawn_blocking(move || meta::library_facets(&db_for_facets))
        .await
        .unwrap_or_default();
    let db_label = crate::cli::short_path(&db);
    let initial = match app.source() {
        Source::LibraryQuery(q) => q,
        _ => String::new(),
    };
    let Some(text) = app
        .palette
        .ask_filter(&initial, move |_| FilterSnapshot {
            title: format!("Search indexed library ({db_label})"),
            facets: facets.clone(),
        })
        .await
    else {
        return Ok(None);
    };
    let query = Query::parse(&text);
    if query.is_empty() {
        return open_library(app, true).await;
    }
    app.say("searching index…", false);
    let query_clone = query.clone();
    let entries = gio::spawn_blocking(move || meta::search_library_with_meta(&db, &query_clone))
        .await
        .map_err(|_| "library search crashed".to_string())??;
    if entries.is_empty() {
        return Err(format!("no indexed images match '{}'", query.raw));
    }
    if let Some(lost) = app.session.borrow().work_summary() {
        let question = format!("Discard the current session ({lost})?");
        if app.palette.ask_yes_no(&question, false).await != Some(true) {
            return Ok(None);
        }
    }
    let count = app.open_with_meta(entries, Source::LibraryQuery(query.raw.clone()));
    Ok(Some(format!("{count} images matching '{}'", query.raw)))
}

async fn name_people(app: &Rc<App>) -> Outcome {
    let Some(db) = app.db_path().cloned() else {
        return Err("no AI index database configured".into());
    };
    if !db.is_file() {
        return Err(format!("no AI index database at {}", crate::cli::short_path(&db)));
    }
    let db_load = db.clone();
    let mut clusters = gio::spawn_blocking(move || meta::load_clusters(&db_load))
        .await
        .map_err(|_| "cluster load crashed".to_string())??;
    if clusters.is_empty() {
        return Err("no face clusters yet (run `omapicd scan` or `omapicd people recluster`)".into());
    }

    let mut named: Vec<String> = clusters
        .iter()
        .filter(|c| !c.unnamed)
        .map(|c| c.name.clone())
        .collect();
    let mut idx = 0usize;
    let mut changed = 0usize;

    loop {
        if clusters.is_empty() {
            app.people.close();
            break;
        }
        idx %= clusters.len();
        let unnamed_left = clusters.iter().filter(|c| c.unnamed).count();
        let current = clusters[idx].clone();
        let action = app
            .people
            .ask_cluster(&current, idx, clusters.len(), unnamed_left, named.clone())
            .await;

        match action {
            ClusterAction::Rename(new_name) => {
                if new_name == current.name {
                    idx = (idx + 1) % clusters.len();
                    continue;
                }
                match run_omapicd(app, vec!["people".into(), "rename".into(), current.name.clone(), new_name.clone()]).await {
                    Ok(msg) => {
                        changed += 1;
                        app.say(&msg, false);
                        if !new_name.starts_with("person_") && !named.contains(&new_name) {
                            named.push(new_name.clone());
                            named.sort();
                        }
                        clusters.remove(idx);
                        app.load_metadata();
                    }
                    Err(e) => app.say(&e, true),
                }
            }
            ClusterAction::Ignore => {
                match run_omapicd(app, vec!["people".into(), "ignore".into(), current.name.clone()]).await {
                    Ok(msg) => {
                        changed += 1;
                        app.say(&msg, false);
                        clusters.remove(idx);
                        app.load_metadata();
                    }
                    Err(e) => app.say(&e, true),
                }
            }
            ClusterAction::OpenPhotos => {
                app.people.close();
                let query = Query::parse(&format!("@{}", current.name));
                let db_q = db.clone();
                let q_clone = query.clone();
                let entries = gio::spawn_blocking(move || meta::search_library_with_meta(&db_q, &q_clone))
                    .await
                    .map_err(|_| "library search crashed".to_string())??;
                if entries.is_empty() {
                    return Err(format!("no photos found for @{}", current.name));
                }
                if let Some(lost) = app.session.borrow().work_summary() {
                    let question = format!("Discard the current session ({lost})?");
                    if app.palette.ask_yes_no(&question, false).await != Some(true) {
                        return Ok(None);
                    }
                }
                let count = app.open_with_meta(entries, Source::Cluster(current.name.clone()));
                app.preview.set_show_faces(true);
                app.set_pinned_highlight(Some(current.name.clone()));
                return Ok(Some(format!("{count} photos of @{} (click any face box to edit)", current.name)));
            }
            ClusterAction::Next => {
                idx = (idx + 1) % clusters.len();
            }
            ClusterAction::Prev => {
                idx = (idx + clusters.len() - 1) % clusters.len();
            }
            ClusterAction::Close => {
                app.people.close();
                break;
            }
        }
    }

    if changed > 0 {
        Ok(Some(format!("updated {changed} person cluster(s)")))
    } else {
        Ok(None)
    }
}

/// More images for the session at hand; nothing is lost, so no questions.
async fn add(app: &Rc<App>) -> Outcome {
    let title = format!("Add folder (or image) to {}", app.view_name());
    let Some(choice) = app.palette.ask_dir(&title, &app.current_folder(), app.recent_dirs(), true).await else {
        return Ok(None);
    };
    let (typed, suffix_recursive) = crate::cli::split_recursive(&choice.path);
    let recursive = choice.recursive || suffix_recursive;
    let path = fsops::expand(typed);
    if !path.exists() {
        return Err(format!("no such folder: {}", path.display()));
    }
    if recursive {
        app.say("looking through subfolders…", false);
    }
    let dir = path.clone();
    let found = gio::spawn_blocking(move || crate::cli::expand(&[dir], recursive))
        .await
        .map_err(|_| "folder scan crashed".to_string())?;
    let capped = found.len() >= crate::cli::TREE_LIMIT;
    let place = app.view_name();
    match app.add_and_show(found) {
        0 => Err(format!("nothing new in {}", path.display())),
        n if capped => Ok(Some(format!("{n} images added to {place} (stopped at {})", crate::cli::TREE_LIMIT))),
        n => Ok(Some(format!("{n} images added to {place} from {}", crate::cli::short_path(&path)))),
    }
}

/// Run a shell command over the shown images, per file or all at once.
async fn shell(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let history_file = history::default_path();
    let mut offers: Vec<(String, String)> = history_file
        .as_deref()
        .map(history::load)
        .unwrap_or_default()
        .into_iter()
        .map(|line| (line, "history".to_string()))
        .collect();
    let suggestions = shell::SUGGESTIONS.iter().filter(|(line, _)| offers.iter().all(|(h, _)| h != line));
    let suggestions: Vec<_> = suggestions.map(|(line, note)| (line.to_string(), note.to_string())).collect();
    offers.extend(suggestions);

    let title = format!("Shell command on {} ({} files, in display order)", app.view_name(), files.len());
    let Some(template) = app.palette.ask_with_offers(&title, shell::PLACEHOLDERS, offers).await else {
        return Ok(None);
    };
    if template.trim().is_empty() {
        return Ok(None);
    }
    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let jobs = shell::expand(&template, &paths)?;

    const SHOWN: usize = 3;
    let mut lines: Vec<String> = jobs.iter().take(SHOWN).map(|job| job.line.clone()).collect();
    if jobs.len() > SHOWN {
        lines.push(format!("… and {} more", jobs.len() - SHOWN));
    }
    lines.push(format!("in {}", jobs[0].cwd.display()));
    let runs = if jobs.len() == 1 { "Run this command?".to_string() } else { format!("Run these {} commands?", jobs.len()) };
    if app.palette.confirm(&runs, &lines.join("\n"), false).await != Some(true) {
        return Ok(None);
    }
    if let Some(file) = &history_file {
        let _ = history::remember(file, &template); // convenience only
    }

    app.say("running…", false);
    let total = jobs.len();
    // Images the command creates (`{.}_web.jpg`, `strip.jpg`…) should show up:
    // compare the folders involved before and after.
    let mut folders: Vec<PathBuf> = jobs.iter().map(|job| job.cwd.clone()).collect();
    folders.extend(paths.iter().filter_map(|p| p.parent().map(PathBuf::from)));
    folders.sort();
    folders.dedup();
    let (failures, created) = gio::spawn_blocking(move || {
        let listing = || folders.iter().flat_map(|dir| crate::cli::scan_dir(dir)).collect::<Vec<PathBuf>>();
        let before: std::collections::HashSet<PathBuf> = listing().into_iter().collect();
        let failures = jobs.iter().filter_map(|job| shell::run(job).err()).collect::<Vec<String>>();
        let created: Vec<PathBuf> = listing().into_iter().filter(|p| !before.contains(p)).collect();
        (failures, created)
    })
    .await
    .map_err(|_| "shell command crashed".to_string())?;

    let added = app.add_images(created).len();
    let ids: Vec<usize> = files.iter().map(|(id, _)| *id).collect();
    app.files_changed(&ids);
    let new = match added {
        0 => String::new(),
        1 => " · 1 new image joined".into(),
        n => format!(" · {n} new images joined"),
    };
    match failures.first() {
        Some(first) => Err(format!("{} of {total} failed: {first}{new}", failures.len())),
        None if total == 1 => Ok(Some(format!("command finished{new}"))),
        None => Ok(Some(format!("{total} commands finished{new}"))),
    }
}

/// Names only, for confirmations that have no target side.
fn name_list(files: &[(usize, PathBuf)]) -> String {
    const SHOWN: usize = 5;
    let mut lines: Vec<String> = files.iter().take(SHOWN).map(|(_, p)| file_name(p)).collect();
    if files.len() > SHOWN {
        lines.push(format!("… and {} more", files.len() - SHOWN));
    }
    lines.join("\n")
}

async fn trash_selected(app: &Rc<App>) -> Outcome {
    let files = app.selected_files();
    if files.is_empty() {
        return Err("no image selected".into());
    }
    let (question, detail) = if files.len() == 1 {
        let path = &files[0].1;
        (format!("Move {} to the trash?", file_name(path)), crate::cli::short_path(path))
    } else {
        (format!("Move {} selected images to the trash?", files.len()), name_list(&files))
    };
    trash_files(app, files, &question, &detail).await
}

async fn trash(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let question = format!("Move the {} files of {} to the trash?", files.len(), app.view_name());
    let detail = name_list(&files);
    trash_files(app, files, &question, &detail).await
}

async fn trash_files(app: &Rc<App>, files: Vec<(usize, PathBuf)>, question: &str, detail: &str) -> Outcome {
    if app.palette.confirm(question, detail, false).await != Some(true) {
        return Ok(None);
    }
    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let outcome = gio::spawn_blocking(move || fsops::trash(&paths)).await.map_err(|_| "trash crashed".to_string())?;
    let gone: Vec<usize> = outcome.done.iter().map(|&i| files[i].0).collect();
    let trashed_paths: Vec<String> = outcome.done.iter().map(|&i| files[i].1.display().to_string()).collect();
    app.session.borrow_mut().remove(&gone);
    app.sync();
    // Keep SQLite index in sync via `omapicd prune` (omapic itself stays strictly read-only).
    if !trashed_paths.is_empty() && app.db_path().is_some_and(|p| p.is_file()) {
        for chunk in trashed_paths.chunks(500) {
            let mut args = Vec::with_capacity(chunk.len() + 1);
            args.push("prune".into());
            args.extend(chunk.iter().cloned());
            let _ = run_omapicd(app, args).await;
        }
    }
    match outcome.error {
        Some(error) => Err(format!("trashed {} of {}: {error}", gone.len(), files.len())),
        None if gone.len() == 1 => Ok(Some(format!("moved {} to the trash", file_name(&files[0].1)))),
        None => Ok(Some(format!("{} files moved to the trash", gone.len()))),
    }
}

fn free_name(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    (1..)
        .map(|n| match n {
            1 => dir.join(format!("{stem}.{extension}")),
            n => dir.join(format!("{stem}-{n}.{extension}")),
        })
        .find(|p| p.symlink_metadata().is_err())
        .unwrap()
}

async fn contact_sheet(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let palette = &app.palette;
    let suggestion = free_name(Path::new(&default_dir(&files)), "contact-sheet", "jpg");
    let title = format!("Contact sheet of {} ({} images) — output file", app.view_name(), files.len());
    let Some(output) = palette.ask(&title, &suggestion.display().to_string(), true).await else {
        return Ok(None);
    };
    let output = fsops::expand(&output);
    if output.symlink_metadata().is_ok() {
        return Err(format!("exists: {}", output.display()));
    }
    let Some(columns) = palette.ask("Columns", "6", false).await else { return Ok(None) };
    let columns: u32 = columns.trim().parse().ok().filter(|c| (1..=100).contains(c)).ok_or("columns: 1–100")?;
    let Some(size) = palette.ask("Thumbnail size (px)", "256", false).await else { return Ok(None) };
    let size: u32 = size.trim().parse().ok().filter(|s| (16..=4096).contains(s)).ok_or("size: 16–4096 px")?;
    let Some(labels) = palette.ask_yes_no("Label thumbnails with file names?", true).await else {
        return Ok(None);
    };

    let theme = Theme::load();
    let sheet = ContactSheet {
        output: output.clone(),
        columns,
        thumb_size: size,
        labels,
        background: theme.color("background").to_string(),
        foreground: theme.color("foreground").to_string(),
        font: montage::label_font(),
    };
    let paths: Vec<(PathBuf, u8)> = {
        let session = app.session.borrow();
        files.into_iter().map(|(id, p)| (p, session.image(id).rotation)).collect()
    };
    app.say("magick montage…", false);
    gio::spawn_blocking(move || sheet.run(&paths))
        .await
        .map_err(|_| "montage crashed".to_string())??;
    Ok(Some(format!("contact sheet → {}", output.display())))
}

fn open_folder(app: &Rc<App>) -> Outcome {
    let session = app.session.borrow();
    let Some(id) = session.selected() else { return Err("no image selected".into()) };
    let file = gio::File::for_path(&session.image(id).path);
    gtk::FileLauncher::new(Some(&file)).open_containing_folder(
        Some(&app.window),
        gio::Cancellable::NONE,
        |_| {},
    );
    Ok(Some(format!("opened folder of {}", app.selected_name().unwrap_or_default())))
}

fn find_manual() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(xdg).join("omapic/docs/index.html"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(home).join(".local/share/omapic/docs/index.html"));
    }
    candidates.push(PathBuf::from("/usr/share/doc/omapic/index.html"));
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/index.html"));
    candidates.into_iter().find(|p| p.is_file())
}

fn open_manual(app: &Rc<App>) -> Outcome {
    if let Some(path) = find_manual() {
        let file = gio::File::for_path(&path);
        gtk::FileLauncher::new(Some(&file)).launch(
            Some(&app.window),
            gio::Cancellable::NONE,
            |_| {},
        );
        Ok(Some(format!("opened manual ({})", crate::cli::short_path(&path))))
    } else {
        gtk::UriLauncher::new("https://github.com/tilman-schieber/omapic/blob/main/docs/index.html")
            .launch(Some(&app.window), gio::Cancellable::NONE, |_| {});
        Ok(Some("opened online manual".into()))
    }
}

// ── AI index feedback commands (delegated to `omapicd`) ──────────────────

/// Infer a person name from a cluster source, active `@person` filter, or selected photo.
fn suggested_person(app: &Rc<App>) -> String {
    if let Source::Cluster(name) = app.source() {
        return name;
    }
    let session = app.session.borrow();
    if let Some(tok) = session
        .filter()
        .raw
        .split_whitespace()
        .find_map(|w| w.strip_prefix('@'))
        .map(|s| s.trim_matches(|c: char| matches!(c, '"' | ',' | ')' | '(')).to_string())
        .filter(|s| !s.is_empty())
    {
        return tok;
    }
    session
        .selected()
        .and_then(|id| session.image(id).meta.as_ref())
        .and_then(|m| m.people.first().cloned())
        .unwrap_or_default()
}

fn suggested_tag(app: &Rc<App>) -> String {
    let session = app.session.borrow();
    if let Some(tok) = session
        .filter()
        .raw
        .split_whitespace()
        .find_map(|w| w.strip_prefix('#'))
        .map(|s| s.trim_matches(|c: char| matches!(c, '"' | ',' | ')' | '(')).to_string())
        .filter(|s| !s.is_empty())
    {
        return tok;
    }
    session
        .selected()
        .and_then(|id| session.image(id).meta.as_ref())
        .and_then(|m| m.tags.first().cloned())
        .unwrap_or_default()
}

async fn run_omapicd(app: &Rc<App>, args: Vec<String>) -> Result<String, String> {
    let db = app.db_path().cloned();
    gio::spawn_blocking(move || {
        let bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("omapicd")))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("omapicd"));
        let mut cmd = std::process::Command::new(&bin);
        if let Some(db) = db {
            cmd.arg("--db").arg(db);
        }
        cmd.args(&args);
        let out = cmd
            .output()
            .map_err(|e| format!("cannot run omapicd ({e}); install with `cargo install --path omapicd`"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() { format!("omapicd exited with {}", out.status) } else { err })
        }
    })
    .await
    .map_err(|_| "omapicd task crashed".to_string())?
}

/// Replace the selected photo's caption via `omapicd caption set`; edited captions survive re-tagging.
async fn edit_caption(app: &Rc<App>) -> Outcome {
    let (path, current) = {
        let session = app.session.borrow();
        let Some(id) = session.selected() else { return Err("no photo selected".into()) };
        let image = session.image(id);
        let caption = image.meta.as_ref().map(|m| m.caption.clone()).unwrap_or_default();
        (image.path.clone(), caption)
    };
    if app.db_path().is_none() {
        return Err("no index database; captions come from omapicd".into());
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let title = format!("Edit caption of {name} (Enter saves, Esc cancels)");
    let Some(text) = app.palette.ask(&title, &current, false).await else { return Ok(None) };
    let text = text.trim().to_string();
    if text == current.trim() {
        return Ok(None);
    }
    run_omapicd(app, vec!["caption".into(), "set".into(), path.display().to_string(), text]).await?;
    app.load_metadata();
    Ok(Some(format!("caption saved for {name}")))
}

async fn reject_person(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let default = suggested_person(app);
    let title = format!("Reject person from {} ({} files) — permanently flags false positives", app.view_name(), files.len());
    let Some(person) = app.palette.ask(&title, &default, false).await else { return Ok(None) };
    let person = person.trim().trim_start_matches('@').to_lowercase();
    if person.is_empty() {
        return Ok(None);
    }
    let question = format!("Permanently flag @{} as false positive on {} file(s)?", person, files.len());
    if app.palette.confirm(&question, &name_list(&files), false).await != Some(true) {
        return Ok(None);
    }
    let mut args = vec!["people".into(), "reject".into(), person];
    args.extend(files.iter().map(|(_, p)| p.display().to_string()));
    let msg = run_omapicd(app, args).await?;
    app.load_metadata();
    Ok(Some(msg))
}

async fn reassign_person(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let default_from = suggested_person(app);
    let from_title = "Reassign FROM which person? (leave blank for single-face photos)";
    let Some(from) = app.palette.ask(from_title, &default_from, false).await else { return Ok(None) };
    let from = from.trim().trim_start_matches('@').to_lowercase();
    let to_title = format!("Reassign faces in {} ({} files) TO person", app.view_name(), files.len());
    let Some(to) = app.palette.ask(&to_title, "", false).await else { return Ok(None) };
    let to = to.trim().trim_start_matches('@').to_lowercase();
    if to.is_empty() {
        return Ok(None);
    }
    let question = if from.is_empty() {
        format!("Assign single-face photos in {} ({} files) to @{to}?", app.view_name(), files.len())
    } else {
        format!("Reassign @{from} → @{to} on {} file(s) (and reject @{from})?", files.len())
    };
    if app.palette.confirm(&question, &name_list(&files), false).await != Some(true) {
        return Ok(None);
    }
    let mut args = vec!["people".into(), "reassign".into()];
    if !from.is_empty() {
        args.push("--from".into());
        args.push(from);
    }
    args.push(to);
    args.extend(files.iter().map(|(_, p)| p.display().to_string()));
    let msg = run_omapicd(app, args).await?;
    app.load_metadata();
    Ok(Some(msg))
}

async fn rename_person(app: &Rc<App>) -> Outcome {
    let default_old = suggested_person(app);
    let Some(old) = app.palette.ask("Rename / merge person — current name", &default_old, false).await else {
        return Ok(None);
    };
    let old = old.trim().trim_start_matches('@').to_lowercase();
    if old.is_empty() {
        return Ok(None);
    }
    let Some(new) = app.palette.ask(&format!("New name for @{old} (existing name merges)"), "", false).await else {
        return Ok(None);
    };
    let new = new.trim().trim_start_matches('@').to_lowercase();
    if new.is_empty() {
        return Ok(None);
    }
    let question = format!("Rename / merge @{old} → @{new} across the entire index?");
    if app.palette.ask_yes_no(&question, false).await != Some(true) {
        return Ok(None);
    }
    let msg = run_omapicd(app, vec!["people".into(), "rename".into(), old.clone(), new.clone()]).await?;
    if let Source::Cluster(cur) = app.source() {
        if cur == old {
            app.set_source(Source::Cluster(new.clone()));
            app.set_pinned_highlight(Some(new.clone()));
        }
    }
    // If the active filter mentions `@old`, update it to `@new` so the view stays populated.
    let updated_filter = {
        let session = app.session.borrow();
        let raw = &session.filter().raw;
        if raw.contains(&format!("@{old}")) {
            Some(raw.replace(&format!("@{old}"), &format!("@{new}")))
        } else {
            None
        }
    };
    if let Some(raw) = updated_filter {
        app.session.borrow_mut().set_filter(Query::parse(&raw));
    }
    app.load_metadata();
    Ok(Some(msg))
}

async fn not_a_face(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let default_person = suggested_person(app);
    let person_title = "Only mark detections assigned to this person? (leave blank for ALL detections in shown files)";
    let Some(person) = app.palette.ask(person_title, &default_person, false).await else { return Ok(None) };
    let person = person.trim().trim_start_matches('@').to_lowercase();
    let scope = if person.is_empty() { "all faces".into() } else { format!("@{person} detections") };
    let question = format!("Permanently mark {scope} in {} ({} files) as not-a-face?", app.view_name(), files.len());
    if app.palette.confirm(&question, &name_list(&files), false).await != Some(true) {
        return Ok(None);
    }
    let mut args = vec!["people".into(), "not-a-face".into()];
    if !person.is_empty() {
        args.push("--person".into());
        args.push(person);
    }
    args.extend(files.iter().map(|(_, p)| p.display().to_string()));
    let msg = run_omapicd(app, args).await?;
    app.load_metadata();
    Ok(Some(msg))
}

async fn reject_tag(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let default = suggested_tag(app);
    let title = format!("Reject AI tag from {} ({} files) — permanently hides it", app.view_name(), files.len());
    let Some(tag) = app.palette.ask(&title, &default, false).await else { return Ok(None) };
    let tag = tag.trim().trim_start_matches('#').to_lowercase();
    if tag.is_empty() {
        return Ok(None);
    }
    let question = format!("Permanently reject #{tag} on {} file(s)?", files.len());
    if app.palette.confirm(&question, &name_list(&files), false).await != Some(true) {
        return Ok(None);
    }
    let mut args = vec!["tags".into(), "reject".into(), tag];
    args.extend(files.iter().map(|(_, p)| p.display().to_string()));
    let msg = run_omapicd(app, args).await?;
    app.load_metadata();
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(person: Option<&str>) -> FaceBox {
        FaceBox { id: 1, x: 0.1, y: 0.1, w: 0.2, h: 0.2, person: person.map(str::to_string) }
    }

    #[test]
    fn caption_note_only_for_named_people_in_caption() {
        assert!(caption_note("Jonas laughing", &face(Some("jonas"))).is_some());
        assert!(caption_note("Jonas Bucher at the door", &face(Some("jonas_bucher"))).is_some());
        assert!(caption_note("Jonasson laughing", &face(Some("jonas"))).is_none());
        assert!(caption_note("Kids on a bridge", &face(Some("jonas"))).is_none());
        assert!(caption_note("Person laughing", &face(Some("person_03"))).is_none());
        assert!(caption_note("Jonas laughing", &face(None)).is_none());
    }
}
