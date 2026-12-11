//! A small slippy-map widget shared by the route map, the neighbours map and the Map page:
//! Web Mercator, optional OpenStreetMap tiles, scroll to zoom, drag to pan, double-click to fit.
//!
//! It draws what it is given (pins, lines, circles) and reports which pin is hovered or
//! clicked. Large sets of pins (the whole node directory) are culled to the view and thinned
//! so that at most one pin is drawn per few pixels, keeping a frame cheap.

use crate::tiles::{metres_per_pixel, project, Tiles, ATTRIBUTION};
use eframe::egui::{self, Color32, Pos2, Rect, Stroke};
use std::collections::HashSet;

/// Zoom and centre (zoom-0 world pixels) of a map the user has moved; `acc` gathers wheel
/// movement towards the next zoom step.
#[derive(Clone, Copy)]
pub struct MapState {
    pub zoom: u8,
    pub centre: (f64, f64),
    acc: f32,
}

impl MapState {
    pub fn at(lat: f64, lon: f64, zoom: u8) -> MapState {
        MapState { zoom, centre: project(lat, lon), acc: 0.0 }
    }
}

pub struct Pin {
    /// Zoom-0 world pixels (see [`project`]).
    pub world: (f64, f64),
    pub radius: f32,
    pub fill: Color32,
    pub stroke: Stroke,
    /// Drawn beside the pin when few enough pins are in view (or always, for `force_label`).
    pub label: Option<String>,
    pub force_label: bool,
}

impl Pin {
    pub fn new(lat: f64, lon: f64, radius: f32, fill: Color32, stroke: Stroke) -> Pin {
        Pin { world: project(lat, lon), radius, fill, stroke, label: None, force_label: false }
    }
}

pub struct Line {
    pub a: (f64, f64),
    pub b: (f64, f64),
    pub stroke: Stroke,
    pub dashed: bool,
}

impl Line {
    pub fn new(a: (f64, f64), b: (f64, f64), stroke: Stroke) -> Line {
        Line { a: project(a.0, a.1), b: project(b.0, b.1), stroke, dashed: false }
    }
}

/// A circle of a given real-world radius, e.g. where a sender probably is.
pub struct Area {
    pub centre: (f64, f64),
    pub radius_km: f64,
    pub colour: Color32,
}

pub struct MapOut {
    pub hovered: Option<usize>,
    pub clicked: Option<usize>,
    pub rect: Rect,
    zoom: u8,
    centre: (f64, f64),
}

impl MapOut {
    /// Where a place is on screen in the map just drawn.
    pub fn screen(&self, lat: f64, lon: f64) -> Pos2 {
        let n = (1u64 << self.zoom) as f64;
        let (x, y) = project(lat, lon);
        egui::pos2(self.rect.center().x + ((x - self.centre.0) * n) as f32, self.rect.center().y + ((y - self.centre.1) * n) as f32)
    }
}

