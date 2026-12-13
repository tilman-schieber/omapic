//! World map view: an offline Natural Earth base map (from `omapicd maps pull`) drawn in the
//! theme's colours, with the shown photos as dots. Click a dot or shift-drag a box to filter.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{cairo, gdk, glib};

use crate::model::ImageId;
use crate::query::GeoArea;
use crate::theme::Theme;

/// A photo with a GPS position, in display order (first = shown first in the grid).
pub struct MapPoint {
    pub id: ImageId,
    pub lat: f64,
    pub lon: f64,
    /// Short place name for labels ("Rio de Janeiro").
    pub place: String,
}

/// Pixel size of the screen grid photos are clustered on.
const CLUSTER_CELL: f64 = 44.0;
/// World widths in pixels: fully zoomed out, and the closest zoom.
const MIN_SCALE: f64 = 256.0;
const MAX_SCALE: f64 = 256.0 * 32768.0;
/// Above this world width the detailed (1:10M) layers are drawn.
const DETAIL_SCALE: f64 = 256.0 * 12.0;
const MAX_LAT: f64 = 85.05;

struct Ring {
    /// min_lon, min_lat, max_lon, max_lat
    bbox: [f32; 4],
    pts: Vec<(f32, f32)>,
}

struct Place {
    name: String,
    lon: f64,
    lat: f64,
    rank: i32,
}

#[derive(Default)]
struct BaseMap {
    land: [Vec<Ring>; 2],
    lakes: [Vec<Ring>; 2],
    borders: [Vec<Ring>; 2],
    places: Vec<Place>,
}

pub fn maps_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    Some(data.join("omapic").join("maps"))
}

fn read_rings(bytes: &[u8]) -> Option<Vec<Ring>> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let slice = bytes.get(at..at + n)?;
        at += n;
        Some(slice)
    };
    if take(8)? != b"OMRINGS1" {
        return None;
    }
    let u32_of = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    let f32_of = |b: &[u8]| f32::from_le_bytes(b.try_into().unwrap());
    let count = u32_of(take(4)?) as usize;
    let mut rings = Vec::with_capacity(count);
    for _ in 0..count {
        let n = u32_of(take(4)?) as usize;
        let b = take(16)?;
        let bbox = [f32_of(&b[0..4]), f32_of(&b[4..8]), f32_of(&b[8..12]), f32_of(&b[12..16])];
        let raw = take(n * 8)?;
        let pts = raw.chunks_exact(8).map(|c| (f32_of(&c[0..4]), f32_of(&c[4..8]))).collect();
        rings.push(Ring { bbox, pts });
    }
    Some(rings)
}

impl BaseMap {
    fn load() -> Option<Self> {
        let dir = maps_dir()?;
        let rings = |name: &str| std::fs::read(dir.join(name)).ok().and_then(|b| read_rings(&b));
        let land50 = rings("land50.rings")?;
        let places = std::fs::read_to_string(dir.join("places.tsv"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                Some(Place {
                    name: f.next()?.to_string(),
                    lon: f.next()?.parse().ok()?,
                    lat: f.next()?.parse().ok()?,
                    rank: f.next()?.parse().ok()?,
                })
            })
            .collect::<Vec<_>>();
        let mut places = places;
        places.sort_by_key(|p| p.rank);
        Some(BaseMap {
            land: [rings("land10.rings").unwrap_or_default(), land50],
            lakes: [rings("lakes10.rings").unwrap_or_default(), rings("lakes50.rings").unwrap_or_default()],
            borders: [rings("borders10.rings").unwrap_or_default(), rings("borders50.rings").unwrap_or_default()],
            places,
        })
    }
}

fn merc_x(lon: f64) -> f64 {
    (lon + 180.0) / 360.0
}

