//! The Map page: your contacts and the public node directory on one map.
//!
//! Contacts (from your radio) are solid dots and use the location they advertised; nodes only
//! known from map.meshcore.io are rings that fade the longer they haven't been heard. A
//! contact that advertised no location is placed where the directory puts it.

use super::map::{self, Pin};
use super::Gui;
use crate::proto;
use crate::util::{self, hex};
use eframe::egui::{self, Color32, RichText, Stroke};

#[derive(Clone, Copy, PartialEq)]
enum Src {
    Me,
    Contact,
    Directory,
}

struct Entry {
    src: Src,
    pk: [u8; 32],
    lat: f64,
    lon: f64,
    kind: u8,
    /// When last heard (unix seconds, 0 if unknown).
    heard: u64,
    /// A contact placed by the directory because it advertised no location itself.
    loc_from_dir: bool,
}

/// Built from the contacts and directory when either (or a filter) changes; pins match entries.
#[derive(Default)]
pub(super) struct MapPage {
    stamp: u64,
    entries: Vec<Entry>,
    pins: Vec<Pin>,
    selected: Option<[u8; 32]>,
    search: String,
}

/// How long ago something was heard, as shown on the map's age filter (days; 0 = any age).
const AGES: [(u32, &str); 6] = [(1, "1 day"), (7, "7 days"), (30, "30 days"), (90, "90 days"), (365, "1 year"), (0, "any time")];
const KINDS: [(u8, &str); 4] = [(proto::ADV_REPEATER, "Repeaters"), (proto::ADV_CHAT, "Companions"), (proto::ADV_ROOM, "Room servers"), (proto::ADV_SENSOR, "Sensors")];

fn kind_colour(kind: u8) -> Color32 {
    match kind {
        proto::ADV_REPEATER => Color32::from_rgb(50, 130, 230),
        proto::ADV_CHAT => Color32::from_rgb(60, 175, 90),
        proto::ADV_ROOM => Color32::from_rgb(165, 95, 215),
        proto::ADV_SENSOR => Color32::from_rgb(230, 140, 40),
        _ => Color32::GRAY,
    }
}

/// Opacity for a directory node last heard `age` seconds ago: full for a day, fading to about
/// a fifth after a year.
fn fade(heard: u64, now: u64) -> f32 {
    if heard == 0 {
        return 0.15;
    }
    let days = (now.saturating_sub(heard) as f32 / 86_400.0).max(1.0);
    (1.0 - 0.8 * days.ln() / 365f32.ln()).clamp(0.15, 1.0)
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (a * 255.0) as u8)
}

impl Gui {
    fn map_setting(&self, key: &str, default: bool) -> bool {
        match self.app.settings.get(key) {
            Some(v) => v == "1",
            None => default,
        }
    }

    fn map_kinds(&self) -> u8 {
        self.app.settings.get("map_kinds").and_then(|v| v.parse().ok()).unwrap_or(0b1111)
    }

    fn map_age(&self) -> u32 {
        self.app.settings.get("map_age").and_then(|v| v.parse().ok()).unwrap_or(90)
    }

