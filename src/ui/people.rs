//! Floating face-crop people naming & single-face correction overlay.
//!
//! `P` opens cluster-by-cluster naming with 4 tight face crops per person
//! (even for people who only appear in large group shots). Clicking any face
//! box in the preview opens the same card in single-face mode.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use crate::meta::{self, FaceBox, PersonCluster};

const CROP_PX: i32 = 132;
const SINGLE_CROP_PX: i32 = 152;

/// Outcome returned by `PeopleOverlay::ask_cluster_action`.
pub enum ClusterAction {
    Rename(String),
    Ignore,
    OpenPhotos,
    Next,
    Prev,
    Close,
}

/// Outcome returned by `PeopleOverlay::ask_face_action`.
pub enum FaceAction {
    Assign(String),
    Reject,
    NotAFace,
    /// `f` stepping: keep this face as is and move on (Enter on empty input, →, PgDn).
    Next,
    Prev,
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Closed,
    Cluster,
    SingleFace,
}

pub struct PeopleOverlay {
    /// Full-window transparent modal backdrop added to the `gtk::Overlay`.
    pub root: gtk::Box,
    card: gtk::Box,
    title: gtk::Label,
    crops: gtk::Box,
    entry: gtk::Entry,
    list_scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    hint: gtk::Label,
    mode: Cell<Mode>,
    crop_generation: Cell<u64>,
    existing_names: RefCell<Vec<String>>,
    filtered_names: RefCell<Vec<String>>,
    /// Closest already-named person suggestion for the current unnamed cluster.
    suggested: RefCell<Option<(String, f32)>>,
    cluster_reply: RefCell<Option<async_channel::Sender<ClusterAction>>>,
    face_reply: RefCell<Option<async_channel::Sender<FaceAction>>>,
    /// Single-face dialog opened by `f` (stepping through a photo's faces) rather than a click.
    stepping: Cell<bool>,
    focus_return: RefCell<Option<gtk::Widget>>,
}

