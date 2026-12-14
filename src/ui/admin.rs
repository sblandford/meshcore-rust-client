//! "Manage" window: remote administration of a logged-in repeater, room server or sensor,
//! done over the node's command line (one queued command at a time) and binary requests.

use super::accent;
use super::*;

#[derive(PartialEq, Clone, Copy)]
pub(super) enum ManageTab {
    Overview,
    Settings,
    Actions,
    Neighbours,
    Access,
    Sensors,
    Regions,
    Log,
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Password,
    OnOff,
    Choice(&'static [&'static str]),
    Multiline,
}

struct Field {
    key: &'static str,
    label: &'static str,
    kind: Kind,
    help: &'static str,
}

const fn f(key: &'static str, label: &'static str, kind: Kind, help: &'static str) -> Field {
    Field { key, label, kind, help }
}

const IDENTITY: &[Field] = &[
    f("name", "Name", Kind::Text, "Node name shown in adverts"),
    f("lat", "Latitude", Kind::Text, "Decimal degrees, e.g. 51.5074"),
    f("lon", "Longitude", Kind::Text, "Decimal degrees, e.g. -0.1278"),
    f("advert.loc", "Location in adverts", Kind::Choice(&["none", "share", "prefs"]), "none: no location; share: current (GPS) location; prefs: the latitude/longitude set here"),
    f("owner.info", "Owner info", Kind::Multiline, "Shown to people who request owner info, e.g. callsign and contact details"),
];
const RADIO: &[Field] = &[
    f("radio", "Radio (MHz,kHz,SF,CR)", Kind::Text, "Frequency, bandwidth, spreading factor, coding rate, e.g. 869.525,250,11,5. Takes effect after a reboot — get it wrong and you may lose contact with the node."),
    f("tx", "TX power (dBm)", Kind::Text, "Transmit power"),
    f("af", "Airtime factor", Kind::Text, "0–9. Higher values leave more quiet time between transmissions (lower duty cycle)"),
    f("rxdelay", "Receive delay base", Kind::Text, "0–20. Delays re-transmitting weaker packets so better-placed repeaters go first"),
    f("int.thresh", "Interference threshold", Kind::Text, "Signal level treated as interference"),
    f("cad", "Channel activity detection", Kind::OnOff, "Listen for other LoRa transmissions before sending"),
    f("radio.rxgain", "Boosted receive gain", Kind::OnOff, "Supported by some radio chips only"),
    f("agc.reset.interval", "AGC reset interval (s)", Kind::Text, "0 = off"),
    f("path.hash.mode", "Path hash mode", Kind::Choice(&["0", "1", "2"]), "Bytes per hop in routes, minus one (0 = 1 byte)"),
];
const ROUTING: &[Field] = &[
    f("repeat", "Repeat packets", Kind::OnOff, "Forward packets for other nodes"),
    f("advert.interval", "Zero-hop advert interval (min)", Kind::Text, "0 = off; otherwise 60–240 minutes on current firmware"),
    f("flood.advert.interval", "Flood advert interval (h)", Kind::Text, "0 = off; otherwise 3–168 hours"),
    f("flood.max", "Max hops: floods", Kind::Text, "0–64"),
    f("flood.max.advert", "Max hops: flooded adverts", Kind::Text, "0–64"),
    f("flood.max.unscoped", "Max hops: floods without a region", Kind::Text, "0–64"),
    f("loop.detect", "Loop detection", Kind::Choice(&["off", "minimal", "moderate", "strict"]), "How aggressively to drop packets that loop"),
];
const ACCESS: &[Field] = &[
    f("guest.password", "Guest password", Kind::Password, "Empty = guests need no password"),
    f("ro.password", "Read-only password", Kind::Password, "Empty = read-only logins disabled"),
    f("allow.read.only", "Allow read-only access", Kind::OnOff, "Room servers: let read-only users in without a password"),
];
const INFO_KEYS: &[(&str, &str)] = &[
    ("ver", "Firmware"),
    ("board", "Board"),
    ("role", "Role"),
    ("clock", "Clock"),
    ("power", "Power"),
    ("powersaving", "Power saving"),
    ("public.key", "Public key"),
];
const ROLES: [&str; 4] = ["Guest", "Read-only", "Read-write", "Admin"];

