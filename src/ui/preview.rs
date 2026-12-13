//! Preview pane. Shows the thumbnail at once, then swaps in a full decode
//! made off the main thread, and decodes the neighbours ahead of time so
//! stepping through images is instant. `z` switches between fit-to-pane and
//! actual pixels; the latter pans by dragging and keeps its position from
//! image to image, for comparing near-duplicates. `c` opens a 2-up A/B
//! compare pane with synchronized 1:1 zoom and pan.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk_pixbuf::Pixbuf;
use gtk::prelude::*;
use gtk::{cairo, gdk, gio, glib};

use crate::meta::{FaceBox, ImageMeta};
use crate::model::ImageId;
use crate::{query, thumbs};

/// Longest edge of a preview decode; larger images are scaled while loading.
const MAX_EDGE: i32 = 4096;
const CACHED: usize = 8;
/// Sweeping the pointer across the grid shouldn't start a decode per thumbnail.
const SETTLE: Duration = Duration::from_millis(40);

/// An image as the preview should show it.
#[derive(Clone)]
pub struct Shot {
    pub id: ImageId,
    pub path: PathBuf,
    /// Display name (bare filename, or relative subfolder path in multi-folder sessions).
    pub label: String,
    /// Optional AI metadata (people, tags, caption, face boxes).
    pub meta: Option<ImageMeta>,
    /// Pending rotation, quarter turns clockwise.
    pub turns: u8,
}

struct Full {
    id: ImageId,
    turns: u8,
    texture: gdk::Texture,
    dimensions: (i32, i32),
    /// File and camera facts for the info line.
    info: String,
}

pub struct Preview {
    pub root: gtk::Box,
    // Primary (or right-hand B) pane
    scroller: gtk::ScrolledWindow,
    picture: gtk::Picture,
    face_overlay: gtk::DrawingArea,
    caption: gtk::Label,
    meta_tags: gtk::Label,
    meta_caption: gtk::Label,
    info: gtk::Label,
    // Secondary (left-hand A) compare pane
    ref_pane: gtk::Box,
    ref_scroller: gtk::ScrolledWindow,
    ref_picture: gtk::Picture,
    ref_face_overlay: gtk::DrawingArea,
    ref_caption: gtk::Label,
    ref_meta_tags: gtk::Label,
    ref_meta_caption: gtk::Label,
    ref_info: gtk::Label,

    info_visible: Cell<bool>,
    show_faces: Cell<bool>,
    /// Face being edited with `f`: drawn highlighted, all other boxes dimmed.
    focus_face: Cell<Option<i64>>,
    highlight_people: RefCell<Vec<String>>,
    on_face_click: RefCell<Option<Box<dyn Fn(PathBuf, FaceBox)>>>,
    on_tag_click: RefCell<Option<Box<dyn Fn(String)>>>,

    target: Cell<Option<ImageId>>,
    target_path: RefCell<PathBuf>,
    target_label: RefCell<String>,
    target_faces: RefCell<Vec<FaceBox>>,
    target_turns: Cell<u8>,
    has_full: Cell<bool>,

    ref_shot: RefCell<Option<Shot>>,
    ref_has_full: Cell<bool>,

    /// One image pixel per screen pixel instead of fit-to-pane.
    actual_size: Cell<bool>,
    /// Undownscaled decodes when the cached ones aren't.
    original: RefCell<Option<(ImageId, gdk::Texture)>>,
    ref_original: RefCell<Option<(ImageId, gdk::Texture)>>,
    /// A GIF playing in place of its still frame.
    animation: RefCell<Option<gtk::MediaFile>>,
    /// Last pointer position over the primary pane.
    pointer: Cell<Option<(f64, f64)>>,
    /// Scroll values to apply once the adjustments have grown: (value, needed upper).
    pending_scroll: [Cell<Option<(f64, f64)>>; 2],
    ref_pending_scroll: [Cell<Option<(f64, f64)>>; 2],
    generation: Cell<u64>,
    session_generation: Cell<u64>,
    cache: RefCell<VecDeque<Full>>,
    loading: RefCell<HashSet<ImageId>>,
}