/// Show a map of `size`. Pins are given most important first: where they crowd, earlier ones
/// win and are drawn on top. Without a saved `state` the view fits `fit` (lat, lon points).
/// Pins without a label of their own get one from `label_of` (by index), asked only for the
/// few pins labelled, so large sets needn't carry names.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    tiles: &mut Tiles,
    tiles_on: bool,
    state: &mut Option<MapState>,
    size: egui::Vec2,
    fit: &[(f64, f64)],
    pins: &[Pin],
    lines: &[Line],
    areas: &[Area],
    label_of: &dyn Fn(usize) -> Option<String>,
) -> MapOut {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, ui.visuals().extreme_bg_color);

    if resp.double_clicked() {
        *state = None;
    }
    let mut st = state.unwrap_or_else(|| fit_view(rect, fit, areas));
    let mut changed = false;
    if resp.dragged() {
        let d = resp.drag_delta();
        let n = (1u64 << st.zoom) as f64;
        st.centre = (st.centre.0 - d.x as f64 / n, st.centre.1 - d.y as f64 / n);
        changed = true;
    }
    if resp.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll != 0.0 {
            // The map uses the wheel for zooming: don't also scroll the window around it.
            ui.input_mut(|i| i.smooth_scroll_delta = egui::Vec2::ZERO);
            st.acc += scroll;
            changed = true;
            let step = if st.acc >= 40.0 { 1 } else if st.acc <= -40.0 { -1 } else { 0 };
            if step != 0 {
                st.acc = 0.0;
            }
            let new_zoom = (st.zoom as i32 + step).clamp(2, 18) as u8;
            if new_zoom != st.zoom {
                // Keep the point under the mouse pointer where it is.
                if let Some(p) = resp.hover_pos() {
                    let (dx, dy) = ((p.x - rect.center().x) as f64, (p.y - rect.center().y) as f64);
                    let (n0, n1) = ((1u64 << st.zoom) as f64, (1u64 << new_zoom) as f64);
                    let under = (st.centre.0 + dx / n0, st.centre.1 + dy / n0);
                    st.centre = (under.0 - dx / n1, under.1 - dy / n1);
                }
                st.zoom = new_zoom;
            }
        }
    }
    if changed {
        *state = Some(st);
    }

    let zoom = st.zoom;
    let n = (1u64 << zoom) as f64;
    let (cx, cy) = (st.centre.0 * n, st.centre.1 * n);
    let to_screen = |(x, y): (f64, f64)| egui::pos2(rect.center().x + (x * n - cx) as f32, rect.center().y + (y * n - cy) as f32);
    if tiles_on {
        draw_tiles(ui.ctx(), &painter, tiles, rect, zoom, (cx, cy));
    }
    let text_col = if tiles_on { Color32::BLACK } else { ui.visuals().text_color() };

    for a in areas {
        let radius = (a.radius_km * 1000.0 / metres_per_pixel(a.centre.0, zoom)) as f32;
        let fill = Color32::from_rgba_unmultiplied(a.colour.r(), a.colour.g(), a.colour.b(), 40);
        painter.circle(to_screen(project(a.centre.0, a.centre.1)), radius, fill, Stroke::new(1.5, a.colour));
    }
    for l in lines {
        let (a, b) = (to_screen(l.a), to_screen(l.b));
        if l.dashed {
            painter.extend(egui::Shape::dashed_line(&[a, b], l.stroke, 8.0, 6.0));
        } else {
            painter.line_segment([a, b], l.stroke);
        }
    }

    // Cull to the view and thin out crowds: one pin per cell, earlier pins first.
    let view = rect.expand(8.0);
    let cell = 5.0f32;
    let mut taken: HashSet<(i32, i32)> = HashSet::new();
    let mut shown: Vec<(usize, Pos2)> = Vec::new();
    for (i, p) in pins.iter().enumerate() {
        let s = to_screen(p.world);
        if !view.contains(s) {
            continue;
        }
        if !p.force_label && !taken.insert(((s.x / cell) as i32, (s.y / cell) as i32)) {
            continue;
        }
        shown.push((i, s));
    }
    for &(i, s) in shown.iter().rev() {
        let p = &pins[i];
        painter.circle(s, p.radius, p.fill, p.stroke);
    }
    // Labels: always for forced ones, for the rest only when the view isn't crowded.
    let few = shown.len() <= 60;
    let font = egui::FontId::proportional(11.0);
    for &(i, s) in shown.iter().rev() {
        let p = &pins[i];
        if !(p.force_label || few) {
            continue;
        }
        let Some(label) = p.label.clone().or_else(|| label_of(i)) else { continue };
        let galley = painter.layout_no_wrap(label, font.clone(), text_col);
        let at = s + egui::vec2(p.radius + 2.0, -p.radius - 2.0 - galley.size().y);
        if tiles_on {
            painter.rect_filled(Rect::from_min_size(at, galley.size()).expand(2.0), 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 200));
        }
        painter.galley(at, galley, text_col);
    }

    // The pin under the pointer (nearest within reach).
    let hovered = resp.hover_pos().and_then(|m| {
        shown
            .iter()
            .map(|&(i, s)| (i, s.distance(m)))
            .filter(|&(i, d)| d <= pins[i].radius + 4.0)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    });
    if let Some(i) = hovered {
        let s = shown.iter().find(|x| x.0 == i).map(|x| x.1).unwrap_or_default();
        painter.circle_stroke(s, pins[i].radius + 3.0, Stroke::new(2.0, Color32::from_rgb(255, 210, 60)));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let clicked = if resp.clicked() { hovered } else { None };

    if resp.hovered() {
        overlay_text(&painter, rect.left_top() + egui::vec2(6.0, 5.0), "scroll: zoom · drag: move · double-click: fit", text_col, tiles_on);
    }
    // Scale bar (for the latitude at the centre of the view) and attribution.
    let view_lat = (std::f64::consts::PI * (1.0 - 2.0 * st.centre.1 / 256.0)).sinh().atan().to_degrees();
    let mpp = metres_per_pixel(view_lat, zoom);
    let km = [0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1000.0].into_iter().find(|km| km * 1000.0 / mpp > 50.0).unwrap_or(2000.0);
    let len = (km * 1000.0 / mpp) as f32;
    let a = rect.left_bottom() + egui::vec2(10.0, -12.0);
    if tiles_on {
        painter.rect_filled(Rect::from_min_max(a - egui::vec2(4.0, 8.0), a + egui::vec2(len + 50.0, 8.0)), 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 200));
        let t = painter.layout_no_wrap(ATTRIBUTION.into(), egui::FontId::proportional(10.0), Color32::from_gray(40));
        let at = rect.right_bottom() - t.size() - egui::vec2(4.0, 3.0);
        painter.rect_filled(Rect::from_min_size(at, t.size()).expand(2.0), 2.0, Color32::from_rgba_unmultiplied(255, 255, 255, 210));
        painter.galley(at, t, Color32::from_gray(40));
    }
    painter.line_segment([a, a + egui::vec2(len, 0.0)], Stroke::new(2.0, text_col));
    painter.text(a + egui::vec2(len + 4.0, 0.0), egui::Align2::LEFT_CENTER, format!("{km} km"), egui::FontId::proportional(10.0), text_col);

    MapOut { hovered, clicked, rect, zoom, centre: st.centre }
}

