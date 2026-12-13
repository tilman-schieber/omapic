//! Window, key handling and the glue between session state and widgets.

mod commands;
#[cfg(debug_assertions)]
mod debug;
mod grid;
mod item;
mod map;
mod palette;
mod people;
mod preview;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use crate::cli::{self, Input, SortKey, file_name};
use crate::{history, meta};
use crate::model::{DirtyItems, ImageId, MARKED, Session, UNBINNED, WORKSPACES, bin_label};
use crate::theme::{self, Theme};
use crate::thumbs::{Thumbnail, Thumbnailer};
use item::ImageItem;
use map::{MapPoint, MapView};
use palette::Palette;
use people::PeopleOverlay;
use preview::{Preview, Shot};

/// Thumbnails kept in memory; beyond this, off-screen ones are dropped again.
const THUMB_CACHE: usize = 1200;
const RECENT_DIRS: usize = 24;
/// Default longest edge (px) for `Ctrl+C` clipboard copies (keeps paste size ~250 KB).
pub(super) const CLIPBOARD_MAX_EDGE: i32 = 1600;
/// JPEG quality used for clipboard copies and resized JPEG workspace exports.
pub(super) const EXPORT_JPEG_QUALITY: i32 = 88;

const HELP_LEFT: &str = "\
<span alpha=\"60%\">NAVIGATE &amp; LOOK</span>
<b>←↓↑→</b>            move · <b>Home</b>/<b>End</b> · <b>PgUp</b>/<b>PgDn</b>
<b>Shift+←↓↑→</b>      select range · <b>Ctrl+A</b> select all
<b>Space</b> / <b>Enter</b>   enlarge preview
<b>c</b> / <b>Shift+C</b>     2-up compare (<b>Shift+C</b> re-pin A)
<b>z</b>               1:1 zoom (drag or <b>Shift+←↓↑→</b> pan)
<b>i</b>  <b>b</b>  <b>+</b>/<b>-</b>       EXIF info · face boxes · thumb size

<span alpha=\"60%\">CULL &amp; ORGANIZE</span>
<b>1</b>…<b>9</b>, <b>0</b>          toggle bin · <b>m</b> mark
<b>Alt+1</b>…<b>0</b>         show bin · <b>Alt+M</b> marked · <b>Alt+U</b> todo
<b>Esc</b>             back out (range → zoom → filter → all)
<b>Alt+←</b>/<b>→</b> / drag  manual reorder
<b>r</b> / <b>Shift+R</b>     rotate right / left (save via <b>Ctrl+K</b>)
<b>Del</b>             move selected image(s) to trash
<b>Ctrl+Z</b>          undo · <b>Ctrl+Shift+Z</b> redo";

const HELP_RIGHT: &str = "\
<span alpha=\"60%\">SOURCES &amp; FILTER</span>
<b>Ctrl+L</b>          open entire indexed library
<b>Ctrl+O</b>          open folder (<b>Ctrl+Shift+O</b> add)
<b>[</b>  <b>]</b>            previous / next sibling folder
<b>/</b>  <b>Ctrl+F</b>       live filter (@person #tag loc: d: near:)
<b>g</b>               world map (click a dot / shift+drag a box)

<span alpha=\"60%\">PEOPLE, CLIPBOARD &amp; COMMANDS</span>
<b>p</b>               name face clusters (4-crop triage)
<b>b</b>               face boxes (click any box to edit)
<b>f</b>               fix faces in selected photo (step through)
<b>e</b>               edit caption of selected photo
<b>Ctrl+C</b>          copy 1600px image (~250 KB)
<b>Ctrl+Shift+C</b>    copy selected file path(s)
<b>Ctrl+E</b>          export workspace as resized JPEGs
<b>Ctrl+K</b>          command palette (sort, shell, trash…)

<span alpha=\"60%\">APP</span>
<b>Ctrl+K</b> manual   open full workflow guide in browser
<b>F1</b> / <b>?</b>  <b>Ctrl+Q</b>  this sheet · quit (or <b>q</b>)";

/// What set of images the current session represents, shown first in the status breadcrumb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// Entire indexed SQLite library (newest-first).
    Library,
    /// A library search query (`Ctrl+Shift+F`), showing its query string.
    LibraryQuery(String),
    /// A face cluster opened from `p` → `Ctrl+O`.
    Cluster(String),
    /// One folder (or recursive tree), opened via CLI, `Ctrl+O`, or `[`/`]`.
    Folder { path: PathBuf, recursive: bool },
    /// Explicit file list passed on the CLI.
    Files,
}

impl Source {
    pub(super) fn is_library_backed(&self) -> bool {
        matches!(self, Source::Library | Source::LibraryQuery(_) | Source::Cluster(_))
    }

    pub(super) fn short_label(&self) -> String {
        match self {
            Source::Library => "library".into(),
            Source::LibraryQuery(q) => format!("library: {q}"),
            Source::Cluster(name) => format!("cluster: @{name}"),
            Source::Folder { path, recursive } => {
                let short = cli::short_path(path);
                if *recursive { format!("{short}/**") } else { short }
            }
            Source::Files => "files".into(),
        }
    }
}

/// What `y` or `Ctrl+C` placed on the clipboard, to hand over via `wl-copy` on quit.
enum Yanked {
    Text(String),
    Image { jpeg: Option<Vec<u8>>, texture: gdk::Texture },
}

pub struct App {
    window: gtk::ApplicationWindow,
    session: RefCell<Session>,
    /// One per image, indexed by `ImageId`; reset on `open()`.
    items: RefCell<Vec<ImageItem>>,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    grid: gtk::GridView,
    scroller: gtk::ScrolledWindow,
    /// Swaps the grid for the world map (`g`).
    stack: gtk::Stack,
    map: Rc<MapView>,
    preview: Rc<Preview>,
    palette: Rc<Palette>,
    people: Rc<PeopleOverlay>,
    strip: gtk::Box,
    source_label: gtk::Label,
    info: gtk::Label,
    message: gtk::Label,
    message_generation: Cell<u64>,
    /// A transient message currently covers the key hints.
    message_shown: Cell<bool>,
    thumbs: Thumbnailer,
    thumb_order: RefCell<VecDeque<ImageId>>,
    bound: RefCell<HashSet<ImageId>>,
    /// Ids in the store, in display order.
    view: RefCell<Vec<ImageId>>,
    /// Last `Session::view_version()` synced into `store` (lets navigation skip O(N) rebuilds).
    last_synced_view: Cell<u64>,
    hovered: Cell<Option<ImageId>>,
    /// The keyboard took over: hovering doesn't preview until the pointer moves.
    hover_paused: Cell<bool>,
    /// Pointer position in window coordinates, as last seen over a cell.
    pointer: Cell<Option<(f32, f32)>>,
    show_names: Cell<bool>,
    /// What `y` or `Ctrl+C` put on the clipboard, to hand over when quitting.
    yanked: RefCell<Option<Yanked>>,
    sort_key: Cell<SortKey>,
    sort_reversed: Cell<bool>,
    /// After binning or marking an image, move on to the next one.
    advance: Cell<bool>,
    /// Frame and file name label of every grid cell built so far.
    cells: RefCell<Vec<(glib::WeakRef<gtk::AspectFrame>, glib::WeakRef<gtk::Label>)>>,
    /// Logical cell size, one of `grid::CELLS`.
    cell_size: Cell<i32>,
    /// Device pixels per logical pixel, and the largest size decoded for so far.
    scale: i32,
    decoded_for: Cell<i32>,
    enlarged: Cell<bool>,
    /// Whether the preview was already enlarged before entering 2-up compare mode.
    compare_was_enlarged: Cell<bool>,
    /// Active folder for directory navigation, sibling stepping, and status/title.
    current_dir: RefCell<PathBuf>,
    /// What set of images the session currently shows (library, query, cluster, folder, files).
    source: RefCell<Source>,
    /// Recently opened folders during this run (never persisted to disk).
    recent_dirs: RefCell<VecDeque<PathBuf>>,
    /// Common ancestor when session images span multiple directories.
    multi_root: RefCell<Option<PathBuf>>,
    /// Person highlighted after opening a cluster's photos from the `p` overlay.
    pinned_highlight: RefCell<Option<String>>,
    /// Started with `--print` / `--print0`: `q` exits immediately without asking.
    print_mode: bool,
    /// Optional read-only SQLite AI index path.
    db_path: Option<PathBuf>,
    db_monitor: RefCell<Option<gio::FileMonitor>>,
    syncing: Cell<bool>,
    css: gtk::CssProvider,
    theme_monitor: RefCell<Option<gio::FileMonitor>>,
}