impl Preview {
    pub fn new() -> Rc<Self> {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .css_classes(["preview"])
            .build();

        let make_pane = || {
            let pane = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .hexpand(true)
                .vexpand(true)
                .build();
            let picture = gtk::Picture::builder()
                .content_fit(gtk::ContentFit::ScaleDown)
                .can_shrink(true)
                .vexpand(true)
                .hexpand(true)
                .build();
            let face_overlay = gtk::DrawingArea::builder()
                .can_target(false)
                .hexpand(true)
                .vexpand(true)
                .build();
            let pic_overlay = gtk::Overlay::builder().child(&picture).hexpand(true).vexpand(true).build();
            pic_overlay.add_overlay(&face_overlay);
            let scroller = gtk::ScrolledWindow::builder().child(&pic_overlay).vexpand(true).hexpand(true).build();
            let caption = gtk::Label::builder()
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .css_classes(["caption"])
                .build();
            let meta_tags = gtk::Label::builder()
                .wrap(true)
                .use_markup(true)
                .justify(gtk::Justification::Center)
                .visible(false)
                .css_classes(["meta-tags"])
                .build();
            let meta_caption = gtk::Label::builder()
                .wrap(true)
                .justify(gtk::Justification::Center)
                .visible(false)
                .css_classes(["meta-caption"])
                .build();
            let info = gtk::Label::builder()
                .wrap(true)
                .justify(gtk::Justification::Center)
                .visible(false)
                .css_classes(["info"])
                .build();
            pane.append(&scroller);
            pane.append(&caption);
            pane.append(&meta_tags);
            pane.append(&meta_caption);
            pane.append(&info);
            (pane, scroller, picture, face_overlay, caption, meta_tags, meta_caption, info)
        };

        let (ref_pane, ref_scroller, ref_picture, ref_face_overlay, ref_caption, ref_meta_tags, ref_meta_caption, ref_info) =
            make_pane();
        ref_pane.add_css_class("compare-ref");
        ref_pane.set_visible(false);
        let (main_pane, scroller, picture, face_overlay, caption, meta_tags, meta_caption, info) = make_pane();

        root.append(&ref_pane);
        root.append(&main_pane);

        let preview = Rc::new(Preview {
            root,
            scroller,
            picture,
            face_overlay,
            caption,
            meta_tags,
            meta_caption,
            info,
            ref_pane,
            ref_scroller,
            ref_picture,
            ref_face_overlay,
            ref_caption,
            ref_meta_tags,
            ref_meta_caption,
            ref_info,
            info_visible: Cell::new(false),
            show_faces: Cell::new(false),
            focus_face: Cell::new(None),
            highlight_people: RefCell::default(),
            on_face_click: RefCell::default(),
            on_tag_click: RefCell::default(),
            target: Cell::new(None),
            target_path: RefCell::default(),
            target_label: RefCell::default(),
            target_faces: RefCell::default(),
            target_turns: Cell::new(0),
            has_full: Cell::new(false),
            ref_shot: RefCell::default(),
            ref_has_full: Cell::new(false),
            actual_size: Cell::new(false),
            original: RefCell::default(),
            ref_original: RefCell::default(),
            animation: RefCell::default(),
            pointer: Cell::new(None),
            pending_scroll: Default::default(),
            ref_pending_scroll: Default::default(),
            generation: Cell::new(0),
            session_generation: Cell::new(0),
            cache: RefCell::default(),
            loading: RefCell::default(),
        });
        preview.connect_panning();
        preview.connect_face_draw();
        preview.connect_tag_links();
        preview
    }

    fn adjustments(&self) -> [gtk::Adjustment; 2] {
        [self.scroller.hadjustment(), self.scroller.vadjustment()]
    }

    fn ref_adjustments(&self) -> [gtk::Adjustment; 2] {
        [self.ref_scroller.hadjustment(), self.ref_scroller.vadjustment()]
    }