fn merc_y(lat: f64) -> f64 {
    let lat = lat.clamp(-MAX_LAT, MAX_LAT).to_radians();
    (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0
}

fn lon_of(x: f64) -> f64 {
    x * 360.0 - 180.0
}

fn lat_of(y: f64) -> f64 {
    (std::f64::consts::PI * (1.0 - 2.0 * y)).sinh().atan().to_degrees()
}

#[derive(Clone, Copy)]
struct Rgb(f64, f64, f64);

impl Rgb {
    fn parse(hex: &str) -> Rgb {
        let h = hex.trim_start_matches('#');
        let h: String = if h.len() == 3 { h.chars().flat_map(|c| [c, c]).collect() } else { h.chars().take(6).collect() };
        let v = |i: usize| u8::from_str_radix(h.get(i..i + 2).unwrap_or("80"), 16).unwrap_or(128) as f64 / 255.0;
        Rgb(v(0), v(2), v(4))
    }

    fn mix(self, other: Rgb, t: f64) -> Rgb {
        Rgb(self.0 + (other.0 - self.0) * t, self.1 + (other.1 - self.1) * t, self.2 + (other.2 - self.2) * t)
    }

    fn set(self, cr: &cairo::Context, alpha: f64) {
        cr.set_source_rgba(self.0, self.1, self.2, alpha);
    }
}

struct Palette {
    water: Rgb,
    land: Rgb,
    ink: Rgb,
    accent: Rgb,
    muted: Rgb,
}

impl Palette {
    fn from_theme(theme: &Theme) -> Self {
        let bg = Rgb::parse(theme.color("background"));
        let fg = Rgb::parse(theme.color("foreground"));
        Palette {
            water: bg,
            land: bg.mix(fg, 0.62),
            ink: bg,
            accent: Rgb::parse(theme.color("accent")),
            muted: Rgb::parse(theme.color("muted")),
        }
    }
}

/// A group of nearby photos, as drawn last.
struct Cluster {
    sx: f64,
    sy: f64,
    r: f64,
    /// Indices into `points`, in display order.
    members: Vec<usize>,
    place: String,
}

pub struct MapView {
    pub root: gtk::DrawingArea,
    base: RefCell<Option<Option<Rc<BaseMap>>>>,
    palette: RefCell<Palette>,
    points: RefCell<Vec<MapPoint>>,
    without_location: Cell<usize>,
    /// Map centre in Mercator units (0..1) and world width in pixels.
    center: Cell<(f64, f64)>,
    scale: Cell<f64>,
    clusters: RefCell<Vec<Cluster>>,
    hovered: Cell<Option<usize>>,
    highlight: Cell<Option<(f64, f64)>>,
    /// Drag state: centre at drag start, and whether it draws a selection box.
    drag_from: Cell<Option<(f64, f64)>>,
    boxing: Cell<bool>,
    selection_box: Cell<Option<(f64, f64, f64, f64)>>,
    /// Point set the view was last fitted to (count, first, last).
    fitted_for: Cell<Option<(usize, ImageId, ImageId)>>,
    /// Fit on the next draw, once the widget has its real size.
    pending_fit: Cell<bool>,
    on_hover: RefCell<Option<Box<dyn Fn(Option<ImageId>)>>>,
    on_pick: RefCell<Option<Box<dyn Fn(GeoArea, usize, String)>>>,
}

impl MapView {
    pub fn new(theme: &Theme) -> Rc<Self> {
        let root = gtk::DrawingArea::builder().hexpand(true).vexpand(true).focusable(true).build();
        let map = Rc::new(MapView {
            root,
            base: RefCell::new(None),
            palette: RefCell::new(Palette::from_theme(theme)),
            points: RefCell::default(),
            without_location: Cell::new(0),
            center: Cell::new((0.5, 0.42)),
            scale: Cell::new(MIN_SCALE * 3.0),
            clusters: RefCell::default(),
            hovered: Cell::new(None),
            highlight: Cell::new(None),
            drag_from: Cell::new(None),
            boxing: Cell::new(false),
            selection_box: Cell::new(None),
            fitted_for: Cell::new(None),
            pending_fit: Cell::new(true),
            on_hover: RefCell::default(),
            on_pick: RefCell::default(),
        });
        map.connect();
        map
    }

    pub fn set_theme(&self, theme: &Theme) {
        *self.palette.borrow_mut() = Palette::from_theme(theme);
        self.root.queue_draw();
    }

    pub fn connect_hover(&self, f: impl Fn(Option<ImageId>) + 'static) {
        *self.on_hover.borrow_mut() = Some(Box::new(f));
    }

    /// Called with the picked area, its photo count and a place name.
    pub fn connect_pick(&self, f: impl Fn(GeoArea, usize, String) + 'static) {
        *self.on_pick.borrow_mut() = Some(Box::new(f));
    }

    pub fn has_base_map(&self) -> bool {
        self.base_map().is_some()
    }

    fn base_map(&self) -> Option<Rc<BaseMap>> {
        self.base.borrow_mut().get_or_insert_with(|| BaseMap::load().map(Rc::new)).clone()
    }

    /// Replace the photos shown; fits the view when the set changed.
    pub fn set_points(&self, points: Vec<MapPoint>, without_location: usize) {
        let key = points.first().zip(points.last()).map(|(a, b)| (points.len(), a.id, b.id));
        *self.points.borrow_mut() = points;
        self.without_location.set(without_location);
        self.hovered.set(None);
        if key != self.fitted_for.get() {
            self.fitted_for.set(key);
            self.fit();
        }
        self.root.queue_draw();
    }

    pub fn set_highlight(&self, coords: Option<(f64, f64)>) {
        if self.highlight.replace(coords) != coords {
            self.root.queue_draw();
        }
    }

    /// Zoom to show every photo (the whole world when there are none).
    pub fn fit(&self) {
        self.pending_fit.set(true);
        self.root.queue_draw();
    }

    fn fit_now(&self, w: f64, h: f64) {
        let points = self.points.borrow();
        if points.is_empty() {
            self.center.set((0.5, 0.45));
            self.scale.set(self.min_scale());
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for p in points.iter() {
            let (x, y) = (merc_x(p.lon), merc_y(p.lat));
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        let span = ((x1 - x0) / w).max((y1 - y0) / h).max(1e-9);
        self.center.set(((x0 + x1) / 2.0, (y0 + y1) / 2.0));
        self.scale.set((0.8 / span).clamp(self.min_scale(), 256.0 * 4096.0));
    }

    /// Fully zoomed out, the world is as wide as the view.
    fn min_scale(&self) -> f64 {
        self.size().0.max(MIN_SCALE)
    }

    pub fn zoom_by(&self, factor: f64, at: Option<(f64, f64)>) {
        let (w, h) = self.size();
        let (ax, ay) = at.unwrap_or((w / 2.0, h / 2.0));
        let (cx, cy) = self.center.get();
        let s = self.scale.get();
        let world = (cx + (ax - w / 2.0) / s, cy + (ay - h / 2.0) / s);
        let ns = (s * factor).clamp(self.min_scale(), MAX_SCALE);
        self.scale.set(ns);
        self.set_center(world.0 - (ax - w / 2.0) / ns, world.1 - (ay - h / 2.0) / ns);
        self.hover_at(None);
    }

    /// Pan by a fraction of the view size.
    pub fn pan(&self, fx: f64, fy: f64) {
        let (w, h) = self.size();
        let (cx, cy) = self.center.get();
        let s = self.scale.get();
        self.set_center(cx + fx * w / s, cy + fy * h / s);
    }

    fn set_center(&self, x: f64, y: f64) {
        self.center.set((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
        self.root.queue_draw();
    }

    /// Pick the hovered cluster (Enter).
    pub fn pick_hovered(&self) -> bool {
        match self.hovered.get() {
            Some(i) => {
                self.pick_cluster(i);
                true
            }
            None => false,
        }
    }

    fn size(&self) -> (f64, f64) {
        (self.root.width().max(200) as f64, self.root.height().max(200) as f64)
    }

    fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        let (w, h) = self.size();
        let (cx, cy) = self.center.get();
        let s = self.scale.get();
        ((x - cx) * s + w / 2.0, (y - cy) * s + h / 2.0)
    }

    fn to_world(&self, sx: f64, sy: f64) -> (f64, f64) {
        let (w, h) = self.size();
        let (cx, cy) = self.center.get();
        let s = self.scale.get();
        (cx + (sx - w / 2.0) / s, cy + (sy - h / 2.0) / s)
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.root.set_draw_func(move |_, cr, w, h| {
            if let Some(map) = weak.upgrade() {
                map.draw(cr, w as f64, h as f64);
            }
        });

        let drag = gtk::GestureDrag::new();
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |gesture, _, _| {
            let Some(map) = weak.upgrade() else { return };
            map.root.grab_focus();
            let shift = gesture.current_event_state().contains(gdk::ModifierType::SHIFT_MASK);
            map.boxing.set(shift);
            map.drag_from.set(Some(map.center.get()));
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |gesture, dx, dy| {
            let Some(map) = weak.upgrade() else { return };
            let Some((sx, sy)) = gesture.start_point() else { return };
            if map.boxing.get() {
                map.selection_box.set(Some((sx, sy, sx + dx, sy + dy)));
                map.root.queue_draw();
            } else if let Some((cx, cy)) = map.drag_from.get() {
                let s = map.scale.get();
                map.set_center(cx - dx / s, cy - dy / s);
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |gesture, dx, dy| {
            let Some(map) = weak.upgrade() else { return };
            let Some((sx, sy)) = gesture.start_point() else { return };
            map.drag_from.set(None);
            let selection = map.selection_box.take();
            if dx.abs() + dy.abs() < 4.0 {
                map.root.queue_draw();
                if let Some(i) = map.cluster_at(sx, sy) {
                    map.pick_cluster(i);
                }
            } else if let Some((x0, y0, x1, y1)) = selection {
                map.root.queue_draw();
                map.pick_box(x0, y0, x1, y1);
            }
        });
        self.root.add_controller(drag);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let pointer: Rc<Cell<Option<(f64, f64)>>> = Rc::default();
        let weak = Rc::downgrade(self);
        let at = pointer.clone();
        scroll.connect_scroll(move |_, _, dy| {
            if let Some(map) = weak.upgrade() {
                map.zoom_by(2f64.powf(-dy * 0.5), at.get());
            }
            glib::Propagation::Stop
        });
        self.root.add_controller(scroll);

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        let at = pointer.clone();
        motion.connect_motion(move |_, x, y| {
            at.set(Some((x, y)));
            if let Some(map) = weak.upgrade() {
                if map.drag_from.get().is_none() {
                    map.hover_at(Some((x, y)));
                }
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            pointer.set(None);
            if let Some(map) = weak.upgrade() {
                map.hover_at(None);
            }
        });
        self.root.add_controller(motion);

        let double = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        double.connect_pressed(move |_, n, x, y| {
            if n == 2 {
                if let Some(map) = weak.upgrade() {
                    map.zoom_by(2.0, Some((x, y)));
                }
            }
        });
        self.root.add_controller(double);
    }

    fn cluster_at(&self, x: f64, y: f64) -> Option<usize> {
        self.clusters
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, c)| (i, (c.sx - x).hypot(c.sy - y) - c.r))
            .filter(|&(_, d)| d <= 6.0)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    fn hover_at(&self, at: Option<(f64, f64)>) {
        let hit = at.and_then(|(x, y)| self.cluster_at(x, y));
        if self.hovered.replace(hit) != hit {
            self.root.queue_draw();
            let id = hit.and_then(|i| {
                let first = *self.clusters.borrow()[i].members.first()?;
                Some(self.points.borrow()[first].id)
            });
            if let Some(f) = self.on_hover.borrow().as_ref() {
                f(id);
            }
        }
    }

    fn pick_cluster(&self, index: usize) {
        let (area, count, place) = {
            let clusters = self.clusters.borrow();
            let Some(cluster) = clusters.get(index) else { return };
            let points = self.points.borrow();
            let (mut s, mut w, mut n, mut e) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for &m in &cluster.members {
                let p = &points[m];
                (s, w, n, e) = (s.min(p.lat), w.min(p.lon), n.max(p.lat), e.max(p.lon));
            }
            // A little slack (~100 m) so rounding never drops a photo on the edge.
            let pad = 0.001;
            (GeoArea::bbox(s - pad, w - pad, n + pad, e + pad), cluster.members.len(), cluster.place.clone())
        };
        if let Some(f) = self.on_pick.borrow().as_ref() {
            f(area, count, place);
        }
    }

    fn pick_box(&self, x0: f64, y0: f64, x1: f64, y1: f64) {
        let (wx0, wy0) = self.to_world(x0.min(x1), y0.min(y1));
        let (wx1, wy1) = self.to_world(x0.max(x1), y0.max(y1));
        let (north, west, south, east) = (lat_of(wy0), lon_of(wx0), lat_of(wy1), lon_of(wx1));
        let area = GeoArea::bbox(south, west, north, east);
        let points = self.points.borrow();
        let inside: Vec<&MapPoint> = points.iter().filter(|p| area.contains(p.lat, p.lon)).collect();
        let place = most_common(inside.iter().map(|p| p.place.as_str()));
        let count = inside.len();
        drop(points);
        if let Some(f) = self.on_pick.borrow().as_ref() {
            f(area, count, place);
        }
    }

    fn draw(&self, cr: &cairo::Context, w: f64, h: f64) {
        if self.pending_fit.replace(false) {
            self.fit_now(w, h);
        }
        let pal = self.palette.borrow();
        pal.water.set(cr, 1.0);
        let _ = cr.paint();
        let s = self.scale.get();
        // Don't show empty space above/below the world: keep it filled.
        let (wx0, wy0) = self.to_world(0.0, 0.0);
        let (wx1, wy1) = self.to_world(w, h);
        let view = [lon_of(wx0) as f32, lat_of(wy1.min(1.0)) as f32, lon_of(wx1) as f32, lat_of(wy0.max(0.0)) as f32];
        let base = self.base_map();
        let lod = if s >= DETAIL_SCALE { 0 } else { 1 };

        if let Some(base) = &base {
            // Land, then lakes cut back out in water colour.
            self.trace_rings(cr, &base.land[lod], view, true);
            cr.set_fill_rule(cairo::FillRule::EvenOdd);
            pal.land.set(cr, 1.0);
            let _ = cr.fill();
            self.trace_rings(cr, &base.lakes[lod], view, true);
            pal.water.set(cr, 1.0);
            let _ = cr.fill();
            self.trace_rings(cr, &base.borders[lod], view, false);
            pal.ink.set(cr, 0.35);
            cr.set_line_width(0.8);
            cr.set_dash(&[3.0, 2.0], 0.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
        self.draw_graticule(cr, w, h, view, &pal);
        cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        let mut taken: Vec<(f64, f64, f64, f64)> = Vec::new();
        self.draw_clusters(cr, w, h, &pal, &mut taken);
        if let Some(base) = &base {
            self.draw_places(cr, w, h, &base.places, &pal, &mut taken);
        }
        self.draw_hover_label(cr, w, &pal);
        if let Some((lat, lon)) = self.highlight.get() {
            let (x, y) = self.to_screen(merc_x(lon), merc_y(lat));
            pal.ink.set(cr, 0.9);
            cr.set_line_width(2.5);
            cr.arc(x, y, 7.0, 0.0, std::f64::consts::TAU);
            let _ = cr.stroke();
            pal.land.mix(Rgb(1.0, 1.0, 1.0), 0.5).set(cr, 1.0);
            cr.set_line_width(1.2);
            cr.arc(x, y, 7.0, 0.0, std::f64::consts::TAU);
            let _ = cr.stroke();
        }
        if let Some((x0, y0, x1, y1)) = self.selection_box.get() {
            cr.rectangle(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs());
            pal.accent.set(cr, 0.15);
            let _ = cr.fill_preserve();
            pal.accent.set(cr, 0.9);
            cr.set_line_width(1.5);
            let _ = cr.stroke();
        }
        self.draw_footer(cr, w, h, base.is_some(), &pal);
    }

    fn trace_rings(&self, cr: &cairo::Context, rings: &[Ring], view: [f32; 4], close: bool) {
        cr.new_path();
        for ring in rings {
            let b = ring.bbox;
            if b[2] < view[0] || b[0] > view[2] || b[3] < view[1] || b[1] > view[3] || b[3] < -60.0 {
                continue;
            }
            let mut last: Option<(f64, f64)> = None;
            for (i, &(lon, lat)) in ring.pts.iter().enumerate() {
                let (x, y) = self.to_screen(merc_x(lon as f64), merc_y(lat as f64));
                match last {
                    None => cr.move_to(x, y),
                    Some((lx, ly)) if (x - lx).abs() + (y - ly).abs() < 0.8 && i + 1 < ring.pts.len() => continue,
                    Some(_) => cr.line_to(x, y),
                }
                last = Some((x, y));
            }
            if close {
                cr.close_path();
            }
        }
    }

    fn draw_graticule(&self, cr: &cairo::Context, w: f64, h: f64, view: [f32; 4], pal: &Palette) {
        let s = self.scale.get();
        let step = [30.0, 15.0, 10.0, 5.0, 2.0, 1.0, 0.5, 0.25, 0.1, 0.05, 0.02, 0.01]
            .into_iter()
            .rev()
            .find(|deg: &f64| deg / 360.0 * s >= 90.0)
            .unwrap_or(30.0);
        pal.land.set(cr, 0.10);
        cr.set_line_width(1.0);
        let mut lon = (view[0] as f64 / step).floor() * step;
        while lon <= view[2] as f64 {
            let (x, _) = self.to_screen(merc_x(lon), 0.0);
            cr.move_to(x.round() + 0.5, 0.0);
            cr.line_to(x.round() + 0.5, h);
            lon += step;
        }
        let mut lat = (view[1] as f64 / step).floor() * step;
        while lat <= view[3] as f64 {
            let (_, y) = self.to_screen(0.0, merc_y(lat));
            cr.move_to(0.0, y.round() + 0.5);
            cr.line_to(w, y.round() + 0.5);
            lat += step;
        }
        let _ = cr.stroke();
    }

    fn draw_clusters(&self, cr: &cairo::Context, w: f64, h: f64, pal: &Palette, taken: &mut Vec<(f64, f64, f64, f64)>) {
        let points = self.points.borrow();
        let mut cells: HashMap<(i64, i64), usize> = HashMap::new();
        let mut clusters: Vec<(f64, f64, Vec<usize>)> = Vec::new();
        for (i, p) in points.iter().enumerate() {
            let (x, y) = self.to_screen(merc_x(p.lon), merc_y(p.lat));
            if x < -CLUSTER_CELL || y < -CLUSTER_CELL || x > w + CLUSTER_CELL || y > h + CLUSTER_CELL {
                continue;
            }
            let key = ((x / CLUSTER_CELL).floor() as i64, (y / CLUSTER_CELL).floor() as i64);
            let idx = *cells.entry(key).or_insert_with(|| {
                clusters.push((0.0, 0.0, Vec::new()));
                clusters.len() - 1
            });
            let c = &mut clusters[idx];
            c.0 += x;
            c.1 += y;
            c.2.push(i);
        }
        // Merge grid cells whose dots would overlap, biggest first.
        let radius = |n: usize| (3.5 + 2.6 * (n as f64).log2()).min(17.0);
        clusters.sort_by_key(|c| std::cmp::Reverse(c.2.len()));
        let mut merged: Vec<(f64, f64, Vec<usize>)> = Vec::new();
        for (sx, sy, members) in clusters {
            let (x, y) = (sx / members.len() as f64, sy / members.len() as f64);
            let near = merged.iter().position(|(mx, my, mm)| {
                let (cx, cy) = (mx / mm.len() as f64, my / mm.len() as f64);
                (cx - x).hypot(cy - y) < radius(mm.len()) + radius(members.len()) + 2.0
            });
            match near {
                Some(i) => {
                    let m = &mut merged[i];
                    m.0 += sx;
                    m.1 += sy;
                    m.2.extend(members);
                }
                None => merged.push((sx, sy, members)),
            }
        }
        let mut drawn: Vec<Cluster> = merged
            .into_iter()
            .map(|(sx, sy, mut members)| {
                members.sort_unstable();
                let n = members.len();
                let place = most_common(members.iter().map(|&m| points[m].place.as_str()));
                Cluster { sx: sx / n as f64, sy: sy / n as f64, r: radius(n), members, place }
            })
            .collect();
        // Big clusters on top.
        drawn.sort_by_key(|c| c.members.len());
        let hovered = self.hovered.get();
        cr.set_font_size(10.5);
        for (i, c) in drawn.iter().enumerate() {
            pal.accent.set(cr, 0.22);
            cr.arc(c.sx, c.sy, c.r + 4.0, 0.0, std::f64::consts::TAU);
            let _ = cr.fill();
            pal.accent.set(cr, if hovered == Some(i) { 1.0 } else { 0.85 });
            cr.arc(c.sx, c.sy, c.r, 0.0, std::f64::consts::TAU);
            let _ = cr.fill_preserve();
            pal.ink.set(cr, 0.8);
            cr.set_line_width(1.2);
            let _ = cr.stroke();
            if c.members.len() >= 10 {
                let text = c.members.len().to_string();
                if let Ok(ext) = cr.text_extents(&text) {
                    let (tx, ty) = (c.sx + c.r + 4.0, c.sy + ext.height() / 2.0);
                    halo_text(cr, &text, tx, ty, pal.ink, pal.land, 1.0);
                    taken.push((tx, ty - ext.height(), tx + ext.x_advance(), ty));
                }
            }
            taken.push((c.sx - c.r, c.sy - c.r, c.sx + c.r, c.sy + c.r));
        }
        drop(points);
        // Indices refer to the sorted order from here on.
        if let Some(i) = hovered {
            if i >= drawn.len() {
                self.hovered.set(None);
            }
        }
        *self.clusters.borrow_mut() = drawn;
    }

    fn draw_places(&self, cr: &cairo::Context, w: f64, h: f64, places: &[Place], pal: &Palette, taken: &mut Vec<(f64, f64, f64, f64)>) {
        let zoom = (self.scale.get() / 256.0).log2();
        let max_rank = (zoom * 1.6).floor() as i32 - 1;
        cr.set_font_size(11.0);
        let mut shown = 0;
        for place in places.iter().take_while(|p| p.rank <= max_rank) {
            let (x, y) = self.to_screen(merc_x(place.lon), merc_y(place.lat));
            if x < 0.0 || y < 0.0 || x > w || y > h {
                continue;
            }
            let Ok(ext) = cr.text_extents(&place.name) else { continue };
            let rect = (x - 3.0, y - ext.height() - 4.0, x + 8.0 + ext.x_advance(), y + 4.0);
            if taken.iter().any(|t| rect.0 < t.2 && rect.2 > t.0 && rect.1 < t.3 && rect.3 > t.1) {
                continue;
            }
            taken.push(rect);
            pal.ink.set(cr, 0.75);
            cr.arc(x, y, 2.2, 0.0, std::f64::consts::TAU);
            let _ = cr.fill();
            halo_text(cr, &place.name, x + 6.0, y + ext.height() / 2.0 - 1.0, pal.ink, pal.land, 0.85);
            shown += 1;
            if shown > 60 {
                break;
            }
        }
    }

    fn draw_hover_label(&self, cr: &cairo::Context, w: f64, pal: &Palette) {
        let Some(i) = self.hovered.get() else { return };
        let clusters = self.clusters.borrow();
        let Some(c) = clusters.get(i) else { return };
        let n = c.members.len();
        let text = match (c.place.is_empty(), n) {
            (true, 1) => "1 photo".to_string(),
            (true, _) => format!("{n} photos"),
            (false, 1) => format!("{} · 1 photo", c.place),
            (false, _) => format!("{} · {n} photos", c.place),
        };
        cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
        cr.set_font_size(12.5);
        let Ok(ext) = cr.text_extents(&text) else { return };
        let (bw, bh) = (ext.x_advance() + 16.0, 24.0);
        let x = (c.sx - bw / 2.0).clamp(4.0, (w - bw - 4.0).max(4.0));
        let y = if c.sy - c.r - bh - 8.0 > 4.0 { c.sy - c.r - bh - 8.0 } else { c.sy + c.r + 8.0 };
        pal.ink.set(cr, 0.92);
        cr.rectangle(x, y, bw, bh);
        let _ = cr.fill();
        pal.accent.set(cr, 1.0);
        cr.set_line_width(1.0);
        cr.rectangle(x + 0.5, y + 0.5, bw - 1.0, bh - 1.0);
        let _ = cr.stroke();
        pal.land.mix(Rgb(1.0, 1.0, 1.0), 0.3).set(cr, 1.0);
        cr.move_to(x + 8.0, y + bh / 2.0 + ext.height() / 2.0 - 1.0);
        let _ = cr.show_text(&text);
        cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    }

    fn draw_footer(&self, cr: &cairo::Context, _w: f64, h: f64, has_base: bool, pal: &Palette) {
        let shown = self.points.borrow().len();
        let missing = self.without_location.get();
        let mut text = format!("{shown} photos on the map");
        if missing > 0 {
            text.push_str(&format!(" · {missing} without location"));
        }
        if !has_base {
            text.push_str(" · no base map: run `omapicd maps pull`");
        }
        cr.set_font_size(11.0);
        let Ok(ext) = cr.text_extents(&text) else { return };
        pal.water.set(cr, 0.85);
        cr.rectangle(6.0, h - 28.0, ext.x_advance() + 14.0, 22.0);
        let _ = cr.fill();
        pal.muted.mix(pal.land, 0.6).set(cr, 1.0);
        cr.move_to(13.0, h - 13.0);
        let _ = cr.show_text(&text);
    }
}

/// Text with an outline in `halo`, readable over land and water alike.
fn halo_text(cr: &cairo::Context, text: &str, x: f64, y: f64, ink: Rgb, halo: Rgb, alpha: f64) {
    cr.move_to(x, y);
    cr.text_path(text);
    halo.set(cr, 0.8 * alpha);
    cr.set_line_width(3.0);
    cr.set_line_join(cairo::LineJoin::Round);
    let _ = cr.stroke_preserve();
    ink.set(cr, alpha);
    let _ = cr.fill();
}

fn most_common<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for name in names.filter(|n| !n.is_empty()) {
        let c = counts.entry(name).or_insert(0);
        if *c == 0 {
            order.push(name);
        }
        *c += 1;
    }
    order.into_iter().max_by_key(|n| counts[n]).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercator_round_trips() {
        for (lat, lon) in [(52.52, 13.405), (-22.9, -43.2), (0.0, 0.0), (70.0, 179.0)] {
            assert!((lat_of(merc_y(lat)) - lat).abs() < 1e-9);
            assert!((lon_of(merc_x(lon)) - lon).abs() < 1e-9);
        }
    }

    #[test]
    fn reads_ring_files() {
        let mut bytes = b"OMRINGS1".to_vec();
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        for v in [0f32, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0] {
            bytes.extend(v.to_le_bytes());
        }
        let rings = read_rings(&bytes).unwrap();
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].pts, [(0.0, 0.0), (1.0, 1.0)]);
        assert!(read_rings(&bytes[..bytes.len() - 1]).is_none());
    }

    #[test]
    fn most_common_place_wins() {
        assert_eq!(most_common(["a", "b", "b", ""].into_iter()), "b");
        assert_eq!(most_common(std::iter::empty()), "");
    }
}