/// `print`: on quit, write the shown images' paths to stdout with this terminator.
pub fn build(
    application: &gtk::Application,
    input: Input,
    recursive: bool,
    force_library: bool,
    explicit_files: bool,
    print: Option<char>,
    db_path: Option<PathBuf>,
) {
    let display = gdk::Display::default().expect("no display");
    let scale = display
        .monitors()
        .iter::<gdk::Monitor>()
        .flatten()
        .map(|m| m.scale_factor())
        .max()
        .unwrap_or(1);
    let (thumbs, thumb_results) = Thumbnailer::new(grid::CELL * scale);

    let current_dir = input
        .dir
        .clone()
        .or_else(|| input.paths.first().and_then(|p| p.parent().map(PathBuf::from)))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let multi_root = cli::multi_folder_root(&input.paths);
    let items: Vec<ImageItem> = input
        .paths
        .iter()
        .enumerate()
        .map(|(id, path)| {
            let item = ImageItem::new(id);
            item.set_name(cli::display_name(path, multi_root.as_deref()));
            item
        })
        .collect();

    let store = gio::ListStore::new::<ImageItem>();
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let grid = gtk::GridView::builder()
        .model(&selection)
        .min_columns(1)
        .max_columns(64)
        .css_classes(["grid"])
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&grid)
        .hexpand(true)
        .vexpand(true)
        .build();
    let preview = Preview::new();
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    stack.add_named(&scroller, Some("grid"));
    let map = MapView::new(&Theme::load());
    stack.add_named(&map.root, Some("map"));
    let paned = gtk::Paned::builder()
        .start_child(&stack)
        .end_child(&preview.root)
        .resize_start_child(true)
        .resize_end_child(true)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .vexpand(true)
        .build();
    preview.root.set_size_request(320, -1);
    // Start with the grid on roughly three fifths of whatever width we are given.
    let placed = Cell::new(false);
    paned.connect_max_position_notify(move |paned| {
        if paned.width() > 1 && !placed.replace(true) {
            paned.set_position(paned.width() * 3 / 5);
        }
    });
    scroller.set_size_request(grid::CELL + 40, -1);

    let strip = gtk::Box::builder().spacing(2).css_classes(["strip"]).build();
    let source_label = gtk::Label::builder()
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .max_width_chars(36)
        .css_classes(["source"])
        .build();
    let source_sep = gtk::Label::builder().label("›").css_classes(["source-sep"]).build();
    let info = gtk::Label::builder().css_classes(["info"]).build();
    let message = gtk::Label::builder()
        .hexpand(true)
        .xalign(1.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["message"])
        .build();
    let status = gtk::Box::builder().spacing(10).css_classes(["status"]).build();
    status.append(&source_label);
    status.append(&source_sep);
    status.append(&strip);
    status.append(&info);
    status.append(&message);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&paned);
    content.append(&status);

    let palette = Palette::new(commands::titles(), (HELP_LEFT, HELP_RIGHT));
    let people = PeopleOverlay::new();
    let overlay = gtk::Overlay::builder().child(&content).build();
    overlay.add_overlay(&palette.root);
    overlay.add_overlay(&people.root);
    palette.set_focus_return(&grid);
    people.set_focus_return(&grid);

    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title("omapic")
        .default_width(1400)
        .default_height(900)
        .decorated(false)
        .child(&overlay)
        .build();

    let css = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let has_initial_images = !input.paths.is_empty();
    let auto_library =
        force_library || (!has_initial_images && db_path.as_deref().is_some_and(meta::has_indexed_images));
    let initial_source = if auto_library {
        Source::Library
    } else if explicit_files {
        Source::Files
    } else {
        Source::Folder { path: current_dir.clone(), recursive }
    };
    let mut session = Session::new(input.paths);
    session.set_active(0);
    if input.select.is_some() {
        session.select(input.select);
    }

    let mut recent_dirs: VecDeque<PathBuf> = history::recent_folders_path()
        .as_deref()
        .map(history::load_recent_folders)
        .unwrap_or_default()
        .into();
    if has_initial_images && current_dir.is_dir() {
        recent_dirs.retain(|d| d != &current_dir);
        recent_dirs.push_front(current_dir.clone());
        recent_dirs.truncate(RECENT_DIRS);
        if let Some(path) = history::recent_folders_path() {
            let _ = history::remember_folder(&path, &current_dir);
        }
    }

    let app = Rc::new(App {
        window,
        session: RefCell::new(session),
        items: RefCell::new(items),
        store,
        selection,
        grid,
        scroller,
        stack,
        map,
        preview,
        palette,
        people,
        strip,
        source_label,
        info,
        message,
        message_generation: Cell::new(0),
        message_shown: Cell::new(false),
        thumbs,
        thumb_order: RefCell::default(),
        bound: RefCell::default(),
        view: RefCell::default(),
        last_synced_view: Cell::new(0),
        hovered: Cell::new(None),
        hover_paused: Cell::new(false),
        pointer: Cell::new(None),
        show_names: Cell::new(false),
        yanked: RefCell::default(),
        sort_key: Cell::new(SortKey::Input),
        sort_reversed: Cell::new(false),
        advance: Cell::new(false),
        cells: RefCell::default(),
        cell_size: Cell::new(grid::CELL),
        scale,
        decoded_for: Cell::new(grid::CELL),
        enlarged: Cell::new(false),
        compare_was_enlarged: Cell::new(false),
        current_dir: RefCell::new(current_dir),
        source: RefCell::new(initial_source),
        recent_dirs: RefCell::new(recent_dirs),
        multi_root: RefCell::new(multi_root),
        pinned_highlight: RefCell::default(),
        print_mode: print.is_some(),
        db_path,
        db_monitor: RefCell::default(),
        syncing: Cell::new(false),
        css,
        theme_monitor: RefCell::default(),
    });

    app.load_theme();
    app.watch_theme();
    app.watch_db();
    app.grid.set_factory(Some(&grid::factory(&app)));
    app.connect_signals();
    app.connect_map();
    app.update_title();
    app.sync();
    app.load_metadata();

    let weak = Rc::downgrade(&app);
    glib::spawn_future_local(async move {
        while let Ok(thumbnail) = thumb_results.recv().await {
            let Some(app) = weak.upgrade() else { break };
            app.thumbnail_ready(thumbnail);
        }
    });

    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let weak = Rc::downgrade(&app);
    drop.connect_drop(move |_, value, _, _| {
        let (Some(app), Ok(files)) = (weak.upgrade(), value.get::<gdk::FileList>()) else { return false };
        app.dropped(files.files().iter().filter_map(|f| f.path()).collect());
        true
    });
    app.window.add_controller(drop);
    let weak = Rc::downgrade(&app);
    app.window.connect_close_request(move |_| {
        if let Some(app) = weak.upgrade() {
            app.keep_clipboard();
            if let Some(terminator) = print {
                use std::io::Write;
                let mut out = std::io::stdout().lock();
                for (_, path) in app.visible_files() {
                    let _ = write!(out, "{}{terminator}", path.display());
                }
            }
        }
        glib::Propagation::Proceed
    });
    app.window.present();
    app.grid.grab_focus();
    if auto_library {
        // Default into the indexed library when launched without a folder (or with --library).
        glib::spawn_future_local(commands::run_open_library_initial(app.clone()));
    } else if app.items.borrow().is_empty() {
        // No index yet and no images in CWD: ask where the images are.
        glib::spawn_future_local(commands::run_open(app.clone()));
    }
    // Once the grid has a size, bring the initially selected image into view.
    let weak = Rc::downgrade(&app);
    glib::idle_add_local_once(move || {
        if let Some(app) = weak.upgrade() {
            app.scroll_to_selected();
        }
    });
    #[cfg(debug_assertions)]
    debug::run_script(&app);
    // The window keeps the app alive through its key controller.
}