    fn connect_panning(self: &Rc<Self>) {
        let motion = gtk::EventControllerMotion::new();
        let this = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(this) = this.upgrade() {
                this.pointer.set(Some((x, y)));
            }
        });
        let this = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(this) = this.upgrade() {
                this.pointer.set(None);
            }
        });
        self.scroller.add_controller(motion);

        // Dragging either pane pans both when comparing.
        for scroller in [&self.scroller, &self.ref_scroller] {
            let drag = gtk::GestureDrag::new();
            let start = Rc::new(Cell::new(((0.0, 0.0), (0.0, 0.0))));
            let (this, from) = (Rc::downgrade(self), start.clone());
            drag.connect_drag_begin(move |_, _, _| {
                if let Some(this) = this.upgrade() {
                    let [h, v] = this.adjustments();
                    let [rh, rv] = this.ref_adjustments();
                    from.set(((h.value(), v.value()), (rh.value(), rv.value())));
                }
            });
            let this = Rc::downgrade(self);
            drag.connect_drag_update(move |_, dx, dy| {
                if let Some(this) = this.upgrade().filter(|t| t.actual_size.get()) {
                    let ((hx, vy), (rhx, rvy)) = start.get();
                    let [h, v] = this.adjustments();
                    h.set_value(hx - dx);
                    v.set_value(vy - dy);
                    if this.is_comparing() {
                        let [rh, rv] = this.ref_adjustments();
                        rh.set_value(rhx - dx);
                        rv.set_value(rvy - dy);
                    }
                }
            });
            scroller.add_controller(drag);
        }

        // A freshly enlarged picture only becomes scrollable after layout.
        for (axis, adjustment) in self.adjustments().into_iter().enumerate() {
            let this = Rc::downgrade(self);
            adjustment.connect_changed(move |adjustment| {
                let Some(this) = this.upgrade() else { return };
                if let Some((value, upper)) = this.pending_scroll[axis].get() {
                    if adjustment.upper() >= upper - 1.0 {
                        this.pending_scroll[axis].set(None);
                        adjustment.set_value(value);
                    }
                }
            });
        }
        for (axis, adjustment) in self.ref_adjustments().into_iter().enumerate() {
            let this = Rc::downgrade(self);
            adjustment.connect_changed(move |adjustment| {
                let Some(this) = this.upgrade() else { return };
                if let Some((value, upper)) = this.ref_pending_scroll[axis].get() {
                    if adjustment.upper() >= upper - 1.0 {
                        this.ref_pending_scroll[axis].set(None);
                        adjustment.set_value(value);
                    }
                }
            });
        }
    }

    /// `i`: toggle technical file and camera facts under the preview.
    pub fn toggle_info(&self) {
        let visible = !self.info_visible.get();
        self.info_visible.set(visible);
        self.info.set_visible(visible);
        self.ref_info.set_visible(visible);
    }

    pub fn connect_tag_click(&self, f: impl Fn(String) + 'static) {
        self.on_tag_click.replace(Some(Box::new(f)));
    }

    fn connect_tag_links(self: &Rc<Self>) {
        for label in [&self.meta_tags, &self.ref_meta_tags] {
            let weak = Rc::downgrade(self);
            label.connect_activate_link(move |_, uri| {
                if let Some(this) = weak.upgrade() {
                    if let Some(cb) = &*this.on_tag_click.borrow() {
                        cb(uri.to_string());
                    }
                }
                glib::Propagation::Stop
            });
        }
    }

    /// `b`: toggle detected face bounding boxes & labels over the preview.
    pub fn toggle_faces(&self) -> bool {
        let on = !self.show_faces.get();
        self.set_show_faces(on);
        on
    }

    pub fn set_show_faces(&self, on: bool) {
        self.show_faces.set(on);
        self.face_overlay.queue_draw();
        self.ref_face_overlay.queue_draw();
    }

    pub fn faces_shown(&self) -> bool {
        self.show_faces.get()
    }

    /// Highlight one face box (by `image_faces.id`) and dim the rest; `None` restores normal drawing.
    pub fn set_focus_face(&self, face_id: Option<i64>) {
        if self.focus_face.replace(face_id) != face_id {
            self.face_overlay.queue_draw();
        }
    }

    pub fn set_highlight_people(&self, people: Vec<String>) {
        if *self.highlight_people.borrow() != people {
            self.highlight_people.replace(people);
            if self.show_faces.get() {
                self.face_overlay.queue_draw();
                self.ref_face_overlay.queue_draw();
            }
        }
    }

    pub fn connect_face_click(&self, f: impl Fn(PathBuf, FaceBox) + 'static) {
        self.on_face_click.replace(Some(Box::new(f)));
    }

    fn connect_face_draw(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.face_overlay.set_draw_func(move |_, cr, w, h| {
            let Some(this) = weak.upgrade() else { return };
            if !this.show_faces.get() {
                return;
            }
            let faces = this.target_faces.borrow();
            if faces.is_empty() {
                return;
            }
            let dims = this.target.get().and_then(|id| this.dimensions(id));
            let hi = this.highlight_people.borrow();
            let focus = this.focus_face.get();
            draw_face_boxes(cr, w as f64, h as f64, dims, &this.picture, &faces, this.target_turns.get(), &hi, focus);
        });

        let weak = Rc::downgrade(self);
        self.ref_face_overlay.set_draw_func(move |_, cr, w, h| {
            let Some(this) = weak.upgrade() else { return };
            if !this.show_faces.get() {
                return;
            }
            let ref_shot = this.ref_shot.borrow();
            let Some(shot) = ref_shot.as_ref() else { return };
            let Some(meta) = shot.meta.as_ref() else { return };
            if meta.faces.is_empty() {
                return;
            }
            let dims = this.ref_dimensions(shot);
            let hi = this.highlight_people.borrow();
            draw_face_boxes(cr, w as f64, h as f64, dims, &this.ref_picture, &meta.faces, shot.turns, &hi, None);
        });

        // Clicking a face box when `b` is active opens instant single-face naming/rejection.
        let click = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        click.connect_released(move |_, n_press, x, y| {
            if n_press != 1 {
                return;
            }
            let Some(this) = weak.upgrade() else { return };
            if !this.show_faces.get() {
                return;
            }
            let area_w = this.picture.width() as f64;
            let area_h = this.picture.height() as f64;
            let dims = this.target.get().and_then(|id| this.dimensions(id));
            let Some((ox, oy, draw_w, draw_h)) = fitted_rect(area_w, area_h, dims, &this.picture) else { return };
            let turns = this.target_turns.get();
            let hit = this
                .target_faces
                .borrow()
                .iter()
                .find(|face| {
                    let (nx, ny, nw, nh) =
                        rotate_box(face.x as f64, face.y as f64, face.w as f64, face.h as f64, turns % 4);
                    let fx = ox + nx * draw_w;
                    let fy = oy + ny * draw_h;
                    let fw = nw * draw_w;
                    let fh = nh * draw_h;
                    x >= fx - 6.0 && x <= fx + fw + 6.0 && y >= fy - 22.0 && y <= fy + fh + 6.0
                })
                .cloned();
            if let Some(face) = hit {
                let path = this.target_path.borrow().clone();
                if let Some(cb) = &*this.on_face_click.borrow() {
                    cb(path, face);
                }
            }
        });
        self.picture.add_controller(click);
    }

    fn set_meta_display(tags_label: &gtk::Label, caption_label: &gtk::Label, meta: Option<&ImageMeta>) {
        let Some(meta) = meta else {
            tags_label.set_markup("");
            tags_label.set_visible(false);
            caption_label.set_label("");
            caption_label.set_visible(false);
            return;
        };
        let markup = format_meta_tags_markup(meta);
        tags_label.set_markup(&markup);
        tags_label.set_visible(!markup.is_empty());
        caption_label.set_label(&meta.caption);
        caption_label.set_visible(!meta.caption.is_empty());
    }

    pub fn is_comparing(&self) -> bool {
        self.ref_shot.borrow().is_some()
    }

    pub fn compare_id(&self) -> Option<ImageId> {
        self.ref_shot.borrow().as_ref().map(|s| s.id)
    }

    /// Pin or clear the left-hand A reference image for 2-up comparison.
    pub fn set_compare(self: &Rc<Self>, shot: Option<Shot>, placeholder: Option<gdk::Texture>) {
        let Some(shot) = shot else {
            self.ref_shot.replace(None);
            self.ref_has_full.set(false);
            self.ref_original.take();
            self.ref_picture.set_paintable(gdk::Paintable::NONE);
            self.ref_caption.set_label("");
            self.ref_info.set_label("");
            Self::set_meta_display(&self.ref_meta_tags, &self.ref_meta_caption, None);
            self.ref_pane.set_visible(false);
            self.root.set_homogeneous(false);
            self.refresh_main_caption();
            return;
        };
        let same = self
            .ref_shot
            .borrow()
            .as_ref()
            .is_some_and(|s| s.id == shot.id && s.turns == shot.turns);
        self.ref_shot.replace(Some(shot.clone()));
        self.ref_pane.set_visible(true);
        self.root.set_homogeneous(true);
        Self::set_meta_display(&self.ref_meta_tags, &self.ref_meta_caption, shot.meta.as_ref());
        self.ref_face_overlay.queue_draw();
        self.refresh_main_caption();
        if same {
            self.set_ref_caption(&shot.label, self.cached_dimensions_for(shot.id, shot.turns));
            return;
        }
        self.ref_original.take();
        if self.display_cached_ref(&shot) {
            self.fetch_original_ref(&shot);
            return;
        }
        self.ref_has_full.set(false);
        self.ref_picture.set_paintable(placeholder.as_ref());
        self.set_ref_caption(&shot.label, None);
        self.ref_info.set_label("");
        self.layout_ref();
        self.fetch(shot, Vec::new());
    }

    /// Scroll by fractions of the pane, e.g. (0.25, 0.0) a quarter to the right.
    pub fn pan(&self, dx: f64, dy: f64) {
        for (adjustment, step) in self.adjustments().into_iter().zip([dx, dy]) {
            adjustment.set_value(adjustment.value() + step * adjustment.page_size());
        }
        if self.is_comparing() {
            for (adjustment, step) in self.ref_adjustments().into_iter().zip([dx, dy]) {
                adjustment.set_value(adjustment.value() + step * adjustment.page_size());
            }
        }
    }

    pub fn is_actual_size(&self) -> bool {
        self.actual_size.get()
    }

    pub fn fit(&self) {
        self.actual_size.set(false);
        self.original.take();
        self.ref_original.take();
        self.pending_scroll.iter().for_each(|p| p.set(None));
        self.ref_pending_scroll.iter().for_each(|p| p.set(None));
        self.layout();
        self.layout_ref();
    }

    /// Switch to actual pixels, keeping the spot under the pointer in place.
    pub fn actual_size(self: &Rc<Self>) {
        let Some(id) = self.target.get() else { return };
        let Some((width, height)) = self.dimensions(id) else { return };
        let (pane_w, pane_h) = (self.scroller.width().max(1) as f64, self.scroller.height().max(1) as f64);
        let scale = self.screen_scale();
        let (full_w, full_h) = (width as f64 / scale, height as f64 / scale);
        // Where the image sits while fitted, to find the spot under the pointer.
        let shrink = (pane_w / full_w).min(pane_h / full_h).min(1.0);
        let (fit_w, fit_h) = (full_w * shrink, full_h * shrink);
        let (x, y) = self.pointer.get().unwrap_or((pane_w / 2.0, pane_h / 2.0));
        let spot_x = ((x - (pane_w - fit_w) / 2.0) / fit_w).clamp(0.0, 1.0);
        let spot_y = ((y - (pane_h - fit_h) / 2.0) / fit_h).clamp(0.0, 1.0);
        self.pending_scroll[0].set(Some((spot_x * full_w - x, full_w)));
        self.pending_scroll[1].set(Some((spot_y * full_h - y, full_h)));

        if let Some(ref_shot) = self.ref_shot.borrow().clone() {
            if let Some((rw, rh)) = self.ref_dimensions(&ref_shot) {
                let (rfull_w, rfull_h) = (rw as f64 / scale, rh as f64 / scale);
                let (rpane_w, rpane_h) =
                    (self.ref_scroller.width().max(1) as f64, self.ref_scroller.height().max(1) as f64);
                self.ref_pending_scroll[0].set(Some((spot_x * rfull_w - rpane_w / 2.0, rfull_w)));
                self.ref_pending_scroll[1].set(Some((spot_y * rfull_h - rpane_h / 2.0, rfull_h)));
            }
        }

        self.actual_size.set(true);
        self.layout();
        self.layout_ref();
        self.fetch_original(id);
        if let Some(ref_shot) = self.ref_shot.borrow().clone() {
            self.fetch_original_ref(&ref_shot);
        }
    }

    fn screen_scale(&self) -> f64 {
        self.root.native().and_then(|n| n.surface()).map_or(1.0, |s| s.scale())
    }

    fn dimensions(&self, id: ImageId) -> Option<(i32, i32)> {
        self.cached_dimensions(id).or_else(|| {
            let paintable = self.picture.paintable()?;
            Some((paintable.intrinsic_width(), paintable.intrinsic_height()))
        })
    }

    fn ref_dimensions(&self, shot: &Shot) -> Option<(i32, i32)> {
        self.cached_dimensions_for(shot.id, shot.turns).or_else(|| {
            let paintable = self.ref_picture.paintable()?;
            Some((paintable.intrinsic_width(), paintable.intrinsic_height()))
        })
    }

    /// Size and fit of the picture for the current mode and image.
    fn layout(&self) {
        let dimensions = self.target.get().and_then(|id| self.dimensions(id));
        self.apply_layout(&self.picture, dimensions, self.has_full.get());
    }

    fn layout_ref(&self) {
        let dimensions = self.ref_shot.borrow().as_ref().and_then(|s| self.ref_dimensions(s));
        self.apply_layout(&self.ref_picture, dimensions, self.ref_has_full.get());
    }

    fn apply_layout(&self, picture: &gtk::Picture, dimensions: Option<(i32, i32)>, has_full: bool) {
        match dimensions.filter(|_| self.actual_size.get()) {
            Some((width, height)) => {
                let scale = self.screen_scale();
                let (w, h) = ((width as f64 / scale).round() as i32, (height as f64 / scale).round() as i32);
                picture.set_size_request(w, h);
                picture.set_halign(gtk::Align::Center);
                picture.set_valign(gtk::Align::Center);
                picture.set_content_fit(gtk::ContentFit::Contain);
                picture.set_cursor_from_name(Some("grab"));
            }
            None => {
                picture.set_size_request(-1, -1);
                picture.set_halign(gtk::Align::Fill);
                picture.set_valign(gtk::Align::Fill);
                // Scaled-up thumbnails look better than a flash of nothing;
                // real images are never blown up.
                let fit = if has_full { gtk::ContentFit::ScaleDown } else { gtk::ContentFit::Contain };
                picture.set_content_fit(fit);
                picture.set_cursor(None::<&gdk::Cursor>);
            }
        }
    }

    /// Previews are capped at `MAX_EDGE`; actual size deserves every pixel.
    fn fetch_original(self: &Rc<Self>, id: ImageId) {
        let downscaled = self.cached_dimensions(id).is_some_and(|(w, h)| w.max(h) > MAX_EDGE);
        if !downscaled || self.original.borrow().as_ref().is_some_and(|(have, _)| *have == id) {
            return;
        }
        let (this, path, turns, session_gen) =
            (self.clone(), self.target_path.borrow().clone(), self.target_turns.get(), self.session_generation.get());
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(move || thumbs::decode(&path, i32::MAX, turns)).await;
            if let Ok(Some(texture)) = loaded {
                if this.session_generation.get() == session_gen && this.wants(id, turns) && this.actual_size.get() {
                    this.picture.set_paintable(Some(&texture));
                    this.original.replace(Some((id, texture)));
                }
            }
        });
    }

    fn fetch_original_ref(self: &Rc<Self>, shot: &Shot) {
        let downscaled = self.cached_dimensions_for(shot.id, shot.turns).is_some_and(|(w, h)| w.max(h) > MAX_EDGE);
        if !downscaled || self.ref_original.borrow().as_ref().is_some_and(|(have, _)| *have == shot.id) {
            return;
        }
        let (this, id, path, turns, session_gen) =
            (self.clone(), shot.id, shot.path.clone(), shot.turns, self.session_generation.get());
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(move || thumbs::decode(&path, i32::MAX, turns)).await;
            if let Ok(Some(texture)) = loaded {
                let still_wants = this
                    .ref_shot
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.id == id && s.turns == turns);
                if this.session_generation.get() == session_gen && still_wants && this.actual_size.get() {
                    this.ref_picture.set_paintable(Some(&texture));
                    this.ref_original.replace(Some((id, texture)));
                }
            }
        });
    }

    /// The file behind `id` changed: drop what was decoded from it.
    pub fn forget(&self, id: ImageId) {
        self.cache.borrow_mut().retain(|f| f.id != id);
        if self.target.get() == Some(id) {
            self.target.set(None);
            self.original.take();
        }
        if self.ref_shot.borrow().as_ref().is_some_and(|s| s.id == id) {
            self.ref_original.take();
            self.ref_has_full.set(false);
        }
    }

    /// Drop everything cached from a previous session so memory is reclaimed
    /// and in-flight decodes from the old folder are ignored.
    pub fn reset(self: &Rc<Self>) {
        self.session_generation.set(self.session_generation.get() + 1);
        self.cache.borrow_mut().clear();
        self.loading.borrow_mut().clear();
        self.original.take();
        self.ref_original.take();
        self.set_compare(None, None);
        self.fit();
        self.clear();
    }

    pub fn clear(&self) {
        self.stop_animation();
        self.target.set(None);
        self.target_label.borrow_mut().clear();
        self.generation.set(self.generation.get() + 1);
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.caption.set_label("");
        self.info.set_label("");
        Self::set_meta_display(&self.meta_tags, &self.meta_caption, None);
        self.target_faces.borrow_mut().clear();
        self.face_overlay.queue_draw();
        self.layout();
    }

    /// The thumbnail arrived after the preview was requested.
    pub fn offer_placeholder(&self, id: ImageId, texture: &gdk::Texture) {
        if self.target.get() == Some(id) && !self.has_full.get() {
            self.picture.set_paintable(Some(texture));
        }
        if self.ref_shot.borrow().as_ref().is_some_and(|s| s.id == id) && !self.ref_has_full.get() {
            self.ref_picture.set_paintable(Some(texture));
        }
    }

    fn wants(&self, id: ImageId, turns: u8) -> bool {
        self.target.get() == Some(id) && self.target_turns.get() == turns
    }

    /// `neighbours` are decoded ahead once the shot itself is on screen.
    pub fn show(self: &Rc<Self>, shot: Shot, placeholder: Option<gdk::Texture>, neighbours: Vec<Shot>) {
        Self::set_meta_display(&self.meta_tags, &self.meta_caption, shot.meta.as_ref());
        self.target_faces.replace(shot.meta.as_ref().map_or_else(Vec::new, |m| m.faces.clone()));
        self.face_overlay.queue_draw();
        if self.wants(shot.id, shot.turns) {
            self.target_label.replace(shot.label.clone());
            self.set_main_caption(&shot.label, self.cached_dimensions(shot.id));
            return;
        }
        self.stop_animation();
        self.target.set(Some(shot.id));
        self.target_turns.set(shot.turns);
        self.target_path.replace(shot.path.clone());
        self.target_label.replace(shot.label.clone());
        self.original.take();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);

        if self.display_cached(&shot) {
            self.animate(&shot);
            self.fetch_original(shot.id);
            for neighbour in neighbours {
                self.fetch(neighbour, Vec::new());
            }
            return;
        }
        self.has_full.set(false);
        self.picture.set_paintable(placeholder.as_ref());
        self.set_main_caption(&shot.label, None);
        self.info.set_label("");
        self.layout();

        let this = Rc::downgrade(self);
        glib::timeout_add_local_once(SETTLE, move || {
            if let Some(this) = this.upgrade().filter(|t| t.generation.get() == generation) {
                this.fetch(shot, neighbours);
            }
        });
    }

    fn stop_animation(&self) {
        if let Some(media) = self.animation.take() {
            media.pause();
        }
    }

    /// GIFs play once their still frame is up — if GTK's media backend can
    /// decode them; otherwise the still simply stays.
    fn animate(self: &Rc<Self>, shot: &Shot) {
        let is_gif = shot.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        if !is_gif || shot.turns != 0 {
            return;
        }
        let media = gtk::MediaFile::for_filename(&shot.path);
        media.set_loop(true);
        media.set_muted(true);
        let (this, id, session_gen) = (Rc::downgrade(self), shot.id, self.session_generation.get());
        media.connect_prepared_notify(move |media| {
            let Some(this) = this.upgrade() else { return };
            let current = this.animation.borrow().as_ref() == Some(media);
            if current
                && this.session_generation.get() == session_gen
                && media.is_prepared()
                && media.error().is_none()
                && this.wants(id, 0)
            {
                this.picture.set_paintable(Some(media));
            }
        });
        media.play();
        self.animation.replace(Some(media));
    }

    /// Show the shot from the cache, marking it most recently used.
    fn display_cached(&self, shot: &Shot) -> bool {
        {
            let mut cache = self.cache.borrow_mut();
            let Some(index) = cache.iter().position(|f| f.id == shot.id && f.turns == shot.turns) else {
                return false;
            };
            let full = cache.remove(index).unwrap();
            self.has_full.set(true);
            self.picture.set_paintable(Some(&full.texture));
            self.set_main_caption(&shot.label, Some(full.dimensions));
            self.info.set_label(&full.info);
            cache.push_back(full);
        }
        self.layout();
        true
    }

    fn display_cached_ref(&self, shot: &Shot) -> bool {
        {
            let mut cache = self.cache.borrow_mut();
            let Some(index) = cache.iter().position(|f| f.id == shot.id && f.turns == shot.turns) else {
                return false;
            };
            let full = cache.remove(index).unwrap();
            self.ref_has_full.set(true);
            self.ref_picture.set_paintable(Some(&full.texture));
            self.set_ref_caption(&shot.label, Some(full.dimensions));
            self.ref_info.set_label(&full.info);
            cache.push_back(full);
        }
        self.layout_ref();
        true
    }

    /// Decode into the cache; display if it is (still) the image wanted.
    /// `then` are fetched afterwards, so they never compete with `shot`.
    fn fetch(self: &Rc<Self>, shot: Shot, then: Vec<Shot>) {
        let known = self.cache.borrow().iter().any(|f| f.id == shot.id && f.turns == shot.turns);
        if known || !self.loading.borrow_mut().insert(shot.id) {
            for next in then {
                self.fetch(next, Vec::new());
            }
            return;
        }
        let this = self.clone();
        let session_gen = self.session_generation.get();
        glib::spawn_future_local(async move {
            let job = shot.clone();
            let loaded = gio::spawn_blocking(move || {
                let dimensions = Pixbuf::file_info(&job.path).map(|(_, w, h)| (w, h));
                (thumbs::decode(&job.path, MAX_EDGE, job.turns), dimensions, facts(&job.path))
            })
            .await;
            if this.session_generation.get() != session_gen {
                return;
            }
            this.loading.borrow_mut().remove(&shot.id);
            if let Ok((Some(texture), dimensions, (sideways, info))) = loaded {
                let (w, h) = dimensions.unwrap_or((texture.width(), texture.height()));
                // Dimensions as shown: EXIF orientation and pending rotation applied.
                let dimensions = if sideways != (shot.turns % 2 == 1) { (h, w) } else { (w, h) };
                {
                    let mut cache = this.cache.borrow_mut();
                    cache.retain(|f| f.id != shot.id);
                    cache.push_back(Full { id: shot.id, turns: shot.turns, texture, dimensions, info });
                    while cache.len() > CACHED {
                        cache.pop_front();
                    }
                }
                if this.wants(shot.id, shot.turns) && !this.has_full.get() {
                    this.display_cached(&shot);
                    this.animate(&shot);
                    this.fetch_original(shot.id);
                }
                let ref_matches = this
                    .ref_shot
                    .borrow()
                    .as_ref()
                    .filter(|s| s.id == shot.id && s.turns == shot.turns)
                    .cloned();
                if let Some(ref_shot) = ref_matches {
                    if !this.ref_has_full.get() {
                        this.display_cached_ref(&ref_shot);
                        this.fetch_original_ref(&ref_shot);
                    }
                }
            }
            for next in then {
                this.fetch(next, Vec::new());
            }
        });
    }

    fn cached_dimensions(&self, id: ImageId) -> Option<(i32, i32)> {
        self.cached_dimensions_for(id, self.target_turns.get())
    }

    fn cached_dimensions_for(&self, id: ImageId, turns: u8) -> Option<(i32, i32)> {
        self.cache.borrow().iter().find(|f| f.id == id && f.turns == turns).map(|f| f.dimensions)
    }

    fn refresh_main_caption(&self) {
        if let Some(id) = self.target.get() {
            let label = self.target_label.borrow().clone();
            self.set_main_caption(&label, self.cached_dimensions(id));
        }
    }

    fn set_main_caption(&self, label: &str, dimensions: Option<(i32, i32)>) {
        let mut text = if self.is_comparing() { format!("B  ·  {label}") } else { label.to_string() };
        if let Some((w, h)) = dimensions {
            text.push_str(&format!("  ·  {w}×{h}"));
        }
        self.caption.set_label(&text);
    }

    fn set_ref_caption(&self, label: &str, dimensions: Option<(i32, i32)>) {
        let mut text = format!("A  ·  {label}");
        if let Some((w, h)) = dimensions {
            text.push_str(&format!("  ·  {w}×{h}"));
        }
        self.ref_caption.set_label(&text);
    }
}