    /// Rebuild the entries and pins if the inputs changed (or once a minute, for the fading).
    fn refresh_map_page(&mut self) {
        let now = util::now();
        let (show_contacts, show_dir, my_radio) = (self.map_setting("map_contacts", true), self.map_setting("map_directory", true), self.map_setting("map_my_radio", false));
        let (kinds, age) = (self.map_kinds(), self.map_age());
        let mut h: u64 = 1469598103934665603;
        let mut mix = |v: u64| h = (h ^ v).wrapping_mul(1099511628211);
        for c in &self.app.contacts {
            mix(u64::from_le_bytes(c.pubkey[..8].try_into().unwrap()));
            mix(c.lat.to_bits() ^ c.lon.to_bits().rotate_left(1));
            mix(c.last_advert as u64);
        }
        if let Some(d) = &self.app.directory {
            mix(d.fetched);
            mix(d.nodes.len() as u64);
        }
        if let Some(me) = &self.app.me {
            mix(me.lat.to_bits() ^ me.lon.to_bits().rotate_left(3));
            mix(me.freq_khz as u64 ^ (me.sf as u64) << 40);
        }
        for v in [show_contacts as u64, show_dir as u64, my_radio as u64, kinds as u64, age as u64, now / 60] {
            mix(v);
        }
        if h == self.map_page.stamp {
            return;
        }
        self.map_page.stamp = h;

        let app = &self.app;
        let mut entries: Vec<Entry> = Vec::new();
        if let Some(me) = app.me.as_ref().filter(|m| m.lat != 0.0 || m.lon != 0.0) {
            entries.push(Entry { src: Src::Me, pk: me.pubkey, lat: me.lat, lon: me.lon, kind: proto::ADV_CHAT, heard: now, loc_from_dir: false });
        }
        let kind_on = |k: u8| KINDS.iter().position(|(kk, _)| *kk == k).map(|i| kinds & (1 << i) != 0).unwrap_or(true);
        let recent = |heard: u64| age == 0 || (heard != 0 && now.saturating_sub(heard) <= age as u64 * 86_400);
        if show_contacts {
            let mut cs: Vec<Entry> = app
                .contacts
                .iter()
                .filter(|c| kind_on(c.kind))
                .filter_map(|c| {
                    let ((lat, lon), from_dir) = app.node_position(&c.pubkey)?;
                    Some(Entry { src: Src::Contact, pk: c.pubkey, lat, lon, kind: c.kind, heard: c.heard(), loc_from_dir: from_dir })
                })
                .collect();
            // Repeaters first: they matter most when the map is crowded.
            cs.sort_by_key(|e| (e.kind != proto::ADV_REPEATER, std::cmp::Reverse(e.heard)));
            entries.extend(cs);
        }
        if let (true, Some(d)) = (show_dir, &app.directory) {
            let radio = app.me.as_ref().map(|m| (m.freq_khz, m.bw_hz, m.sf));
            let mut ds: Vec<Entry> = d
                .nodes
                .iter()
                .filter(|n| (n.lat != 0.0 || n.lon != 0.0) && kind_on(n.kind) && recent(n.last_advert as u64))
                .filter(|n| !my_radio || radio.is_none_or(|(f, bw, sf)| n.freq_khz.abs_diff(f) <= 25 && n.bw_hz == bw && n.sf == sf))
                .filter(|n| !show_contacts || app.contact(&n.pubkey).is_none())
                .map(|n| Entry { src: Src::Directory, pk: n.pubkey, lat: n.lat as f64, lon: n.lon as f64, kind: n.kind, heard: n.last_advert as u64, loc_from_dir: true })
                .collect();
            ds.sort_by_key(|e| (e.kind != proto::ADV_REPEATER, std::cmp::Reverse(e.heard)));
            entries.extend(ds);
        }
        let pins = entries
            .iter()
            .map(|e| match e.src {
                Src::Me => Pin { label: Some("you".into()), force_label: true, ..Pin::new(e.lat, e.lon, 7.0, Color32::from_rgb(255, 210, 40), Stroke::new(2.0, Color32::from_gray(30))) },
                Src::Contact => Pin::new(e.lat, e.lon, 5.0, kind_colour(e.kind), Stroke::new(1.5, Color32::WHITE)),
                Src::Directory => {
                    let a = fade(e.heard, now);
                    let c = kind_colour(e.kind);
                    Pin::new(e.lat, e.lon, 4.0, with_alpha(c, a * 0.25), Stroke::new(1.5, with_alpha(c, a)))
                }
            })
            .collect();
        self.map_page.entries = entries;
        self.map_page.pins = pins;
    }

    fn entry_name(&self, e: &Entry) -> String {
        match e.src {
            Src::Me => "you".into(),
            Src::Contact => self.app.contact(&e.pk).map(|c| c.name.clone()).unwrap_or_default(),
            Src::Directory => self.app.directory.as_ref().and_then(|d| d.get(&e.pk)).map(|n| n.name.clone()).unwrap_or_default(),
        }
    }

    fn entry_details(&self, e: &Entry) -> String {
        let mut t = format!("{}\n{} · {}…", self.entry_name(e), proto::type_name(e.kind), hex(&e.pk[..4]));
        match e.src {
            Src::Me => t = "You (your radio's location)".into(),
            Src::Contact => {
                t += "\nIn your contacts (from your radio)";
                if e.loc_from_dir {
                    t += "\nNo location advertised; placed where map.meshcore.io puts it";
                }
            }
            Src::Directory => {
                t += "\nFrom map.meshcore.io (not in your contacts)";
                if let Some(n) = self.app.directory.as_ref().and_then(|d| d.get(&e.pk)) {
                    if n.freq_khz != 0 {
                        t += &format!("\n{:.3} MHz, BW {:.1} kHz, SF{}", n.freq_khz as f64 / 1000.0, n.bw_hz as f64 / 1000.0, n.sf);
                    }
                }
            }
        }
        if e.src != Src::Me {
            t += &format!("\nLast heard: {}", if e.heard == 0 { "unknown".into() } else { util::ago(e.heard) });
        }
        t += &format!("\n{:.4}, {:.4}", e.lat, e.lon);
        if let Some(me) = self.app.me.as_ref().filter(|m| (m.lat != 0.0 || m.lon != 0.0) && e.src != Src::Me) {
            t += &format!(" ({:.0} km from you)", crate::directory::distance_km(me.lat, me.lon, e.lat, e.lon));
        }
        t
    }

