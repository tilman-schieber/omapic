//! Palette commands. Each is a linear conversation: ask, plan, confirm, run.
//! Filesystem work happens in `fsops`/`montage`, off the main thread.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::prelude::GtkWindowExt;

use super::palette::FilterSnapshot;
use super::App;
use crate::cli::file_name;
use crate::fsops::{self, Op};
use crate::montage::{self, ContactSheet};
use crate::query::Query;
use crate::theme::Theme;
use crate::{history, meta, shell};

#[derive(Clone, Copy)]
enum Command {
    Open,
    Add,
    SearchLibrary,
    Transfer(Op),
    Rename,
    ContactSheet,
    SaveRotations,
    Shell,
    Trash,
    OpenFolder,
    Unbin,
    Help,
}

const COMMANDS: &[(&str, Command)] = &[
    ("Open folder… (new session)", Command::Open),
    ("Add folder to what is shown…", Command::Add),
    ("Search indexed library… (new session)", Command::SearchLibrary),
    ("Move workspace to folder…", Command::Transfer(Op::Move)),
    ("Copy workspace to folder…", Command::Transfer(Op::Copy)),
    ("Symlink workspace into folder…", Command::Transfer(Op::Symlink)),
    ("Hard-link workspace into folder…", Command::Transfer(Op::Hardlink)),
    ("Rename files in workspace according to current order…", Command::Rename),
    ("Create contact sheet…", Command::ContactSheet),
    ("Save rotations to files…", Command::SaveRotations),
    ("Run shell command on workspace…", Command::Shell),
    ("Move workspace to trash…", Command::Trash),
    ("Open containing folder", Command::OpenFolder),
    ("Remove selected image from workspace", Command::Unbin),
    ("Keyboard shortcuts", Command::Help),
];

pub fn titles() -> Vec<&'static str> {
    COMMANDS.iter().map(|(title, _)| *title).collect()
}

pub async fn run(app: Rc<App>, index: usize) {
    if let Some(&(_, command)) = COMMANDS.get(index) {
        execute(app, command).await;
    }
}

/// `Ctrl+O`, and what an empty window starts with.
pub async fn run_open(app: Rc<App>) {
    execute(app, Command::Open).await;
}

/// `Ctrl+Shift+O`.
pub async fn run_add(app: Rc<App>) {
    execute(app, Command::Add).await;
}

/// `!` goes straight to the shell prompt.
pub async fn run_shell(app: Rc<App>) {
    execute(app, Command::Shell).await;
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
                session.set_filter(query.clone());
                session.facets_for(&query, seed_id)
            };
            app.sync();
            let prefix = if seed_from_selected { "Filter (selected photo's tags first)" } else { "Filter" };
            FilterSnapshot {
                title: format!("{prefix} {base_view} — {matched} / {base_count}"),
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
        Command::Open => open(&app).await,
        Command::Add => add(&app).await,
        Command::SearchLibrary => search_library(&app).await,
        Command::Shell => shell(&app).await,
        Command::Transfer(op) => transfer(&app, op).await,
        Command::Rename => rename(&app).await,
        Command::ContactSheet => contact_sheet(&app).await,
        Command::SaveRotations => save_rotations(&app).await,
        Command::Trash => trash(&app).await,
        Command::OpenFolder => open_folder(&app),
        Command::Unbin => {
            app.assign(None);
            Ok(None)
        }
        Command::Help => {
            app.palette.open_help();
            Ok(None)
        }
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
    let count = app.open(input);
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
    let count = app.open(crate::cli::Input { paths, select: None, dir: Some(dir.clone()) });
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
    let Some(text) = app
        .palette
        .ask_filter("", move |_| FilterSnapshot {
            title: format!("Search indexed library ({db_label})"),
            facets: facets.clone(),
        })
        .await
    else {
        return Ok(None);
    };
    let query = Query::parse(&text);
    if query.is_empty() {
        return Ok(None);
    }
    app.say("searching index…", false);
    let query_clone = query.clone();
    let paths = gio::spawn_blocking(move || meta::search_library(&db, &query_clone))
        .await
        .map_err(|_| "library search crashed".to_string())??;
    if paths.is_empty() {
        return Err(format!("no indexed images match '{}'", query.raw));
    }
    if let Some(lost) = app.session.borrow().work_summary() {
        let question = format!("Discard the current session ({lost})?");
        if app.palette.ask_yes_no(&question, false).await != Some(true) {
            return Ok(None);
        }
    }
    let dir = crate::cli::common_parent(&paths);
    let count = app.open(crate::cli::Input { paths, select: None, dir });
    Ok(Some(format!("{count} images matching '{}'", query.raw)))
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

async fn trash(app: &Rc<App>) -> Outcome {
    let files = app.visible_files();
    if files.is_empty() {
        return Err(format!("{} is empty", app.view_name()));
    }
    let question = format!("Move the {} files of {} to the trash?", files.len(), app.view_name());
    if app.palette.confirm(&question, &name_list(&files), false).await != Some(true) {
        return Ok(None);
    }
    let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
    let outcome = gio::spawn_blocking(move || fsops::trash(&paths)).await.map_err(|_| "trash crashed".to_string())?;
    let gone: Vec<usize> = outcome.done.iter().map(|&i| files[i].0).collect();
    app.session.borrow_mut().remove(&gone);
    app.sync();
    match outcome.error {
        Some(error) => Err(format!("trashed {} of {}: {error}", gone.len(), files.len())),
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
