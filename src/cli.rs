//! Turn command-line arguments into the list of images to open.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const CORE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "tif", "tiff"];
/// Additional image extensions enabled automatically when gdk-pixbuf has a loader for them.
const EXTRA_EXTENSIONS: &[&str] = &[
    "avif", "heic", "heif", "jxl", "bmp", "svg", "ico", "qoi", "ppm", "pgm", "pbm", "pnm", "tga",
];

fn supported_extensions() -> &'static [String] {
    static EXTS: OnceLock<Vec<String>> = OnceLock::new();
    EXTS.get_or_init(|| {
        let mut exts: Vec<String> = CORE_EXTENSIONS.iter().map(|s| (*s).to_string()).collect();
        for format in gtk::gdk_pixbuf::Pixbuf::formats() {
            for ext in format.extensions() {
                let lower = ext.to_ascii_lowercase();
                if EXTRA_EXTENSIONS.contains(&lower.as_str()) && !exts.contains(&lower) {
                    exts.push(lower);
                }
            }
        }
        exts
    })
}

pub struct Input {
    pub paths: Vec<PathBuf>,
    /// Index into `paths` to select initially.
    pub select: Option<usize>,
    /// Folder this session belongs to, if opened from one.
    pub dir: Option<PathBuf>,
}

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| supported_extensions().iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// What the unsorted ("natural") order goes by.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    /// As given on the command line / found in the directory.
    Input,
    Taken,
    Modified,
    Size,
    Name,
}

impl SortKey {
    pub fn next(self) -> Self {
        match self {
            SortKey::Input => SortKey::Taken,
            SortKey::Taken => SortKey::Modified,
            SortKey::Modified => SortKey::Size,
            SortKey::Size => SortKey::Name,
            SortKey::Name => SortKey::Input,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Input => "natural",
            SortKey::Taken => "by date taken",
            SortKey::Modified => "by date modified",
            SortKey::Size => "by size",
            SortKey::Name => "by name",
        }
    }
}

/// Indices of `paths` in `key` order. Reads file metadata (and EXIF for
/// `Taken`), so call it off the main thread. Ties keep their input order.
pub fn order(paths: &[PathBuf], key: SortKey) -> Vec<usize> {
    use std::io::Read;
    let modified = |p: &Path| {
        let time = p.metadata().and_then(|m| m.modified()).ok()?;
        Some(time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
    };
    // EXIF dates are local time without zone: "2024:05:01 12:30:00".
    let local = |secs: u64| {
        let time = gtk::glib::DateTime::from_unix_local(secs as i64).ok()?;
        Some(time.format("%Y:%m:%d %H:%M:%S").ok()?.to_string())
    };
    let taken = |p: &Path| {
        let mut head = Vec::new();
        if is_jpeg(p) {
            let _ = std::fs::File::open(p).map(|f| f.take(128 * 1024).read_to_end(&mut head));
        }
        let exif = crate::exif::Exif::find(&head).and_then(|e| e.text(crate::exif::DATE_TAKEN));
        exif.or_else(|| local(modified(p)?)).unwrap_or_default()
    };
    let mut indices: Vec<usize> = (0..paths.len()).collect();
    match key {
        SortKey::Input => {}
        SortKey::Name => indices.sort_by(|&a, &b| natural_cmp(&file_name(&paths[a]), &file_name(&paths[b]))),
        SortKey::Taken => indices.sort_by_cached_key(|&i| taken(&paths[i])),
        SortKey::Modified => indices.sort_by_cached_key(|&i| modified(&paths[i])),
        SortKey::Size => indices.sort_by_cached_key(|&i| paths[i].metadata().map_or(0, |m| m.len())),
    }
    indices
}

pub fn is_jpeg(path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg")
}

/// Most images a subfolder scan collects; beyond that it stops.
pub const TREE_LIMIT: usize = 20_000;

/// Images in `dir` and all its subfolders, in natural order of their paths.
/// Hidden folders and symlinked folders are skipped; stops at `TREE_LIMIT`.
/// Returns whether the limit cut the scan short. Blocking.
pub fn scan_tree(dir: &Path) -> (Vec<PathBuf>, bool) {
    let mut images = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        let mut subfolders = Vec::new();
        let mut here = Vec::new();
        for entry in read.flatten() {
            let (path, kind) = (entry.path(), entry.file_type());
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            match kind {
                Ok(kind) if kind.is_dir() && !hidden => subfolders.push(path),
                // symlinks to files count, symlinks to folders don't (cycles)
                Ok(kind) if !kind.is_dir() && is_image(&path) && path.is_file() => here.push(path),
                _ => {}
            }
        }
        here.sort_by(|a, b| natural_cmp(&file_name(a), &file_name(b)));
        images.extend(here);
        if images.len() >= TREE_LIMIT {
            images.truncate(TREE_LIMIT);
            return (images, true);
        }
        subfolders.sort_by(|a, b| natural_cmp(&file_name(b), &file_name(a))); // popped in order
        pending.extend(subfolders);
    }
    (images, false)
}

