//! The one floating surface of the app: command list, text prompts,
//! confirmations, directory navigator, faceted live filter, and shortcut sheet
//! all appear in the same centred box over the grid.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use crate::meta::Facet;
use crate::{cli, fsops, query};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Closed,
    Commands,
    Prompt { complete_dirs: bool },
    /// Single-keypress yes/no confirmation without a text box.
    Confirm { default: bool },
    /// Interactive directory browser with live filtering and subfolder summaries.
    Dir { allow_recursive: bool },
    /// A prompt with a list of lines to pick from: history, suggestions, or presets.
    Pick { immediate: bool },
    /// Live boolean filter with co-occurring `@person` / `#tag` facet completion.
    Filter,
    Help,
}

#[derive(Clone, Copy, PartialEq)]
enum DirRowKind {
    Parent,
    Subdir,
    QuickJump,
}

struct DirRow {
    label: String,
    path: PathBuf,
    kind: DirRowKind,
    note: String,
}

/// Result of `Palette::ask_dir`.
pub struct DirChoice {
    pub path: String,
    pub recursive: bool,
}

/// Live feedback returned by the filter callback on every edit.
pub struct FilterSnapshot {
    pub title: String,
    pub facets: Vec<Facet>,
}

const FILTER_SYNTAX: &str = "space = AND · , | = OR · - = NOT · @person · #tag #solo #duo · loc: · 22-26 · 04.26-03.27 · january";

pub struct Palette {
    /// Full-window transparent modal backdrop added to the `gtk::Overlay`.
    pub root: gtk::Box,
    card: gtk::Box,
    title: gtk::Label,
    entry: gtk::Entry,
    list_scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    help: gtk::Box,
    /// What a confirmation is about to do, or syntax help for prompts.
    detail: gtk::Label,
    hint: gtk::Label,
    mode: Cell<Mode>,
    commands: Vec<&'static str>,
    /// Indices into `commands` / `offers` currently listed.
    filtered: RefCell<Vec<usize>>,
    /// Lines offered in `Pick` mode: (text, note).
    offers: RefCell<Vec<(String, String)>>,
    /// Facet tokens currently listed in `Filter` mode (formatted as `@name` / `#tag`).
    filter_tokens: RefCell<Vec<String>>,
    /// Cached facets from the last grid filter pass so autocomplete stays instant during the 500ms grace period.
    last_facets: RefCell<Vec<Facet>>,
    on_filter_change: RefCell<Option<Box<dyn Fn(&str) -> FilterSnapshot>>>,
    /// Rows currently displayed in `Dir` mode.
    dir_rows: RefCell<Vec<DirRow>>,
    /// Recent directories offered as quick jumps in `Dir` mode.
    dir_recent: RefCell<Vec<PathBuf>>,
    /// Note labels for `dir_rows`, updated asynchronously with image/dir counts.
    dir_note_labels: RefCell<Vec<gtk::Label>>,
    dir_generation: Cell<u64>,
    /// Debounce counter for live `Mode::Filter` edits so typing fast stays smooth on 30k+ libraries.
    filter_generation: Cell<u64>,
    /// Text-prompt / filter reply channel.
    reply: RefCell<Option<async_channel::Sender<Option<String>>>>,
    /// Directory-navigator reply channel.
    dir_reply: RefCell<Option<async_channel::Sender<Option<DirChoice>>>>,
    on_command: RefCell<Option<Box<dyn Fn(usize)>>>,
    focus_return: RefCell<Option<gtk::Widget>>,
}