fn fitted_rect(
    area_w: f64,
    area_h: f64,
    dims: Option<(i32, i32)>,
    picture: &gtk::Picture,
) -> Option<(f64, f64, f64, f64)> {
    let (iw, ih) = dims.filter(|&(w, h)| w > 0 && h > 0)?;
    let (iw, ih) = (iw as f64, ih as f64);
    let scale = match picture.content_fit() {
        gtk::ContentFit::ScaleDown => (area_w / iw).min(area_h / ih).min(1.0),
        _ => (area_w / iw).min(area_h / ih),
    };
    let (draw_w, draw_h) = (iw * scale, ih * scale);
    let ox = (area_w - draw_w) / 2.0;
    let oy = (area_h - draw_h) / 2.0;
    Some((ox, oy, draw_w, draw_h))
}

/// Draw crisp face bounding boxes & `@person` labels aligned to the rendered image.
/// When `highlight` is non-empty (e.g. filtering `@person_01` in a group shot),
/// matching faces pop with thick vivid boxes while other faces dim subtly.
fn draw_face_boxes(
    cr: &cairo::Context,
    area_w: f64,
    area_h: f64,
    dims: Option<(i32, i32)>,
    picture: &gtk::Picture,
    faces: &[FaceBox],
    turns: u8,
    highlight: &[String],
    focus: Option<i64>,
) {
    let Some((ox, oy, draw_w, draw_h)) = fitted_rect(area_w, area_h, dims, picture) else { return };
    let filtering_people = !highlight.is_empty() || focus.is_some();
    let highlighted = |face: &FaceBox| match focus {
        Some(id) => face.id == id,
        None => face.person.as_ref().is_some_and(|p| highlight.iter().any(|h| p.contains(h))),
    };

    cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(12.0);

    // Draw dimmed boxes first so highlighted boxes and labels always sit on top.
    let mut order: Vec<usize> = (0..faces.len()).collect();
    order.sort_by_key(|&i| highlighted(&faces[i]));

    for idx in order {
        let face = &faces[idx];
        let is_hi = highlighted(face);
        let dimmed = filtering_people && !is_hi;

        let (nx, ny, nw, nh) = rotate_box(face.x as f64, face.y as f64, face.w as f64, face.h as f64, turns % 4);
        let x = ox + nx * draw_w;
        let y = oy + ny * draw_h;
        let w = nw * draw_w;
        let h = nh * draw_h;

        if dimmed {
            cr.set_line_width(1.2);
            cr.set_source_rgba(0.85, 0.85, 0.88, 0.35);
            cr.rectangle(x, y, w, h);
            let _ = cr.stroke();
            continue;
        }

        let lw = if is_hi { 3.5 } else { 2.0 };
        cr.set_line_width(lw + 2.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.80);
        cr.rectangle(x, y, w, h);
        let _ = cr.stroke();

        cr.set_line_width(lw);
        if is_hi {
            cr.set_source_rgba(0.25, 0.95, 0.65, 1.0);
        } else if face.person.is_some() {
            cr.set_source_rgba(0.45, 0.85, 1.0, 0.95);
        } else {
            cr.set_source_rgba(0.95, 0.80, 0.35, 0.90);
        }
        cr.rectangle(x, y, w, h);
        let _ = cr.stroke();

        let tag = match &face.person {
            Some(name) => format!("@{name}"),
            None => "?".into(),
        };
        if let Ok(ext) = cr.text_extents(&tag) {
            let pad_x = 5.0;
            let pad_y = 3.0;
            let bw = ext.width() + pad_x * 2.0;
            let bh = ext.height() + pad_y * 2.0;
            let ly = if y - bh - 2.0 >= 0.0 { y - bh - 2.0 } else { y + 2.0 };
            if is_hi {
                cr.set_source_rgba(0.25, 0.95, 0.65, 0.95);
            } else {
                cr.set_source_rgba(0.08, 0.08, 0.10, 0.82);
            }
            cr.rectangle(x, ly, bw, bh);
            let _ = cr.fill();
            if is_hi {
                cr.set_source_rgba(0.05, 0.08, 0.07, 1.0);
            } else {
                cr.set_source_rgba(0.96, 0.97, 0.99, 0.98);
            }
            cr.move_to(x + pad_x - ext.x_bearing(), ly + pad_y - ext.y_bearing());
            let _ = cr.show_text(&tag);
        }
    }
}