impl Gui {
    pub(super) fn open_manage(&mut self, pk: [u8; 32]) {
        if self.manage != Some(pk) {
            self.admin_edits.clear();
            self.admin_dirty.clear();
            self.manage_tab = ManageTab::Overview;
        }
        self.manage = Some(pk);
        let auto = self.app.settings.get("manage_autoload") != Some("0");
        if auto && self.app.connected() && !self.app.remotes.get(&pk).map(|r| r.admin.values.contains_key("ver")).unwrap_or(false) {
            for (k, _) in INFO_KEYS {
                self.app.admin_get(pk, k);
            }
        }
    }

    pub(super) fn manage_window(&mut self, ctx: &egui::Context) {
        let Some(pk) = self.manage else { return };
        let Some(c) = self.app.contact(&pk).cloned() else {
            self.manage = None;
            return;
        };
        let mut open = true;
        egui::Window::new(format!("Manage {}", c.name)).id(egui::Id::new("manage")).open(&mut open).default_size([620.0, 520.0]).show(ctx, |ui| {
            let logged = self.app.remotes.get(&pk).and_then(|r| r.logged_in);
            match logged {
                None => {
                    ui.colored_label(accent(ui, Color32::from_rgb(240, 200, 90)), "Not logged in. Log in as admin in the chat window first; the node ignores commands otherwise.");
                }
                Some(false) => {
                    ui.colored_label(accent(ui, Color32::from_rgb(240, 200, 90)), "Logged in without admin rights: most settings and actions need an admin login.");
                }
                Some(true) => {}
            }
            // queue status
            let pending = self.app.admin_pending(&pk);
            ui.horizontal(|ui| {
                if let Some((cmd, attempt)) = self.app.admin_current(&pk).map(|(c, a)| (c.to_string(), a)) {
                    ui.spinner();
                    let retry = if attempt > 0 { format!(", retry {attempt}") } else { String::new() };
                    let more = if pending > 1 { format!(" ({} more queued)", pending - 1) } else { String::new() };
                    ui.label(RichText::new(format!("Waiting for reply to `{cmd}`{retry}{more}")).small());
                    if ui.small_button("Cancel").clicked() {
                        self.app.admin_cancel(pk);
                    }
                } else {
                    ui.label(RichText::new("Each command is a radio round trip; values load when you open a section.").small().color(Color32::GRAY));
                }
            });
            ui.horizontal_wrapped(|ui| {
                let tabs = [
                    (ManageTab::Overview, "Overview"),
                    (ManageTab::Settings, "Settings"),
                    (ManageTab::Actions, "Actions"),
                    (ManageTab::Neighbours, "Neighbours"),
                    (ManageTab::Access, "Access"),
                    (ManageTab::Sensors, "Sensors & GPS"),
                    (ManageTab::Regions, "Regions"),
                    (ManageTab::Log, "Log"),
                ];
                for (t, l) in tabs {
                    if t == ManageTab::Neighbours && c.kind != proto::ADV_REPEATER {
                        continue;
                    }
                    ui.selectable_value(&mut self.manage_tab, t, l);
                }
            });
            ui.separator();
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_enabled_ui(self.app.connected(), |ui| match self.manage_tab {
                    ManageTab::Overview => self.tab_overview(ui, &c),
                    ManageTab::Settings => self.tab_settings(ui, pk),
                    ManageTab::Actions => self.tab_actions(ui, &c),
                    ManageTab::Neighbours => self.tab_neighbours(ui, pk),
                    ManageTab::Access => self.tab_access(ui, pk),
                    ManageTab::Sensors => self.tab_sensors(ui, pk),
                    ManageTab::Regions => self.tab_regions(ui, pk),
                    ManageTab::Log => self.tab_log(ui, pk),
                });
            });
        });
        if !open {
            self.manage = None;
        }
    }

    fn admin_value(&self, pk: &[u8; 32], key: &str) -> Option<String> {
        self.app.remotes.get(pk).and_then(|r| r.admin.values.get(key).cloned())
    }

    fn admin_result(&self, pk: &[u8; 32], key: &str) -> Option<String> {
        self.app.remotes.get(pk).and_then(|r| r.admin.results.get(key).cloned())
    }

    /// Show the latest reply for `key` (green for OK, amber otherwise).
    fn result_label(&self, ui: &mut egui::Ui, pk: &[u8; 32], key: &str) {
        if let Some(r) = self.admin_result(pk, key) {
            let ok = r.to_lowercase().starts_with("ok") || r.starts_with("password now");
            ui.label(RichText::new(r).small().color(accent(ui, if ok { Color32::from_rgb(90, 200, 120) } else { Color32::from_rgb(240, 200, 90) })));
        }
    }

    fn tab_overview(&mut self, ui: &mut egui::Ui, c: &Contact) {
        let pk = c.pubkey;
        ui.horizontal(|ui| {
            if ui.button("Refresh").clicked() {
                for (k, _) in INFO_KEYS {
                    self.app.admin_get(pk, k);
                }
            }
            if c.kind != proto::ADV_SENSOR && ui.button("Status").clicked() {
                self.app.request_status(pk);
            }
            if ui.button("Telemetry").clicked() {
                self.app.request_telemetry(pk);
            }
            if ui.button("Owner info").clicked() {
                self.app.request_owner(pk);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut auto = self.app.settings.get("manage_autoload") != Some("0");
                if ui
                    .checkbox(&mut auto, "Load automatically when opening")
                    .on_hover_text("Read this information (7 commands) whenever a Manage window opens. Untick to load it only when you press Refresh, which saves waiting on distant repeaters.")
                    .changed()
                {
                    self.app.settings.set("manage_autoload", if auto { "1" } else { "0" });
                    if !auto {
                        self.app.admin_cancel(pk); // stop anything already loading
                    }
                }
            });
        });
        egui::Grid::new("adm_info").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            for (k, label) in INFO_KEYS {
                ui.label(RichText::new(*label).color(Color32::GRAY));
                match (self.admin_value(&pk, k), self.admin_result(&pk, k)) {
                    (Some(v), _) => ui.add(egui::Label::new(v).wrap()),
                    (None, Some(r)) => ui.label(RichText::new(r).small().color(Color32::GRAY)),
                    (None, None) => ui.label(RichText::new("–").color(Color32::GRAY)),
                };
                ui.end_row();
            }
        });
        if let Some(r) = self.app.remotes.get(&pk) {
            if let Some(o) = &r.owner {
                ui.label(format!("Owner info: {}", o.replace('\n', " · ")));
            }
            for (title, rows) in [("Status", &r.status), ("Telemetry", &r.telemetry)] {
                if !rows.is_empty() {
                    ui.strong(title);
                    egui::Grid::new(title).num_columns(4).spacing([16.0, 2.0]).show(ui, |ui| {
                        for (i, (k, v)) in rows.iter().enumerate() {
                            ui.label(RichText::new(k).color(Color32::GRAY));
                            ui.label(v);
                            if i % 2 == 1 {
                                ui.end_row();
                            }
                        }
                    });
                }
            }
        }
    }

    fn field_group(&mut self, ui: &mut egui::Ui, pk: [u8; 32], id: &str, title: &str, fields: &[Field]) {
        egui::CollapsingHeader::new(title).id_salt(id).default_open(false).show(ui, |ui| {
            if ui.small_button("Load from node").clicked() {
                for fd in fields {
                    self.app.admin_get(pk, fd.key);
                }
            }
            egui::Grid::new(id).num_columns(3).spacing([10.0, 4.0]).show(ui, |ui| {
                for fd in fields {
                    self.field_row(ui, pk, fd);
                    ui.end_row();
                }
            });
        });
    }

    fn field_row(&mut self, ui: &mut egui::Ui, pk: [u8; 32], fd: &Field) {
        let loaded = self.admin_value(&pk, fd.key);
        let shown = loaded.as_deref().map(|v| if matches!(fd.kind, Kind::Multiline) { v.replace('|', "\n") } else { v.to_string() });
        // Keep the editor in step with the node until the user starts editing.
        if !self.admin_dirty.contains(fd.key) {
            self.admin_edits.insert(fd.key.to_string(), shown.clone().unwrap_or_default());
        }
        ui.label(fd.label).on_hover_text(fd.help);
        let edit = self.admin_edits.entry(fd.key.to_string()).or_default();
        let before = edit.clone();
        match fd.kind {
            Kind::Text => {
                ui.add(egui::TextEdit::singleline(edit).desired_width(200.0).hint_text(if loaded.is_none() { "not loaded" } else { "" }));
            }
            Kind::Password => {
                ui.add(egui::TextEdit::singleline(edit).password(true).desired_width(200.0).hint_text(if loaded.is_none() { "not loaded" } else { "(empty)" }));
            }
            Kind::Multiline => {
                ui.add(egui::TextEdit::multiline(edit).desired_width(200.0).desired_rows(2));
            }
            Kind::OnOff | Kind::Choice(_) => {
                let opts: &[&str] = match fd.kind {
                    Kind::Choice(o) => o,
                    _ => &["on", "off"],
                };
                egui::ComboBox::from_id_salt(fd.key).width(200.0).selected_text(if edit.is_empty() { "not loaded" } else { edit.as_str() }).show_ui(ui, |ui| {
                    for o in opts {
                        ui.selectable_value(edit, o.to_string(), *o);
                    }
                });
            }
        }
        if *edit != before {
            self.admin_dirty.insert(fd.key.to_string());
        }
        let value = self.admin_edits.get(fd.key).cloned().unwrap_or_default();
        ui.horizontal(|ui| {
            let changed = Some(&value) != shown.as_ref() && (loaded.is_some() || !value.is_empty() || matches!(fd.kind, Kind::Password));
            if ui.add_enabled(changed && self.admin_dirty.contains(fd.key), egui::Button::new("Save").small()).clicked() {
                let v = if matches!(fd.kind, Kind::Multiline) { value.trim().replace('\n', "|") } else { value.trim().to_string() };
                self.app.admin_set(pk, fd.key, &v);
                self.admin_dirty.remove(fd.key);
            }
            self.result_label(ui, &pk, fd.key);
        });
    }

    fn tab_settings(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.label(RichText::new("Open a section and press \"Load from node\" to read the current values. Changes are saved on the node straight away; radio changes take effect after a reboot.").small().color(Color32::GRAY));
        self.field_group(ui, pk, "adm_id", "Identity & location", IDENTITY);
        self.field_group(ui, pk, "adm_radio", "Radio", RADIO);
        self.field_group(ui, pk, "adm_route", "Routing & adverts", ROUTING);
        egui::CollapsingHeader::new("Passwords & access").id_salt("adm_access").show(ui, |ui| {
            if ui.small_button("Load from node").clicked() {
                for fd in ACCESS {
                    self.app.admin_get(pk, fd.key);
                }
            }
            egui::Grid::new("adm_access_grid").num_columns(3).spacing([10.0, 4.0]).show(ui, |ui| {
                for fd in ACCESS {
                    self.field_row(ui, pk, fd);
                    ui.end_row();
                }
                ui.label("Admin password").on_hover_text("Change the admin password. It can't be read back.");
                let e = self.admin_edits.entry("password".into()).or_default();
                ui.add(egui::TextEdit::singleline(e).password(true).desired_width(200.0).hint_text("new admin password"));
                let v = e.trim().to_string();
                ui.horizontal(|ui| {
                    if ui.add_enabled(!v.is_empty(), egui::Button::new("Change").small()).clicked() {
                        let msg = "Change the admin password? Make sure you remember it; you will need it to log in again.".to_string();
                        self.confirm = Some((msg, Box::new(move |a: &mut App| a.admin_set(pk, "password", &v))));
                        self.admin_edits.remove("password");
                    }
                    self.result_label(ui, &pk, "password");
                });
                ui.end_row();
            });
        });
    }

    fn action_row(&mut self, ui: &mut egui::Ui, pk: [u8; 32], label: &str, cmd: &'static str, help: &str, confirm: Option<&str>) {
        ui.horizontal(|ui| {
            if ui.button(label).on_hover_text(help).clicked() {
                match confirm {
                    Some(q) => self.confirm = Some((q.to_string(), Box::new(move |a: &mut App| a.admin_action(pk, cmd, cmd)))),
                    None => self.app.admin_action(pk, cmd, cmd),
                }
            }
            self.result_label(ui, &pk, cmd);
        });
    }

    fn tab_actions(&mut self, ui: &mut egui::Ui, c: &Contact) {
        let pk = c.pubkey;
        ui.strong("Adverts & clock");
        self.action_row(ui, pk, "Send flood advert", "advert", "Announce the node across the mesh", None);
        self.action_row(ui, pk, "Send zero-hop advert", "advert.zerohop", "Announce the node to direct neighbours only", None);
        self.action_row(ui, pk, "Sync clock", "clock sync", "Set the node's clock from your radio's clock (it can only move forwards)", None);
        self.action_row(ui, pk, "Clear statistics", "clear stats", "Reset the node's packet counters", None);
        if c.kind == proto::ADV_REPEATER {
            self.action_row(ui, pk, "Discover neighbours", "discover.neighbors", "Ask nearby nodes to identify themselves", None);
        }
        ui.add_space(6.0);
        ui.strong("Power & logging");
        ui.horizontal(|ui| {
            if ui.button("Power saving on").clicked() {
                self.app.admin_action(pk, "powersaving", "powersaving on");
            }
            if ui.button("Power saving off").clicked() {
                self.app.admin_action(pk, "powersaving", "powersaving off");
            }
            self.result_label(ui, &pk, "powersaving");
        });
        ui.horizontal(|ui| {
            for (l, cmd) in [("Start logging", "log start"), ("Stop logging", "log stop"), ("Erase log", "log erase")] {
                if ui.button(l).clicked() {
                    self.app.admin_action(pk, "log", cmd);
                }
            }
            self.result_label(ui, &pk, "log");
        });
        ui.add_space(6.0);
        ui.strong("Temporary radio settings");
        ui.label(RichText::new("Switch to other radio settings for a number of minutes, then revert automatically: freq MHz,bw kHz,SF,CR,minutes").small().color(Color32::GRAY));
        ui.horizontal(|ui| {
            let e = self.admin_edits.entry("tempradio".into()).or_default();
            ui.add(egui::TextEdit::singleline(e).hint_text("869.525,250,11,5,30").desired_width(200.0));
            let v = e.trim().to_string();
            if ui.add_enabled(v.split(',').count() == 5, egui::Button::new("Apply")).clicked() {
                let q = format!("Switch the node to temporary radio settings {v}? You may lose contact with it until they expire.");
                self.confirm = Some((q, Box::new(move |a: &mut App| a.admin_action(pk, "tempradio", &format!("tempradio {v}")))));
            }
            self.result_label(ui, &pk, "tempradio");
        });
        ui.add_space(6.0);
        ui.strong(RichText::new("Restart & maintenance").color(accent(ui, Color32::LIGHT_RED)));
        self.action_row(ui, pk, "Reboot", "reboot", "Restart the node", Some("Reboot this node now?"));
        self.action_row(ui, pk, "Start OTA update", "start ota", "Put the node into over-the-air firmware update mode", Some("Start an over-the-air firmware update on this node? It stops working as a node until updated or restarted."));
        self.action_row(ui, pk, "Shut down", "shutdown", "Power the node off", Some("Shut this node down? It can only be restarted by someone with physical access to it."));
    }

    fn tab_neighbours(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.horizontal(|ui| {
            if ui.button("Load neighbours").clicked() {
                self.app.request_neighbours(pk);
            }
            if ui.button("Discover").on_hover_text("Ask nearby nodes to identify themselves").clicked() {
                self.app.admin_action(pk, "discover.neighbors", "discover.neighbors");
            }
            self.result_label(ui, &pk, "discover.neighbors");
        });
        let list = self.app.remotes.get(&pk).and_then(|r| r.neighbours.clone());
        match list {
            None => {
                ui.label(RichText::new("Not loaded yet.").color(Color32::GRAY));
            }
            Some((total, list, at)) => {
                ui.label(RichText::new(format!("{} of {total} neighbours, strongest first ({})", list.len(), util::fmt_time(at))).small().color(Color32::GRAY));
                let prefixes: Vec<Vec<u8>> = list.iter().map(|n| n.prefix.clone()).collect();
                egui::Grid::new("adm_neigh").num_columns(4).striped(true).spacing([14.0, 3.0]).show(ui, |ui| {
                    for n in &list {
                        self.node_name_cell(ui, &n.prefix);
                        ui.label(format!("{:+.1} dB", n.snr));
                        ui.label(RichText::new(util::ago(util::now().saturating_sub(n.heard_secs_ago as u64))).color(Color32::GRAY));
                        if ui.small_button("Remove").on_hover_text("Forget this neighbour").clicked() {
                            let cmd = format!("neighbor.remove {}", hex(&n.prefix));
                            self.app.admin_action(pk, "neighbor.remove", &cmd);
                        }
                        ui.end_row();
                    }
                });
                self.directory_hint(ui, &prefixes);
                self.result_label(ui, &pk, "neighbor.remove");
                egui::CollapsingHeader::new("Map").id_salt("adm_neigh_map").default_open(true).show(ui, |ui| {
                    self.neighbours_map(ui, pk, &list);
                });
            }
        }
    }

    fn tab_access(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.label(RichText::new("Who may log in, and with which rights. Needs an admin login.").small().color(Color32::GRAY));
        ui.horizontal(|ui| {
            if ui.button("Load access list").clicked() {
                self.app.request_acl(pk);
            }
            self.result_label(ui, &pk, "setperm");
        });
        let acl = self.app.remotes.get(&pk).and_then(|r| r.admin.acl.clone());
        if let Some((list, at)) = acl {
            ui.label(RichText::new(format!("{} entries ({})", list.len(), util::fmt_time(at))).small().color(Color32::GRAY));
            let prefixes: Vec<Vec<u8>> = list.iter().map(|(p, _)| p.to_vec()).collect();
            egui::Grid::new("adm_acl").num_columns(3).striped(true).spacing([14.0, 3.0]).show(ui, |ui| {
                for (prefix, perms) in list {
                    self.node_name_cell(ui, &prefix);
                    let role = (perms & 3) as usize;
                    let mut sel = role;
                    egui::ComboBox::from_id_salt(("acl", prefix)).selected_text(ROLES[role]).show_ui(ui, |ui| {
                        for (i, r) in ROLES.iter().enumerate() {
                            ui.selectable_value(&mut sel, i, *r);
                        }
                    });
            self.directory_hint(ui, &prefixes);
                    if sel != role {
                        let cmd = format!("setperm {} {}", hex(&prefix), (perms & !3) | sel as u8);
                        self.app.admin_action(pk, "setperm", &cmd);
                        self.app.request_acl(pk);
                    }
                    if ui.small_button("Remove").clicked() {
                        let cmd = format!("setperm {} 0", hex(&prefix));
                        let q = "Remove this entry from the access list?".to_string();
                        self.confirm = Some((q, Box::new(move |a: &mut App| {
                            a.admin_action(pk, "setperm", &cmd);
                            a.request_acl(pk);
                        })));
                    }
                    ui.end_row();
                }
            });
        }
        ui.add_space(6.0);
        ui.strong("Add a contact");
        ui.horizontal(|ui| {
            let mut contacts: Vec<&Contact> = self.app.contacts.iter().filter(|c| c.kind == proto::ADV_CHAT).collect();
            contacts.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            let cur = self.admin_edits.get("acl.add").and_then(|h| util::unhex(h)).and_then(|v| <[u8; 32]>::try_from(v).ok());
            let label = cur.map(|k| self.app.name_of(&k)).unwrap_or_else(|| "Choose a contact…".into());
            let mut pick = None;
            egui::ComboBox::from_id_salt("acl_add").width(200.0).selected_text(label).show_ui(ui, |ui| {
                for c in contacts {
                    if ui.selectable_label(cur == Some(c.pubkey), &c.name).clicked() {
                        pick = Some(c.pubkey);
                    }
                }
            });
            if let Some(k) = pick {
                self.admin_edits.insert("acl.add".into(), hex(&k));
            }
            let role: usize = self.admin_edits.get("acl.role").and_then(|r| r.parse().ok()).unwrap_or(2);
            let mut sel = role;
            egui::ComboBox::from_id_salt("acl_add_role").selected_text(ROLES[role]).show_ui(ui, |ui| {
                for (i, r) in ROLES.iter().enumerate().skip(1) {
                    ui.selectable_value(&mut sel, i, *r);
                }
            });
            self.admin_edits.insert("acl.role".into(), sel.to_string());
            if ui.add_enabled(cur.is_some(), egui::Button::new("Add")).clicked() {
                if let Some(k) = cur {
                    self.app.admin_action(pk, "setperm", &format!("setperm {} {sel}", hex(&k)));
                    self.app.request_acl(pk);
                }
            }
        });
    }

    fn tab_sensors(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.strong("Sensor settings");
        ui.horizontal(|ui| {
            if ui.button("Load").clicked() {
                self.app.admin_get(pk, "sensor list");
            }
            self.result_label(ui, &pk, "sensor list");
        });
        let sensors = self.app.remotes.get(&pk).map(|r| r.admin.sensors.clone()).unwrap_or_default();
        if !sensors.is_empty() {
            egui::Grid::new("adm_sensors").num_columns(3).spacing([10.0, 4.0]).show(ui, |ui| {
                for (k, v) in sensors {
                    let key = format!("sensor {k}");
                    ui.label(&k);
                    let e = self.admin_edits.entry(key.clone()).or_insert_with(|| v.clone());
                    ui.add(egui::TextEdit::singleline(e).desired_width(160.0));
                    let nv = e.trim().to_string();
                    ui.horizontal(|ui| {
                        if ui.add_enabled(nv != v, egui::Button::new("Save").small()).clicked() {
                            self.app.admin_set(pk, &key, &nv);
                            self.app.admin_get(pk, "sensor list");
                            self.admin_edits.remove(&key);
                        }
                        self.result_label(ui, &pk, &key);
                    });
                    ui.end_row();
                }
            });
        }
        ui.add_space(8.0);
        ui.strong("GPS");
        ui.horizontal(|ui| {
            if ui.button("Status").clicked() {
                self.app.admin_get(pk, "gps");
            }
            for (l, cmd, help) in [
                ("On", "gps on", "Switch the GPS on"),
                ("Off", "gps off", "Switch the GPS off"),
                ("Sync clock", "gps sync", "Set the node's clock from GPS"),
                ("Set location from GPS", "gps setloc", "Store the current GPS position as the node's location"),
            ] {
                if ui.button(l).on_hover_text(help).clicked() {
                    self.app.admin_action(pk, "gps", cmd);
                }
            }
        });
        if let Some(v) = self.admin_value(&pk, "gps") {
            ui.label(RichText::new(v).monospace().small());
        }
        self.result_label(ui, &pk, "gps");
    }

    fn tab_regions(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.label(RichText::new("Regions limit which flood traffic a repeater forwards. Changes apply at once but are lost on reboot unless saved.").small().color(Color32::GRAY));
        if ui.button("Load").clicked() {
            for k in ["region", "region home", "region default"] {
                self.app.admin_get(pk, k);
            }
        }
        egui::Grid::new("adm_regions").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            for (k, l) in [("region home", "Home region"), ("region default", "Default region")] {
                ui.label(RichText::new(l).color(Color32::GRAY));
                ui.label(self.admin_value(&pk, k).or_else(|| self.admin_result(&pk, k)).unwrap_or_else(|| "–".into()));
                ui.end_row();
            }
        });
        if let Some(v) = self.admin_value(&pk, "region").or_else(|| self.admin_result(&pk, "region")) {
            ui.label(RichText::new("Region table (F = flooding allowed):").small().color(Color32::GRAY));
            ui.label(RichText::new(v).monospace());
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Region");
            let n = self.admin_edits.entry("region.name".into()).or_default();
            ui.add(egui::TextEdit::singleline(n).desired_width(120.0).hint_text("name"));
            ui.label("parent");
            let p = self.admin_edits.entry("region.parent".into()).or_default();
            ui.add(egui::TextEdit::singleline(p).desired_width(100.0).hint_text("(optional)"));
        });
        let name = self.admin_edits.get("region.name").map(|s| s.trim().to_string()).unwrap_or_default();
        let parent = self.admin_edits.get("region.parent").map(|s| s.trim().to_string()).unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let ok = !name.is_empty() && !name.contains(' ');
            let cmds = [
                ("Add", if parent.is_empty() { format!("region put {name}") } else { format!("region put {name} {parent}") }),
                ("Remove", format!("region remove {name}")),
                ("Allow flood", format!("region allowf {name}")),
                ("Deny flood", format!("region denyf {name}")),
                ("Set as home", format!("region home {name}")),
                ("Set as default", format!("region default {name}")),
            ];
            for (l, cmd) in cmds {
                if ui.add_enabled(ok, egui::Button::new(l)).clicked() {
                    self.app.admin_action(pk, "region.edit", &cmd);
                    self.app.admin_get(pk, "region");
                }
            }
            if ui.button("Save regions").on_hover_text("Keep the region table after a reboot").clicked() {
                self.app.admin_action(pk, "region.edit", "region save");
            }
        });
        self.result_label(ui, &pk, "region.edit");
    }

    fn tab_log(&mut self, ui: &mut egui::Ui, pk: [u8; 32]) {
        ui.horizontal(|ui| {
            let e = self.admin_edits.entry("console".into()).or_default();
            let r = ui.add(egui::TextEdit::singleline(e).hint_text("any command, e.g. get radio").desired_width(300.0));
            let go = (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) || ui.button("Run").clicked();
            let cmd = e.trim().to_string();
            if go && !cmd.is_empty() {
                self.app.admin_action(pk, "console", &cmd);
                self.admin_edits.remove("console");
                r.request_focus();
            }
        });
        let log: Vec<(u64, String, String)> = self.app.remotes.get(&pk).map(|r| r.admin.log.iter().cloned().collect()).unwrap_or_default();
        if log.is_empty() {
            ui.label(RichText::new("No commands sent yet.").color(Color32::GRAY));
        }
        for (t, cmd, reply) in log.iter().rev() {
            ui.label(RichText::new(format!("{}  > {cmd}", util::fmt_clock(*t))).monospace().small().color(Color32::GRAY));
            ui.label(RichText::new(reply).monospace().small());
        }
    }
}