fn overlay_text(painter: &egui::Painter, at: Pos2, text: &str, col: Color32, tiles_on: bool) {
    let t = painter.layout_no_wrap(text.into(), egui::FontId::proportional(10.0), col);
    if tiles_on {
        painter.rect_filled(Rect::from_min_size(at, t.size()).expand(2.0), 2.0, Color32::from_rgba_unmultiplied(255, 255, 255, 210));
    }
    painter.galley(at, t, col);
}

/// The largest zoom that shows all of `fit` (and the areas), centred on them.
fn fit_view(rect: Rect, fit: &[(f64, f64)], areas: &[Area]) -> MapState {
    if fit.is_empty() {
        return MapState { zoom: 2, centre: (128.0, 128.0), acc: 0.0 };
    }
    let world: Vec<(f64, f64)> = fit.iter().map(|p| project(p.0, p.1)).collect();
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (x, y) in &world {
        (x0, y0, x1, y1) = (x0.min(*x), y0.min(*y), x1.max(*x), y1.max(*y));
    }
    let mid_lat = fit.iter().map(|p| p.0).sum::<f64>() / fit.len() as f64;
    let pad_km = areas.iter().map(|a| a.radius_km).fold(0.0, f64::max);
    let zoom = (2..=15u8)
        .rev()
        .find(|z| {
            let n = (1u64 << z) as f64;
            let pad = pad_km * 1000.0 / metres_per_pixel(mid_lat, *z);
            (x1 - x0) * n + 2.0 * pad < rect.width() as f64 - 60.0 && (y1 - y0) * n + 2.0 * pad < rect.height() as f64 - 50.0
        })
        .unwrap_or(2);
    MapState { zoom, centre: ((x0 + x1) / 2.0, (y0 + y1) / 2.0), acc: 0.0 }
}

/// OpenStreetMap tiles under the view. While a tile loads, a coarser one already in memory
/// stands in for it, scaled up, so panning and zooming don't flash empty squares.
fn draw_tiles(ctx: &egui::Context, painter: &egui::Painter, tiles: &mut Tiles, rect: Rect, zoom: u8, (cx, cy): (f64, f64)) {
    let (left, top) = (cx - rect.width() as f64 / 2.0, cy - rect.height() as f64 / 2.0);
    let max = (1u64 << zoom) as i64;
    let (tx0, ty0) = ((left / 256.0).floor() as i64, (top / 256.0).floor() as i64);
    let (tx1, ty1) = (((left + rect.width() as f64) / 256.0).floor() as i64, ((top + rect.height() as f64) / 256.0).floor() as i64);
    for ty in ty0.max(0)..=ty1.min(max - 1) {
        for tx in tx0..=tx1 {
            let wx = tx.rem_euclid(max) as u32;
            let r = Rect::from_min_size(
                egui::pos2(rect.left() + (tx as f64 * 256.0 - left) as f32, rect.top() + (ty as f64 * 256.0 - top) as f32),
                egui::vec2(256.0, 256.0),
            );
            if let Some(t) = tiles.get(ctx, (zoom, wx, ty as u32)) {
                painter.image(t.id(), r, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                continue;
            }
            for up in 1..=4u8 {
                if up > zoom {
                    break;
                }
                let (px, py) = (wx >> up, (ty as u32) >> up);
                if let Some(t) = tiles.cached((zoom - up, px, py)) {
                    let k = (1u32 << up) as f32;
                    let (ox, oy) = ((wx - (px << up)) as f32 / k, (ty as u32 - (py << up)) as f32 / k);
                    let uv = Rect::from_min_size(egui::pos2(ox, oy), egui::vec2(1.0 / k, 1.0 / k));
                    painter.image(t.id(), r, uv, Color32::WHITE);
                    break;
                }
            }
        }
    }
}