impl Palette {
    pub fn new(commands: Vec<&'static str>, help_columns: (&str, &str)) -> Rc<Self> {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Fill)
            .hexpand(true)
            .vexpand(true)
            .visible(false)
            .build();
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .margin_top(40)
            .width_request(660)
            .focusable(true)
            .css_classes(["palette"])
            .build();
        let title = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["palette-title"]).build();
        let entry = gtk::Entry::builder().has_frame(false).css_classes(["palette-entry"]).build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["palette-list"])
            .build();
        let list_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(360)
            .propagate_natural_height(true)
            .focusable(false)
            .child(&list)
            .build();
        let help = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(28)
            .css_classes(["palette-help"])
            .build();
        for col in [help_columns.0, help_columns.1] {
            let label = gtk::Label::builder().xalign(0.0).yalign(0.0).use_markup(true).build();
            label.set_markup(col);
            help.append(&label);
        }
        let hint = gtk::Label::builder().xalign(0.0).css_classes(["palette-hint"]).build();
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .css_classes(["palette-detail"])
            .build();
        let parts: [&gtk::Widget; 6] = [
            title.upcast_ref(),
            detail.upcast_ref(),
            entry.upcast_ref(),
            list_scroller.upcast_ref(),
            help.upcast_ref(),
            hint.upcast_ref(),
        ];
        for w in parts {
            card.append(w);
        }
        root.append(&card);

        let palette = Rc::new(Palette {
            root,
            card,
            title,
            entry,
            list_scroller,
            list,
            help,
            detail,
            hint,
            mode: Cell::new(Mode::Closed),
            commands,
            filtered: RefCell::default(),
            offers: RefCell::default(),
            filter_tokens: RefCell::default(),
            last_facets: RefCell::default(),
            on_filter_change: RefCell::default(),
            dir_rows: RefCell::default(),
            dir_recent: RefCell::default(),
            dir_note_labels: RefCell::default(),
            dir_generation: Cell::new(0),
            filter_generation: Cell::new(0),
            reply: RefCell::default(),
            dir_reply: RefCell::default(),
            on_command: RefCell::default(),
            focus_return: RefCell::default(),
        });

        let weak = Rc::downgrade(&palette);
        palette.entry.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                match p.mode.get() {
                    Mode::Commands | Mode::Pick { .. } => p.refilter(),
                    Mode::Dir { .. } => p.refresh_dirs(),
                    Mode::Filter => p.schedule_refresh_filter(),
                    _ => {}
                }
            }
        });
        let weak = Rc::downgrade(&palette);
        palette.entry.connect_activate(move |_| {
            if let Some(p) = weak.upgrade() {
                p.accept(false);
            }
        });
        let weak = Rc::downgrade(&palette);
        palette.list.connect_row_activated(move |_, _| {
            if let Some(p) = weak.upgrade() {
                if p.mode.get() == Mode::Filter {
                    p.complete_facet(false);
                } else {
                    p.accept(false);
                }
            }
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&palette);
        keys.connect_key_pressed(move |_, key, _, state| {
            weak.upgrade().map_or(glib::Propagation::Proceed, |p| p.key(key, state))
        });
        palette.root.add_controller(keys);

        // Full-window backdrop catches clicks outside the card (or anywhere in Help)
        // so clicks never leak to the grid or steal focus and soft-lock the overlay.
        let click = gtk::GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        click.set_button(0);
        let weak = Rc::downgrade(&palette);
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(p) = weak.upgrade() else { return };
            if !p.is_open() {
                return;
            }
            let in_card = p.card.compute_bounds(&p.root).is_some_and(|b| {
                b.contains_point(&gtk::graphene::Point::new(x as f32, y as f32))
            });
            if p.mode.get() == Mode::Help || !in_card {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if p.mode.get() == Mode::Filter {
                    p.accept(false);
                } else {
                    p.close();
                }
            }
        });
        palette.root.add_controller(click);
        palette
    }

    pub fn set_focus_return(&self, widget: &impl IsA<gtk::Widget>) {
        self.focus_return.replace(Some(widget.clone().upcast()));
    }

    pub fn connect_command(&self, f: impl Fn(usize) + 'static) {
        self.on_command.replace(Some(Box::new(f)));
    }

    pub fn is_open(&self) -> bool {
        self.mode.get() != Mode::Closed
    }

    pub fn focus(&self) {
        let has_entry = !matches!(self.mode.get(), Mode::Closed | Mode::Help | Mode::Confirm { .. });
        if has_entry {
            self.entry.grab_focus();
            self.entry.set_position(-1);
        } else {
            self.card.grab_focus();
        }
    }

    pub fn handle_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        self.key(key, state)
    }

    pub fn open_commands(&self) {
        self.show(Mode::Commands, "", "");
        self.refilter();
    }

    pub fn open_help(&self) {
        self.show(Mode::Help, "keys", "");
        self.card.grab_focus();
    }

    /// Ask for a line of text. Resolves to `None` when cancelled.
    pub async fn ask(&self, title: &str, initial: &str, complete_dirs: bool) -> Option<String> {
        self.ask_about(title, "", initial, complete_dirs).await
    }

    /// Like `ask`, with `detail` lines under the title.
    pub async fn ask_about(&self, title: &str, detail: &str, initial: &str, complete_dirs: bool) -> Option<String> {
        let (tx, rx) = async_channel::bounded(1);
        self.reply.replace(Some(tx)); // dropping an older sender cancels that prompt
        self.show(Mode::Prompt { complete_dirs }, title, initial);
        self.detail.set_label(detail);
        self.detail.set_visible(!detail.is_empty());
        rx.recv().await.ok().flatten()
    }

    /// Interactive directory navigator: browse subfolders, filter live, see image counts.
    pub async fn ask_dir(
        self: &Rc<Self>,
        title: &str,
        initial: &str,
        recent: Vec<PathBuf>,
        allow_recursive: bool,
    ) -> Option<DirChoice> {
        let (tx, rx) = async_channel::bounded(1);
        self.dir_reply.replace(Some(tx));
        self.dir_recent.replace(recent);
        self.show(Mode::Dir { allow_recursive }, title, initial);
        self.refresh_dirs();
        rx.recv().await.ok().flatten()
    }

    /// Live boolean filter prompt with co-occurring `@person` / `#tag` facet completion.
    pub async fn ask_filter(
        &self,
        initial: &str,
        on_change: impl Fn(&str) -> FilterSnapshot + 'static,
    ) -> Option<String> {
        let (tx, rx) = async_channel::bounded(1);
        self.reply.replace(Some(tx));
        self.on_filter_change.replace(Some(Box::new(on_change)));
        self.show(Mode::Filter, "", initial);
        self.detail.set_label(FILTER_SYNTAX);
        self.detail.set_visible(true);
        self.refresh_filter();
        rx.recv().await.ok().flatten()
    }

    /// Ask for a line, offering `offers` (text, note) underneath: typing
    /// narrows them down, picking one puts it into the entry for editing.
    pub async fn ask_with_offers(&self, title: &str, detail: &str, offers: Vec<(String, String)>) -> Option<String> {
        self.ask_pick(title, detail, offers, false).await
    }

    /// Ask for a value with selectable presets (`offers`): picking a row with
    /// Enter or click submits immediately, or type any custom value and press Enter.
    pub async fn ask_choice(&self, title: &str, detail: &str, offers: Vec<(String, String)>) -> Option<String> {
        self.ask_pick(title, detail, offers, true).await
    }

    async fn ask_pick(
        &self,
        title: &str,
        detail: &str,
        offers: Vec<(String, String)>,
        immediate: bool,
    ) -> Option<String> {
        let (tx, rx) = async_channel::bounded(1);
        self.reply.replace(Some(tx));
        self.offers.replace(offers);
        self.show(Mode::Pick { immediate }, title, "");
        self.detail.set_label(detail);
        self.detail.set_visible(!detail.is_empty());
        self.refilter();
        rx.recv().await.ok().flatten()
    }

    /// Single-keypress yes/no question; `Enter` picks `default`.
    pub async fn ask_yes_no(&self, question: &str, default: bool) -> Option<bool> {
        self.confirm(question, "", default).await
    }

    /// Single-keypress yes/no with `detail` lines spelling out what would happen.
    pub async fn confirm(&self, question: &str, detail: &str, default: bool) -> Option<bool> {
        let (tx, rx) = async_channel::bounded(1);
        self.reply.replace(Some(tx));
        let choices = if default { "[Y/n]" } else { "[y/N]" };
        self.show(Mode::Confirm { default }, &format!("{question} {choices}"), "");
        self.detail.set_label(detail);
        self.detail.set_visible(!detail.is_empty());
        self.card.grab_focus();
        let answer = rx.recv().await.ok().flatten()?;
        Some(answer == "y")
    }

    fn show(&self, mode: Mode, title: &str, text: &str) {
        self.mode.set(mode);
        self.title.set_label(title);
        self.title.set_visible(!title.is_empty());
        let has_entry = !matches!(mode, Mode::Help | Mode::Confirm { .. });
        let has_list = matches!(mode, Mode::Commands | Mode::Pick { .. } | Mode::Dir { .. } | Mode::Filter);
        self.entry.set_visible(has_entry);
        self.list_scroller.set_visible(has_list);
        self.help.set_visible(mode == Mode::Help);
        self.card.set_width_request(if mode == Mode::Help { -1 } else { 660 });
        self.detail.set_visible(false);
        self.hint.set_label(match mode {
            Mode::Prompt { complete_dirs: true } => "enter accept · tab complete · esc cancel",
            Mode::Prompt { .. } => "enter accept · esc cancel",
            Mode::Confirm { default: true } => "y / enter yes · n / esc no",
            Mode::Confirm { default: false } => "y yes · n / esc no",
            Mode::Dir { allow_recursive: true } => {
                "↑↓ browse · →/tab enter dir · shift+tab up · enter open · shift+enter recursive · esc cancel"
            }
            Mode::Dir { allow_recursive: false } => {
                "↑↓ browse · →/tab enter dir · shift+tab up · enter accept · esc cancel"
            }
            Mode::Pick { immediate: true } => "↑↓ pick preset · or type px · enter accept · esc cancel",
            Mode::Pick { immediate: false } => "↑↓ pick a line to edit · enter run · esc cancel",
            Mode::Filter => "↑↓ facets · tab AND · shift+tab OR · enter apply · esc cancel",
            Mode::Help => "any key or click to close · Ctrl+K → Open full manual (browser)",
            _ => "",
        });
        self.hint.set_visible(!self.hint.label().is_empty());
        self.entry.set_placeholder_text(match mode {
            Mode::Commands => Some("command"),
            Mode::Filter => Some("@person #tag keyword…"),
            _ => None,
        });
        self.entry.set_text(text);
        self.root.set_visible(true);
        if has_entry {
            self.entry.grab_focus();
            self.entry.set_position(-1);
        }
    }

    pub fn close(&self) {
        self.mode.set(Mode::Closed);
        self.dir_generation.set(self.dir_generation.get() + 1);
        self.filter_generation.set(self.filter_generation.get() + 1);
        self.reply.take();
        self.dir_reply.take();
        self.on_filter_change.take();
        self.last_facets.borrow_mut().clear();
        self.root.set_visible(false);
        if let Some(w) = &*self.focus_return.borrow() {
            w.grab_focus();
        }
    }

    fn refilter(&self) {
        const OFFERED: usize = 12;
        let query = self.entry.text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let matches = |text: &str| {
            let text = text.to_lowercase();
            words.iter().all(|w| text.contains(w))
        };
        self.list.remove_all();
        let filtered: Vec<usize> = match self.mode.get() {
            Mode::Pick { .. } => {
                let offers = self.offers.borrow();
                let shown: Vec<usize> = (0..offers.len())
                    .filter(|&i| matches(&format!("{} {}", offers[i].0, offers[i].1)) && offers[i].0 != self.entry.text())
                    .take(OFFERED)
                    .collect();
                for &i in &shown {
                    self.append_note_row(&offers[i].0, &offers[i].1);
                }
                self.list.unselect_all(); // nothing is picked until asked for
                shown
            }
            _ => {
                let shown: Vec<usize> = (0..self.commands.len()).filter(|&i| matches(self.commands[i])).collect();
                for &i in &shown {
                    let label = gtk::Label::builder().label(self.commands[i]).xalign(0.0).build();
                    self.list.append(&label);
                }
                self.list.select_row(self.list.row_at_index(0).as_ref());
                shown
            }
        };
        self.filtered.replace(filtered);
    }

    fn append_note_row(&self, text: &str, note: &str) -> gtk::Label {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        let left = gtk::Label::builder().label(text).xalign(0.0).hexpand(true).build();
        left.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let right = gtk::Label::builder().label(note).css_classes(["palette-note"]).build();
        row.append(&left);
        row.append(&right);
        self.list.append(&row);
        right
    }

    // ── faceted live filter ──────────────────────────────────────────────

    fn schedule_refresh_filter(self: &Rc<Self>) {
        // Keep facet autocomplete instant from the cached list; defer the heavy
        // grid re-filter until 500ms after the user pauses typing.
        self.render_filter_facets(&self.entry.text());
        let generation = self.filter_generation.get().wrapping_add(1);
        self.filter_generation.set(generation);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
            if let Some(p) = weak.upgrade() {
                if p.mode.get() == Mode::Filter && p.filter_generation.get() == generation {
                    p.refresh_filter();
                }
            }
        });
    }

    fn refresh_filter(&self) {
        self.filter_generation.set(self.filter_generation.get().wrapping_add(1));
        let text = self.entry.text().to_string();
        let snapshot = {
            let cb = self.on_filter_change.borrow();
            cb.as_ref().map(|f| f(&text))
        };
        let Some(snapshot) = snapshot else { return };
        self.title.set_label(&snapshot.title);
        self.title.set_visible(!snapshot.title.is_empty());
        self.last_facets.replace(snapshot.facets);
        self.render_filter_facets(&text);
    }

    fn render_filter_facets(&self, text: &str) {
        const FACET_MAX: usize = 36;
        let (_, active) = query::active_token(text);
        let active_lower = active.to_lowercase();
        let (want_sigil, needle) = if let Some(rest) = active_lower.strip_prefix('@') {
            (Some('@'), rest.trim_start_matches('"'))
        } else if let Some(rest) = active_lower.strip_prefix('#') {
            (Some('#'), rest.trim_start_matches('"'))
        } else if let Some(rest) = active_lower
            .strip_prefix("p:")
            .or_else(|| active_lower.strip_prefix("person:"))
            .or_else(|| active_lower.strip_prefix("face:"))
        {
            (Some('@'), rest.trim_start_matches('"'))
        } else if let Some(rest) = active_lower.strip_prefix("t:").or_else(|| active_lower.strip_prefix("tag:")) {
            (Some('#'), rest.trim_start_matches('"'))
        } else if let Some(rest) = active_lower
            .strip_prefix("loc:")
            .or_else(|| active_lower.strip_prefix("location:"))
            .or_else(|| active_lower.strip_prefix("place:"))
        {
            (Some('L'), rest.trim_start_matches('"'))
        } else {
            (None, active_lower.trim_start_matches('"'))
        };

        let cached = self.last_facets.borrow();
        let mut matching: Vec<&Facet> = cached
            .iter()
            .filter(|f| want_sigil.is_none_or(|s| f.sigil == s))
            .filter(|f| needle.is_empty() || f.name.contains(needle))
            .collect();
        if !needle.is_empty() {
            matching.sort_by(|a, b| {
                let pa = !a.name.starts_with(needle);
                let pb = !b.name.starts_with(needle);
                pa.cmp(&pb).then_with(|| b.count.cmp(&a.count)).then_with(|| a.name.cmp(&b.name))
            });
        }
        matching.truncate(FACET_MAX);

        self.list.remove_all();
        let mut tokens = Vec::with_capacity(matching.len() + 1);
        if let Some((token, note)) = query::date_suggestion(active) {
            self.append_note_row(&token, &note);
            tokens.push(token);
        }
        for facet in matching {
            let formatted = query::format_facet(facet.sigil, &facet.name);
            let note = if facet.from_selected {
                format!("this photo · {}", facet.count)
            } else {
                facet.count.to_string()
            };
            self.append_note_row(&formatted, &note);
            tokens.push(formatted);
        }
        self.list_scroller.set_visible(!tokens.is_empty());
        self.filter_tokens.replace(tokens);
        self.list.unselect_all();
        self.list_scroller.vadjustment().set_value(0.0);
    }

    fn complete_facet(&self, as_or: bool) {
        let tokens = self.filter_tokens.borrow();
        let idx = self.list.selected_row().map(|r| r.index() as usize).unwrap_or(0);
        let Some(token) = tokens.get(idx).cloned() else { return };
        drop(tokens);
        let updated = query::apply_completion(&self.entry.text(), &token, as_or);
        self.entry.set_text(&updated);
        self.entry.set_position(-1);
    }

    // ── interactive directory navigator ─────────────────────────────────

    /// Parse the entry into `(directory_to_list, filter_substring)`.
    fn split_dir_input(text: &str) -> (PathBuf, String) {
        let raw = text.trim_start();
        let trimmed = raw.strip_suffix("**").unwrap_or(raw);
        if trimmed.trim_end() == "~" {
            return (fsops::expand("~"), String::new());
        }
        if let Some((head, tail)) = trimmed.rsplit_once('/') {
            let dir_str = if head.is_empty() { "/" } else { head };
            let base = fsops::expand(&format!("{dir_str}/"));
            (base, tail.to_string())
        } else {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            (cwd, trimmed.to_string())
        }
    }

    fn refresh_dirs(self: &Rc<Self>) {
        let text = self.entry.text().to_string();
        // If the user pasted an absolute path onto the pre-filled trailing `/`, snap cleanly to it.
        if let Some(pos) = text.rfind("//") {
            if !text.trim_start().starts_with("file://") {
                let tail = text[pos + 1..].trim();
                if tail.len() > 1 {
                    let cleaned = fsops::expand(tail).display().to_string();
                    if cleaned != text {
                        self.entry.set_text(&cleaned);
                        self.entry.set_position(-1);
                        return;
                    }
                }
            }
        }
        let (base_dir, filter) = Self::split_dir_input(&text);
        let filter_lower = filter.to_lowercase();
        let include_hidden = filter.starts_with('.');

        let mut rows = Vec::new();
        let mut seen = vec![base_dir.clone()];
        if filter.is_empty() {
            if let Some(parent) = base_dir.parent() {
                rows.push(DirRow {
                    label: "../".into(),
                    path: parent.to_path_buf(),
                    kind: DirRowKind::Parent,
                    note: "parent".into(),
                });
            }
            // Show recently visited folders right at the top for instant one-key jumping.
            let mut added_recent = 0;
            for path in self.dir_recent.borrow().iter() {
                if added_recent >= 6 {
                    break;
                }
                if path.is_dir() && !seen.contains(path) {
                    seen.push(path.clone());
                    rows.push(DirRow {
                        label: cli::short_path(path),
                        path: path.clone(),
                        kind: DirRowKind::QuickJump,
                        note: "recent".into(),
                    });
                    added_recent += 1;
                }
            }
        }

        let words: Vec<&str> = filter_lower.split_whitespace().collect();
        let mut subdirs: Vec<PathBuf> = cli::list_subdirs(&base_dir, include_hidden)
            .into_iter()
            .filter(|p| {
                if words.is_empty() {
                    return true;
                }
                let name = cli::file_name(p).to_lowercase();
                words.iter().all(|w| name.contains(w))
            })
            .collect();
        // Prefix matches first, then natural order within each bucket.
        if !words.is_empty() {
            let prefix = filter_lower.trim();
            subdirs.sort_by(|a, b| {
                let na = cli::file_name(a);
                let nb = cli::file_name(b);
                let pa = !na.to_lowercase().starts_with(prefix);
                let pb = !nb.to_lowercase().starts_with(prefix);
                pa.cmp(&pb).then_with(|| cli::natural_cmp(&na, &nb))
            });
        }
        for sub in subdirs {
            rows.push(DirRow {
                label: format!("{}/", cli::file_name(&sub)),
                path: sub,
                kind: DirRowKind::Subdir,
                note: String::new(),
            });
        }

        // Standard shortcuts below subfolders when not typing a filter.
        if filter.is_empty() {
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                let shortcuts = [
                    (home.join("Pictures"), "shortcut"),
                    (home.join("Downloads"), "shortcut"),
                    (home.join("Desktop"), "shortcut"),
                    (home, "home"),
                ];
                let mut added = 0;
                for (path, tag) in shortcuts {
                    if added >= 3 {
                        break;
                    }
                    if path.is_dir() && !seen.contains(&path) {
                        seen.push(path.clone());
                        rows.push(DirRow {
                            label: cli::short_path(&path),
                            path,
                            kind: DirRowKind::QuickJump,
                            note: tag.into(),
                        });
                        added += 1;
                    }
                }
            }
        }

        self.list.remove_all();
        let mut note_labels = Vec::with_capacity(rows.len());
        let mut to_summarize: Vec<(usize, PathBuf, String)> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let label = self.append_note_row(&row.label, &row.note);
            if row.kind != DirRowKind::Parent && to_summarize.len() < 40 {
                to_summarize.push((i, row.path.clone(), row.note.clone()));
            }
            note_labels.push(label);
        }
        self.dir_rows.replace(rows);
        self.dir_note_labels.replace(note_labels);
        self.list.unselect_all();
        self.list_scroller.vadjustment().set_value(0.0);
        self.summarize_dir_rows(to_summarize);
    }

    fn summarize_dir_rows(self: &Rc<Self>, to_summarize: Vec<(usize, PathBuf, String)>) {
        // Count direct images & subfolders off the main thread so the popup never stutters.
        let generation = self.dir_generation.get() + 1;
        self.dir_generation.set(generation);
        if !to_summarize.is_empty() {
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let Ok(results) = gio::spawn_blocking(move || {
                    to_summarize
                        .into_iter()
                        .map(|(i, path, prefix)| (i, prefix, cli::dir_summary(&path)))
                        .collect::<Vec<_>>()
                })
                .await
                else {
                    return;
                };
                let Some(this) = weak.upgrade() else { return };
                if this.dir_generation.get() != generation {
                    return;
                }
                let labels = this.dir_note_labels.borrow();
                for (i, prefix, summary) in results {
                    if let Some(label) = labels.get(i) {
                        let note = summary.format_note();
                        let text = if prefix.is_empty() { note } else { format!("{prefix} · {note}") };
                        label.set_label(&text);
                    }
                }
            });
        }
    }

    fn set_dir_path(&self, dir: &Path) {
        let formatted = format!("{}/", dir.display().to_string().trim_end_matches('/'));
        self.entry.set_text(&formatted);
        self.entry.set_position(-1);
    }

    fn dir_go_up(&self) {
        let (base_dir, filter) = Self::split_dir_input(&self.entry.text());
        let target = if !filter.is_empty() {
            base_dir
        } else {
            base_dir.parent().map(PathBuf::from).unwrap_or(base_dir)
        };
        self.set_dir_path(&target);
    }

    fn dir_descend(&self) {
        if let Some(row) = self.list.selected_row() {
            let idx = row.index() as usize;
            let path = self.dir_rows.borrow().get(idx).map(|r| r.path.clone());
            if let Some(path) = path {
                self.set_dir_path(&path);
            }
            return;
        }
        // No row selected: if exactly one subdir matches, descend straight into it;
        // otherwise try prefix completion, and if unchanged highlight the first subdir.
        let subdirs: Vec<(usize, PathBuf)> = self
            .dir_rows
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == DirRowKind::Subdir)
            .map(|(i, r)| (i, r.path.clone()))
            .collect();
        if subdirs.len() == 1 {
            self.set_dir_path(&subdirs[0].1);
            return;
        }
        let current = self.entry.text().to_string();
        if let Some(done) = fsops::complete_dir(&current) {
            if done != current {
                self.entry.set_text(&done);
                self.entry.set_position(-1);
                return;
            }
        }
        if let Some(&(first_idx, _)) = subdirs.first() {
            self.list.select_row(self.list.row_at_index(first_idx as i32).as_ref());
        }
    }

    fn move_row(&self, delta: i32) {
        let count = match self.mode.get() {
            Mode::Dir { .. } => self.dir_rows.borrow().len() as i32,
            Mode::Filter => self.filter_tokens.borrow().len() as i32,
            _ => self.filtered.borrow().len() as i32,
        };
        if count == 0 {
            return;
        }
        let next = match self.list.selected_row() {
            Some(row) => (row.index() + delta).rem_euclid(count),
            None if delta > 0 => 0,
            None => count - 1,
        };
        if let Some(row) = self.list.row_at_index(next) {
            self.list.select_row(Some(&row));
            row.grab_focus();
            self.entry.grab_focus();
            self.entry.set_position(-1);
        }
    }

    fn accept(&self, shift: bool) {
        match self.mode.get() {
            Mode::Commands => {
                let index = self.list.selected_row().map(|r| r.index() as usize);
                let command = index.and_then(|i| self.filtered.borrow().get(i).copied());
                self.close();
                if let (Some(command), Some(f)) = (command, &*self.on_command.borrow()) {
                    f(command);
                }
            }
            Mode::Confirm { default } => {
                self.finish_confirm(default);
            }
            Mode::Dir { allow_recursive } => {
                let recursive = shift && allow_recursive;
                if let Some(row) = self.list.selected_row() {
                    let idx = row.index() as usize;
                    let chosen = self.dir_rows.borrow().get(idx).map(|r| (r.kind, r.path.clone()));
                    if let Some((DirRowKind::Parent, parent)) = chosen {
                        self.set_dir_path(&parent);
                        return;
                    }
                    if let Some((_, path)) = chosen {
                        let reply = self.dir_reply.take();
                        self.close();
                        if let Some(tx) = reply {
                            let _ = tx.try_send(Some(DirChoice {
                                path: path.display().to_string(),
                                recursive,
                            }));
                        }
                        return;
                    }
                }
                let text = self.entry.text().to_string();
                let reply = self.dir_reply.take();
                self.close();
                if let Some(tx) = reply {
                    let _ = tx.try_send(Some(DirChoice { path: text, recursive }));
                }
            }
            Mode::Filter => {
                // If a facet is explicitly highlighted, splice it in before applying.
                let text = if let Some(row) = self.list.selected_row() {
                    let idx = row.index() as usize;
                    if let Some(token) = self.filter_tokens.borrow().get(idx).cloned() {
                        query::apply_completion(&self.entry.text(), &token, false).trim().to_string()
                    } else {
                        self.entry.text().to_string()
                    }
                } else {
                    self.entry.text().to_string()
                };
                let reply = self.reply.take();
                self.close();
                if let Some(tx) = reply {
                    let _ = tx.try_send(Some(text));
                }
            }
            Mode::Pick { immediate } if self.list.selected_row().is_some() => {
                let picked = self.list.selected_row().map(|r| r.index() as usize);
                let index = picked.and_then(|i| self.filtered.borrow().get(i).copied());
                let text = index.map(|i| self.offers.borrow()[i].0.clone()).unwrap_or_default();
                if immediate {
                    let reply = self.reply.take();
                    self.close();
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Some(text));
                    }
                } else {
                    // Picked lines go into the entry to be looked at, not straight to the shell.
                    self.entry.set_text(&text);
                    self.entry.set_position(-1);
                }
            }
            Mode::Prompt { .. } | Mode::Pick { .. } => {
                let reply = self.reply.take();
                let text = self.entry.text().to_string();
                self.close();
                if let Some(tx) = reply {
                    let _ = tx.try_send(Some(text));
                }
            }
            _ => self.close(),
        }
    }

    fn finish_confirm(&self, yes: bool) {
        let reply = self.reply.take();
        self.close();
        if let Some(tx) = reply {
            let _ = tx.try_send(Some(if yes { "y".into() } else { "n".into() }));
        }
    }

    fn key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let mode = self.mode.get();

        if mode == Mode::Help {
            let modifier_only = matches!(
                key,
                gdk::Key::Shift_L | gdk::Key::Shift_R | gdk::Key::Control_L | gdk::Key::Control_R
                    | gdk::Key::Alt_L | gdk::Key::Alt_R | gdk::Key::Super_L | gdk::Key::Super_R
                    | gdk::Key::ISO_Level3_Shift
            );
            if !modifier_only {
                self.close();
            }
            return glib::Propagation::Stop;
        }

        if let Mode::Confirm { default } = mode {
            match key {
                gdk::Key::y | gdk::Key::Y | gdk::Key::j | gdk::Key::J => self.finish_confirm(true),
                gdk::Key::n | gdk::Key::N => self.finish_confirm(false),
                gdk::Key::Return | gdk::Key::KP_Enter => self.finish_confirm(default),
                gdk::Key::Escape => self.close(),
                _ => {}
            }
            return glib::Propagation::Stop;
        }

        let listing = matches!(mode, Mode::Commands | Mode::Pick { .. } | Mode::Dir { .. } | Mode::Filter);
        match key {
            gdk::Key::Escape => self.close(),
            gdk::Key::Return | gdk::Key::KP_Enter => {
                self.accept(shift && matches!(mode, Mode::Dir { .. }));
            }
            gdk::Key::Down if listing => self.move_row(1),
            gdk::Key::Up if listing && !alt => self.move_row(-1),
            gdk::Key::n if ctrl && listing => self.move_row(1),
            gdk::Key::p if ctrl && listing => self.move_row(-1),
            gdk::Key::Up | gdk::Key::Left if alt && matches!(mode, Mode::Dir { .. }) => self.dir_go_up(),
            gdk::Key::Right if matches!(mode, Mode::Dir { .. }) && self.list.selected_row().is_some() => {
                self.dir_descend();
            }
            gdk::Key::Left if matches!(mode, Mode::Dir { .. }) && self.list.selected_row().is_some() => {
                self.dir_go_up();
            }
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => match mode {
                Mode::Commands | Mode::Pick { .. } => {
                    self.move_row(if key == gdk::Key::Tab { 1 } else { -1 })
                }
                Mode::Filter => {
                    self.complete_facet(key == gdk::Key::ISO_Left_Tab || shift);
                }
                Mode::Dir { .. } => {
                    if key == gdk::Key::ISO_Left_Tab || shift {
                        self.dir_go_up();
                    } else {
                        self.dir_descend();
                    }
                }
                Mode::Prompt { complete_dirs: true } => {
                    if let Some(done) = fsops::complete_dir(&self.entry.text()) {
                        self.entry.set_text(&done);
                        self.entry.set_position(-1);
                    }
                }
                _ => {}
            },
            _ => {
                // Only reclaim focus if `entry` (including its inner `GtkText`) lost focus completely.
                let has_entry = !matches!(mode, Mode::Closed | Mode::Help | Mode::Confirm { .. });
                if has_entry && self.entry.focus_child().is_none() && !self.entry.has_focus() && !ctrl && !alt {
                    self.entry.grab_focus();
                    self.entry.set_position(-1);
                }
                return glib::Propagation::Proceed;
            }
        }
        glib::Propagation::Stop
    }

    #[cfg(debug_assertions)]
    pub fn debug_text(&self, text: &str) {
        self.entry.set_text(text);
    }

    #[cfg(debug_assertions)]
    pub fn debug_answer(&self, text: &str) {
        if let Mode::Confirm { default } = self.mode.get() {
            let yes = match text.trim().to_lowercase().as_str() {
                "" => default,
                "y" | "yes" | "j" | "ja" => true,
                _ => false,
            };
            self.finish_confirm(yes);
            return;
        }
        self.entry.set_text(text);
        self.accept(false);
    }

    #[cfg(debug_assertions)]
    pub fn debug_key(&self, key: gdk::Key, state: gdk::ModifierType) {
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        if key == gdk::Key::Return {
            self.accept(shift);
        } else {
            self.key(key, state);
        }
    }
}