/// A path as typed into a prompt: a trailing `**` asks for subfolders too.
pub fn split_recursive(text: &str) -> (&str, bool) {
    let text = text.trim();
    match text.strip_suffix("**") {
        Some(rest) => (rest, true),
        None => (text, false),
    }
}

/// * no argument: images of the current directory
/// * one file: all images of its directory, that file selected
/// * several paths: exactly those files (directories contribute their images)
/// `recursive`: folders contribute their subfolders' images too.
pub fn resolve(args: &[String], recursive: bool) -> Input {
    let scan_dir = |dir: &Path| if recursive { scan_tree(dir).0 } else { scan_dir(dir) };
    let absolute = |p: &str| std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    match args {
        [] => {
            let dir = absolute(".");
            Input { paths: scan_dir(&dir), select: None, dir: Some(dir) }
        }
        [one] => {
            let path = absolute(one);
            if path.is_dir() {
                return Input { paths: scan_dir(&path), select: None, dir: Some(path) };
            }
            let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
            let mut paths = scan_dir(&dir);
            if !paths.contains(&path) && path.is_file() {
                paths.push(path.clone()); // unknown extension, but asked for explicitly
            }
            let select = paths.iter().position(|p| *p == path);
            Input { paths, select, dir: Some(dir) }
        }
        many => {
            let mut paths = Vec::new();
            for arg in many {
                let path = absolute(arg);
                if path.is_dir() {
                    paths.extend(scan_dir(&path));
                } else if path.is_file() && is_image(&path) {
                    paths.push(path);
                }
            }
            let mut seen = std::collections::HashSet::new();
            paths.retain(|p| seen.insert(p.clone()));
            let dir = common_parent(&paths);
            Input { paths, select: None, dir }
        }
    }
}

/// Images among `paths`: files as they are, folders by their content.
pub fn expand(paths: &[PathBuf], recursive: bool) -> Vec<PathBuf> {
    let mut images = Vec::new();
    for path in paths {
        if path.is_dir() {
            images.extend(if recursive { scan_tree(path).0 } else { scan_dir(path) });
        } else if path.is_file() && is_image(path) {
            images.push(path.clone());
        }
    }
    images
}

pub fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_image(p) && p.is_file())
        .collect();
    paths.sort_by(|a, b| natural_cmp(&file_name(a), &file_name(b)));
    paths
}

pub fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Immediate contents of a directory, for directory navigator annotations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DirSummary {
    pub images: usize,
    pub dirs: usize,
}

impl DirSummary {
    pub fn format_note(self) -> String {
        match (self.images, self.dirs) {
            (0, 0) => "empty".into(),
            (i, 0) => format!("{i} {}", if i == 1 { "img" } else { "imgs" }),
            (0, d) => format!("{d} {}", if d == 1 { "dir" } else { "dirs" }),
            (i, d) => format!(
                "{i} {} · {d} {}",
                if i == 1 { "img" } else { "imgs" },
                if d == 1 { "dir" } else { "dirs" }
            ),
        }
    }
}

/// Count direct images and non-hidden subdirectories of `dir`. Blocking.
pub fn dir_summary(dir: &Path) -> DirSummary {
    let Ok(read) = std::fs::read_dir(dir) else {
        return DirSummary::default();
    };
    let mut summary = DirSummary::default();
    for entry in read.flatten() {
        let name = entry.file_name();
        let hidden = name.to_string_lossy().starts_with('.');
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                if !hidden {
                    summary.dirs += 1;
                }
            }
            Ok(kind) if !kind.is_dir() && is_image(&path) && path.is_file() => {
                summary.images += 1;
            }
            Ok(_) if path.is_dir() && !hidden => summary.dirs += 1,
            _ => {}
        }
    }
    summary
}

/// Direct subdirectories of `dir`, natural-sorted by name.
pub fn list_subdirs(dir: &Path, include_hidden: bool) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read
        .flatten()
        .filter(|e| include_hidden || !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_by(|a, b| natural_cmp(&file_name(a), &file_name(b)));
    dirs
}

/// Quick check whether `dir` has any image in a non-hidden subfolder. Stops on the first hit.
pub fn has_images_recursive(dir: &Path) -> bool {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        for entry in read.flatten() {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            match entry.file_type() {
                Ok(kind) if kind.is_dir() && !hidden => pending.push(path),
                Ok(kind) if !kind.is_dir() && is_image(&path) && path.is_file() => return true,
                _ => {}
            }
        }
    }
    false
}

/// Longest common ancestor directory of `paths`.
pub fn common_parent(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut iter = paths.iter().filter_map(|p| p.parent());
    let first = iter.next()?.to_path_buf();
    let mut common = first;
    for parent in iter {
        while !parent.starts_with(&common) {
            if !common.pop() {
                return Some(PathBuf::from("/"));
            }
        }
    }
    Some(common)
}