impl App {
    fn connect_signals(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let app = self.clone();
        keys.connect_key_pressed(move |_, key, _, state| app.key(key, state));
        self.window.add_controller(keys);

        // Clicking the source badge jumps to its natural switcher:
        // cluster → people naming (`p`), library query → edit search, otherwise → folder navigator (`Ctrl+O`).
        let source_click = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        source_click.connect_released(move |_, _, _, _| {
            if let Some(app) = weak.upgrade() {
                if !app.palette.is_open() && !app.people.is_open() {
                    match app.source() {
                        Source::Cluster(_) => {
                            glib::spawn_future_local(commands::run_name_people(app));
                        }
                        Source::LibraryQuery(_) => {
                            glib::spawn_future_local(commands::run_library_search(app));
                        }
                        _ => {
                            glib::spawn_future_local(commands::run_open(app));
                        }
                    }
                }
            }
        });
        self.source_label.add_controller(source_click);
        self.source_label.set_cursor_from_name(Some("pointer"));

        // Clicking the status sort readout cycles sort (left-click) or reverses it (right-click).
        let info_click = gtk::GestureClick::new();
        info_click.set_button(0);
        let weak = Rc::downgrade(self);
        info_click.connect_released(move |gesture, _, _, _| {
            let Some(app) = weak.upgrade() else { return };
            if app.palette.is_open() || app.people.is_open() {
                return;
            }
            if gesture.current_button() == gdk::BUTTON_SECONDARY {
                app.toggle_sort_reverse();
            } else {
                app.cycle_sort_key();
            }
        });
        self.info.add_controller(info_click);
        self.info.set_cursor_from_name(Some("pointer"));
        self.info.set_tooltip_text(Some("Click to cycle sort · right-click to reverse"));

        // Clicks: plain selects, shift/ctrl-click mark a range.
        let weak = Rc::downgrade(self);
        self.selection.connect_selection_changed(move |selection, _, _| {
            let Some(app) = weak.upgrade() else { return };
            if app.syncing.get() {
                return;
            }
            let chosen = selection.selection();
            if chosen.is_empty() {
                return app.sync(); // keep the current image selected
            }
            let (first, last) = (chosen.minimum() as usize, chosen.maximum() as usize);
            let ends = {
                let view = app.view.borrow();
                view.get(first).copied().zip(view.get(last).copied())
            };
            if let Some((first, last)) = ends {
                let mut session = app.session.borrow_mut();
                // The end that moved is the cursor.
                if session.selected() == Some(last) {
                    session.select_range(last, first);
                } else {
                    session.select_range(first, last);
                }
            }
            app.hovered.set(None);
            app.sync();
        });

        let weak = Rc::downgrade(self);
        self.grid.connect_activate(move |_, _| {
            if let Some(app) = weak.upgrade() {
                app.toggle_enlarged();
            }
        });

        let weak = Rc::downgrade(self);
        self.scroller.vadjustment().connect_value_changed(move |_| {
            if let Some(app) = weak.upgrade() {
                app.update_thumb_focus();
            }
        });

        let weak = Rc::downgrade(self);
        self.scroller.vadjustment().connect_changed(move |_| {
            if let Some(app) = weak.upgrade() {
                app.update_thumb_focus();
            }
        });

        let leave = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        leave.connect_leave(move |_| {
            if let Some(app) = weak.upgrade() {
                app.hover(None);
            }
        });
        self.scroller.add_controller(leave);

        let weak = Rc::downgrade(self);
        self.palette.connect_command(move |index| {
            if let Some(app) = weak.upgrade() {
                glib::spawn_future_local(commands::run(app, index));
            }
        });

        let weak = Rc::downgrade(self);
        self.preview.connect_face_click(move |path, face| {
            if let Some(app) = weak.upgrade() {
                if !app.palette.is_open() && !app.people.is_open() {
                    glib::spawn_future_local(commands::run_edit_face(app, path, face));
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.preview.connect_tag_click(move |token| {
            if let Some(app) = weak.upgrade() {
                if !app.palette.is_open() && !app.people.is_open() {
                    app.add_filter_token(&token);
                }
            }
        });
    }

    // ── theme ────────────────────────────────────────────────────────────

    fn load_theme(&self) {
        let theme = Theme::load();
        self.css.load_from_string(&theme.css());
        self.map.set_theme(&theme);
    }

    /// Follow Omarchy theme switches while running.
    fn watch_theme(self: &Rc<Self>) {
        let Some(dir) = theme::theme_dir() else { return };
        let file = gio::File::for_path(dir);
        let Ok(monitor) = file.monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else {
            return;
        };
        let weak = Rc::downgrade(self);
        let pending = Rc::new(Cell::new(false));
        monitor.connect_changed(move |_, _, _, _| {
            if pending.replace(true) {
                return;
            }
            let (weak, pending) = (weak.clone(), pending.clone());
            glib::timeout_add_local_once(Duration::from_millis(400), move || {
                pending.set(false);
                if let Some(app) = weak.upgrade() {
                    app.load_theme();
                }
            });
        });
        self.theme_monitor.replace(Some(monitor));
    }

    // ── AI metadata index ────────────────────────────────────────────────

    pub(super) fn db_path(&self) -> Option<&PathBuf> {
        self.db_path.as_ref()
    }

    /// Load AI captions, tags, and faces for the current session off-thread.
    pub(super) fn load_metadata(self: &Rc<Self>) {
        let app = self.clone();
        glib::spawn_future_local(async move { app.reload_metadata().await });
    }

    /// Like `load_metadata`, but resolves once the fresh metadata is applied.
    pub(super) async fn reload_metadata(self: &Rc<Self>) {
        let Some(db) = self.db_path.clone() else { return };
        let paths: Vec<PathBuf> = self
            .session
            .borrow()
            .images()
            .iter()
            .filter(|e| !e.removed)
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let generation = self.thumbs.generation();
        let Ok(map) = gio::spawn_blocking(move || meta::load_for_paths(&db, &paths)).await else { return };
        if self.thumbs.generation() != generation {
            return;
        }
        self.session.borrow_mut().apply_metadata_owned(map);
        self.sync();
    }

    /// Follow writes to the external SQLite DB (and its WAL) while running.
    fn watch_db(self: &Rc<Self>) {
        let Some(db) = self.db_path.as_ref() else { return };
        let Some(dir) = db.parent() else { return };
        let Some(db_name) = db.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
        let file = gio::File::for_path(dir);
        let Ok(monitor) = file.monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else {
            return;
        };
        let weak = Rc::downgrade(self);
        let pending = Rc::new(Cell::new(false));
        let wal_name = format!("{db_name}-wal");
        monitor.connect_changed(move |_, changed, _, _| {
            let Some(name) = changed.basename().map(|n| n.to_string_lossy().into_owned()) else { return };
            if name != db_name && name != wal_name {
                return;
            }
            if pending.replace(true) {
                return;
            }
            let delay_ms = weak
                .upgrade()
                .map_or(500, |app| if app.items.borrow().len() > 5000 { 1500 } else { 500 });
            let (weak, pending) = (weak.clone(), pending.clone());
            glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
                pending.set(false);
                if let Some(app) = weak.upgrade() {
                    app.load_metadata();
                }
            });
        });
        self.db_monitor.replace(Some(monitor));
    }

    // ── session → widgets ────────────────────────────────────────────────

    pub(super) fn source(&self) -> Source {
        self.source.borrow().clone()
    }

    pub(super) fn set_source(&self, source: Source) {
        self.source.replace(source);
        self.update_title();
    }

    fn update_title(&self) {
        let source = self.source.borrow();
        let label = source.short_label();
        self.source_label.set_label(&label);
        self.source_label.remove_css_class("library");
        self.source_label.remove_css_class("cluster");
        let tooltip = match &*source {
            Source::Library => {
                self.source_label.add_css_class("library");
                "Entire indexed library · / to filter · click or Ctrl+O for a folder".to_string()
            }
            Source::LibraryQuery(q) => {
                self.source_label.add_css_class("library");
                format!("Library query: {q} · click or Ctrl+Shift+F to edit · Ctrl+L for full library")
            }
            Source::Cluster(name) => {
                self.source_label.add_css_class("cluster");
                format!("Face cluster @{name} · click or p for people naming · Ctrl+L for full library")
            }
            Source::Folder { path, recursive } => {
                let suffix = if *recursive { "/**" } else { "" };
                format!("{}{suffix} · click or Ctrl+O to switch · Ctrl+L for full library", path.display())
            }
            Source::Files => "Explicit file list · click or Ctrl+O for a folder · Ctrl+L for full library".to_string(),
        };
        self.source_label.set_tooltip_text(Some(&tooltip));
        self.window.set_title(Some(&format!("omapic — {label}")));
    }

    /// Recompute `multi_root` and update every `ImageItem`'s displayed name.
    /// Called only when paths change (open, add, move, rename, remove).
    pub(super) fn refresh_names(&self) {
        let session = self.session.borrow();
        let live_paths: Vec<PathBuf> = session.images().iter().filter(|e| !e.removed).map(|e| e.path.clone()).collect();
        let root = cli::multi_folder_root(&live_paths);
        self.multi_root.replace(root.clone());
        for (item, entry) in self.items.borrow().iter().zip(session.images()) {
            if entry.removed {
                continue;
            }
            let name = cli::display_name(&entry.path, root.as_deref());
            if item.name() != name {
                item.set_name(name);
            }
        }
        drop(session);
        self.update_title();
    }

    fn display_name_of(&self, path: &std::path::Path) -> String {
        cli::display_name(path, self.multi_root.borrow().as_deref())
    }

    /// Bring store, selection, preview and status in line with the session.
    /// Fast path: pure cursor navigation skips `visible()`, `store.splice()`, and the item loop.
    fn sync(self: &Rc<Self>) {
        let view_ver = self.session.borrow().view_version();
        if view_ver != self.last_synced_view.get() && self.map_shown() {
            self.refresh_map();
        }
        if view_ver != self.last_synced_view.get() {
            let want = self.session.borrow().visible();
            {
                let mut have = self.view.borrow_mut();
                let prefix = have.iter().zip(&want).take_while(|(a, b)| a == b).count();
                let suffix = have[prefix..]
                    .iter()
                    .rev()
                    .zip(want[prefix..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                let removed = have.len() - prefix - suffix;
                let added: Vec<ImageItem> =
                    want[prefix..want.len() - suffix].iter().map(|&id| self.item(id).clone()).collect();
                if removed > 0 || !added.is_empty() {
                    self.syncing.set(true);
                    self.store.splice(prefix as u32, removed as u32, &added);
                    self.syncing.set(false);
                }
                *have = want;
            }
            self.last_synced_view.set(view_ver);
        }
        let dirty = self.session.borrow_mut().take_dirty_items();
        if !matches!(dirty, DirtyItems::None) {
            let items = self.items.borrow();
            let session = self.session.borrow();
            let sync_one = |id: ImageId| {
                let (Some(item), Some(entry)) = (items.get(id), session.images().get(id)) else { return };
                if entry.removed {
                    return;
                }
                let ws = entry.workspace.map_or(0, u32::from);
                if item.workspace() != ws {
                    item.set_workspace(ws);
                }
                if item.mark() != entry.mark {
                    item.set_mark(entry.mark);
                }
                let (shown, wanted) = (item.turns() as u8 % 4, entry.rotation);
                if shown != wanted {
                    if let Some(texture) = item.texture() {
                        item.set_texture(Some(crate::quick::rotate(&texture, (wanted + 4 - shown) % 4)));
                    }
                    item.set_turns(wanted as u32);
                }
            };
            match dirty {
                DirtyItems::None => {}
                DirtyItems::Some(ids) => {
                    for id in ids {
                        sync_one(id);
                    }
                }
                DirtyItems::All => {
                    for id in 0..items.len() {
                        sync_one(id);
                    }
                }
            }
        }
        // Keep the pinned compare reference in sync if it was rotated, renamed, or removed.
        if let Some(ref_id) = self.preview.compare_id() {
            let ref_shot = {
                let session = self.session.borrow();
                session.images().get(ref_id).filter(|e| !e.removed).map(|e| Shot {
                    id: ref_id,
                    path: e.path.clone(),
                    label: self.display_name_of(&e.path),
                    meta: e.meta.clone(),
                    turns: e.rotation,
                })
            };
            match ref_shot {
                Some(shot) => self.preview.set_compare(Some(shot), self.item(ref_id).texture()),
                None => self.exit_compare(),
            }
        }
        self.syncing.set(true);
        let marked: Vec<usize> = {
            let (session, view) = (self.session.borrow(), self.view.borrow());
            session.selection().iter().filter_map(|id| view.iter().position(|x| x == id)).collect()
        };
        self.selection.unselect_all();
        if let (Some(&first), Some(&last)) = (marked.iter().min(), marked.iter().max()) {
            self.selection.select_range(first as u32, (last - first + 1) as u32, true);
        }
        self.syncing.set(false);
        self.update_face_highlights();
        self.scroll_to_selected();
        self.update_preview();
        self.update_status();
    }

    pub(super) fn set_pinned_highlight(&self, person: Option<String>) {
        self.pinned_highlight.replace(person);
        self.update_face_highlights();
    }

    fn update_face_highlights(&self) {
        let raw = self.session.borrow().filter().raw.clone();
        let mut people: Vec<String> = raw
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '|' | '&' | '(' | ')'))
            .filter_map(|tok| tok.strip_prefix('@'))
            .map(|s| s.trim_matches('"').to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if people.is_empty() {
            if let Some(pinned) = self.pinned_highlight.borrow().clone() {
                people.push(pinned);
            }
        }
        self.preview.set_highlight_people(people);
    }

    fn item(&self, id: ImageId) -> ImageItem {
        self.items.borrow()[id].clone()
    }

    fn selected_position(&self) -> Option<usize> {
        let id = self.session.borrow().selected()?;
        self.view.borrow().iter().position(|&x| x == id)
    }

    fn scroll_to_selected(&self) {
        if let Some(position) = self.selected_position() {
            self.syncing.set(true);
            // Never steal keyboard focus from an open filter / palette / people overlay.
            let flags = if self.palette.is_open() || self.people.is_open() {
                gtk::ListScrollFlags::NONE
            } else {
                gtk::ListScrollFlags::FOCUS
            };
            self.grid.scroll_to(position as u32, flags, None);
            self.syncing.set(false);
        }
    }

    fn update_preview(self: &Rc<Self>) {
        let session = self.session.borrow();
        let target = self
            .hovered
            .get()
            .filter(|_| !self.enlarged.get())
            .or(session.selected());
        match target {
            Some(id) => {
                let shot = |id: ImageId| {
                    let entry = session.image(id);
                    Shot {
                        id,
                        path: entry.path.clone(),
                        label: self.display_name_of(&entry.path),
                        meta: entry.meta.clone(),
                        turns: entry.rotation,
                    }
                };
                // Stepping with the keyboard: have both neighbours ready.
                let mut neighbours = Vec::new();
                if session.selected() == Some(id) {
                    let view = self.view.borrow();
                    if let Some(position) = view.iter().position(|&x| x == id) {
                        let around = [position.checked_add(1), position.checked_sub(1)];
                        neighbours.extend(around.iter().flatten().filter_map(|&p| view.get(p)).map(|&n| shot(n)));
                    }
                }
                self.preview.show(shot(id), self.item(id).texture(), neighbours);
                if self.item(id).texture().is_none() && !self.item(id).failed() {
                    let position = self.view.borrow().iter().position(|&x| x == id).unwrap_or(0);
                    self.thumbs.request(id, session.image(id).path.clone(), position, false);
                }
            }
            None => self.preview.clear(),
        }
    }

    fn update_status(self: &Rc<Self>) {
        let session = self.session.borrow();
        while let Some(child) = self.strip.first_child() {
            self.strip.remove(&child);
        }
        let add_pill = |label_text: String, classes: &[&str], view_id: u8, active: bool| {
            let label = gtk::Label::builder().label(label_text).css_classes(classes).build();
            if active {
                label.add_css_class("active");
            }
            label.set_cursor_from_name(Some("pointer"));
            let click = gtk::GestureClick::new();
            let weak = Rc::downgrade(self);
            click.connect_released(move |_, _, _, _| {
                if let Some(app) = weak.upgrade() {
                    if !app.palette.is_open() {
                        app.show_workspace(view_id);
                    }
                }
            });
            label.add_controller(click);
            self.strip.append(&label);
        };
        let counts = session.counts();
        for view in 0..=WORKSPACES {
            let count = if view == 0 { counts.total } else { counts.workspaces[view as usize] };
            if view != 0 && count == 0 && session.active() != view {
                continue;
            }
            let text = if view == 0 { format!("all {count}") } else { format!("{}:{count}", bin_label(view)) };
            add_pill(text, &["ws"], view, session.active() == view);
        }
        let marked = counts.marked;
        if marked > 0 || session.active() == MARKED {
            add_pill(format!("● {marked}"), &["ws", "marked"], MARKED, session.active() == MARKED);
        }
        let unbinned = counts.unbinned;
        if session.active() == UNBINNED || (unbinned > 0 && unbinned < counts.total) {
            add_pill(format!("unbinned {unbinned}"), &["ws"], UNBINNED, session.active() == UNBINNED);
        }
        if session.has_filter() {
            let shown = self.view.borrow().len();
            let pill = gtk::Label::builder()
                .label(format!("filter: {} · {shown}", session.filter().raw))
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(34)
                .css_classes(["ws", "filter-pill"])
                .build();
            pill.set_cursor_from_name(Some("pointer"));
            pill.set_tooltip_text(Some("Click to edit filter · right-click or Esc to clear"));
            let click = gtk::GestureClick::new();
            click.set_button(0);
            let weak = Rc::downgrade(self);
            click.connect_released(move |gesture, _, _, _| {
                let Some(app) = weak.upgrade() else { return };
                if app.palette.is_open() {
                    return;
                }
                if gesture.current_button() == gdk::BUTTON_SECONDARY {
                    app.clear_filter();
                } else {
                    glib::spawn_future_local(commands::run_filter(app, false));
                }
            });
            pill.add_controller(click);
            self.strip.append(&pill);
        }
        let position = self.selected_position().map_or(0, |p| p + 1);
        let sort_name = if self.sort_key.get() == SortKey::Input && self.source.borrow().is_library_backed() {
            "newest"
        } else {
            self.sort_key.get().label()
        };
        let sort = if session.manual_sort() {
            "manual".to_string()
        } else if self.sort_reversed.get() {
            format!("{sort_name} ↓")
        } else {
            sort_name.to_string()
        };
        let advance = if self.advance.get() { "  ·  bin→next" } else { "" };
        let rotated = match counts.pending_rotations {
            0 => String::new(),
            n => format!("  ·  {n} rotated, unsaved"),
        };
        self.info.set_label(&format!("{position}/{}  ·  {sort}{advance}{rotated}", self.view.borrow().len()));
        if session.manual_sort() {
            self.info.add_css_class("manual");
        } else {
            self.info.remove_css_class("manual");
        }
        drop(session);
        self.update_hints();
    }

    /// Keys that matter right now, shown while no message occupies the spot.
    fn update_hints(&self) {
        if self.message_shown.get() {
            return;
        }
        let session = self.session.borrow();
        let in_workspace = session.active() != 0;
        // First, so a narrow window never ellipsizes it away.
        let mut hints: Vec<(&str, &str)> = vec![("?", "keys")];
        if self.map_shown() {
            hints.extend([
                ("drag ←↓↑→", "pan"),
                ("scroll +/-", "zoom"),
                ("click", "photos at dot"),
                ("shift+drag", "photos in box"),
                ("f", "fit"),
                ("g esc", "grid"),
            ]);
            drop(session);
            let markup: Vec<String> = hints
                .iter()
                .map(|(key, what)| format!("<b>{}</b> {what}", glib::markup_escape_text(key)))
                .collect();
            self.message.remove_css_class("error");
            self.message.add_css_class("hints");
            self.message.set_markup(&markup.join("   "));
            return;
        }
        if session.pending_rotations() > 0 {
            hints.push(("ctrl+k", "save rotations"));
        }
        let marked = session.selection().len();
        let count = format!("bin {marked} images");
        let unbin_key;
        if session.has_range() {
            hints.extend([("0-9", count.as_str()), ("same key", "unbin"), ("m", "mark"), ("c", "compare"), ("esc", "end range")]);
        } else if self.view.borrow().is_empty() {
            if session.has_filter() {
                hints.extend([("/", "edit filter"), ("esc", "clear filter")]);
            } else if in_workspace {
                hints.push(("esc", "all images"));
            }
        } else if self.preview.is_comparing() {
            if self.preview.is_actual_size() {
                hints.extend([("drag / shift+←↓↑→", "pan both"), ("z", "fit"), ("←→", "step B"), ("shift+c", "pin A"), ("c esc", "done")]);
            } else {
                hints.extend([("←→", "step B"), ("shift+c", "pin A"), ("z", "1:1 sync"), ("0-9", "bin B"), ("c esc", "done")]);
            }
        } else if self.enlarged.get() {
            if self.preview.is_actual_size() {
                hints.extend([("drag / shift+←↓↑→", "pan"), ("z", "fit"), ("←→", "compare")]);
            } else {
                hints.extend([("←→", "browse"), ("c", "compare"), ("z", "1:1"), ("r", "rotate"), ("0-9", "bin"), ("esc", "back")]);
            }
        } else {
            let binned_view = (1..=WORKSPACES).contains(&session.active());
            hints.push(("0-9", if binned_view { "rebin" } else { "bin" }));
            if let Some(ws) = session.selected().and_then(|id| session.image(id).workspace) {
                unbin_key = bin_label(ws);
                hints.push((unbin_key.as_str(), "unbin"));
            }
            let is_marked = session.selected().is_some_and(|id| session.image(id).mark);
            hints.push(("m", if is_marked { "unmark" } else { "mark" }));
            if session.manual_sort() {
                hints.push(("alt+←→", "reorder"));
            }
            if session.has_filter() {
                hints.extend([("/", "filter"), ("esc", "clear filter"), ("ctrl+k", "actions")]);
            } else if in_workspace {
                hints.extend([("esc", "all"), ("ctrl+k", "actions")]);
            } else {
                let switch = if matches!(*self.source.borrow(), Source::Library) {
                    ("ctrl+o", "folders")
                } else {
                    ("ctrl+l", "library")
                };
                hints.extend([("alt+0-9", "show bin"), switch, ("/", "filter"), ("ctrl+k", "commands")]);
            }
        }
        let markup: Vec<String> = hints
            .iter()
            .map(|(key, what)| format!("<b>{}</b> {what}", glib::markup_escape_text(key)))
            .collect();
        self.message.remove_css_class("error");
        self.message.add_css_class("hints");
        self.message.set_markup(&markup.join("   "));
    }

    /// Transient note on the right of the status line.
    pub fn say(self: &Rc<Self>, text: &str, error: bool) {
        self.message_shown.set(true);
        self.message.remove_css_class("hints");
        self.message.set_label(text);
        if error {
            self.message.add_css_class("error");
        } else {
            self.message.remove_css_class("error");
        }
        let generation = self.message_generation.get() + 1;
        self.message_generation.set(generation);
        let weak = Rc::downgrade(self);
        let linger = Duration::from_secs(if error { 12 } else { 6 });
        glib::timeout_add_local_once(linger, move || {
            if let Some(app) = weak.upgrade() {
                if app.message_generation.get() == generation {
                    app.message_shown.set(false);
                    app.update_hints();
                }
            }
        });
    }

    // ── thumbnails ───────────────────────────────────────────────────────

    fn cell_bound(&self, item: &ImageItem, position: usize) {
        let id = item.id() as usize;
        let session = self.session.borrow();
        if id >= session.images().len() || session.image(id).removed {
            return;
        }
        self.bound.borrow_mut().insert(id);
        if !item.sharp() && !item.failed() {
            let path = session.image(id).path.clone();
            self.thumbs.request(id, path, position, item.texture().is_some());
        }
    }

    /// Tell the workers which grid position is mid-viewport.
    fn update_thumb_focus(&self) {
        let adjustment = self.scroller.vadjustment();
        let upper = adjustment.upper().max(1.0);
        let middle = (adjustment.value() + adjustment.page_size() / 2.0) / upper;
        self.thumbs.set_focus((middle * self.view.borrow().len() as f64) as usize);
    }

    fn cell_unbound(&self, item: &ImageItem) {
        let id = item.id() as usize;
        self.bound.borrow_mut().remove(&id);
        self.thumbs.cancel(id);
    }

    fn thumbnail_ready(&self, Thumbnail { id, texture, sharp, generation }: Thumbnail) {
        if generation != self.thumbs.generation() {
            return;
        }
        if id >= self.items.borrow().len() {
            return;
        }
        let item = &self.item(id);
        let Some(texture) = texture else {
            item.set_failed(true);
            return;
        };
        // Thumbnails come from the file; a pending rotation goes on top.
        let turns = self.session.borrow().image(id).rotation;
        let texture = if turns == 0 { texture } else { crate::quick::rotate(&texture, turns) };
        item.set_turns(turns as u32);
        self.preview.offer_placeholder(id, &texture);
        if item.texture().is_none() {
            self.thumb_order.borrow_mut().push_back(id);
        }
        item.set_texture(Some(texture));
        item.set_sharp(sharp);

        let mut order = self.thumb_order.borrow_mut();
        let mut spared = Vec::new();
        while order.len() + spared.len() > THUMB_CACHE {
            let Some(old) = order.pop_front() else { break };
            if self.bound.borrow().contains(&old) {
                spared.push(old);
            } else if old < self.items.borrow().len() {
                self.item(old).set_texture(gdk::Texture::NONE);
                self.item(old).set_sharp(false);
            }
        }
        order.extend(spared);
    }

    // ── actions ──────────────────────────────────────────────────────────

    /// The pointer is over a thumbnail. If it hasn't moved in the window,
    /// the grid scrolled underneath it — which only counts while the mouse
    /// is in charge, not after the keyboard took over.
    fn pointer_over(self: &Rc<Self>, id: ImageId, at: (f32, f32)) {
        let moved = self.pointer.get().is_none_or(|(x, y)| (x - at.0).abs() + (y - at.1).abs() > 2.0);
        self.pointer.set(Some(at));
        if moved {
            self.hover_paused.set(false);
        }
        if !self.hover_paused.get() {
            self.hover(Some(id));
        }
    }

    /// Keys move the selection; the preview follows it until the mouse moves.
    fn pause_hover(self: &Rc<Self>) {
        self.hover_paused.set(true);
        if self.hovered.take().is_some() && !self.palette.is_open() {
            self.update_preview();
        }
    }

    fn hover(self: &Rc<Self>, id: Option<ImageId>) {
        if self.hovered.replace(id) != id && !self.palette.is_open() {
            self.update_preview();
        }
    }

    /// Columns the grid currently has: the number of distinct x positions
    /// among the cells on screen. (Dividing widths is off by one as soon as
    /// margins add up over many columns.)
    fn columns(&self) -> usize {
        let mut lefts = HashSet::new();
        let mut child = self.grid.first_child();
        while let Some(cell) = child {
            if cell.is_mapped() && cell.width() > 0 {
                if let Some(bounds) = cell.compute_bounds(&self.grid) {
                    lefts.insert(bounds.x().round() as i32);
                }
            }
            child = cell.next_sibling();
        }
        lefts.len().max(1)
    }

    fn select_position(self: &Rc<Self>, position: usize, extend: bool) {
        let id = self.view.borrow().get(position).copied();
        if id.is_none() {
            return;
        }
        {
            let mut session = self.session.borrow_mut();
            if extend {
                if !session.has_range() {
                    session.toggle_range();
                }
            } else {
                session.clear_range();
            }
            session.select(id);
        }
        self.hovered.set(None);
        self.sync();
    }

    // ── map view ─────────────────────────────────────────────────────────

    fn connect_map(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.map.connect_hover(move |id| {
            if let Some(app) = weak.upgrade() {
                app.hover(id);
            }
        });
        let weak = Rc::downgrade(self);
        self.map.connect_pick(move |area, count, place| {
            if let Some(app) = weak.upgrade() {
                app.pick_area(area, count, &place);
            }
        });
    }

    fn map_shown(&self) -> bool {
        self.stack.visible_child_name().as_deref() == Some("map")
    }

    pub(super) fn toggle_map(self: &Rc<Self>) {
        if self.map_shown() {
            self.close_map();
            return;
        }
        self.refresh_map();
        self.stack.set_visible_child_name("map");
        self.map.root.grab_focus();
        self.update_hints();
        if !self.map.has_base_map() {
            self.say("no base map yet: run `omapicd maps pull` (photo dots work without it)", false);
        }
    }

    fn close_map(self: &Rc<Self>) {
        self.stack.set_visible_child_name("grid");
        self.hover(None);
        self.grid.grab_focus();
        self.scroll_to_selected();
        self.update_hints();
    }

    /// Photos of the current view and filter (ignoring its own `near:`/`area:` words) as map dots.
    fn refresh_map(&self) {
        let session = self.session.borrow();
        let ids = session.ids_matching(&session.filter().without_geo());
        let mut points = Vec::new();
        for &id in &ids {
            let Some(meta) = &session.image(id).meta else { continue };
            let Some((lat, lon)) = meta.coords else { continue };
            let place = meta.location.split(',').next().unwrap_or("").trim().to_string();
            points.push(MapPoint { id, lat, lon, place });
        }
        let without = ids.len() - points.len();
        let highlight = session.selected().and_then(|id| session.image(id).meta.as_ref()?.coords);
        drop(session);
        self.map.set_points(points, without);
        self.map.set_highlight(highlight);
    }

    /// A dot or box on the map was picked: filter to it and show the photos.
    fn pick_area(self: &Rc<Self>, area: crate::query::GeoArea, count: usize, place: &str) {
        if count == 0 {
            self.say("no photos in that area", false);
            return;
        }
        let query = self.session.borrow().filter().with_geo(&area);
        self.session.borrow_mut().set_filter(query);
        self.hovered.set(None);
        self.sync();
        self.close_map();
        let what = if count == 1 { "1 photo".to_string() } else { format!("{count} photos") };
        let near = if place.is_empty() { String::new() } else { format!(" around {place}") };
        self.say(&format!("{what}{near} · g back to the map · esc clears"), false);
    }

    /// Keys while the map is shown; `None` lets the normal handler run.
    fn map_key(self: &Rc<Self>, key: gdk::Key) -> Option<()> {
        use gdk::Key;
        match key {
            Key::g | Key::Escape => self.close_map(),
            Key::plus | Key::equal | Key::KP_Add => self.map.zoom_by(2.0, None),
            Key::minus | Key::KP_Subtract => self.map.zoom_by(0.5, None),
            Key::Left => self.map.pan(-0.2, 0.0),
            Key::Right => self.map.pan(0.2, 0.0),
            Key::Up => self.map.pan(0.0, -0.2),
            Key::Down => self.map.pan(0.0, 0.2),
            Key::Home | Key::_0 | Key::f => self.map.fit(),
            Key::Return | Key::KP_Enter => {
                if !self.map.pick_hovered() {
                    self.say("hover a dot first (or click it)", false);
                }
            }
            Key::slash | Key::question | Key::F1 | Key::q => return None,
            _ => {}
        }
        Some(())
    }

    fn clear_filter(self: &Rc<Self>) {
        self.session.borrow_mut().clear_filter();
        self.hovered.set(None);
        self.sync();
    }

    /// Clicking a `@person` or `#tag` under the preview narrows the active filter by it.
    fn add_filter_token(self: &Rc<Self>, token: &str) {
        let next = {
            let session = self.session.borrow();
            let current = session.filter().raw.trim();
            if current.is_empty() {
                token.to_string()
            } else if current.split_whitespace().any(|w| w.eq_ignore_ascii_case(token)) {
                return;
            } else {
                format!("{current} {token}")
            }
        };
        self.session.borrow_mut().set_filter(crate::query::Query::parse(&next));
        self.hovered.set(None);
        self.sync();
    }

    fn navigate(self: &Rc<Self>, columns: isize, rows: isize, extend: bool) {
        let len = self.view.borrow().len();
        if len == 0 {
            return;
        }
        let Some(current) = self.selected_position() else {
            return self.select_position(0, false);
        };
        let mut target = current.saturating_add_signed(columns).min(len - 1);
        if rows != 0 {
            let width = if self.enlarged.get() { 1 } else { self.columns() };
            let step = rows * width as isize;
            let moved = current as isize + step;
            if moved >= 0 && (moved as usize) < len {
                target = moved as usize;
            } else if moved > 0 && current / width < (len - 1) / width {
                target = len - 1; // short last row: land on its last image
            } else if moved < 0 {
                target = 0;
            }
        }
        if target != current || (!extend && self.session.borrow().has_range()) {
            self.select_position(target, extend);
        }
    }

    /// Bin keys toggle: into the bin, or out again if already there.
    fn toggle_bin(self: &Rc<Self>, workspace: u8) {
        let target = self.session.borrow().toggle_target(workspace);
        self.assign(target);
    }

    fn assign(self: &Rc<Self>, workspace: Option<u8>) {
        let marked = self.session.borrow().selection();
        let Some(&last) = marked.last() else { return };
        let after = self.view.borrow().iter().position(|&x| x == last).map(|p| p + 1);
        let next = after.and_then(|p| self.view.borrow().get(p).copied());
        let mut session = self.session.borrow_mut();
        session.assign_selection(workspace);
        // If the images left the view, the next one already slid into place.
        let still_here = session.selected().is_some_and(|id| marked.contains(&id));
        if self.advance.get() && workspace.is_some() && still_here && next.is_some() {
            session.select(next);
        }
        drop(session);
        if marked.len() > 1 {
            let place = workspace.map_or("out of their bins".into(), |w| format!("→ bin {}", bin_label(w)));
            self.say(&format!("{} images {place}", marked.len()), false);
        }
        self.hovered.set(None);
        self.sync();
    }

    /// Session-only, like binning; "Save rotations" writes it to the files.
    fn rotate(self: &Rc<Self>, quarters: i8) {
        let session = self.session.borrow();
        let (jpegs, others): (Vec<ImageId>, Vec<ImageId>) =
            session.selection().into_iter().partition(|&id| crate::cli::is_jpeg(&session.image(id).path));
        drop(session);
        if !others.is_empty() {
            self.say("only JPEGs can be rotated", true);
        }
        if !jpegs.is_empty() {
            self.session.borrow_mut().rotate(&jpegs, quarters);
            self.sync();
        }
    }

    /// A command wrote these rotations to disk: what is on screen is now
    /// simply what the files look like.
    fn rotations_saved(self: &Rc<Self>, ids: &[ImageId]) {
        for &id in ids {
            self.session.borrow_mut().rotation_saved(id);
            self.item(id).set_turns(0);
        }
        self.sync();
    }

    /// A command rewrote these files (or made them disappear): look again.
    fn files_changed(self: &Rc<Self>, ids: &[ImageId]) {
        let vanished: Vec<ImageId> =
            ids.iter().copied().filter(|&id| !self.session.borrow().image(id).path.exists()).collect();
        self.session.borrow_mut().remove(&vanished);
        self.thumb_order.borrow_mut().retain(|id| !ids.contains(id));
        for &id in ids {
            let item = &self.item(id);
            item.set_texture(gdk::Texture::NONE);
            item.set_sharp(false);
            item.set_failed(false);
            self.preview.forget(id);
        }
        if !vanished.is_empty() {
            self.refresh_names();
        }
        self.sync();
        let view = self.view.borrow();
        for &id in ids.iter().filter(|id| self.bound.borrow().contains(id)) {
            if let Some(position) = view.iter().position(|&x| x == id) {
                self.thumbs.request(id, self.session.borrow().image(id).path.clone(), position, false);
            }
        }
    }

    /// On Wayland a clipboard dies with its owner. If ours still holds yanked
    /// paths or a copied image when quitting, `wl-copy` takes over (it stays
    /// behind as a tiny background process until something else is copied).
    fn keep_clipboard(&self) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let Some(yanked) = self.yanked.take().filter(|_| self.window.clipboard().is_local()) else { return };
        let (args, bytes): (&[&str], Vec<u8>) = match yanked {
            Yanked::Text(text) => (&[], text.into_bytes()),
            Yanked::Image { jpeg: Some(jpeg), .. } => (&["--type", "image/jpeg"], jpeg),
            Yanked::Image { jpeg: None, texture } => (&["--type", "image/png"], texture.save_to_png_bytes().to_vec()),
        };
        let child = Command::new("wl-copy")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&bytes);
            }
            let _ = child.wait(); // returns at once: wl-copy forks to serve the clipboard
        }
    }

    /// Image files that appeared in the session's folders (made by a shell
    /// command) join the session, unbinned, at the end.
    pub(super) fn add_images(self: &Rc<Self>, paths: Vec<PathBuf>) -> Vec<ImageId> {
        let known: HashSet<PathBuf> =
            self.session.borrow().images().iter().filter(|e| !e.removed).map(|e| e.path.clone()).collect();
        let new: Vec<_> = paths.into_iter().filter(|p| !known.contains(p)).collect();
        let ids = self.session.borrow_mut().add(new);
        self.items.borrow_mut().extend(ids.iter().map(|&id| ImageItem::new(id)));
        if !ids.is_empty() {
            self.refresh_names();
            self.load_metadata();
            if self.sort_key.get() != SortKey::Input || self.sort_reversed.get() {
                self.apply_sort_key(); // slot them in where the current order wants them
            }
        }
        ids
    }

    /// More images for the running session (palette, or dropped on the
    /// window). They join the view on screen: a bin, the marks, or just all.
    pub(super) fn add_and_show(self: &Rc<Self>, paths: Vec<PathBuf>) -> usize {
        let ids = self.add_images(paths);
        if let Some(&first) = ids.first() {
            let mut session = self.session.borrow_mut();
            session.adopt(&ids); // into the bin (or marks) being looked at
            session.select(Some(first));
        }
        self.hovered.set(None);
        self.sync();
        ids.len()
    }

    fn remember_dir(&self, dir: PathBuf) {
        if !dir.is_dir() {
            return;
        }
        let abs = std::path::absolute(&dir).unwrap_or(dir);
        let mut recent = self.recent_dirs.borrow_mut();
        recent.retain(|d| d != &abs);
        recent.push_front(abs.clone());
        recent.truncate(RECENT_DIRS);
        if let Some(path) = history::recent_folders_path() {
            let _ = history::remember_folder(&path, &abs);
        }
    }

    /// Start a new session in this window. The caller has made sure nothing
    /// is lost that the user wants to keep.
    pub(super) fn open(self: &Rc<Self>, input: Input, source: Source) -> usize {
        let new_dir = input
            .dir
            .clone()
            .or_else(|| input.paths.first().and_then(|p| p.parent().map(PathBuf::from)));
        self.reset_session_widgets();
        let ids = self.session.borrow_mut().replace(input.paths);
        let new_items: Vec<ImageItem> = ids.iter().map(|&id| ImageItem::new(id)).collect();
        self.items.replace(new_items);
        if let Some(&id) = input.select.and_then(|index| ids.get(index)) {
            self.session.borrow_mut().select(Some(id));
        }
        self.finish_open(new_dir, source, true, ids.len())
    }

    /// Start a new session directly from `(path, meta)` rows loaded from SQLite (single pass, no re-query).
    pub(super) fn open_with_meta(
        self: &Rc<Self>,
        entries: Vec<(PathBuf, meta::ImageMeta)>,
        source: Source,
    ) -> usize {
        let new_dir = entries.first().and_then(|(p, _)| p.parent().map(PathBuf::from));
        self.reset_session_widgets();
        let wrapped: Vec<(PathBuf, Option<meta::ImageMeta>)> =
            entries.into_iter().map(|(p, m)| (p, Some(m))).collect();
        let ids = self.session.borrow_mut().replace_with_meta(wrapped);
        let new_items: Vec<ImageItem> = ids.iter().map(|&id| ImageItem::new(id)).collect();
        self.items.replace(new_items);
        self.finish_open(new_dir, source, false, ids.len())
    }

    fn reset_session_widgets(&self) {
        self.thumbs.reset();
        self.preview.reset();
        self.thumb_order.borrow_mut().clear();
        self.bound.borrow_mut().clear();
        self.view.borrow_mut().clear();
        self.last_synced_view.set(0);
        self.syncing.set(true);
        self.store.remove_all();
        self.syncing.set(false);
        for item in self.items.borrow().iter() {
            item.set_texture(gdk::Texture::NONE);
            item.set_sharp(false);
        }
    }

    fn finish_open(
        self: &Rc<Self>,
        new_dir: Option<PathBuf>,
        source: Source,
        fetch_meta: bool,
        count: usize,
    ) -> usize {
        if let Some(dir) = new_dir {
            if matches!(source, Source::Folder { .. }) {
                self.remember_dir(dir.clone());
            }
            self.current_dir.replace(dir);
        }
        self.source.replace(source);
        self.sort_key.set(SortKey::Input);
        self.sort_reversed.set(false);
        if self.enlarged.get() {
            self.toggle_enlarged();
        }
        self.hovered.set(None);
        self.pinned_highlight.replace(None);
        self.refresh_names();
        self.sync();
        if fetch_meta {
            self.load_metadata();
        }
        count
    }

    pub(super) fn current_dir(&self) -> PathBuf {
        self.current_dir.borrow().clone()
    }

    pub(super) fn recent_dirs(&self) -> Vec<PathBuf> {
        self.recent_dirs.borrow().iter().cloned().collect()
    }

    /// Where path prompts start: the active folder (or the selected image's folder).
    pub(super) fn current_folder(&self) -> String {
        let folder = {
            let session = self.session.borrow();
            session
                .selected()
                .and_then(|id| session.image(id).path.parent().map(PathBuf::from))
                .unwrap_or_else(|| self.current_dir.borrow().clone())
        };
        format!("{}/", folder.display().to_string().trim_end_matches('/'))
    }

    /// Files and folders dropped from a file manager join the session — or
    /// become it, if there is none yet.
    fn dropped(self: &Rc<Self>, paths: Vec<PathBuf>) {
        let args: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        let count = if self.session.borrow().len() == 0 {
            let input = crate::cli::resolve(&args, false);
            let source = match &input.dir {
                Some(dir) => Source::Folder { path: dir.clone(), recursive: false },
                None => Source::Files,
            };
            self.open(input, source)
        } else {
            self.add_and_show(crate::cli::expand(&paths, false))
        };
        let text = match count {
            0 => "nothing new among what was dropped".to_string(),
            1 => "1 image added".to_string(),
            n => format!("{n} images added"),
        };
        self.say(&text, count == 0);
    }

    /// Copy paths to the clipboard: the selected image(s), or everything shown.
    pub(super) fn yank(self: &Rc<Self>, everything: bool) {
        let session = self.session.borrow();
        let ids = if everything { self.view.borrow().clone() } else { session.selection() };
        let paths: Vec<String> = ids.iter().map(|&id| session.image(id).path.display().to_string()).collect();
        drop(session);
        if paths.is_empty() {
            return;
        }
        let text = paths.join("\n");
        self.window.clipboard().set_text(&text);
        self.yanked.replace(Some(Yanked::Text(text)));
        let what = if paths.len() == 1 { "path".to_string() } else { format!("{} paths", paths.len()) };
        self.say(&format!("{what} copied to the clipboard"), false);
    }

    /// `Ctrl+C` (1600px default) or palette sized copy: decode with EXIF & pending
    /// rotation, scale to `max_edge` (`i32::MAX` for full resolution), and offer both
    /// `image/jpeg` (compact) and `gdk::Texture` (PNG fallback) on the clipboard.
    pub(super) fn copy_image_resized(self: &Rc<Self>, max_edge: i32) {
        let info = {
            let session = self.session.borrow();
            session.selected().map(|id| {
                let e = session.image(id);
                (e.path.clone(), e.rotation)
            })
        };
        let Some((path, turns)) = info else {
            self.say("no image selected", true);
            return;
        };
        self.say("copying image…", false);
        let app = self.clone();
        glib::spawn_future_local(async move {
            let encoded = gio::spawn_blocking(move || {
                let texture = crate::thumbs::decode(&path, max_edge, turns)?;
                let jpeg = crate::thumbs::encode_jpeg(&texture, EXPORT_JPEG_QUALITY).ok();
                Some((texture, jpeg))
            })
            .await;
            match encoded {
                Ok(Some((texture, jpeg))) => {
                    let (w, h) = (texture.width(), texture.height());
                    let clipboard = app.window.clipboard();
                    if let Some(ref jpeg_bytes) = jpeg {
                        let providers = [
                            gdk::ContentProvider::for_bytes(
                                "image/jpeg",
                                &glib::Bytes::from_owned(jpeg_bytes.clone()),
                            ),
                            gdk::ContentProvider::for_value(&texture.to_value()),
                        ];
                        let union = gdk::ContentProvider::new_union(&providers);
                        let _ = clipboard.set_content(Some(&union));
                    } else {
                        clipboard.set_texture(&texture);
                    }
                    let size_note = jpeg
                        .as_ref()
                        .map(|b| format!(" ({})", format_bytes(b.len() as u64)))
                        .unwrap_or_default();
                    app.yanked.replace(Some(Yanked::Image { jpeg, texture }));
                    app.say(&format!("copied {w}×{h} to clipboard{size_note}"), false);
                }
                _ => app.say("could not decode image for clipboard", true),
            }
        });
    }

    /// `m`: the one non-exclusive set, on top of whatever bin an image is in.
    fn toggle_mark(self: &Rc<Self>) {
        let marked = self.session.borrow().selection();
        let Some(&last) = marked.last() else { return };
        let will_mark = !marked.iter().all(|&id| self.session.borrow().image(id).mark);
        let after = self.view.borrow().iter().position(|&x| x == last).map(|p| p + 1);
        let next = after.and_then(|p| self.view.borrow().get(p).copied());
        let mut session = self.session.borrow_mut();
        session.toggle_mark();
        let still_here = session.selected().is_some_and(|id| marked.contains(&id));
        if self.advance.get() && will_mark && still_here && next.is_some() {
            session.select(next);
        }
        drop(session);
        self.hovered.set(None);
        self.sync();
    }

    /// `Ctrl+A`: select everything in the active view as a range.
    fn select_all(self: &Rc<Self>) {
        let view = self.view.borrow();
        let (Some(&first), Some(&last)) = (view.first(), view.last()) else { return };
        let count = view.len();
        drop(view);
        self.session.borrow_mut().select_range(first, last);
        self.hovered.set(None);
        self.sync();
        if count > 1 {
            self.say(&format!("{count} images selected"), false);
        }
    }

    pub(super) fn toggle_advance(self: &Rc<Self>) {
        let on = !self.advance.get();
        self.advance.set(on);
        self.update_status();
        self.say(if on { "auto-advance on" } else { "auto-advance off" }, false);
    }

    fn show_workspace(self: &Rc<Self>, view: u8) {
        let mut session = self.session.borrow_mut();
        let next = if view != 0 && session.active() == view { 0 } else { view };
        session.set_active(next);
        drop(session);
        self.hovered.set(None);
        self.sync();
    }

    fn undo(self: &Rc<Self>, redo: bool) {
        let mut session = self.session.borrow_mut();
        let changed = if redo { session.redo() } else { session.undo() };
        drop(session);
        self.hovered.set(None);
        if changed {
            self.sync();
        }
        let what = if redo { "redo" } else { "undo" };
        self.say(if changed { what } else { "nothing to take back" }, false);
    }

    /// Cycle what unsorted views are ordered by. Reads files, so off-thread.
    pub(super) fn cycle_sort_key(self: &Rc<Self>) {
        self.sort_key.set(self.sort_key.get().next());
        self.apply_sort_key();
    }

    /// Reverse the current unsorted order (e.g. newest or largest first).
    pub(super) fn toggle_sort_reverse(self: &Rc<Self>) {
        self.sort_reversed.set(!self.sort_reversed.get());
        self.apply_sort_key();
    }

    /// (Re-)establish the natural order for the current sort key and direction.
    fn apply_sort_key(self: &Rc<Self>) {
        let key = self.sort_key.get();
        let reversed = self.sort_reversed.get();
        // Fast in-memory paths: never `stat()` 30k files when SQLite already gave us `mtime` or input order.
        if key == SortKey::Input {
            let len = self.session.borrow().images().len();
            let mut order: Vec<usize> = (0..len).collect();
            if reversed {
                order.reverse();
            }
            self.session.borrow_mut().set_natural_order(order);
            self.sync();
            return;
        }
        if key == SortKey::Modified {
            let cached_mtimes: Option<Vec<i64>> = {
                let s = self.session.borrow();
                let imgs = s.images();
                let have_all = !imgs.is_empty() && imgs.iter().all(|e| e.meta.as_ref().and_then(|m| m.mtime).is_some());
                have_all.then(|| imgs.iter().map(|e| e.meta.as_ref().and_then(|m| m.mtime).unwrap_or(0)).collect())
            };
            if let Some(mtimes) = cached_mtimes {
                let mut order: Vec<usize> = (0..mtimes.len()).collect();
                order.sort_by_key(|&i| mtimes[i]);
                if reversed {
                    order.reverse();
                }
                self.session.borrow_mut().set_natural_order(order);
                self.sync();
                return;
            }
        }
        let generation = self.thumbs.generation();
        let paths: Vec<PathBuf> = self.session.borrow().images().iter().map(|e| e.path.clone()).collect();
        if paths.len() > 2000 && matches!(key, SortKey::Taken | SortKey::Modified | SortKey::Size) {
            self.say(&format!("sorting {} images {}…", paths.len(), key.label()), false);
        }
        let app = self.clone();
        glib::spawn_future_local(async move {
            let Ok(mut order) = gio::spawn_blocking(move || crate::cli::order(&paths, key)).await else { return };
            if app.thumbs.generation() != generation {
                return;
            }
            if app.sort_key.get() == key && app.sort_reversed.get() == reversed {
                if reversed {
                    order.reverse();
                }
                app.session.borrow_mut().set_natural_order(order);
                app.sync();
                if app.session.borrow().manual_sort() {
                    let dir = if reversed { " ↓" } else { "" };
                    app.say(&format!("other views are now {}{dir}; this one is arranged by hand", key.label()), false);
                }
            }
        });
    }

    pub(super) fn toggle_sort(self: &Rc<Self>) {
        self.session.borrow_mut().toggle_manual_sort();
        self.sync();
        let manual = self.session.borrow().manual_sort();
        self.say(if manual { "manual order on (Alt+←/→ or drag)" } else { "automatic sort restored" }, false);
    }

    fn move_selected(self: &Rc<Self>, delta: isize) {
        self.session.borrow_mut().clear_range();
        if self.session.borrow_mut().move_selected(delta) {
            self.sync();
        }
    }

    fn reorder_by_drop(self: &Rc<Self>, dragged: ImageId, target: ImageId) {
        let Some(position) = self.view.borrow().iter().position(|&x| x == target) else { return };
        let mut session = self.session.borrow_mut();
        session.clear_range();
        session.move_to(dragged, position);
        session.select(Some(dragged));
        drop(session);
        self.hovered.set(None);
        self.sync();
    }

    fn register_cell(&self, frame: &gtk::AspectFrame, name: &gtk::Label) {
        frame.set_size_request(self.cell_size.get(), self.cell_size.get());
        name.set_visible(self.show_names.get());
        self.cells.borrow_mut().push((frame.downgrade(), name.downgrade()));
    }

    /// Bring every cell built so far in line with size and name settings.
    fn restyle_cells(&self) {
        let (size, names) = (self.cell_size.get(), self.show_names.get());
        self.cells.borrow_mut().retain(|(frame, name)| {
            let Some((frame, name)) = frame.upgrade().zip(name.upgrade()) else { return false };
            frame.set_size_request(size, size);
            name.set_visible(names);
            true
        });
    }

    pub(super) fn toggle_names(self: &Rc<Self>) {
        let on = !self.show_names.get();
        self.show_names.set(on);
        self.restyle_cells();
        self.say(if on { "filenames shown" } else { "filenames hidden" }, false);
    }

    /// `+` / `-`: step through the cell sizes.
    fn resize_cells(self: &Rc<Self>, step: isize) {
        let sizes = grid::CELLS;
        let current = sizes.iter().position(|&s| s == self.cell_size.get()).unwrap_or(0);
        let size = sizes[current.saturating_add_signed(step).min(sizes.len() - 1)];
        if size == self.cell_size.get() {
            return;
        }
        self.cell_size.set(size);
        self.restyle_cells();
        if size > self.decoded_for.get() {
            // What is loaded was decoded for smaller cells: keep it as a
            // stand-in and fetch sharper versions of what is on screen.
            self.decoded_for.set(size);
            self.thumbs.set_size(size * self.scale);
            self.items.borrow().iter().for_each(|item| item.set_sharp(false));
            let (session, view) = (self.session.borrow(), self.view.borrow());
            for &id in self.bound.borrow().iter() {
                if let Some(position) = view.iter().position(|&x| x == id) {
                    let standin = self.item(id).texture().is_some();
                    self.thumbs.request(id, session.image(id).path.clone(), position, standin);
                }
            }
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(app) = weak.upgrade() {
                app.scroll_to_selected();
            }
        });
    }

    // ── 2-up compare mode ────────────────────────────────────────────────

    fn pin_as_compare(self: &Rc<Self>, id: ImageId) {
        let shot = {
            let session = self.session.borrow();
            let entry = session.image(id);
            Shot {
                id,
                path: entry.path.clone(),
                label: self.display_name_of(&entry.path),
                meta: entry.meta.clone(),
                turns: entry.rotation,
            }
        };
        self.preview.set_compare(Some(shot), self.item(id).texture());
    }

    /// `c`: toggle 2-up compare mode. Uses range ends if a range is active,
    /// otherwise pins the selected image as A and steps B to the next image.
    fn toggle_compare(self: &Rc<Self>) {
        if self.preview.is_comparing() {
            self.exit_compare();
            return;
        }
        let (selected, anchor) = {
            let s = self.session.borrow();
            (s.selected(), s.anchor())
        };
        let Some(selected) = selected else { return };
        self.compare_was_enlarged.set(self.enlarged.get());

        if let Some(anchor) = anchor.filter(|&a| a != selected) {
            self.session.borrow_mut().clear_range();
            self.pin_as_compare(anchor);
        } else {
            self.pin_as_compare(selected);
            // Step B to the neighbour so you immediately see two different frames.
            let next = {
                let view = self.view.borrow();
                view.iter()
                    .position(|&x| x == selected)
                    .and_then(|pos| view.get(pos + 1).or_else(|| pos.checked_sub(1).and_then(|p| view.get(p))))
                    .copied()
            };
            if let Some(next) = next {
                self.session.borrow_mut().select(Some(next));
            }
        }
        if !self.enlarged.get() {
            self.toggle_enlarged();
        }
        self.hovered.set(None);
        self.sync();
    }

    /// `C`: re-pin the currently selected image as the A reference.
    fn repin_compare(self: &Rc<Self>) {
        let Some(selected) = self.session.borrow().selected() else { return };
        if !self.preview.is_comparing() {
            self.compare_was_enlarged.set(self.enlarged.get());
            if !self.enlarged.get() {
                self.toggle_enlarged();
            }
        }
        self.pin_as_compare(selected);
        self.update_hints();
        self.say("pinned as A", false);
    }

    fn exit_compare(self: &Rc<Self>) {
        self.preview.set_compare(None, None);
        if self.enlarged.get() && !self.compare_was_enlarged.get() {
            self.toggle_enlarged();
        } else {
            self.update_hints();
        }
    }

    /// `z`: actual pixels ↔ fit, enlarging the preview first if need be.
    fn toggle_actual_size(self: &Rc<Self>) {
        if self.preview.is_actual_size() {
            self.preview.fit();
        } else {
            if !self.enlarged.get() {
                self.toggle_enlarged();
            }
            self.preview.actual_size();
        }
        self.update_hints();
    }

    fn toggle_enlarged(self: &Rc<Self>) {
        let enlarged = !self.enlarged.get();
        self.enlarged.set(enlarged);
        self.scroller.set_visible(!enlarged);
        if enlarged {
            self.preview.root.add_css_class("enlarged");
        } else {
            self.preview.root.remove_css_class("enlarged");
            self.preview.set_compare(None, None);
            self.preview.fit();
            self.grid.grab_focus();
        }
        self.hovered.set(None);
        self.update_preview();
        self.update_hints();
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(app) = weak.upgrade() {
                app.scroll_to_selected();
            }
        });
    }

    fn key(self: &Rc<Self>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        if self.palette.is_open() {
            let focused_here = GtkWindowExt::focus(&self.window)
                .is_some_and(|w| w == self.palette.root || w.is_ancestor(&self.palette.root));
            if !focused_here {
                self.palette.focus();
                return self.palette.handle_key(key, state);
            }
            return glib::Propagation::Proceed;
        }
        if self.people.is_open() {
            let focused_here = GtkWindowExt::focus(&self.window)
                .is_some_and(|w| w == self.people.root || w.is_ancestor(&self.people.root));
            if !focused_here {
                self.people.focus();
                return self.people.handle_key(key, state);
            }
            return glib::Propagation::Proceed;
        }
        let handled = self.handle_key(key, state);
        if handled == glib::Propagation::Stop {
            self.pause_hover();
        }
        handled
    }

    fn request_quit(self: &Rc<Self>) {
        if self.print_mode {
            self.window.close();
        } else {
            glib::spawn_future_local(commands::confirm_quit(self.clone()));
        }
    }

    fn handle_key(self: &Rc<Self>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        use gdk::Key;
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let panning = self.preview.is_actual_size();
        let digit = key.to_unicode().and_then(|c| c.to_digit(10)).map(|d| d as u8);

        if self.map_shown() && !ctrl && !alt && self.map_key(key).is_some() {
            return glib::Propagation::Stop;
        }
        match (key, digit) {
            // ── Alt+ : views & manual reorder ───────────────────────────
            (_, Some(d)) if alt && !ctrl => self.show_workspace(if d == 0 { 10 } else { d }),
            (Key::m | Key::M, _) if alt && !ctrl => self.show_workspace(MARKED),
            (Key::u | Key::U, _) if alt && !ctrl => self.show_workspace(UNBINNED),
            (Key::Left, _) if alt && !ctrl => self.move_selected(-1),
            (Key::Right, _) if alt && !ctrl => self.move_selected(1),

            // ── Ctrl+ : desktop standard app/file/search/edit/clipboard ─
            (Key::a | Key::A, _) if ctrl && !alt => self.select_all(),
            (Key::c | Key::C, _) if ctrl && shift && !alt => self.yank(false),
            (Key::c | Key::C, _) if ctrl && !alt => self.copy_image_resized(CLIPBOARD_MAX_EDGE),
            (Key::e | Key::E, _) if ctrl && !alt => {
                glib::spawn_future_local(commands::run_export_jpeg(self.clone()));
            }
            (Key::f | Key::F, _) if ctrl && !alt => {
                glib::spawn_future_local(commands::run_filter(self.clone(), false));
            }
            (Key::k | Key::K, _) if ctrl && !alt => self.palette.open_commands(),
            (Key::l | Key::L, _) if ctrl && !alt => {
                glib::spawn_future_local(commands::run_open_library(self.clone()));
            }
            (Key::o | Key::O, _) if ctrl && shift && !alt => {
                glib::spawn_future_local(commands::run_add(self.clone()));
            }
            (Key::o | Key::O, _) if ctrl && !alt => {
                glib::spawn_future_local(commands::run_open(self.clone()));
            }
            (Key::q | Key::Q, _) if ctrl && !alt => self.request_quit(),
            (Key::z | Key::Z, _) if ctrl && shift && !alt => self.undo(true),
            (Key::y | Key::Y, _) if ctrl && !alt => self.undo(true),
            (Key::z | Key::Z, _) if ctrl && !alt => self.undo(false),
            _ if ctrl || alt => return glib::Propagation::Proceed,

            // ── Unmodified : fast 1-hand culling, viewing & navigation ──
            (_, Some(d)) => self.toggle_bin(if d == 0 { 10 } else { d }),
            (Key::slash, _) => {
                glib::spawn_future_local(commands::run_filter(self.clone(), false));
            }
            (Key::p | Key::P, _) => {
                glib::spawn_future_local(commands::run_name_people(self.clone()));
            }
            (Key::e, _) => {
                glib::spawn_future_local(commands::run_edit_caption(self.clone()));
            }
            (Key::f, _) => {
                glib::spawn_future_local(commands::run_fix_faces(self.clone()));
            }
            (Key::g, _) => self.toggle_map(),
            (Key::bracketleft, _) => {
                glib::spawn_future_local(commands::step_sibling(self.clone(), false));
            }
            (Key::bracketright, _) => {
                glib::spawn_future_local(commands::step_sibling(self.clone(), true));
            }
            (Key::F1 | Key::question, _) => self.palette.open_help(),
            (Key::q, _) => self.request_quit(),
            (Key::c, _) => self.toggle_compare(),
            (Key::C, _) => self.repin_compare(),
            (Key::r, _) => self.rotate(1),
            (Key::R, _) => self.rotate(-1),
            (Key::Delete | Key::KP_Delete, _) => {
                glib::spawn_future_local(commands::run_trash_selected(self.clone()));
            }
            (Key::m, _) => self.toggle_mark(),
            (Key::plus | Key::equal | Key::KP_Add, _) => self.resize_cells(1),
            (Key::minus | Key::KP_Subtract, _) => self.resize_cells(-1),
            (Key::i, _) => self.preview.toggle_info(),
            (Key::b, _) => {
                let on = self.preview.toggle_faces();
                self.say(if on { "face boxes on" } else { "face boxes off" }, false);
            }
            (Key::z, _) => self.toggle_actual_size(),
            (Key::Return | Key::KP_Enter | Key::space, _) => self.toggle_enlarged(),

            // ── Arrows / Home / End / PageUp / PageDown ─────────────────
            // At 1:1 zoom, Shift+Arrows pan; in grid, Shift+Arrows extend range selection.
            (Key::Left, _) if shift && panning => self.preview.pan(-0.25, 0.0),
            (Key::Right, _) if shift && panning => self.preview.pan(0.25, 0.0),
            (Key::Up, _) if shift && panning => self.preview.pan(0.0, -0.25),
            (Key::Down, _) if shift && panning => self.preview.pan(0.0, 0.25),
            (Key::Left, _) => self.navigate(-1, 0, shift && !self.enlarged.get()),
            (Key::Right, _) => self.navigate(1, 0, shift && !self.enlarged.get()),
            (Key::Up, _) => self.navigate(0, -1, shift && !self.enlarged.get()),
            (Key::Down, _) => self.navigate(0, 1, shift && !self.enlarged.get()),
            (Key::Page_Up, _) => self.navigate(0, -5, shift && !self.enlarged.get()),
            (Key::Page_Down, _) => self.navigate(0, 5, shift && !self.enlarged.get()),
            (Key::Home, _) => self.select_position(0, shift && !self.enlarged.get()),
            (Key::End, _) => {
                let len = self.view.borrow().len();
                self.select_position(len.saturating_sub(1), shift && !self.enlarged.get());
            }

            // ── Esc : peel back one layer at a time ─────────────────────
            (Key::Escape, _) if self.session.borrow().has_range() => {
                self.session.borrow_mut().clear_range();
                self.sync();
            }
            (Key::Escape, _) if self.preview.is_actual_size() => self.toggle_actual_size(),
            (Key::Escape, _) if self.preview.is_comparing() => self.exit_compare(),
            (Key::Escape, _) if self.enlarged.get() => self.toggle_enlarged(),
            (Key::Escape, _) if self.session.borrow().has_filter() => self.clear_filter(),
            (Key::Escape, _) if self.session.borrow().active() != 0 => self.show_workspace(0),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    // ── for commands ─────────────────────────────────────────────────────

    /// Paths of the images on screen, in display order.
    fn visible_files(&self) -> Vec<(ImageId, PathBuf)> {
        let session = self.session.borrow();
        self.view.borrow().iter().map(|&id| (id, session.image(id).path.clone())).collect()
    }

    /// Currently selected image (or selected range), in display order.
    fn selected_files(&self) -> Vec<(ImageId, PathBuf)> {
        let session = self.session.borrow();
        session.selection().into_iter().map(|id| (id, session.image(id).path.clone())).collect()
    }

    fn base_view_name(&self) -> String {
        match self.session.borrow().active() {
            0 => "all images".into(),
            UNBINNED => "unbinned images".into(),
            MARKED => "marked images".into(),
            n => format!("workspace {}", bin_label(n)),
        }
    }

    fn view_name(&self) -> String {
        let base = self.base_view_name();
        let session = self.session.borrow();
        if session.has_filter() {
            format!("{base} (filter: {})", session.filter().raw)
        } else {
            base
        }
    }

    fn selected_name(&self) -> Option<String> {
        let session = self.session.borrow();
        session.selected().map(|id| file_name(&session.image(id).path))
    }
}

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", (bytes + 512) / 1024)
    }
}