impl PeopleOverlay {
    pub fn new() -> Rc<Self> {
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
            .width_request(620)
            .focusable(true)
            .css_classes(["palette", "people-overlay"])
            .build();
        let title = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["palette-title"]).build();
        let crops = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(10)
            .halign(gtk::Align::Center)
            .css_classes(["face-crops"])
            .build();
        let entry = gtk::Entry::builder()
            .has_frame(false)
            .placeholder_text("type name (existing name merges)…")
            .css_classes(["palette-entry"])
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["palette-list"])
            .build();
        let list_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(200)
            .propagate_natural_height(true)
            .child(&list)
            .build();
        let hint = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["palette-hint"]).build();

        card.append(&title);
        card.append(&crops);
        card.append(&entry);
        card.append(&list_scroller);
        card.append(&hint);
        root.append(&card);

        let overlay = Rc::new(PeopleOverlay {
            root,
            card,
            title,
            crops,
            entry,
            list_scroller,
            list,
            hint,
            mode: Cell::new(Mode::Closed),
            crop_generation: Cell::new(0),
            existing_names: RefCell::default(),
            filtered_names: RefCell::default(),
            suggested: RefCell::default(),
            cluster_reply: RefCell::default(),
            face_reply: RefCell::default(),
            stepping: Cell::new(false),
            focus_return: RefCell::default(),
        });

        let weak = Rc::downgrade(&overlay);
        overlay.entry.connect_changed(move |_| {
            if let Some(o) = weak.upgrade() {
                if o.mode.get() != Mode::Closed {
                    o.refilter();
                }
            }
        });
        let weak = Rc::downgrade(&overlay);
        overlay.entry.connect_activate(move |_| {
            if let Some(o) = weak.upgrade() {
                o.accept();
            }
        });
        let weak = Rc::downgrade(&overlay);
        overlay.list.connect_row_activated(move |_, _| {
            if let Some(o) = weak.upgrade() {
                o.accept();
            }
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&overlay);
        keys.connect_key_pressed(move |_, key, _, state| {
            weak.upgrade().map_or(glib::Propagation::Proceed, |o| o.key(key, state))
        });
        overlay.root.add_controller(keys);

        let click = gtk::GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        click.set_button(0);
        let weak = Rc::downgrade(&overlay);
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(o) = weak.upgrade() else { return };
            if !o.is_open() {
                return;
            }
            let in_card = o.card.compute_bounds(&o.root).is_some_and(|b| {
                b.contains_point(&gtk::graphene::Point::new(x as f32, y as f32))
            });
            if !in_card {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                o.close();
            }
        });
        overlay.root.add_controller(click);
        overlay
    }

    pub fn set_focus_return(&self, widget: &impl IsA<gtk::Widget>) {
        self.focus_return.replace(Some(widget.clone().upcast()));
    }

    pub fn is_open(&self) -> bool {
        self.mode.get() != Mode::Closed
    }

    pub fn focus(&self) {
        self.entry.grab_focus();
        self.entry.set_position(-1);
    }

    pub fn handle_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        self.key(key, state)
    }

    pub fn close(&self) {
        self.mode.set(Mode::Closed);
        self.crop_generation.set(self.crop_generation.get() + 1);
        self.cluster_reply.take();
        self.face_reply.take();
        self.root.set_visible(false);
        if let Some(w) = &*self.focus_return.borrow() {
            w.grab_focus();
        }
    }

    /// Show one cluster with up to 4 cropped face thumbnails and wait for the user's action.
    pub async fn ask_cluster(
        self: &Rc<Self>,
        cluster: &PersonCluster,
        index: usize,
        total: usize,
        unnamed_left: usize,
        named_people: Vec<String>,
    ) -> ClusterAction {
        let (tx, rx) = async_channel::bounded(1);
        self.cluster_reply.replace(Some(tx));
        self.mode.set(Mode::Cluster);
        self.existing_names.replace(named_people);
        self.suggested.replace(cluster.suggested.clone());

        let photos = if cluster.photo_count == 1 { "photo" } else { "photos" };
        let closest = match &cluster.suggested {
            Some((name, sim)) => format!("  ·  closest: @{name} ({:.0}%)", sim * 100.0),
            None => String::new(),
        };
        self.title.set_label(&format!(
            "@{}  ·  {} {photos}{closest}   [{}/{total} · {unnamed_left} unnamed]",
            cluster.name,
            cluster.photo_count,
            index + 1,
        ));
        let tab_hint = match &cluster.suggested {
            Some((name, _)) => format!("tab accept @{name}"),
            None => "tab complete".into(),
        };
        self.hint.set_label(&format!(
            "enter name & next (empty skips) · {tab_hint} · ←→ skip · ctrl+i ignore · ctrl+o open photos · esc close"
        ));
        self.entry.set_text("");
        self.root.set_visible(true);
        self.refilter();
        self.load_crops(
            cluster
                .samples
                .iter()
                .map(|s| (s.path.clone(), s.x, s.y, s.w, s.h))
                .collect(),
            CROP_PX,
        );
        self.entry.grab_focus();

        rx.recv().await.unwrap_or(ClusterAction::Close)
    }

    /// Show one face crop from a photo and let the user assign, reject, or mark not-a-face.
    /// `position` = `(index, total)` when stepping through a photo's faces with `f`;
    /// `note` is an extra first hint line (e.g. that the caption will follow the change).
    pub async fn ask_single_face(
        self: &Rc<Self>,
        path: PathBuf,
        face: &FaceBox,
        named_people: Vec<String>,
        position: Option<(usize, usize)>,
        note: Option<String>,
    ) -> FaceAction {
        let (tx, rx) = async_channel::bounded(1);
        self.face_reply.replace(Some(tx));
        self.mode.set(Mode::SingleFace);
        self.existing_names.replace(named_people);
        self.suggested.replace(None);

        let current = match &face.person {
            Some(p) => format!("currently @{p}"),
            None => "unassigned".into(),
        };
        self.stepping.set(position.is_some());
        let which = match position {
            Some((i, n)) => format!("Face {}/{n}", i + 1),
            None => format!("Face #{}", face.id),
        };
        self.title.set_label(&format!("{which}  ·  {current}"));
        let reject_hint = if face.person.is_some() { " · ctrl+x reject person" } else { "" };
        let keys = if position.is_some() {
            format!("enter assign & next (empty: keep) · →/← next/prev{reject_hint} · ctrl+d not a face · esc done")
        } else {
            format!("enter assign & lock · tab complete{reject_hint} · ctrl+d not a face · esc cancel")
        };
        self.hint.set_label(&match note {
            Some(note) => format!("{note}\n{keys}"),
            None => keys,
        });
        self.entry.set_text("");
        self.root.set_visible(true);
        self.refilter();
        self.load_crops(vec![(path, face.x, face.y, face.w, face.h)], SINGLE_CROP_PX);
        self.entry.grab_focus();

        rx.recv().await.unwrap_or(FaceAction::Close)
    }

    fn load_crops(self: &Rc<Self>, samples: Vec<(PathBuf, f32, f32, f32, f32)>, size: i32) {
        while let Some(child) = self.crops.first_child() {
            self.crops.remove(&child);
        }
        let mut pictures = Vec::with_capacity(samples.len());
        for _ in &samples {
            let pic = gtk::Picture::builder()
                .content_fit(gtk::ContentFit::Cover)
                .width_request(size)
                .height_request(size)
                .css_classes(["face-crop"])
                .build();
            self.crops.append(&pic);
            pictures.push(pic);
        }

        let generation = self.crop_generation.get() + 1;
        self.crop_generation.set(generation);
        let scale = self
            .root
            .native()
            .and_then(|n| n.surface())
            .map_or(1, |s| s.scale().ceil() as i32)
            .max(1);
        let decode_px = size * scale;

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(textures) = gio::spawn_blocking(move || {
                samples
                    .into_iter()
                    .map(|(path, x, y, w, h)| meta::crop_face_texture(&path, x, y, w, h, decode_px))
                    .collect::<Vec<_>>()
            })
            .await
            else {
                return;
            };
            let Some(this) = weak.upgrade() else { return };
            if this.crop_generation.get() != generation {
                return;
            }
            for (pic, tex) in pictures.into_iter().zip(textures) {
                if let Some(tex) = tex {
                    pic.set_paintable(Some(&tex));
                }
            }
        });
    }

    fn refilter(&self) {
        let query = self.entry.text().trim().trim_start_matches('@').to_lowercase();
        let names = self.existing_names.borrow();
        let suggested = self.suggested.borrow().clone();
        let mut shown: Vec<String> = names
            .iter()
            .filter(|n| query.is_empty() || n.contains(&query))
            .cloned()
            .collect();
        if !query.is_empty() {
            shown.sort_by(|a, b| {
                let pa = !a.starts_with(&query);
                let pb = !b.starts_with(&query);
                pa.cmp(&pb).then_with(|| a.cmp(b))
            });
        }
        // Float the closest ArcFace suggestion to the top so `Tab` + `Enter` merges it immediately.
        if let Some((ref sug_name, _)) = suggested {
            if query.is_empty() || sug_name.contains(&query) {
                shown.retain(|n| n != sug_name);
                shown.insert(0, sug_name.clone());
            }
        }
        shown.truncate(12);
        self.list.remove_all();
        for name in &shown {
            if let Some((ref sug_name, sim)) = suggested {
                if name == sug_name {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                    let left = gtk::Label::builder().label(format!("@{name}")).xalign(0.0).hexpand(true).build();
                    let right = gtk::Label::builder()
                        .label(format!("closest match · {:.0}% (tab)", sim * 100.0))
                        .css_classes(["palette-note"])
                        .build();
                    row.append(&left);
                    row.append(&right);
                    self.list.append(&row);
                    continue;
                }
            }
            let label = gtk::Label::builder().label(format!("@{name}")).xalign(0.0).build();
            self.list.append(&label);
        }
        self.list_scroller.set_visible(!shown.is_empty());
        self.filtered_names.replace(shown);
        self.list.unselect_all();
    }

    fn move_row(&self, delta: i32) {
        let count = self.filtered_names.borrow().len() as i32;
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

    fn complete_name(&self) {
        let idx = self.list.selected_row().map(|r| r.index() as usize).unwrap_or(0);
        let name = self.filtered_names.borrow().get(idx).cloned();
        if let Some(name) = name {
            self.entry.set_text(&name);
            self.entry.set_position(-1);
        }
    }

    fn chosen_name(&self) -> String {
        if let Some(row) = self.list.selected_row() {
            if let Some(name) = self.filtered_names.borrow().get(row.index() as usize) {
                return name.clone();
            }
        }
        self.entry.text().trim().trim_start_matches('@').to_lowercase()
    }

    fn accept(&self) {
        let name = self.chosen_name();
        match self.mode.get() {
            Mode::Cluster => {
                if name.is_empty() {
                    self.send_cluster(ClusterAction::Next);
                } else {
                    self.send_cluster(ClusterAction::Rename(name));
                }
            }
            Mode::SingleFace => {
                if !name.is_empty() {
                    self.send_face(FaceAction::Assign(name));
                } else if self.stepping.get() {
                    self.send_face(FaceAction::Next);
                }
            }
            Mode::Closed => {}
        }
    }

    fn send_cluster(&self, action: ClusterAction) {
        if let Some(tx) = self.cluster_reply.take() {
            let _ = tx.try_send(action);
        }
    }

    fn send_face(&self, action: FaceAction) {
        if let Some(tx) = self.face_reply.take() {
            let _ = tx.try_send(action);
        }
    }

    fn key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        let mode = self.mode.get();
        match key {
            gdk::Key::Escape => match mode {
                Mode::Cluster => self.send_cluster(ClusterAction::Close),
                Mode::SingleFace => self.send_face(FaceAction::Close),
                Mode::Closed => {}
            },
            gdk::Key::Down => self.move_row(1),
            gdk::Key::Up => self.move_row(-1),
            gdk::Key::n if ctrl => self.move_row(1),
            gdk::Key::p if ctrl => self.move_row(-1),
            gdk::Key::Tab => self.complete_name(),
            // Cluster navigation & quick actions
            gdk::Key::Page_Down if mode == Mode::Cluster => self.send_cluster(ClusterAction::Next),
            gdk::Key::Page_Up if mode == Mode::Cluster => self.send_cluster(ClusterAction::Prev),
            gdk::Key::Right if mode == Mode::Cluster && (alt || ctrl || self.entry.text().is_empty()) => {
                self.send_cluster(ClusterAction::Next);
            }
            gdk::Key::Left if mode == Mode::Cluster && (alt || ctrl || self.entry.text().is_empty()) => {
                self.send_cluster(ClusterAction::Prev);
            }
            gdk::Key::i if ctrl && mode == Mode::Cluster => self.send_cluster(ClusterAction::Ignore),
            gdk::Key::o | gdk::Key::Return if ctrl && mode == Mode::Cluster => {
                self.send_cluster(ClusterAction::OpenPhotos);
            }
            gdk::Key::Return | gdk::Key::KP_Enter if !ctrl => self.accept(),
            // Single-face quick rejection / not-a-face
            gdk::Key::x if ctrl && mode == Mode::SingleFace => self.send_face(FaceAction::Reject),
            gdk::Key::d if ctrl && mode == Mode::SingleFace => self.send_face(FaceAction::NotAFace),
            // `f` stepping through a photo's faces
            gdk::Key::Page_Down if mode == Mode::SingleFace && self.stepping.get() => self.send_face(FaceAction::Next),
            gdk::Key::Page_Up if mode == Mode::SingleFace && self.stepping.get() => self.send_face(FaceAction::Prev),
            gdk::Key::Right
                if mode == Mode::SingleFace && self.stepping.get() && (alt || self.entry.text().is_empty()) =>
            {
                self.send_face(FaceAction::Next)
            }
            gdk::Key::Left
                if mode == Mode::SingleFace && self.stepping.get() && (alt || self.entry.text().is_empty()) =>
            {
                self.send_face(FaceAction::Prev)
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }
}