/// If `paths` come from more than one directory, return their common ancestor so
/// callers can display relative subfolder names (`day2/img.jpg`). Otherwise `None`.
pub fn multi_folder_root(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut parents = paths.iter().filter_map(|p| p.parent());
    let first = parents.next()?;
    if parents.all(|p| p == first) {
        return None;
    }
    common_parent(paths)
}

/// Display `path` relative to `root` when multi-folder context is active, else its bare name.
pub fn display_name(path: &Path, root: Option<&Path>) -> String {
    if let Some(root) = root {
        if let Ok(rel) = path.strip_prefix(root) {
            let text = rel.display().to_string();
            if !text.is_empty() {
                return text;
            }
        }
    }
    file_name(path)
}

/// Replace a leading `$HOME` with `~` for compact UI display.
pub fn short_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if path == home {
            return "~".into();
        }
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

/// Case-insensitive comparison where digit runs compare by value: img2 < img10.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
                        s.push(c);
                    }
                    s.trim_start_matches('0').to_string()
                };
                let (na, nb) = (take(&mut ai), take(&mut bi));
                let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(&nb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["img10.jpg", "IMG2.jpg", "img1.jpg", "a.png", "img02.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a.png", "img1.jpg", "IMG2.jpg", "img02.jpg", "img10.jpg"]);
    }

    #[test]
    fn ordering_by_file_properties() {
        let dir = std::env::temp_dir().join(format!("omapic-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<PathBuf> = [("b10.png", 30), ("a.png", 10), ("b9.png", 20)]
            .iter()
            .map(|(name, size)| {
                let path = dir.join(name);
                std::fs::write(&path, vec![0; *size]).unwrap();
                path
            })
            .collect();
        assert_eq!(order(&paths, SortKey::Input), [0, 1, 2]);
        assert_eq!(order(&paths, SortKey::Name), [1, 2, 0]);
        assert_eq!(order(&paths, SortKey::Size), [1, 2, 0]);
        assert_eq!(order(&paths, SortKey::Taken).len(), 3);
        assert_eq!(SortKey::Name.next(), SortKey::Input);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn subfolders() {
        let dir = std::env::temp_dir().join(format!("omapic-tree-{}", std::process::id()));
        for sub in ["b/deep", "a", ".hidden"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        for file in ["top.jpg", "a/1.png", "b/2.jpg", "b/deep/3.jpg", ".hidden/x.jpg", "a/notes.txt"] {
            std::fs::write(dir.join(file), b"").unwrap();
        }
        std::os::unix::fs::symlink(&dir, dir.join("a/loop")).unwrap();
        let (found, cut) = scan_tree(&dir);
        let names: Vec<String> = found.iter().map(|p| p.strip_prefix(&dir).unwrap().display().to_string()).collect();
        assert_eq!(names, ["top.jpg", "a/1.png", "b/2.jpg", "b/deep/3.jpg"]);
        assert!(!cut);
        assert_eq!(resolve(&[dir.display().to_string()], false).paths.len(), 1);
        assert_eq!(resolve(&[dir.display().to_string()], true).paths.len(), 4);
        assert_eq!(split_recursive(" ~/pics/** "), ("~/pics/", true));
        assert_eq!(split_recursive("~/pics"), ("~/pics", false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extensions() {
        assert!(is_image(Path::new("/x/a.JPG")));
        assert!(is_image(Path::new("b.webp")));
        assert!(!is_image(Path::new("notes.txt")));
        assert!(!is_image(Path::new("jpg")));
    }

    #[test]
    fn dir_helpers_and_multi_folder_root() {
        let dir = std::env::temp_dir().join(format!("omapic-dirhelp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b/deep")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::write(dir.join("top.jpg"), b"").unwrap();
        std::fs::write(dir.join("b/deep/x.png"), b"").unwrap();

        assert_eq!(dir_summary(&dir), DirSummary { images: 1, dirs: 2 });
        assert_eq!(dir_summary(&dir).format_note(), "1 img · 2 dirs");
        assert_eq!(list_subdirs(&dir, false), vec![dir.join("a"), dir.join("b")]);
        assert!(has_images_recursive(&dir.join("b")));
        assert!(!has_images_recursive(&dir.join("a")));

        let single = vec![dir.join("a/1.jpg"), dir.join("a/2.jpg")];
        assert_eq!(multi_folder_root(&single), None);
        let multi = vec![dir.join("a/1.jpg"), dir.join("b/deep/x.png")];
        let root = multi_folder_root(&multi);
        assert_eq!(root.as_deref(), Some(dir.as_path()));
        assert_eq!(display_name(&multi[1], root.as_deref()), "b/deep/x.png");
        assert_eq!(display_name(&multi[1], None), "x.png");

        std::fs::remove_dir_all(dir).unwrap();
    }
}