fn rotate_box(x: f64, y: f64, w: f64, h: f64, turns: u8) -> (f64, f64, f64, f64) {
    match turns % 4 {
        1 => (1.0 - (y + h), x, h, w),
        2 => (1.0 - (x + w), 1.0 - (y + h), w, h),
        3 => (y, 1.0 - (x + w), h, w),
        _ => (x, y, w, h),
    }
}

/// Format clickable `loc:` places, `@people` (bold links), unnamed face count, and `#tags`.
fn format_meta_tags_markup(meta: &ImageMeta) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !meta.location.is_empty() {
        let loc_parts: Vec<String> = meta
            .location
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|part| {
                let token = query::format_facet('L', &part.to_lowercase());
                let href = glib::markup_escape_text(&token);
                let text = glib::markup_escape_text(part);
                format!("<a href=\"{href}\">{text}</a>")
            })
            .collect();
        if !loc_parts.is_empty() {
            sections.push(loc_parts.join(", "));
        }
    }
    let mut people_chips: Vec<String> = Vec::new();
    for person in &meta.people {
        let token = query::format_facet('@', person);
        let href = glib::markup_escape_text(&token);
        let text = glib::markup_escape_text(&format!("@{person}"));
        people_chips.push(format!("<b><a href=\"{href}\">{text}</a></b>"));
    }
    if meta.face_count > meta.people.len() {
        let extra = meta.face_count - meta.people.len();
        let word = if extra == 1 { "face" } else { "faces" };
        if meta.people.is_empty() {
            people_chips.push(format!("{extra} {word}"));
        } else {
            people_chips.push(format!("+{extra} {word}"));
        }
    }
    if !people_chips.is_empty() {
        sections.push(people_chips.join("  "));
    }
    let mut tag_chips: Vec<String> = Vec::new();
    for tag in &meta.tags {
        let token = query::format_facet('#', tag);
        let href = glib::markup_escape_text(&token);
        let text = glib::markup_escape_text(&format!("#{tag}"));
        tag_chips.push(format!("<a href=\"{href}\">{text}</a>"));
    }
    if !tag_chips.is_empty() {
        sections.push(tag_chips.join("  "));
    }
    sections.join("  ·  ")
}

/// Blocking: is the image stored sideways (EXIF), and its info line.
fn facts(path: &std::path::Path) -> (bool, String) {
    use std::io::Read;
    let mut facts = Vec::new();
    if let Ok(meta) = path.metadata() {
        facts.push(glib::format_size(meta.len()).to_string());
        let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let modified = modified.and_then(|d| glib::DateTime::from_unix_local(d.as_secs() as i64).ok());
        if let Some(text) = modified.and_then(|d| d.format("%Y-%m-%d %H:%M").ok()) {
            facts.push(format!("modified {text}"));
        }
    }
    let mut head = Vec::new();
    if crate::cli::is_jpeg(path) {
        let _ = std::fs::File::open(path).map(|f| f.take(128 * 1024).read_to_end(&mut head));
    }
    let exif = crate::exif::Exif::find(&head);
    let sideways = exif.as_ref().and_then(|e| e.orientation()).is_some_and(|(_, _, o)| crate::exif::is_sideways(o));
    facts.extend(exif.map(|e| e.summary()).unwrap_or_default());
    (sideways, facts.join("  ·  "))
}