    pub(super) fn map_page(&mut self, ui: &mut egui::Ui) {
        self.refresh_map_page();
        ui.horizontal_wrapped(|ui| {
            ui.heading("Map");
            ui.add_space(8.0);
            let mut b = self.map_setting("map_contacts", true);
            if ui.checkbox(&mut b, "Contacts").on_hover_text("Nodes in your radio's contact list (solid dots)").changed() {
                self.app.settings.set("map_contacts", if b { "1" } else { "0" });
            }
            let mut b = self.map_setting("map_directory", true);
            let has_dir = self.app.directory.is_some();
            if ui.add_enabled(has_dir, egui::Checkbox::new(&mut b, "Map nodes")).on_hover_text("Other nodes from the public map (map.meshcore.io), as rings").changed() {
                self.app.settings.set("map_directory", if b { "1" } else { "0" });
            }
            let mut b = self.map_setting("map_my_radio", false);
            if ui
                .add_enabled(self.app.me.is_some(), egui::Checkbox::new(&mut b, "Only my radio settings"))
                .on_hover_text("Hide map nodes on other frequencies or LoRa settings (they can't hear you)")
                .changed()
            {
                self.app.settings.set("map_my_radio", if b { "1" } else { "0" });
            }
            ui.separator();
            let kinds = self.map_kinds();
            for (i, (k, name)) in KINDS.iter().enumerate() {
                let mut on = kinds & (1 << i) != 0;
                let text = RichText::new(*name).color(kind_colour(*k));
                if ui.checkbox(&mut on, text).changed() {
                    self.app.settings.set("map_kinds", &(kinds ^ (1 << i)).to_string());
                }
            }
            ui.separator();
            let age = self.map_age();
            let label = AGES.iter().find(|a| a.0 == age).map(|a| a.1).unwrap_or("90 days");
            ui.label("Map nodes heard within");
            egui::ComboBox::from_id_salt("map_age").selected_text(label).show_ui(ui, |ui| {
                for (d, name) in AGES {
                    if ui.selectable_label(d == age, name).clicked() {
                        self.app.settings.set("map_age", &d.to_string());
                    }
                }
            });
        });
        self.map_search(ui);
        if self.app.directory.is_none() {
            let why = if self.app.directory_enabled() { "The node directory is still downloading" } else { "The node directory is switched off (Settings › Node)" };
            ui.label(RichText::new(format!("{why}, so only your contacts are shown.")).small().color(Color32::GRAY));
        }
        self.refresh_map_page();

        // The map fills the page, leaving room for the details and legend below it.
        let below = if self.map_page.selected.is_some() { 120.0 } else { 50.0 };
        let size = egui::vec2(ui.available_width(), (ui.available_height() - below).max(200.0));
        let fit: Vec<(f64, f64)> = self.map_page.entries.iter().filter(|e| e.src != Src::Directory).map(|e| (e.lat, e.lon)).collect();
        let tiles_on = self.app.settings.get("map_tiles") == Some("1");
        // With nothing to fit but ourselves, start at a regional view rather than street level.
        let mut st = self.map_states.get("page").copied().or_else(|| match fit.as_slice() {
            [p] => Some(map::MapState::at(p.0, p.1, 9)),
            _ => None,
        });
        let entries = &self.map_page.entries;
        let (app, dir) = (&self.app, self.app.directory.as_ref());
        let label_of = |i: usize| -> Option<String> {
            let e = entries.get(i)?;
            Some(match e.src {
                Src::Me => "you".into(),
                Src::Contact => app.contact(&e.pk)?.name.clone(),
                Src::Directory => dir?.get(&e.pk)?.name.clone(),
            })
        };
        let out = map::show(ui, &mut self.tiles, tiles_on, &mut st, size, &fit, &self.map_page.pins, &[], &[], &label_of);
        self.set_map_state("page".into(), st);
        if let Some(i) = out.clicked {
            self.map_page.selected = self.map_page.entries.get(i).map(|e| e.pk);
        } else if ui.input(|i| i.pointer.primary_clicked()) && out.rect.contains(ui.input(|i| i.pointer.interact_pos()).unwrap_or_default()) {
            // A click on empty map clears the selection.
            if out.hovered.is_none() {
                self.map_page.selected = None;
            }
        }
        if let Some(i) = out.hovered {
            if let Some(e) = self.map_page.entries.get(i) {
                let tip = self.entry_details(e);
                egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), egui::Id::new("map_tip"), egui::PopupAnchor::Pointer).show(|ui| {
                    ui.label(tip);
                });
            }
        }
        // Ring the selected node.
        if let Some(e) = self.map_page.selected.and_then(|pk| self.map_page.entries.iter().find(|e| e.pk == pk)) {
            let s = out.screen(e.lat, e.lon);
            if out.rect.contains(s) {
                ui.painter_at(out.rect).circle_stroke(s, 10.0, Stroke::new(2.5, Color32::from_rgb(255, 80, 200)));
            }
        }
        self.map_selection(ui);
        self.map_legend(ui);
    }

    fn map_search(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("🔍");
            ui.add(egui::TextEdit::singleline(&mut self.map_page.search).hint_text("Find a node by name").desired_width(220.0));
            if !self.map_page.search.is_empty() && ui.small_button("✖").clicked() {
                self.map_page.search.clear();
            }
        });
        let q = self.map_page.search.trim().to_lowercase();
        if q.len() < 2 {
            return;
        }
        let hits: Vec<(usize, String)> = self
            .map_page
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let n = self.entry_name(e);
                n.to_lowercase().contains(&q).then_some((i, n))
            })
            .take(8)
            .collect();
        ui.horizontal_wrapped(|ui| {
            if hits.is_empty() {
                ui.label(RichText::new("No node shown on the map has that name.").small().color(Color32::GRAY));
            }
            for (i, name) in hits {
                let e = &self.map_page.entries[i];
                let tag = if e.src == Src::Directory { " (map)" } else { "" };
                if ui.small_button(format!("{name}{tag}")).clicked() {
                    let (lat, lon, pk) = (e.lat, e.lon, e.pk);
                    let zoom = self.map_states.get("page").map(|s| s.zoom).unwrap_or(0).max(11);
                    self.map_states.insert("page".into(), map::MapState::at(lat, lon, zoom));
                    self.map_page.selected = Some(pk);
                }
            }
        });
    }

    /// Details of the clicked node, with what can be done with it.
    fn map_selection(&mut self, ui: &mut egui::Ui) {
        let Some(e) = self.map_page.selected.and_then(|pk| self.map_page.entries.iter().find(|e| e.pk == pk)) else { return };
        let (src, pk) = (e.src, e.pk);
        let details = self.entry_details(e);
        ui.horizontal(|ui| {
            ui.label(RichText::new(details.replace('\n', " · ")).small());
        });
        ui.horizontal(|ui| {
            match src {
                Src::Contact => {
                    if ui.button("Open chat").clicked() {
                        self.show_map = false;
                        self.select(crate::app::ChatKey::Contact(pk));
                    }
                }
                Src::Directory => {
                    if ui.add_enabled(self.app.connected(), egui::Button::new("Add to contacts")).on_hover_text("Add this node to your radio's contacts").clicked() {
                        self.app.add_from_directory(pk);
                    }
                }
                Src::Me => {}
            }
            if ui.button("Copy public key").clicked() {
                ui.ctx().copy_text(hex(&pk));
            }
            if ui.button("Close").clicked() {
                self.map_page.selected = None;
            }
        });
    }

    fn map_legend(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let dot = |ui: &mut egui::Ui, fill: Color32, stroke: Stroke| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                ui.painter().circle(r.center(), 5.0, fill, stroke);
            };
            let blue = kind_colour(proto::ADV_REPEATER);
            dot(ui, blue, Stroke::new(1.5, Color32::WHITE));
            ui.label(RichText::new("from your radio (contacts)").small());
            ui.add_space(8.0);
            dot(ui, with_alpha(blue, 0.25), Stroke::new(1.5, blue));
            ui.label(RichText::new("from map.meshcore.io").small());
            dot(ui, with_alpha(blue, 0.05), Stroke::new(1.5, with_alpha(blue, 0.25)));
            ui.label(RichText::new("fainter = not heard for longer").small());
            ui.add_space(8.0);
            dot(ui, Color32::from_rgb(255, 210, 40), Stroke::new(2.0, Color32::from_gray(30)));
            ui.label(RichText::new("you").small());
            ui.add_space(8.0);
            let n = self.map_page.entries.iter().filter(|e| e.src == Src::Directory).count();
            let c = self.map_page.entries.iter().filter(|e| e.src == Src::Contact).count();
            ui.label(RichText::new(format!("{c} contacts, {n} map nodes")).small().color(Color32::GRAY));
        });
        self.tiles_checkbox(ui);
    }
}
