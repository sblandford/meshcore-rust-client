//! egui front-end.

use crate::app::{App, ChatKey, Conn, Message, Status};
use crate::link::{serial, Scanner, Target};
use crate::proto::{self, Contact};
use crate::util::{self, hex};
use eframe::egui::{self, Align, Color32, Layout, RichText, ScrollArea};
use std::collections::{HashMap, HashSet};

mod admin;
mod map;
mod map_page;
use admin::ManageTab;
use std::sync::Arc;

#[derive(PartialEq, Clone, Copy)]
enum Filter {
    All,
    Companions,
    Repeaters,
    Rooms,
    Sensors,
}

#[derive(PartialEq, Clone, Copy)]
enum SettingsTab {
    Node,
    Radio,
    Channels,
    Device,
    Blocked,
}

/// What the user picked from a message's context menu.
enum MsgAction {
    Resend(String),
    Reply(String),
    Info(u64),
    Delete(u64),
    BlockKey([u8; 32]),
    BlockName(String),
    Open([u8; 32]),
}

#[derive(Default)]
struct Form {
    name: String,
    lat: String,
    lon: String,
    freq: String,
    bw: f32,
    sf: u8,
    cr: u8,
    tx: i32,
    manual_add: bool,
    telem: [u8; 3],
    share_loc: bool,
    multi_acks: bool,
    pin: String,
    // contact auto-add (bits as in proto::AUTOADD_*)
    autoadd_types: [bool; 4],
    overwrite_oldest: bool,
    max_hops: u8,
    // radio extras
    repeat: bool,
    path_hash: u8,
    region: String,
    rx_delay: String,
    airtime: String,
    // device
    vars: Vec<(String, String)>,
    key_import: String,
    cli: String,
}

/// Manual route editor state.
struct RouteForm {
    pk: [u8; 32],
    text: String,
    hash_size: usize,
}

#[derive(Default)]
struct ChanForm {
    kind: u8, // 0 hashtag, 1 private (random key), 2 join with key, 3 public
    name: String,
    secret: String,
    edit: Option<u8>,
}

pub struct Gui {
    app: App,
    tiles: crate::tiles::Tiles,
    fonts: crate::fonts::Fonts,
    /// Size of the text sets last checked for missing glyphs.
    font_check: (usize, usize, usize, usize, usize),
    show_connect: bool,
    ports: Vec<(String, String)>,
    scanner: Option<Scanner>,
    pin: String,
    show_settings: bool,
    tab: SettingsTab,
    form: Form,
    show_log: bool,
    show_about: bool,
    show_rx: bool,
    chan: Option<ChanForm>,
    import: Option<String>,
    compose: HashMap<ChatKey, String>,
    search: String,
    filter: Filter,
    favourites_only: bool,
    password: String,
    remember_password: bool,
    confirm: Option<(String, Box<dyn Fn(&mut App)>)>,
    title: String,
    info: Option<(ChatKey, u64)>,
    /// Which of a message's routes the details window shows.
    route_sel: usize,
    /// Message details shown in their own OS window.
    info_popped: bool,
    /// Maps the user has zoomed or panned, by map (e.g. "route-<message>-<route>").
    map_states: HashMap<String, map::MapState>,
    /// The last route worked out: (message id, route, inputs' stamp) and the result.
    route_cache: Option<((u64, usize, u64), crate::app::RouteView)>,
    /// The Map page is shown in place of the chat.
    show_map: bool,
    map_page: map_page::MapPage,
    route: Option<RouteForm>,
    /// Node whose Manage window is open.
    manage: Option<[u8; 32]>,
    manage_tab: ManageTab,
    /// Edit buffers in the Manage window, by setting key; keys in `admin_dirty` were edited by the user.
    admin_edits: HashMap<String, String>,
    admin_dirty: HashSet<String>,
    block_name: String,
}

const BWS: [f32; 10] = [7.8, 10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125.0, 250.0, 500.0];
const MAX_TEXT: usize = 150;
/// Every non-ASCII character the app's own text uses (kept complete by a test), so a system
/// font can be loaded for any the bundled fonts lack.
const UI_GLYPHS: &str = "©°·–—•…›→↻−≈≥●★☆⚙⚠✓✔✕✖➕⟳⧉🌐🌡🏠👤📜📡📣📥🔋🔌🔍🔒🗺";

impl Gui {
    pub fn new(cc: &eframe::CreationContext) -> Gui {
        Gui::with_context(&cc.egui_ctx)
    }

    fn with_context(egui_ctx: &egui::Context) -> Gui {
        let ctx = egui_ctx.clone();
        let app = App::new(Arc::new(move || ctx.request_repaint()));
        let pin = app.settings.get("ble_pin").unwrap_or("123456").to_string();
        let filter = match app.settings.get("contact_filter") {
            Some("companions") => Filter::Companions,
            Some("repeaters") => Filter::Repeaters,
            Some("rooms") => Filter::Rooms,
            Some("sensors") => Filter::Sensors,
            _ => Filter::All,
        };
        let favourites_only = app.settings.get("favourites_only") == Some("1");
        let tiles_ctx = egui_ctx.clone();
        let mut gui = Gui {
            tiles: crate::tiles::Tiles::new(Arc::new(move || tiles_ctx.request_repaint())),
            fonts: crate::fonts::Fonts::install(egui_ctx),
            font_check: (usize::MAX, 0, 0, 0, 0),
            app,
            show_connect: true,
            ports: serial::list_ports(),
            scanner: None,
            pin,
            show_settings: false,
            tab: SettingsTab::Node,
            form: Form::default(),
            show_log: false,
            show_about: false,
            show_rx: false,
            chan: None,
            import: None,
            compose: HashMap::new(),
            search: String::new(),
            filter,
            favourites_only,
            password: String::new(),
            remember_password: true,
            confirm: None,
            title: String::new(),
            info: None,
            route_sel: 0,
            info_popped: false,
            map_states: HashMap::new(),
            show_map: false,
            route_cache: None,
            map_page: Default::default(),
            route: None,
            manage: None,
            manage_tab: ManageTab::Overview,
            admin_edits: HashMap::new(),
            admin_dirty: HashSet::new(),
            block_name: String::new(),
        };
        // Reconnect to the last radio at start-up (optional, on by default).
        if gui.app.settings.get("auto_reconnect") != Some("0") {
            if let Some(t) = gui.last_target() {
                gui.connect(t);
            }
        }
        gui
    }

    /// Load system fonts for any characters in names or messages the bundled fonts can't draw.
    fn check_fonts(&mut self, ctx: &egui::Context) {
        if self.font_check == (usize::MAX, 0, 0, 0, 0) {
            // First time: the app's own symbols, in case the bundled fonts lack some.
            self.fonts.ensure(ctx, [UI_GLYPHS]);
        }
        let a = &self.app;
        let msgs: usize = a.chats.values().map(|c| c.msgs.len()).sum();
        let compose: usize = self.compose.values().map(|t| t.len()).sum();
        let sig = (msgs, a.contacts.len(), a.channels.len() + a.me.as_ref().map(|m| m.name.len()).unwrap_or(0), a.discovered.len(), compose);
        if sig == self.font_check {
            return;
        }
        self.font_check = sig;
        let texts = a
            .chats
            .values()
            .flat_map(|c| c.msgs.iter().flat_map(|m| [m.text.as_str(), m.author.as_str()]))
            .chain(a.contacts.iter().map(|c| c.name.as_str()))
            .chain(a.discovered.iter().map(|c| c.name.as_str()))
            .chain(a.channels.iter().map(|c| c.name.as_str()))
            .chain(a.me.iter().map(|m| m.name.as_str()))
            .chain(self.compose.values().map(|t| t.as_str()));
        self.fonts.ensure(ctx, texts);
    }

    fn load_form(&mut self) {
        let Some(me) = &self.app.me else { return };
        self.form = Form {
            name: me.name.clone(),
            lat: format!("{:.6}", me.lat),
            lon: format!("{:.6}", me.lon),
            freq: format!("{:.3}", me.freq_khz as f64 / 1000.0),
            bw: me.bw_hz as f32 / 1000.0,
            sf: me.sf,
            cr: me.cr,
            tx: me.tx_power as i32,
            manual_add: me.manual_add_contacts & 1 != 0,
            telem: [me.telemetry_modes & 3, (me.telemetry_modes >> 2) & 3, (me.telemetry_modes >> 4) & 3],
            share_loc: me.advert_loc_policy != 0,
            multi_acks: me.multi_acks != 0,
            pin: self.app.device.as_ref().map(|d| if d.ble_pin == 0 { String::new() } else { d.ble_pin.to_string() }).unwrap_or_default(),
            autoadd_types: {
                let c = self.app.autoadd.map(|a| a.0).unwrap_or(0);
                [proto::AUTOADD_CHAT, proto::AUTOADD_REPEATER, proto::AUTOADD_ROOM, proto::AUTOADD_SENSOR].map(|b| c & b != 0)
            },
            overwrite_oldest: self.app.autoadd.map(|a| a.0 & proto::AUTOADD_OVERWRITE_OLDEST != 0).unwrap_or(false),
            max_hops: self.app.autoadd.map(|a| a.1).unwrap_or(0),
            repeat: self.app.device.as_ref().and_then(|d| d.repeat).unwrap_or(false),
            path_hash: self.app.device.as_ref().and_then(|d| d.path_hash_mode).unwrap_or(0),
            region: self.app.default_scope.clone().flatten().map(|s| s.0).unwrap_or_default(),
            rx_delay: self.app.tuning.map(|t| format!("{:.3}", t.0 as f32 / 1000.0)).unwrap_or_default(),
            airtime: self.app.tuning.map(|t| format!("{:.3}", t.1 as f32 / 1000.0)).unwrap_or_default(),
            vars: self.app.custom_vars.clone(),
            key_import: String::new(),
            cli: String::new(),
        };
    }

    fn connect(&mut self, t: Target) {
        self.scanner = None;
        match &t {
            Target::Serial(p) => self.app.settings.set("last", &format!("serial:{p}")),
            Target::Ble { id, name, .. } => self.app.settings.set("last", &format!("ble:{id}\t{name}")),
        }
        self.app.connect(t);
        self.show_connect = false;
    }

    // ------------------------------------------------------------ top bar

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match self.app.conn.clone() {
                Conn::Disconnected => match self.app.reconnect_status() {
                    Some((n, wait)) => {
                        if ui.button("Stop").on_hover_text("Stop reconnecting").clicked() {
                            self.app.disconnect();
                        }
                        if ui.button("Reconnect now").clicked() {
                            self.app.reconnect_now();
                        }
                        let when = wait.map(|w| format!("in {w} s")).unwrap_or_else(|| "now".into());
                        ui.label(RichText::new(format!("Connection lost – reconnecting {when} (attempt {n})")).color(accent(ui, Color32::from_rgb(240, 200, 90))));
                    }
                    None => {
                        if ui.button("🔌 Connect…").clicked() {
                            self.ports = serial::list_ports();
                            self.show_connect = true;
                        }
                        ui.label(RichText::new("Not connected").color(Color32::GRAY));
                    }
                },
                Conn::Connecting(s) => {
                    if ui.button("Cancel").clicked() {
                        self.app.disconnect();
                    }
                    ui.spinner();
                    match self.app.reconnect_status() {
                        Some((n, _)) => ui.label(format!("Reconnecting (attempt {n}): {s}")),
                        None => ui.label(s),
                    };
                }
                Conn::Connected => {
                    if ui.button("Disconnect").clicked() {
                        self.app.disconnect();
                    }
                    let name = self.app.me.as_ref().map(|m| m.name.clone()).unwrap_or_default();
                    ui.label(RichText::new(name).color(accent(ui, Color32::from_rgb(90, 200, 120))).strong());
                    if let Some(t) = &self.app.target {
                        ui.label(RichText::new(t.label()).small().color(Color32::GRAY));
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let update = self.app.update.available().map(|r| r.tag.clone());
                let about = if update.is_some() { "About ●" } else { "About" };
                let r = ui.button(about);
                let r = match &update {
                    Some(t) => r.on_hover_text(format!("Version {t} is available")),
                    None => r,
                };
                if r.clicked() {
                    self.show_about = !self.show_about;
                }
                if ui.selectable_label(self.show_map, "🗺 Map").on_hover_text("Your contacts and the public node map").clicked() {
                    self.show_map = !self.show_map;
                }
                if ui.button("📜 Log").clicked() {
                    self.show_log = !self.show_log;
                }
                let on = self.app.connected();
                if ui.add_enabled(on, egui::Button::new("⚙ Settings")).clicked() {
                    self.load_form();
                    self.show_settings = true;
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.menu_button("📣 Advert", |ui| {
                        if ui.button("Zero-hop (neighbours only)").clicked() {
                            self.app.advert(false);
                            ui.close();
                        }
                        if ui.button("Flood (whole mesh)").clicked() {
                            self.app.advert(true);
                            ui.close();
                        }
                    });
                });
                if let Some((mv, _, _)) = self.app.batt {
                    if on {
                        let v = mv as f32 / 1000.0;
                        let pct = ((v - 3.3) / (4.2 - 3.3) * 100.0).clamp(0.0, 100.0);
                        ui.label(format!("🔋 {v:.2} V ({pct:.0}%)"));
                    }
                }
            });
        });
    }

    // ------------------------------------------------------------ sidebar

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("🔍 Search").desired_width(f32::INFINITY));
        ui.add_space(4.0);
        let q = self.search.to_lowercase();
        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Channels");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(self.app.connected(), egui::Button::new("➕").small()).on_hover_text("Add channel").clicked() {
                        self.chan = Some(ChanForm::default());
                    }
                });
            });
            let chans: Vec<_> = self.app.channels.iter().filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q)).cloned().collect();
            for c in chans {
                let key = ChatKey::Channel(c.secret);
                let unread = self.app.chats.get(&key).map(|c| c.unread).unwrap_or(0);
                let label = if c.name.is_empty() { format!("Channel {}", c.idx) } else { c.name.clone() };
                let kind = c.kind();
                let sub = if kind == crate::app::ChannelKind::Private { "private".to_string() } else { String::new() };
                self.list_row(ui, key, kind.icon(), &label, sub, unread);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.strong("Contacts");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(self.app.connected(), egui::Button::new("📥").small()).on_hover_text("Import contact link").clicked() {
                        self.import = Some(String::new());
                    }
                    if ui.add_enabled(self.app.connected(), egui::Button::new("⟳").small()).on_hover_text("Reload contacts").clicked() {
                        self.app.refresh_contacts();
                    }
                    egui::ComboBox::from_id_salt("filter")
                        .width(96.0)
                        .selected_text(match self.filter {
                            Filter::All => "All",
                            Filter::Companions => "Companions",
                            Filter::Repeaters => "Repeaters",
                            Filter::Rooms => "Rooms",
                            Filter::Sensors => "Sensors",
                        })
                        .show_ui(ui, |ui| {
                            for (f, l) in [
                                (Filter::All, "All"),
                                (Filter::Companions, "Companions"),
                                (Filter::Repeaters, "Repeaters"),
                                (Filter::Rooms, "Rooms"),
                                (Filter::Sensors, "Sensors"),
                            ] {
                                if ui.selectable_value(&mut self.filter, f, l).changed() {
                                    self.app.settings.set("contact_filter", &l.to_lowercase());
                                }
                            }
                        });
                });
            });
            if ui.checkbox(&mut self.favourites_only, "★ Favourites only").on_hover_text("Show only contacts marked as favourite (of the type chosen above)").changed() {
                self.app.settings.set("favourites_only", if self.favourites_only { "1" } else { "0" });
            }
            ui.add_space(6.0);
            let mut list: Vec<&Contact> = self
                .app
                .contacts
                .iter()
                .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q))
                .filter(|c| !self.favourites_only || c.is_favourite())
                .filter(|c| match self.filter {
                    Filter::All => true,
                    Filter::Companions => c.kind == proto::ADV_CHAT,
                    Filter::Repeaters => c.kind == proto::ADV_REPEATER,
                    Filter::Rooms => c.kind == proto::ADV_ROOM,
                    Filter::Sensors => c.kind == proto::ADV_SENSOR,
                })
                .collect();
            let activity = |c: &Contact| {
                let m = self.app.chats.get(&ChatKey::Contact(c.pubkey)).map(|ch| ch.last_time()).unwrap_or(0);
                m.max(c.heard())
            };
            list.sort_by_key(|c| (!c.is_favourite(), std::cmp::Reverse(activity(c))));
            let rows: Vec<(ChatKey, &'static str, String, String)> = list
                .iter()
                .map(|c| {
                    let sub = if self.app.is_key_blocked(&c.pubkey) { "blocked".to_string() } else { heard_text(c.heard()) };
                    (ChatKey::Contact(c.pubkey), icon(c.kind), format!("{}{}", if c.is_favourite() { "★ " } else { "" }, c.name), sub)
                })
                .collect();
            // Conversations with senders no longer in the contact list.
            let mut orphans: Vec<ChatKey> = self
                .app
                .chats
                .iter()
                .filter(|(k, ch)| matches!(k, ChatKey::Contact(pk) if self.app.contact(pk).is_none()) && !ch.msgs.is_empty())
                .map(|(k, _)| *k)
                .collect();
            orphans.sort_by_key(|k| std::cmp::Reverse(self.app.chats[k].last_time()));
            for (key, ic, name, sub) in rows {
                let unread = self.app.chats.get(&key).map(|c| c.unread).unwrap_or(0);
                self.list_row(ui, key, ic, &name, sub, unread);
            }
            if !orphans.is_empty() && self.filter == Filter::All && !self.favourites_only && q.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Other conversations").small().color(Color32::GRAY));
                for key in orphans {
                    let unread = self.app.chats[&key].unread;
                    let title = self.app.chat_title(&key);
                    self.list_row(ui, key, "?", &title, String::new(), unread);
                }
            }
            if !self.app.discovered.is_empty() && q.is_empty() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.strong(format!("Discovered ({})", self.app.discovered.len()));
                    ui.label(RichText::new("heard, not added").small().color(Color32::GRAY));
                });
                for d in self.app.discovered.clone() {
                    ui.horizontal(|ui| {
                        let r = ui.add(egui::Button::new(format!("{}  {}", icon(d.kind), d.name)).frame(false).truncate()).on_hover_text(format!("{} · {}", proto::type_name(d.kind), hex(&d.pubkey[..6])));
                        r.context_menu(|ui| {
                            if ui.add_enabled(self.app.connected(), egui::Button::new("Add to contacts")).clicked() {
                                self.app.add_discovered(d.pubkey);
                                ui.close();
                            }
                            if ui.button("Copy public key").clicked() {
                                ui.ctx().copy_text(hex(&d.pubkey));
                                ui.close();
                            }
                            if ui.button("Dismiss").clicked() {
                                self.app.dismiss_discovered(d.pubkey);
                                ui.close();
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("✕").on_hover_text("Dismiss").clicked() {
                                self.app.dismiss_discovered(d.pubkey);
                            }
                            if ui.add_enabled(self.app.connected(), egui::Button::new("Add").small()).clicked() {
                                self.app.add_discovered(d.pubkey);
                            }
                        });
                    });
                }
            }
            if self.app.contacts.is_empty() && self.app.connected() {
                ui.label(RichText::new("No contacts yet. Send an advert so others can find you.").small().color(Color32::GRAY));
            }
        });
    }

    fn list_row(&mut self, ui: &mut egui::Ui, key: ChatKey, icon: &str, name: &str, sub: String, unread: u32) {
        let selected = self.app.selected == Some(key);
        let text = if unread > 0 { format!("{icon}  {name}   ({unread})") } else { format!("{icon}  {name}") };
        let mut rt = RichText::new(text);
        if unread > 0 {
            rt = rt.strong();
        }
        let resp = ui
            .horizontal(|ui| {
                let r = ui.add(egui::Button::selectable(selected, rt).truncate());
                if !sub.is_empty() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(RichText::new(sub).small().color(Color32::GRAY)));
                }
                r
            })
            .inner;
        if resp.clicked() {
            self.select(key);
        }
        resp.context_menu(|ui| self.row_menu(ui, key));
    }

    /// Right-click menu for a channel/contact row in the sidebar.
    fn row_menu(&mut self, ui: &mut egui::Ui, key: ChatKey) {
        if ui.button("Open").clicked() {
            self.select(key);
            ui.close();
        }
        let unread = self.app.chats.get(&key).map(|c| c.unread).unwrap_or(0);
        if unread > 0 {
            if ui.button("Mark as read").clicked() {
                if let Some(c) = self.app.chats.get_mut(&key) {
                    c.unread = 0;
                }
                ui.close();
            }
        } else if self.app.chats.get(&key).map(|c| !c.msgs.is_empty()).unwrap_or(false) && ui.button("Mark as unread").clicked() {
            self.app.mark_unread(key);
            ui.close();
        }
        ui.separator();
        let contact = match key {
            ChatKey::Contact(pk) => self.app.contact(&pk).cloned(),
            _ => None,
        };
        self.chat_menu(ui, key, contact.as_ref());
    }

    /// Name for a key prefix (contacts, then the online directory), with details on hover and an
    /// "Add" button for nodes found only in the directory.
    pub(super) fn node_name_cell(&mut self, ui: &mut egui::Ui, prefix: &[u8]) {
        let Some(r) = self.app.resolve(prefix, false) else {
            ui.label(RichText::new(hex(prefix)).monospace());
            return;
        };
        ui.horizontal(|ui| {
            let unsure = if r.candidates > 1 { "?" } else { "" };
            let label = ui.label(format!("{}{unsure} ({})", r.name, hex(prefix)));
            if !r.from_directory {
                return;
            }
            ui.label(RichText::new("map").small().color(Color32::GRAY));
            let mut tip = format!("From the online node directory (map.meshcore.io)\n{}", proto::type_name(r.kind));
            if r.last_advert > 0 {
                tip += &format!(" · last seen {}", util::ago(r.last_advert as u64));
            }
            if r.lat != 0.0 || r.lon != 0.0 {
                tip += &format!("\n{:.4}, {:.4}", r.lat, r.lon);
            }
            if r.candidates > 1 {
                tip += &format!("\nBest of {} nodes sharing this prefix", r.candidates);
            }
            label.on_hover_text(tip);
            if r.candidates == 1 && ui.add_enabled(self.app.connected(), egui::Button::new("Add").small()).on_hover_text("Add to your contacts").clicked() {
                self.app.add_from_directory(r.pubkey);
            }
        });
    }

    /// Under a list of nodes: if some can't be named, offer the node directory (or show its state).
    pub(super) fn directory_hint(&mut self, ui: &mut egui::Ui, prefixes: &[Vec<u8>]) {
        let unnamed = prefixes.iter().filter(|p| self.app.resolve(p, false).is_none()).count();
        if unnamed == 0 {
            return;
        }
        let plural = if unnamed == 1 { "node isn't" } else { "nodes aren't" };
        let downloading = self.app.dir_status.as_deref().map(|s| s.starts_with("Downloading")).unwrap_or(false);
        ui.horizontal_wrapped(|ui| {
            if !self.app.directory_enabled() {
                ui.label(RichText::new(format!("{unnamed} {plural} in your contacts.")).small().color(Color32::GRAY));
                if ui
                    .small_button("Switch on node directory")
                    .on_hover_text("Name them using the public node list of the official MeshCore map (map.meshcore.io): about 20 MB, refreshed daily. You can switch it off again in Settings › Node.")
                    .clicked()
                {
                    self.app.set_directory_enabled(true);
                }
            } else if downloading {
                ui.spinner();
                ui.label(RichText::new("Downloading the node directory…").small().color(Color32::GRAY));
            } else if let Some(e) = self.app.dir_status.clone() {
                ui.label(RichText::new(e).small().color(accent(ui, Color32::from_rgb(240, 200, 90))));
                if ui.small_button("Retry").clicked() {
                    self.app.update_directory();
                }
            } else {
                let s = if unnamed == 1 { "isn't" } else { "aren't" };
                ui.label(RichText::new(format!("{unnamed} {s} in the node directory either.")).small().color(Color32::GRAY));
            }
        });
    }

    fn directory_settings(&mut self, ui: &mut egui::Ui) {
        let mut on = self.app.directory_enabled();
        if ui.checkbox(&mut on, "Name unknown nodes using the online node directory (map.meshcore.io)").changed() {
            self.app.set_directory_enabled(on);
        }
        ui.label(
            RichText::new("Downloads the official MeshCore map's public node list (about 20 MB) once a day, so relays, neighbours and unknown senders can be named. The whole list is downloaded, so nothing reveals which nodes you look up.")
                .small()
                .color(Color32::GRAY),
        );
        if on {
            ui.horizontal(|ui| {
                match (&self.app.directory, &self.app.dir_status) {
                    (_, Some(st)) if st.starts_with("Downloading") => {
                        ui.spinner();
                        ui.label(st);
                    }
                    (Some(d), st) => {
                        ui.label(format!("{} nodes, updated {}", d.nodes.len(), util::fmt_time(d.fetched)));
                        if let Some(e) = st {
                            ui.colored_label(accent(ui, Color32::from_rgb(240, 200, 90)), e);
                        }
                    }
                    (None, Some(e)) => {
                        ui.colored_label(accent(ui, Color32::from_rgb(240, 200, 90)), e);
                    }
                    (None, None) => {
                        ui.label("Not downloaded yet");
                    }
                }
                if ui.add_enabled(self.app.dir_status.as_deref().map(|s| !s.starts_with("Downloading")).unwrap_or(true), egui::Button::new("Update now")).clicked() {
                    self.app.update_directory();
                }
            });
        }
    }

    fn select(&mut self, key: ChatKey) {
        if let ChatKey::Contact(pk) = key {
            if self.app.connected() && self.app.selected != Some(key) && self.app.contact(&pk).is_some() {
                self.app.request_advert_path(pk);
            }
        }
        self.app.selected = Some(key);
        self.show_map = false;
        if let Some(c) = self.app.chats.get_mut(&key) {
            c.unread = 0;
        }
        self.password.clear();
    }

    // ------------------------------------------------------------ chat view

    fn chat_view(&mut self, ui: &mut egui::Ui, key: ChatKey) {
        let contact = match key {
            ChatKey::Contact(pk) => self.app.contact(&pk).cloned(),
            _ => None,
        };
        let title = self.app.chat_title(&key);
        // header
        egui::Panel::top("chat_header").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let h = ui.add(egui::Label::new(RichText::new(&title).heading()).sense(egui::Sense::click()));
                h.context_menu(|ui| self.chat_menu(ui, key, contact.as_ref()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.menu_button("Actions…", |ui| self.chat_menu(ui, key, contact.as_ref()));
                });
            });
            match (&key, &contact) {
                (ChatKey::Contact(pk), Some(c)) => {
                    if self.app.is_key_blocked(pk) {
                        ui.horizontal(|ui| {
                            ui.colored_label(Color32::LIGHT_RED, "Blocked: incoming messages from this contact are dropped.");
                            if ui.small_button("Unblock").clicked() {
                                self.app.set_key_blocked(*pk, false);
                            }
                        });
                    }
                    ui.label(
                        RichText::new(format!(
                            "{} · {} · heard {} · {}",
                            proto::type_name(c.kind),
                            c.route_text(),
                            heard_text(c.heard()),
                            hex(&pk[..6])
                        ))
                        .small()
                        .color(Color32::GRAY),
                    );
                    if let Some(p) = self.app.remotes.get(pk).and_then(|r| r.advert_path.clone()) {
                        ui.label(RichText::new(format!("Last advert arrived via {p}")).small().color(Color32::GRAY));
                    }
                    if c.kind != proto::ADV_CHAT {
                        self.remote_panel(ui, c);
                    }
                }
                (ChatKey::Contact(pk), None) => {
                    ui.label(RichText::new(format!("Not in your contact list ({})", hex(&pk[..6]))).small().color(Color32::GRAY));
                }
                (ChatKey::Channel(s), _) => {
                    let ch = self.app.channels.iter().find(|c| &c.secret == s);
                    ui.label(RichText::new(match ch {
                        Some(c) => format!("{} {} · slot {} · key {}", c.kind().icon(), c.kind().describe(), c.idx, hex(&s[..4])),
                        None => "This channel is no longer configured on the radio".into(),
                    }).small().color(Color32::GRAY));
                }
            }
            ui.add_space(4.0);
        });
        // composer
        let is_repeater = contact.as_ref().map(|c| c.kind == proto::ADV_REPEATER).unwrap_or(false);
        egui::Panel::bottom("composer").show(ui, |ui| {
            ui.add_space(6.0);
            let limit = match key {
                ChatKey::Channel(_) => MAX_TEXT.saturating_sub(self.app.me.as_ref().map(|m| m.name.len() + 2).unwrap_or(0)),
                _ => MAX_TEXT,
            };
            let text = self.compose.entry(key).or_default();
            let mut send = false;
            ui.horizontal(|ui| {
                let hint = if !self.app.connected() && self.app.can_queue_messages() {
                    "Reconnecting – messages will be sent when the radio is back"
                } else if !self.app.connected() {
                    "Not connected to a radio – click Connect… at the top left to send messages"
                } else if is_repeater {
                    "CLI command (log in as admin first), e.g. ver, neighbors, clock"
                } else {
                    "Type a message…"
                };
                let w = ui.available_width() - 90.0;
                let r = ui.add_enabled(self.app.can_queue_messages(), egui::TextEdit::singleline(text).hint_text(hint).desired_width(w).char_limit(limit));
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    send = true;
                    r.request_focus();
                }
                if ui.add_enabled(self.app.can_queue_messages() && !text.trim().is_empty(), egui::Button::new("Send")).clicked() {
                    send = true;
                }
            });
            let n = text.len();
            ui.label(RichText::new(format!("{n}/{limit} bytes")).small().color(if n > limit { Color32::RED } else { Color32::GRAY }));
            if send && !text.trim().is_empty() && text.len() <= limit {
                let t = std::mem::take(text);
                self.app.send_text(key, &t);
            }
        });
        // messages
        let mono = is_repeater;
        let room = contact.as_ref().map(|c| c.kind == proto::ADV_ROOM).unwrap_or(false);
        let is_channel = matches!(key, ChatKey::Channel(_));
        let mut action: Option<MsgAction> = None;
        ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            let Some(chat) = self.app.chats.get(&key) else {
                ui.label(RichText::new("No messages yet.").color(Color32::GRAY));
                return;
            };
            let mut last_day = String::new();
            for m in &chat.msgs {
                if !m.out && (is_channel || room) && self.app.is_name_blocked(&m.author) {
                    continue;
                }
                let day = util::fmt_time(m.time());
                let day = day.split(' ').next().unwrap_or("").to_string();
                if day.contains('-') && day != last_day {
                    ui.vertical_centered(|ui| ui.label(RichText::new(&day).small().color(Color32::GRAY)));
                    last_day = day;
                }
                if let Some(a) = bubble(ui, m, mono, is_channel || room, &self.app, key) {
                    action = Some(a);
                }
            }
        });
        match action {
            Some(MsgAction::Resend(t)) => self.app.send_text(key, &t),
            Some(MsgAction::Reply(name)) => {
                let c = self.compose.entry(key).or_default();
                let mention = format!("@[{name}] ");
                if !c.starts_with(&mention) {
                    c.insert_str(0, &mention);
                }
            }
            Some(MsgAction::Info(id)) => {
                self.info = Some((key, id));
                self.route_sel = 0;
            }
            Some(MsgAction::Delete(id)) => self.app.delete_message(key, id),
            Some(MsgAction::BlockKey(pk)) => {
                let name = self.app.name_of(&pk);
                self.confirm = Some((format!("Block '{name}'? Direct messages from this contact will be dropped."), Box::new(move |a: &mut App| a.set_key_blocked(pk, true))));
            }
            Some(MsgAction::BlockName(n)) => {
                let msg = format!("Block sender '{n}'? Their channel and room posts will be hidden and dropped.");
                self.confirm = Some((msg, Box::new(move |a: &mut App| a.set_name_blocked(&n, true))));
            }
            Some(MsgAction::Open(pk)) => self.select(ChatKey::Contact(pk)),
            None => {}
        }
    }

    fn chat_menu(&mut self, ui: &mut egui::Ui, key: ChatKey, contact: Option<&Contact>) {
        let on = self.app.connected();
        if let Some(c) = contact {
            let pk = c.pubkey;
            if ui.add_enabled(on, egui::Button::new(if c.is_favourite() { "☆ Remove favourite" } else { "★ Mark as favourite" })).clicked() {
                self.app.toggle_favourite(pk);
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Reset path (flood next time)")).clicked() {
                self.app.reset_path(pk);
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Discover path")).clicked() {
                self.app.path_discovery(pk);
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Set route manually…")).clicked() {
                let (text, sz) = if c.out_path_len == proto::OUT_PATH_UNKNOWN {
                    (String::new(), self.app.device.as_ref().and_then(|d| d.path_hash_mode).unwrap_or(0) as usize + 1)
                } else {
                    let (_, sz) = proto::path_dims(c.out_path_len);
                    (c.path_bytes().chunks(sz).map(hex).collect::<Vec<_>>().join(","), sz)
                };
                self.route = Some(RouteForm { pk, text, hash_size: sz });
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Request telemetry")).clicked() {
                self.app.request_telemetry(pk);
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Share contact (zero-hop advert)")).clicked() {
                self.app.share_contact(pk);
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new("Copy contact link")).clicked() {
                self.app.export_contact(Some(pk));
                ui.close();
            }
            if ui.button("Copy public key").clicked() {
                ui.ctx().copy_text(hex(&pk));
                ui.close();
            }
            if c.kind != proto::ADV_CHAT && ui.add_enabled(on, egui::Button::new("⚙ Manage…")).clicked() {
                self.open_manage(pk);
                ui.close();
            }
            if c.kind == proto::ADV_REPEATER || c.kind == proto::ADV_ROOM {
                if self.app.passwords.get(&pk).is_some() && ui.button("Forget saved password").clicked() {
                    self.app.forget_password(pk);
                    ui.close();
                }
                if ui.add_enabled(on, egui::Button::new("Request status")).clicked() {
                    self.app.request_status(pk);
                    ui.close();
                }
                if c.kind == proto::ADV_REPEATER && ui.add_enabled(on, egui::Button::new("Trace route")).clicked() {
                    if let Err(e) = self.app.trace(pk) {
                        self.app.toast(e);
                    }
                    ui.close();
                }
                if self.app.remotes.get(&pk).and_then(|r| r.logged_in).is_some() && ui.add_enabled(on, egui::Button::new("Log out")).clicked() {
                    self.app.logout(pk);
                    ui.close();
                }
            }
            ui.separator();
            if self.app.is_key_blocked(&pk) {
                if ui.button("Unblock contact").clicked() {
                    self.app.set_key_blocked(pk, false);
                    ui.close();
                }
            } else if ui.button("Block contact…").clicked() {
                let name = c.name.clone();
                self.confirm = Some((
                    format!("Block '{name}'? Direct messages from this contact will be dropped (you can unblock in Settings › Blocked)."),
                    Box::new(move |a: &mut App| a.set_key_blocked(pk, true)),
                ));
                ui.close();
            }
            if ui.add_enabled(on, egui::Button::new(RichText::new("Remove contact").color(accent(ui, Color32::LIGHT_RED)))).clicked() {
                let name = c.name.clone();
                self.confirm = Some((format!("Remove contact '{name}' from the radio?"), Box::new(move |a: &mut App| a.remove_contact(pk))));
                ui.close();
            }
        }
        if let ChatKey::Channel(s) = key {
            if let Some(ch) = self.app.channels.iter().find(|c| c.secret == s).cloned() {
                if ui.button("Copy channel link").clicked() {
                    ui.ctx().copy_text(format!("meshcore://channel/add?name={}&secret={}", crate::app::url_encode(&ch.name), hex(&ch.secret)));
                    ui.close();
                }
                if ui.add_enabled(on, egui::Button::new("Edit channel…")).clicked() {
                    self.chan = Some(ChanForm { kind: 2, name: ch.name.clone(), secret: hex(&ch.secret), edit: Some(ch.idx) });
                    ui.close();
                }
                if ui.add_enabled(on, egui::Button::new(RichText::new("Remove channel").color(accent(ui, Color32::LIGHT_RED)))).clicked() {
                    let idx = ch.idx;
                    self.confirm = Some((format!("Remove channel '{}' from slot {idx}?", ch.name), Box::new(move |a: &mut App| a.set_channel(idx, "", [0; 16]))));
                    ui.close();
                }
            }
        }
        ui.separator();
        if ui.button("Clear local history…").clicked() {
            let title = self.app.chat_title(&key);
            self.confirm = Some((format!("Delete all locally stored messages for '{title}'?"), Box::new(move |a: &mut App| a.clear_history(key))));
            ui.close();
        }
    }

    fn remote_panel(&mut self, ui: &mut egui::Ui, c: &Contact) {
        let pk = c.pubkey;
        let on = self.app.connected();
        let busy = self.app.remotes.get(&pk).and_then(|r| r.busy);
        let logged = self.app.remotes.get(&pk).and_then(|r| r.logged_in);
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if c.kind == proto::ADV_REPEATER || c.kind == proto::ADV_ROOM {
                match logged {
                    Some(admin) if !self.app.connected() => {
                        ui.label(RichText::new(if admin { "Logged in (admin) · offline" } else { "Logged in · offline" }).color(Color32::GRAY))
                            .on_hover_text("The radio link is down; the login is kept and usable again once it reconnects.");
                    }
                    Some(admin) => {
                        ui.label(RichText::new(if admin { "✔ Logged in (admin)" } else { "✔ Logged in" }).color(accent(ui, Color32::from_rgb(90, 200, 120))));
                        if ui.add_enabled(on, egui::Button::new("⚙ Manage…")).on_hover_text("Settings, actions, access list and more for this node").clicked() {
                            self.open_manage(pk);
                        }
                        if self.app.passwords.get(&pk).is_some() {
                            ui.label(RichText::new("· password saved").small().color(Color32::GRAY));
                        }
                        if ui.add_enabled(on, egui::Button::new("Log out")).clicked() {
                            self.app.logout(pk);
                        }
                    }
                    None => {
                        let saved = self.app.passwords.get(&pk).map(str::to_string);
                        let hint = match (&saved, c.kind) {
                            (Some(_), _) => "•••••••• saved",
                            (None, proto::ADV_ROOM) => "Room password",
                            (None, _) => "Admin password",
                        };
                        let r = ui.add(egui::TextEdit::singleline(&mut self.password).password(true).hint_text(hint).desired_width(140.0));
                        if saved.is_some() {
                            r.clone().on_hover_text("A saved password will be used. Type a different one to replace it.");
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(on && busy.is_none(), egui::Button::new("Log in")).clicked() || (enter && on && busy.is_none()) {
                            let p = if self.password.is_empty() { saved.clone().unwrap_or_default() } else { std::mem::take(&mut self.password) };
                            self.app.login(pk, &p, self.remember_password);
                        }
                        ui.checkbox(&mut self.remember_password, "Remember").on_hover_text("Save the password on this computer after a successful login");
                        if saved.is_some() && ui.small_button("Forget").on_hover_text("Forget the saved password").clicked() {
                            self.app.forget_password(pk);
                        }
                    }
                }
                ui.separator();
            }
            if c.kind != proto::ADV_SENSOR && ui.add_enabled(on, egui::Button::new("Status")).clicked() {
                self.app.request_status(pk);
            }
            if ui.add_enabled(on, egui::Button::new("Telemetry")).clicked() {
                self.app.request_telemetry(pk);
            }
            if c.kind == proto::ADV_REPEATER {
                if ui.add_enabled(on, egui::Button::new("Ping")).on_hover_text("Time a trace to the repeater and back (uses the known route, or assumes it is in direct range)").clicked() {
                    if let Err(e) = self.app.ping(pk) {
                        self.app.toast(e);
                    }
                }
                if ui.add_enabled(on, egui::Button::new("Trace route")).clicked() {
                    if let Err(e) = self.app.trace(pk) {
                        self.app.toast(e);
                    }
                }
                if ui.add_enabled(on, egui::Button::new("Neighbours")).on_hover_text("Nodes this repeater hears directly (log in first)").clicked() {
                    self.app.request_neighbours(pk);
                }
            }
            if (c.kind == proto::ADV_REPEATER || c.kind == proto::ADV_ROOM) && ui.add_enabled(on, egui::Button::new("Owner info")).on_hover_text("Firmware version, name and owner details (log in first)").clicked() {
                self.app.request_owner(pk);
            }
            if ui.add_enabled(on, egui::Button::new("Discover path")).clicked() {
                self.app.path_discovery(pk);
            }
            if let Some(b) = busy {
                ui.spinner();
                let (n, of) = self.app.remotes.get(&pk).map(|r| r.attempt).unwrap_or((0, 0));
                let r = ui.label(if n > 1 { format!("{b} (try {n} of {of})") } else { b.to_string() });
                r.on_hover_text("The node is asked again if no reply comes within the time the radio expects for its route; the last try floods. See the Log for details.");
                if ui.small_button("✕").on_hover_text("Stop waiting, and cancel any other requests to this node").clicked() {
                    self.app.cancel_remote(pk);
                }
            }
        });
        let Some(r) = self.app.remotes.get(&pk) else { return };
        if let Some(t) = &r.trace {
            ui.label(RichText::new(format!("Trace: {t}")).monospace().small());
        }
        if let Some(d) = &r.discovery {
            ui.label(RichText::new(d).monospace().small());
        }
        if let Some(p) = &r.ping {
            ui.label(RichText::new(format!("Ping: {p}")).monospace().small());
        }
        if let Some(pm) = r.path_map.clone() {
            egui::CollapsingHeader::new(format!("{} map", pm.title)).id_salt("path_map").default_open(true).show(ui, |ui| {
                self.path_map_view(ui, pk, &pm);
            });
        }
        let Some(r) = self.app.remotes.get(&pk) else { return };
        if let Some(o) = &r.owner {
            ui.label(RichText::new(format!("Owner info: {}", o.replace('\n', " · "))).small());
        }
        let neighbours = r.neighbours.clone();
        let table = |ui: &mut egui::Ui, id: &str, title: String, rows: &[(String, String)]| {
            let r = egui::CollapsingHeader::new(title).id_salt(id).default_open(true).show(ui, |ui| {
                egui::Grid::new(id).num_columns(4).spacing([16.0, 2.0]).show(ui, |ui| {
                    for (i, (k, v)) in rows.iter().enumerate() {
                        ui.label(RichText::new(k).color(Color32::GRAY));
                        ui.label(v);
                        if i % 2 == 1 {
                            ui.end_row();
                        }
                    }
                });
            });
            r.header_response.context_menu(|ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(rows.iter().map(|(k, v)| format!("{k}: {v}\n")).collect());
                    ui.close();
                }
            });
        };
        if !r.status.is_empty() {
            table(ui, "status", format!("Status ({})", util::fmt_time(r.status_at)), &r.status);
        }
        if !r.telemetry.is_empty() {
            table(ui, "telem", format!("Telemetry ({})", util::fmt_time(r.telemetry_at)), &r.telemetry);
        }
        if let Some((total, list, at)) = neighbours {
            egui::CollapsingHeader::new(format!("Neighbours ({} of {total}, {})", list.len(), util::fmt_time(at))).id_salt("neigh").default_open(true).show(ui, |ui| {
                let prefixes: Vec<Vec<u8>> = list.iter().map(|n| n.prefix.clone()).collect();
                egui::Grid::new("neighgrid").num_columns(3).spacing([16.0, 2.0]).striped(true).show(ui, |ui| {
                    for n in &list {
                        self.node_name_cell(ui, &n.prefix);
                        ui.label(format!("{:+.1} dB", n.snr));
                        ui.label(RichText::new(util::ago(util::now().saturating_sub(n.heard_secs_ago as u64))).color(Color32::GRAY));
                        ui.end_row();
                    }
                });
                self.directory_hint(ui, &prefixes);
                egui::CollapsingHeader::new("Map").id_salt("neigh_map").default_open(true).show(ui, |ui| {
                    self.neighbours_map(ui, c.pubkey, &list);
                });
            });
        }
    }

    // ------------------------------------------------------------ home page

    fn home(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(60.0);
            ui.heading(crate::APP_NAME);
            ui.label(RichText::new(crate::DISCLAIMER).small().color(Color32::GRAY));
            ui.add_space(10.0);
            match (&self.app.conn, &self.app.me) {
                (Conn::Connected, Some(me)) => {
                    ui.label(RichText::new(&me.name).size(20.0).strong());
                    ui.label(RichText::new(hex(&me.pubkey)).monospace().small().color(Color32::GRAY));
                    if let Some(d) = &self.app.device {
                        ui.label(format!("{} · firmware {} ({})", d.model, d.version, d.build_date));
                    }
                    ui.label(format!(
                        "{:.3} MHz · BW {} kHz · SF{} · CR{} · {} dBm",
                        me.freq_khz as f64 / 1000.0,
                        me.bw_hz as f64 / 1000.0,
                        me.sf,
                        me.cr,
                        me.tx_power
                    ));
                    ui.label(format!("{} contacts · {} channels", self.app.contacts.len(), self.app.channels.len()));
                    ui.add_space(10.0);
                    if ui.button("Copy my contact link").clicked() {
                        self.app.export_contact(None);
                    }
                    ui.add_space(10.0);
                    ui.label(RichText::new("Pick a channel or contact on the left to start chatting.").color(Color32::GRAY));
                }
                (Conn::Connecting(s), _) => {
                    ui.spinner();
                    ui.label(s);
                }
                _ => {
                    ui.label("Connect to your MeshCore companion radio over USB or Bluetooth.");
                    ui.add_space(10.0);
                    if ui.button(RichText::new("🔌 Connect…").size(18.0)).clicked() {
                        self.ports = serial::list_ports();
                        self.show_connect = true;
                    }
                }
            }
        });
    }

    // ------------------------------------------------------------ windows

    /// The radio connected to last time, if any.
    fn last_target(&self) -> Option<Target> {
        let last = self.app.settings.get("last")?;
        if let Some(p) = last.strip_prefix("serial:") {
            Some(Target::Serial(p.to_string()))
        } else if let Some(b) = last.strip_prefix("ble:") {
            let (id, name) = b.split_once('\t').unwrap_or((b, b));
            Some(Target::Ble { id: id.into(), name: name.into(), pin: self.pin.parse().unwrap_or(0) })
        } else {
            None
        }
    }

    fn connect_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_connect;
        let mut pick: Option<Target> = None;
        egui::Window::new("Connect to radio").open(&mut open).collapsible(false).default_width(420.0).pivot(egui::Align2::CENTER_TOP).default_pos(ctx.content_rect().center_top() + egui::vec2(0.0, 80.0)).show(ctx, |ui| {
            {
                if let Some(t) = self.last_target() {
                    if ui.button(format!("↻ Reconnect to {}", t.label())).clicked() {
                        pick = Some(t);
                    }
                    let mut auto = self.app.settings.get("auto_reconnect") != Some("0");
                    if ui.checkbox(&mut auto, "Reconnect to the last radio automatically when the app starts").changed() {
                        self.app.settings.set("auto_reconnect", if auto { "1" } else { "0" });
                    }
                    let mut keep = self.app.keep_connected();
                    if ui.checkbox(&mut keep, "Keep reconnecting if the connection drops").on_hover_text("Retries after 2, 5, 10, 20 and then every 30 seconds until the radio is back or you press Stop or Disconnect.").changed() {
                        self.app.settings.set("keep_connected", if keep { "1" } else { "0" });
                    }
                    ui.separator();
                }
            }
            ui.horizontal(|ui| {
                ui.strong("USB serial");
                if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
                    self.ports = serial::list_ports();
                }
            });
            if self.ports.is_empty() {
                ui.label(RichText::new("No serial ports found. Is the radio plugged in?").color(Color32::GRAY));
            }
            for (p, d) in &self.ports {
                if ui.button(format!("{p}  {d}")).clicked() {
                    pick = Some(Target::Serial(p.clone()));
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong("Bluetooth LE");
                if self.scanner.is_none() {
                    if ui.small_button("Scan").clicked() {
                        let ctx = ui.ctx().clone();
                        self.scanner = Some(Scanner::start(Arc::new(move || ctx.request_repaint())));
                    }
                } else {
                    ui.spinner();
                    if ui.small_button("Stop").clicked() {
                        self.scanner = None;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.pin).desired_width(70.0).char_limit(6));
                    ui.label("PIN");
                });
            });
            if let Some(s) = &self.scanner {
                if let Some(e) = s.error.lock().unwrap().clone() {
                    ui.colored_label(Color32::LIGHT_RED, e);
                }
                let found = s.results.lock().unwrap().clone();
                if found.is_empty() {
                    ui.label(RichText::new("Searching for MeshCore radios…").color(Color32::GRAY));
                }
                for f in found {
                    let rssi = f.rssi.map(|r| format!("{r} dBm")).unwrap_or_else(|| "not seen".into());
                    let txt = format!("{}   {}{}", f.name, rssi, if f.paired { "  · paired" } else { "" });
                    if ui.button(txt).clicked() {
                        pick = Some(Target::Ble { id: f.id.clone(), name: f.name.clone(), pin: self.pin.parse().unwrap_or(0) });
                    }
                }
            }
            ui.label(RichText::new("The PIN is shown on the radio's screen (default 123456). It is only needed the first time you pair.").small().color(Color32::GRAY));
        });
        if let Some(t) = pick {
            self.app.settings.set("ble_pin", &self.pin);
            self.connect(t);
            return;
        }
        if !open {
            self.scanner = None;
        }
        self.show_connect = open;
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new("Settings").open(&mut open).default_width(460.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, SettingsTab::Node, "Node");
                ui.selectable_value(&mut self.tab, SettingsTab::Radio, "Radio");
                ui.selectable_value(&mut self.tab, SettingsTab::Channels, "Channels");
                ui.selectable_value(&mut self.tab, SettingsTab::Device, "Device");
                ui.selectable_value(&mut self.tab, SettingsTab::Blocked, "Blocked");
            });
            ui.separator();
            let on = self.app.connected();
            if self.tab == SettingsTab::Blocked {
                self.blocked_tab(ui);
                return;
            }
            ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.75).auto_shrink([false, true]).show(ui, |ui| {
                ui.add_enabled_ui(on, |ui| match self.tab {
                    SettingsTab::Node => self.node_tab(ui),
                    SettingsTab::Radio => {
                        self.radio_tab(ui);
                        self.radio_extras(ui);
                    }
                    SettingsTab::Channels => self.channels_tab(ui),
                    SettingsTab::Device => self.device_tab(ui),
                    SettingsTab::Blocked => {}
                });
            });
        });
        self.show_settings = open;
    }

    fn node_tab(&mut self, ui: &mut egui::Ui) {
        let f = &mut self.form;
        egui::Grid::new("node").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut f.name).char_limit(31));
            ui.end_row();
            ui.label("Latitude");
            ui.text_edit_singleline(&mut f.lat);
            ui.end_row();
            ui.label("Longitude");
            ui.text_edit_singleline(&mut f.lon);
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut f.share_loc, "Include location in adverts");
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut f.multi_acks, "Send extra ACKs (more reliable delivery)");
            ui.end_row();
            let modes = ["Nobody", "Favourites", "Everyone"];
            for (i, l) in ["Share basic telemetry with", "Share location telemetry with", "Share sensor telemetry with"].iter().enumerate() {
                ui.label(*l);
                egui::ComboBox::from_id_salt(*l).selected_text(modes[(f.telem[i] as usize).min(2)]).show_ui(ui, |ui| {
                    for (v, m) in modes.iter().enumerate() {
                        ui.selectable_value(&mut f.telem[i], v as u8, *m);
                    }
                });
                ui.end_row();
            }
        });
        ui.add_space(6.0);
        ui.separator();
        ui.strong("New contacts heard on the mesh");
        let f = &mut self.form;
        ui.radio_value(&mut f.manual_add, false, "Add every node automatically");
        ui.radio_value(&mut f.manual_add, true, "Add only the types ticked below (others are listed under Discovered)");
        let supported = self.app.autoadd.is_some();
        ui.add_enabled_ui(supported && f.manual_add, |ui| {
            ui.horizontal(|ui| {
                for (i, l) in ["Companions", "Repeaters", "Room servers", "Sensors"].iter().enumerate() {
                    ui.checkbox(&mut f.autoadd_types[i], *l);
                }
            });
        });
        ui.add_enabled_ui(supported, |ui| {
            ui.checkbox(&mut f.overwrite_oldest, "When the contact list is full, overwrite the oldest non-favourite contact");
            ui.horizontal(|ui| {
                ui.label("Only auto-add nodes up to");
                ui.add(egui::DragValue::new(&mut f.max_hops).range(0..=64));
                ui.label("hops away");
            });
            ui.label(RichText::new("0 = no limit; 1 = direct neighbours only; N = up to N−1 relays.").small().color(Color32::GRAY));
        });
        if !supported {
            ui.label(RichText::new("Your radio's firmware doesn't support choosing types, overwriting the oldest contact or the hop limit. Update the firmware to use them.").small().color(Color32::GRAY));
        }
        ui.add_space(6.0);
        ui.separator();
        ui.strong("This computer");
        let mut flash = self.app.settings.get("flash") != Some("0");
        if ui.checkbox(&mut flash, "Flash the taskbar when a message arrives while the window is in the background").changed() {
            self.app.settings.set("flash", if flash { "1" } else { "0" });
        }
        ui.horizontal(|ui| {
            let mut n = self.app.remote_attempts();
            ui.label("Try requests to repeaters and room servers");
            if ui.add(egui::DragValue::new(&mut n).range(1..=10)).changed() {
                self.app.settings.set("remote_attempts", &n.to_string());
            }
            ui.label("times");
        })
        .response
        .on_hover_text("Logins, status, telemetry, neighbours, traces and other requests. Each try waits for the time the radio expects for the route (longer for more hops or flood), and the last one floods. Nodes don't answer a wrong password, so a login also needs all its tries to fail.");
        ui.add_space(4.0);
        self.directory_settings(ui);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Save").clicked() {
                let f = &self.form;
                if self.app.autoadd.is_some() {
                    let mut cfg = if f.overwrite_oldest { proto::AUTOADD_OVERWRITE_OLDEST } else { 0 };
                    for (i, bit) in [proto::AUTOADD_CHAT, proto::AUTOADD_REPEATER, proto::AUTOADD_ROOM, proto::AUTOADD_SENSOR].iter().enumerate() {
                        if f.autoadd_types[i] {
                            cfg |= bit;
                        }
                    }
                    if self.app.autoadd != Some((cfg, f.max_hops)) {
                        self.app.save_autoadd(cfg, f.max_hops);
                    }
                }
                let me = self.app.me.clone().unwrap_or_default();
                if f.name.trim() != me.name && !f.name.trim().is_empty() {
                    self.app.save_name(f.name.trim());
                }
                match (f.lat.trim().parse::<f64>(), f.lon.trim().parse::<f64>()) {
                    (Ok(la), Ok(lo)) if la.abs() <= 90.0 && lo.abs() <= 180.0 => {
                        if (la - me.lat).abs() > 1e-7 || (lo - me.lon).abs() > 1e-7 {
                            self.app.save_location(la, lo);
                        }
                    }
                    _ => self.app.toast("Latitude/longitude are not valid numbers".into()),
                }
                let telem = f.telem[0] | f.telem[1] << 2 | f.telem[2] << 4;
                self.app.save_other(f.manual_add as u8, telem, f.share_loc as u8, f.multi_acks as u8);
            }
            if ui.button("Revert").clicked() {
                self.load_form();
            }
            if ui.button("Copy my contact link").clicked() {
                self.app.export_contact(None);
            }
        });
    }

    fn radio_tab(&mut self, ui: &mut egui::Ui) {
        let f = &mut self.form;
        let max_tx = self.app.me.as_ref().map(|m| m.max_tx_power as i32).unwrap_or(22).max(1);
        ui.label(RichText::new("All nodes in your mesh must use identical frequency, bandwidth, spreading factor and coding rate.").small().color(Color32::GRAY));
        ui.label(
            RichText::new("You are responsible for using a frequency, transmit power and duty cycle that are legal where you are (for example, in the UK and EU the 869.4–869.65 MHz band allows up to 500 mW at 10% duty cycle).")
                .small()
                .color(accent(ui, Color32::from_rgb(240, 200, 90))),
        );
        egui::Grid::new("radio").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Frequency (MHz)");
            ui.text_edit_singleline(&mut f.freq);
            ui.end_row();
            ui.label("Bandwidth (kHz)");
            egui::ComboBox::from_id_salt("bw").selected_text(format!("{}", f.bw)).show_ui(ui, |ui| {
                for b in BWS {
                    ui.selectable_value(&mut f.bw, b, format!("{b}"));
                }
            });
            ui.end_row();
            ui.label("Spreading factor");
            ui.add(egui::Slider::new(&mut f.sf, 5..=12));
            ui.end_row();
            ui.label("Coding rate (4/x)");
            ui.add(egui::Slider::new(&mut f.cr, 5..=8));
            ui.end_row();
            ui.label("TX power (dBm)");
            ui.add(egui::Slider::new(&mut f.tx, -9..=max_tx));
            ui.end_row();
        });
        if self.app.device.as_ref().and_then(|d| d.repeat).is_some() {
            ui.checkbox(&mut f.repeat, "Repeat other nodes' packets (client repeat mode)");
            if !self.app.repeat_freqs.is_empty() {
                let list: Vec<String> = self
                    .app
                    .repeat_freqs
                    .iter()
                    .map(|(lo, hi)| if lo == hi { format!("{:.3}", *lo as f64 / 1000.0) } else { format!("{:.3}–{:.3}", *lo as f64 / 1000.0, *hi as f64 / 1000.0) })
                    .collect();
                ui.label(RichText::new(format!("Repeat mode is only allowed on: {} MHz", list.join(", "))).small().color(Color32::GRAY));
            }
        }
        ui.add_space(8.0);
        if ui.button("Apply radio settings").clicked() {
            match f.freq.trim().parse::<f64>() {
                Ok(mhz) if (150.0..=2500.0).contains(&mhz) => {
                    let (khz, bw, sf, cr, tx) = ((mhz * 1000.0).round() as u32, (f.bw * 1000.0).round() as u32, f.sf, f.cr, f.tx as i8);
                    let me = self.app.me.clone().unwrap_or_default();
                    let dev_repeat = self.app.device.as_ref().and_then(|d| d.repeat);
                    let repeat = dev_repeat.map(|_| f.repeat);
                    let allowed = self.app.repeat_freqs.is_empty() || self.app.repeat_freqs.iter().any(|(lo, hi)| (*lo..=*hi).contains(&khz));
                    if repeat == Some(true) && !allowed {
                        self.app.toast("Repeat mode is only allowed on the frequencies listed".into());
                    } else if (khz, bw, sf, cr) != (me.freq_khz, me.bw_hz, me.sf, me.cr) || repeat != dev_repeat {
                        self.app.save_radio(khz, bw, sf, cr, repeat);
                    }
                    if tx != me.tx_power {
                        self.app.save_tx_power(tx);
                    }
                }
                _ => self.app.toast("Frequency must be between 150 and 2500 MHz".into()),
            }
        }
    }

    /// Extra radio settings that only some firmware versions support.
    fn radio_extras(&mut self, ui: &mut egui::Ui) {
        let f = &mut self.form;
        if let Some(cur) = self.app.device.as_ref().and_then(|d| d.path_hash_mode) {
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Path hash size");
                egui::ComboBox::from_id_salt("phash").selected_text(format!("{} byte{}", f.path_hash + 1, if f.path_hash == 0 { "" } else { "s" })).show_ui(ui, |ui| {
                    for m in 0..3u8 {
                        ui.selectable_value(&mut f.path_hash, m, format!("{} byte{}", m + 1, if m == 0 { "" } else { "s" }));
                    }
                });
                if ui.add_enabled(f.path_hash != cur, egui::Button::new("Apply")).clicked() {
                    self.app.save_path_hash_mode(f.path_hash);
                }
            });
            ui.label(RichText::new("How many bytes identify each relay in a route. Larger values avoid mix-ups in big meshes, but nodes on older firmware may not understand them.").small().color(Color32::GRAY));
        }
        if let Some(cur) = self.app.default_scope.clone() {
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Region (flood scope)");
                ui.add(egui::TextEdit::singleline(&mut f.region).hint_text("none").desired_width(160.0).char_limit(30));
                let now = cur.map(|c| c.0).unwrap_or_default();
                if ui.add_enabled(f.region.trim().trim_start_matches('#') != now, egui::Button::new("Save")).clicked() {
                    let r = f.region.trim().to_string();
                    self.app.save_scope(if r.is_empty() { None } else { Some(&r) });
                }
            });
            ui.label(RichText::new("Limits your flood messages and adverts to repeaters that serve this region. Leave empty for none.").small().color(Color32::GRAY));
        }
        if self.app.tuning.is_some() {
            ui.separator();
            egui::CollapsingHeader::new("Advanced tuning").show(ui, |ui| {
                egui::Grid::new("tuning").num_columns(2).show(ui, |ui| {
                    ui.label("Receive delay base");
                    ui.text_edit_singleline(&mut f.rx_delay);
                    ui.end_row();
                    ui.label("Airtime budget factor");
                    ui.text_edit_singleline(&mut f.airtime);
                    ui.end_row();
                });
                if ui.button("Apply tuning").clicked() {
                    match (f.rx_delay.trim().parse::<f32>(), f.airtime.trim().parse::<f32>()) {
                        (Ok(rx), Ok(af)) if rx >= 0.0 && af >= 0.0 => self.app.save_tuning((rx * 1000.0).round() as u32, (af * 1000.0).round() as u32),
                        _ => self.app.toast("Tuning values must be numbers".into()),
                    }
                }
            });
        }
    }

    fn channels_tab(&mut self, ui: &mut egui::Ui) {
        let max = self.app.device.as_ref().map(|d| d.max_channels).unwrap_or(0);
        ui.label(format!("{} of {max} channel slots used", self.app.channels.len()));
        let chans = self.app.channels.clone();
        egui::Grid::new("chans").num_columns(4).striped(true).show(ui, |ui| {
            for c in chans {
                ui.label(format!("{}", c.idx));
                ui.label(&c.name);
                let kind = c.kind();
                ui.label(format!("{} {}", kind.icon(), match kind {
                    crate::app::ChannelKind::Public => "public",
                    crate::app::ChannelKind::Hashtag => "hashtag",
                    crate::app::ChannelKind::Private => "private",
                }))
                .on_hover_text(kind.describe());
                ui.horizontal(|ui| {
                    if ui.small_button("Edit").clicked() {
                        self.chan = Some(ChanForm { kind: 2, name: c.name.clone(), secret: hex(&c.secret), edit: Some(c.idx) });
                    }
                    if ui.small_button("Copy link").clicked() {
                        ui.ctx().copy_text(format!("meshcore://channel/add?name={}&secret={}", crate::app::url_encode(&c.name), hex(&c.secret)));
                    }
                    if ui.small_button("Remove").clicked() {
                        let idx = c.idx;
                        self.confirm = Some((format!("Remove channel '{}'?", c.name), Box::new(move |a: &mut App| a.set_channel(idx, "", [0; 16]))));
                    }
                });
                ui.end_row();
            }
        });
        if ui.button("➕ Add channel").clicked() {
            self.chan = Some(ChanForm::default());
        }
    }

    fn device_tab(&mut self, ui: &mut egui::Ui) {
        if let Some(d) = self.app.device.clone() {
            egui::Grid::new("dev").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                for (k, v) in [
                    ("Model", d.model.clone()),
                    ("Firmware", format!("{} ({})", d.version, d.build_date)),
                    ("Protocol", d.fw_ver.to_string()),
                    ("Max contacts", d.max_contacts.to_string()),
                ] {
                    ui.label(RichText::new(k).color(Color32::GRAY));
                    ui.label(v);
                    ui.end_row();
                }
                if let Some((mv, used, total)) = self.app.batt {
                    ui.label(RichText::new("Battery").color(Color32::GRAY));
                    ui.label(format!("{:.2} V", mv as f32 / 1000.0));
                    ui.end_row();
                    if total > 0 {
                        ui.label(RichText::new("Storage").color(Color32::GRAY));
                        ui.label(format!("{used} / {total} KB"));
                        ui.end_row();
                    }
                }
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("Refresh statistics").clicked() {
                self.app.refresh_stats();
            }
            if ui.button("Sync clock from PC").clicked() {
                self.app.sync_clock();
            }
        });
        for (i, title) in ["Core", "Radio", "Packets"].iter().enumerate() {
            if !self.app.stats[i].is_empty() {
                ui.strong(*title);
                egui::Grid::new(*title).num_columns(2).show(ui, |ui| {
                    for (k, v) in &self.app.stats[i] {
                        ui.label(RichText::new(k).color(Color32::GRAY));
                        ui.label(v);
                        ui.end_row();
                    }
                });
            }
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("BLE PIN");
            ui.add(egui::TextEdit::singleline(&mut self.form.pin).desired_width(80.0).char_limit(6).hint_text("none"));
            if ui.button("Set PIN").clicked() {
                let p = self.form.pin.trim();
                match p.parse::<u32>() {
                    Ok(v) if (100_000..=999_999).contains(&v) => self.app.save_pin(v),
                    _ if p.is_empty() => self.app.save_pin(0),
                    _ => self.app.toast("PIN must be 6 digits (or empty for none)".into()),
                }
            }
        });
        // clock
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Clock");
            if ui.small_button("Read").clicked() {
                self.app.read_device_clock();
            }
        });
        if let Some((radio, local)) = self.app.device_clock {
            let drift = radio as i64 - local as i64;
            ui.label(format!(
                "Radio: {} · {}",
                util::fmt_full(radio as u64),
                if drift.abs() < 5 { "in step with this computer".to_string() } else { format!("{} s {} this computer", drift.abs(), if drift > 0 { "ahead of" } else { "behind" }) }
            ));
        }
        // own sensors
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("This radio's telemetry");
            if ui.small_button("Read").clicked() {
                self.app.request_self_telemetry();
            }
        });
        if !self.app.self_telemetry.is_empty() {
            egui::Grid::new("selftelem").num_columns(2).show(ui, |ui| {
                for (k, v) in &self.app.self_telemetry {
                    ui.label(RichText::new(k).color(Color32::GRAY));
                    ui.label(v);
                    ui.end_row();
                }
            });
        }
        // sensor/custom settings
        if !self.app.custom_vars.is_empty() {
            ui.separator();
            ui.strong("Sensor settings");
            if self.form.vars.len() != self.app.custom_vars.len() {
                self.form.vars = self.app.custom_vars.clone();
            }
            let mut save = None;
            egui::Grid::new("vars").num_columns(3).show(ui, |ui| {
                for (i, (k, v)) in self.form.vars.iter_mut().enumerate() {
                    ui.label(k.as_str());
                    ui.add(egui::TextEdit::singleline(v).desired_width(140.0));
                    if ui.add_enabled(*v != self.app.custom_vars[i].1, egui::Button::new("Save").small()).clicked() {
                        save = Some((k.clone(), v.clone()));
                    }
                    ui.end_row();
                }
            });
            if let Some((k, v)) = save {
                self.app.save_custom_var(&k, &v);
            }
        }
        // local console (firmware v1.18+, protocol 14)
        if self.app.device.as_ref().map(|d| d.fw_ver >= 14).unwrap_or(false) {
            ui.separator();
            ui.strong("Radio console");
            ScrollArea::vertical().id_salt("cli").max_height(120.0).stick_to_bottom(true).show(ui, |ui| {
                for l in &self.app.cli_log {
                    ui.label(RichText::new(l).monospace().small());
                }
            });
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.form.cli).hint_text("command, e.g. help").desired_width(260.0));
                let go = (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) || ui.button("Run").clicked();
                if go && !self.form.cli.trim().is_empty() {
                    let c = std::mem::take(&mut self.form.cli);
                    self.app.run_cli(c.trim());
                    r.request_focus();
                }
            });
        }
        // identity
        ui.separator();
        egui::CollapsingHeader::new("Identity (private key)").show(ui, |ui| {
            ui.label(RichText::new("The private key is your node's identity. Anyone who has it can impersonate you and read your direct messages. Keep it secret.").small().color(accent(ui, Color32::from_rgb(240, 200, 90))));
            if ui.button("Export private key…").clicked() {
                self.confirm = Some(("Show this radio's private key on screen?".into(), Box::new(|a: &mut App| a.export_private_key())));
            }
            if let Some(k) = self.app.private_key.clone() {
                let mut h = hex(&k);
                ui.add(egui::TextEdit::multiline(&mut h).font(egui::TextStyle::Monospace).desired_rows(2).desired_width(f32::INFINITY));
                ui.horizontal(|ui| {
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(hex(&k));
                    }
                    if ui.button("Hide").clicked() {
                        self.app.private_key = None;
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.form.key_import).hint_text("128 hex characters").password(true).desired_width(260.0));
                if ui.button("Import…").clicked() {
                    match util::unhex(&self.form.key_import).and_then(|v| <[u8; 64]>::try_from(v).ok()) {
                        Some(k) => {
                            self.form.key_import.clear();
                            self.confirm = Some((
                                "Replace this radio's identity with the imported key? Contacts will need to re-learn it, and the current key is lost unless you exported it.".into(),
                                Box::new(move |a: &mut App| a.import_private_key(k)),
                            ));
                        }
                        None => self.app.toast("A private key is 64 bytes (128 hex characters)".into()),
                    }
                }
            });
        });
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button(RichText::new("Reboot radio").color(accent(ui, Color32::LIGHT_RED))).clicked() {
                self.confirm = Some(("Reboot the radio now?".into(), Box::new(|a: &mut App| a.reboot())));
            }
            if ui.button(RichText::new("Factory reset…").color(accent(ui, Color32::LIGHT_RED))).clicked() {
                self.confirm = Some((
                    "Factory reset erases ALL settings, contacts, channels and the radio's identity, then restarts it. This cannot be undone. Continue?".into(),
                    Box::new(|a: &mut App| a.factory_reset()),
                ));
            }
        });
    }

    fn blocked_tab(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Blocked messages are dropped when they arrive. Blocking is local to this computer; the radio still receives them.").small().color(Color32::GRAY));
        ui.add_space(4.0);
        ui.strong("Contacts");
        if self.app.blocked_keys.is_empty() {
            ui.label(RichText::new("None").color(Color32::GRAY));
        }
        for pk in self.app.blocked_keys.clone() {
            ui.horizontal(|ui| {
                ui.label(format!("{}  ({})", self.app.name_of(&pk), hex(&pk[..6])));
                if ui.small_button("Unblock").clicked() {
                    self.app.set_key_blocked(pk, false);
                }
            });
        }
        ui.add_space(6.0);
        ui.strong("Channel / room senders (by name)");
        if self.app.blocked_names.is_empty() {
            ui.label(RichText::new("None").color(Color32::GRAY));
        }
        for n in self.app.blocked_names.clone() {
            ui.horizontal(|ui| {
                ui.label(&n);
                if ui.small_button("Unblock").clicked() {
                    self.app.set_name_blocked(&n, false);
                }
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.block_name).hint_text("Sender name").desired_width(180.0));
            if ui.add_enabled(!self.block_name.trim().is_empty(), egui::Button::new("Block name")).clicked() {
                let n = self.block_name.trim().to_string();
                self.app.set_name_blocked(&n, true);
                self.block_name.clear();
            }
        });
    }

    fn route_window(&mut self, ctx: &egui::Context) {
        let Some(mut f) = self.route.take() else { return };
        let mut open = true;
        let mut done = false;
        let name = self.app.name_of(&f.pk);
        egui::Window::new(format!("Route to {name}")).open(&mut open).collapsible(false).default_width(420.0).show(ctx, |ui| {
            ui.label("List the relays to go through, nearest first, as hex hashes separated by commas (e.g. 5a,7c). Leave empty to send directly (no relays).");
            ui.add(egui::TextEdit::singleline(&mut f.text).hint_text("e.g. 5a,7c").desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                ui.label("Bytes per hop");
                for n in 1..=3usize {
                    ui.radio_value(&mut f.hash_size, n, n.to_string());
                }
            });
            let mut reps: Vec<&Contact> = self.app.contacts.iter().filter(|c| c.kind == proto::ADV_REPEATER).collect();
            reps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            egui::ComboBox::from_id_salt("addhop").selected_text("Add a repeater…").width(260.0).show_ui(ui, |ui| {
                for r in reps {
                    if ui.selectable_label(false, format!("{} ({})", r.name, hex(&r.pubkey[..f.hash_size]))).clicked() {
                        if !f.text.trim().is_empty() {
                            f.text.push(',');
                        }
                        f.text += &hex(&r.pubkey[..f.hash_size]);
                    }
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Save route").clicked() {
                    let mut bytes = Vec::new();
                    let mut ok = true;
                    for h in f.text.split([',', ' ', '>']).map(str::trim).filter(|h| !h.is_empty()) {
                        match util::unhex(h) {
                            Some(b) if b.len() == f.hash_size => bytes.extend(b),
                            _ => ok = false,
                        }
                    }
                    if !ok {
                        self.app.toast(format!("Each hop must be {} hex characters", f.hash_size * 2));
                    } else if bytes.len() / f.hash_size > 63 || bytes.len() > 64 {
                        self.app.toast("Route is too long".into());
                    } else {
                        self.app.set_contact_path(f.pk, Some((bytes, f.hash_size)));
                        done = true;
                    }
                }
                if ui.button("Flood instead (forget route)").clicked() {
                    self.app.set_contact_path(f.pk, None);
                    done = true;
                }
            });
        });
        if open && !done {
            self.route = Some(f);
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_about;
        egui::Window::new("About").open(&mut open).collapsible(false).resizable(false).default_width(420.0).show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.heading(crate::APP_NAME);
                ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
            });
            ui.add_space(6.0);
            ui.label(crate::DISCLAIMER);
            ui.add_space(6.0);
            ui.label("Copyright © Simon Blandford. Free software under the GNU General Public License v3.0; it comes with no warranty.");
            ui.hyperlink_to("Source code and releases", crate::SOURCE_URL);
            ui.add_space(6.0);
            ui.strong("Acknowledgements");
            ui.label("The companion-radio protocol is implemented from the MeshCore firmware (MIT licence, © Scott Powell / rippleradios.com) and meshcore.js (MIT licence). \"MeshCore\" is used only to identify the radios this app works with.");
            ui.add_space(6.0);
            ui.label("This app includes open-source libraries and fonts under their own licences. See THIRD-PARTY-NOTICES.txt, which is supplied with the app and in the source repository.");
            ui.hyperlink_to("Third-party notices", format!("{}/blob/main/THIRD-PARTY-NOTICES.txt", crate::SOURCE_URL));
            ui.separator();
            self.updates_section(ui);
        });
        self.show_about = open;
    }

    fn updates_section(&mut self, ui: &mut egui::Ui) {
        use crate::update::{Finish, Install};
        ui.strong("Updates");
        ui.horizontal(|ui| {
            if self.app.update.checking {
                ui.spinner();
                ui.label("Checking…");
            } else if ui.button("Check for updates").clicked() {
                self.app.check_for_updates();
            }
            let mut auto = self.app.settings.get("update_auto") == Some("1");
            if ui.checkbox(&mut auto, "Check automatically once a day").on_hover_text("Asks api.github.com for the latest release when the app starts, at most once a day.").changed() {
                self.app.settings.set("update_auto", if auto { "1" } else { "0" });
            }
        });
        if let Some(e) = &self.app.update.error {
            ui.colored_label(accent(ui, Color32::from_rgb(240, 200, 90)), e);
        }
        if let Some(f) = &self.app.update.finished {
            match f {
                Finish::Restart(p) => {
                    let p = p.clone();
                    ui.colored_label(accent(ui, Color32::from_rgb(90, 200, 120)), "The update is installed.");
                    if ui.button("Restart now").clicked() {
                        match crate::update::restart(&p) {
                            Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => self.app.update.error = Some(e),
                        }
                    }
                }
                Finish::Quit => {
                    ui.label("The Windows installer has started; this app will close so it can update.");
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            return;
        }
        if let Some(p) = &self.app.update.progress {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(p);
            });
            return;
        }
        let latest = self.app.update.latest.clone();
        match (self.app.update.available().cloned(), latest) {
            (Some(rel), _) => {
                ui.colored_label(accent(ui, Color32::from_rgb(90, 200, 120)), format!("Version {} is available (you have {}).", rel.tag, env!("CARGO_PKG_VERSION")));
                if !rel.notes.trim().is_empty() {
                    egui::CollapsingHeader::new("What's new").show(ui, |ui| {
                        ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                            ui.label(RichText::new(rel.notes.trim()).small());
                        });
                    });
                }
                let inst = self.app.update.install.clone().unwrap_or(Install::NotifyOnly(String::new()));
                ui.horizontal_wrapped(|ui| {
                    if inst.can_install() {
                        let label = if inst == Install::WindowsMsi { "Download and run the installer" } else { "Download and install" };
                        if ui.button(label).on_hover_text("Downloads the update, checks it against the release's checksums, then installs it.").clicked() {
                            self.app.install_update();
                        }
                    }
                    ui.hyperlink_to("Open release page", &rel.page);
                });
                match &inst {
                    Install::Flatpak => {
                        let cmd = format!("flatpak install --user meshcore-rust-client-{}-linux-x86_64.flatpak", rel.tag);
                        ui.label(RichText::new("Flatpak copies update outside the app: download the .flatpak file from the release page, then run:").small().color(Color32::GRAY));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&cmd).monospace().small());
                            if ui.small_button("Copy").clicked() {
                                ui.ctx().copy_text(cmd.clone());
                            }
                        });
                    }
                    Install::NotifyOnly(why) => {
                        ui.label(RichText::new(format!("This copy can't update itself ({why}); use the release page.")).small().color(Color32::GRAY));
                    }
                    other => {
                        ui.label(RichText::new(format!("This copy: {}.", other.describe())).small().color(Color32::GRAY));
                    }
                }
            }
            (None, Some(rel)) => {
                ui.label(format!("You have the latest version ({}).", rel.tag));
            }
            (None, None) => {}
        }
    }

    /// Routes an incoming message took: named hops, sender's (estimated) location and a map.
    fn route_section(&mut self, ui: &mut egui::Ui, key: ChatKey, m: &Message) {
        use crate::route::Confidence;
        ui.separator();
        if m.paths.is_empty() {
            let note = if m.path_len == 0xFF || m.path_len & 63 == 0 {
                "Received directly (no relays), or by a fixed route that leaves no trail."
            } else {
                "Route not captured: the app wasn't connected when the message arrived."
            };
            ui.label(RichText::new(note).small().color(Color32::GRAY));
            return;
        }
        ui.strong(if m.paths.len() == 1 { "Route".to_string() } else { format!("Routes ({} heard)", m.paths.len()) });
        if m.paths.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                for (i, p) in m.paths.iter().enumerate() {
                    let hops = p.hashes.len() / (p.hash_size as usize).max(1);
                    ui.selectable_value(&mut self.route_sel, i, format!("{}: {hops} hop{} ({:+.1} dB)", i + 1, if hops == 1 { "" } else { "s" }, p.snr));
                }
            });
        }
        let sel = self.route_sel.min(m.paths.len() - 1);
        // Solving a long route takes a few milliseconds: do it once, not every frame.
        let stamp = self.app.route_stamp();
        let rv = match &self.route_cache {
            Some((k, rv)) if *k == (m.id, sel, stamp) => rv.clone(),
            _ => {
                let rv = self.app.route_view(key, m, &m.paths[sel]);
                self.route_cache = Some(((m.id, sel, stamp), rv.clone()));
                rv
            }
        };
        let mut prev = rv.sender.or(rv.sender_area.as_ref().map(|a| a.0));
        // A leg's distance, flagged when it is too long for the radio links it spans.
        let leg = |ui: &mut egui::Ui, a: Option<(f64, f64)>, b: Option<(f64, f64)>, links: u32| match (a, b) {
            (Some(a), Some(b)) => {
                let d = crate::directory::distance_km(a.0, a.1, b.0, b.1);
                if d / links.max(1) as f64 > crate::route::IMPLAUSIBLE_LINK_KM {
                    let how = if links > 1 { format!(" over {links} links") } else { String::new() };
                    ui.label(RichText::new(format!("⚠ {d:.0} km")).small().color(accent(ui, Color32::from_rgb(230, 90, 80)))).on_hover_text(format!(
                        "{d:.0} km{how} is further than LoRa repeaters normally reach (about {:.0} km per link), so a hop near here is probably misidentified.",
                        crate::route::IMPLAUSIBLE_LINK_KM
                    ));
                } else {
                    ui.label(RichText::new(format!("{d:.0} km")).small().color(Color32::GRAY));
                }
            }
            _ => {
                ui.label("");
            }
        };
        let mut since = 0u32;
        egui::Grid::new("route_hops").num_columns(5).spacing([10.0, 3.0]).striped(true).show(ui, |ui| {
            ui.label(RichText::new("From").color(Color32::GRAY));
            ui.label("");
            ui.label(&rv.sender_name);
            {
                use crate::app::SenderSource;
                let (txt, tip) = match &rv.sender_source {
                    SenderSource::Advert => ("advertised location".to_string(), None),
                    SenderSource::Unknown => ("location not advertised".to_string(), None),
                    SenderSource::MapSameName(n) => ("located via the public map".to_string(), Some(format!("Not in your contacts with a location, but map.meshcore.io lists a node named \"{n}\" here."))),
                    SenderSource::MapSimilarName(n) => (
                        format!("guessed: near \"{n}\" (map)"),
                        Some(format!("Not in your contacts with a location. map.meshcore.io lists \"{n}\", whose name differs only at the end (often the same person's other device), so the route is assumed to start near it.")),
                    ),
                };
                let col = if matches!(rv.sender_source, SenderSource::MapSimilarName(_)) { Color32::from_rgb(230, 150, 90) } else { Color32::GRAY };
                let r = ui.label(RichText::new(txt).small().color(accent(ui, col)));
                if let Some(t) = tip {
                    r.on_hover_text(t);
                }
            }
            ui.label("");
            ui.end_row();
            for (i, h) in rv.hops.iter().enumerate() {
                ui.label(RichText::new(format!("{}", i + 1)).color(Color32::GRAY));
                ui.label(RichText::new(hex(&h.hash)).monospace());
                let here = h.chosen.as_ref().and_then(|c| c.pos);
                match &h.chosen {
                    Some(c) => ui.label(format!("{}{}", c.name, if c.from_directory { " (map)" } else { "" })),
                    None => ui.label(RichText::new("unknown").color(Color32::GRAY)),
                };
                let (txt, col) = match h.confidence {
                    Confidence::Unique => ("unique".to_string(), Color32::from_rgb(90, 200, 120)),
                    Confidence::ClearBest(n) => (format!("clear best of {n}"), Color32::from_rgb(150, 210, 110)),
                    Confidence::BestFit(n) => (format!("best fit of {n}"), Color32::from_rgb(240, 200, 90)),
                    Confidence::Guess(n) => (format!("guess, {n} share this hash"), Color32::LIGHT_RED),
                    Confidence::Unknown => ("no known node".to_string(), Color32::GRAY),
                };
                let r = ui.label(RichText::new(txt).small().color(accent(ui, col)));
                if !h.alternatives.is_empty() {
                    r.on_hover_ui(|ui| {
                        ui.label(RichText::new(format!("Other nodes with hash {}:", hex(&h.hash))).strong());
                        for a in &h.alternatives {
                            let c = &a.cand;
                            let place = match c.pos {
                                Some((la, lo)) => format!("{la:.3}, {lo:.3}"),
                                None => "location unknown".into(),
                            };
                            let src = if c.from_directory { "map" } else { "your contacts" };
                            let extra = match a.extra_km {
                                Some(e) if e < 1.0 => ", fits about as well".to_string(),
                                Some(e) => format!(", would add {e:.0} km"),
                                None => String::new(),
                            };
                            ui.label(format!("• {} [{}…] ({place}, from {src}){extra}", c.name, hex(&c.pubkey[..4])));
                        }
                        ui.label(
                            RichText::new(format!(
                                "\"Clear best\" means every other node would lengthen the route by {:.0} km or more.",
                                crate::route::CLEAR_MARGIN_KM
                            ))
                            .small()
                            .color(Color32::GRAY),
                        );
                    });
                }
                since += 1;
                if here.is_some() {
                    leg(ui, prev, here, since);
                    prev = here;
                    since = 0;
                } else {
                    ui.label("");
                }
                ui.end_row();
            }
            ui.label(RichText::new("To").color(Color32::GRAY));
            ui.label("");
            ui.label("you");
            ui.label(RichText::new(format!("heard at {:+.1} dB", m.paths[sel].snr)).small().color(Color32::GRAY));
            leg(ui, prev, rv.me, since + 1);
            ui.end_row();
        });
        if m.paths[sel].hash_size <= 1 && rv.hops.iter().any(|h| matches!(h.confidence, Confidence::Guess(_))) {
            ui.label(
                RichText::new(
                    "This route uses 1-byte relay hashes, each shared by many repeaters. Hops marked \"guess\" are the most compact chain that fits, not a certain identification.",
                )
                .small()
                .color(accent(ui, Color32::from_rgb(230, 150, 90))),
            );
        }
        // Unnamed hops: offer the node directory (or show its state), as under neighbour lists.
        let unnamed: Vec<Vec<u8>> = rv.hops.iter().filter(|h| h.chosen.is_none()).map(|h| h.hash.clone()).collect();
        self.directory_hint(ui, &unnamed);
        if let Some((c, r, via)) = &rv.sender_area {
            ui.label(RichText::new(format!("{} is probably within about {r:.0} km of {via} ({:.3}, {:.3}), the first relay to hear them.", rv.sender_name, c.0, c.1)).small());
        }
        if rv.me.is_none() {
            ui.label(RichText::new("Tip: set your own location (Settings › Node) for better guesses near the end of the route.").small().color(Color32::GRAY));
        }
        self.route_map(ui, &rv, (m.id, sel));
        self.tiles_checkbox(ui);
    }

    /// The "OpenStreetMap background" switch shown with every map (one setting for all).
    pub(super) fn tiles_checkbox(&mut self, ui: &mut egui::Ui) {
        let mut on = self.app.settings.get("map_tiles") == Some("1");
        if ui
            .checkbox(&mut on, "OpenStreetMap background")
            .on_hover_text("Downloads map images for the area shown from tile.openstreetmap.org (cached for 30 days). OpenStreetMap then knows which area you viewed.")
            .changed()
        {
            self.app.settings.set("map_tiles", if on { "1" } else { "0" });
        }
    }

    /// Map of a trace or path discovery: out to the node and back, through each relay.
    /// Traces colour each link by how well it was heard; path discovery shows the route out
    /// (blue) and the route back (orange).
    fn path_map_view(&mut self, ui: &mut egui::Ui, pk: [u8; 32], pm: &crate::app::PathMap) {
        use map::{Line, Pin};
        let trace = pm.title == "Trace";
        // One pin per place (a trace passes each relay twice, and starts and ends with us).
        let mut pins: Vec<Pin> = Vec::new();
        let mut pin_points: Vec<Vec<usize>> = Vec::new();
        let mut places: Vec<(f64, f64)> = Vec::new();
        for (i, p) in pm.points.iter().enumerate() {
            let Some(pos) = p.pos else { continue };
            if let Some(k) = places.iter().position(|q| *q == pos) {
                pin_points[k].push(i);
                continue;
            }
            let (radius, fill, stroke) = if p.hash.is_empty() {
                (7.0, Color32::from_rgb(255, 210, 40), egui::Stroke::new(2.0, Color32::from_gray(30)))
            } else if i == pm.target {
                (7.0, Color32::from_rgb(40, 120, 230), egui::Stroke::new(1.5, Color32::WHITE))
            } else {
                (5.0, Color32::from_rgb(120, 120, 120), egui::Stroke::new(1.5, Color32::WHITE))
            };
            let label = format!("{}{}", p.name, if p.unsure { "?" } else { "" });
            pins.push(Pin { label: Some(label), force_label: true, ..Pin::new(pos.0, pos.1, radius, fill, stroke) });
            pin_points.push(vec![i]);
            places.push(pos);
        }
        // Links between consecutive placed points; dashed where unplaced relays lie between.
        let mut lines = Vec::new();
        let mut prev: Option<(f64, f64)> = None;
        let mut skipped = false;
        let mut unplaced = 0;
        for (i, p) in pm.points.iter().enumerate() {
            let Some(pos) = p.pos else {
                skipped = true;
                if !p.hash.is_empty() {
                    unplaced += 1;
                }
                continue;
            };
            if let Some(a) = prev {
                let returning = i > pm.target;
                let (colour, width) = if trace {
                    (p.snr.map(snr_colour).unwrap_or(Color32::GRAY), if returning { 2.0 } else { 4.5 })
                } else if returning {
                    (Color32::from_rgb(240, 140, 40), 2.0)
                } else {
                    (Color32::from_rgb(40, 120, 230), 4.5)
                };
                lines.push(Line { dashed: skipped, ..Line::new(a, pos, egui::Stroke::new(width, colour)) });
            }
            prev = Some(pos);
            skipped = false;
        }
        if places.len() < 2 {
            ui.label(RichText::new("Too few of these nodes have a known location to draw a map.").small().color(Color32::GRAY));
            return;
        }
        let w = ui.available_width().max(220.0);
        let h = (w * 0.6).clamp(220.0, 420.0);
        let key = format!("path-{}", hex(&pk[..6]));
        let tiles_on = self.app.settings.get("map_tiles") == Some("1");
        let mut st = self.map_states.get(&key).copied();
        let out = map::show(ui, &mut self.tiles, tiles_on, &mut st, egui::vec2(w, h), &places, &pins, &lines, &[], &|_| None);
        self.set_map_state(key, st);
        if let Some(k) = out.hovered {
            let mut tip = String::new();
            for &i in &pin_points[k] {
                let p = &pm.points[i];
                if !tip.is_empty() {
                    tip.push('\n');
                }
                let step = if i == 0 {
                    "start".to_string()
                } else if i == pm.points.len() - 1 {
                    "end".to_string()
                } else if i < pm.target {
                    format!("hop {} out", i)
                } else if i == pm.target {
                    "the node".to_string()
                } else {
                    format!("hop {} back", i - pm.target)
                };
                tip += &format!("{} ({step})", p.name);
                if !p.hash.is_empty() && i != pm.target {
                    tip += &format!(" · hash {}", hex(&p.hash));
                }
                if let Some(snr) = p.snr {
                    tip += &format!(" · heard the previous hop at {snr:+.1} dB");
                }
                if p.unsure {
                    tip += " · other nodes share this hash; this is the likeliest";
                }
            }
            egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), egui::Id::new("path_tip"), egui::PopupAnchor::Pointer).show(|ui| {
                ui.label(tip);
            });
        }
        let mut note = if trace {
            String::from("Thick lines: the way out; thin: the way back. Colour: how well each hop heard the one before (green ≥ +5 dB, yellow, orange, red < −10 dB).")
        } else {
            String::from("Blue: the route out to the node; orange: the route its reply took back.")
        };
        if unplaced > 0 {
            note += &format!(" {unplaced} relay{} without a known location {} skipped (dashed lines).", if unplaced == 1 { "" } else { "s" }, if unplaced == 1 { "is" } else { "are" });
        }
        ui.label(RichText::new(note).small().color(Color32::GRAY));
        self.tiles_checkbox(ui);
    }

    /// Map of a repeater's neighbours: a line to each, coloured by how well the repeater hears it.
    pub(super) fn neighbours_map(&mut self, ui: &mut egui::Ui, pk: [u8; 32], list: &[proto::Neighbour]) {
        use map::{Line, Pin};
        let white = egui::Stroke::new(1.5, Color32::WHITE);
        let centre = self.app.node_position(&pk).map(|p| p.0);
        let mut nodes: Vec<(String, (f64, f64), f32, String)> = Vec::new();
        let mut unplaced = 0;
        for n in list {
            let r = self.app.resolve(&n.prefix, false);
            let pos = r.as_ref().and_then(|r| self.app.node_position(&r.pubkey)).map(|p| p.0);
            match (r, pos) {
                (Some(r), Some(pos)) => {
                    let src = if r.from_directory { "map.meshcore.io" } else { "your contacts" };
                    nodes.push((r.name, pos, n.snr, format!("{} ago, from {src}", util::ago(util::now().saturating_sub(n.heard_secs_ago as u64)).trim_end_matches(" ago"))));
                }
                _ => unplaced += 1,
            }
        }
        if nodes.is_empty() {
            ui.label(RichText::new("None of these neighbours has a known location, so there is nothing to map.").small().color(Color32::GRAY));
            return;
        }
        let name = self.app.contact(&pk).map(|c| c.name.clone()).unwrap_or_else(|| "this repeater".into());
        let mut pins = Vec::new();
        let mut lines = Vec::new();
        let mut fit: Vec<(f64, f64)> = nodes.iter().map(|n| n.1).collect();
        if let Some(c) = centre {
            pins.push(Pin { label: Some(name.clone()), force_label: true, ..Pin::new(c.0, c.1, 7.0, Color32::from_rgb(40, 120, 230), white) });
            fit.push(c);
            for n in &nodes {
                lines.push(Line::new(c, n.1, egui::Stroke::new(2.5, snr_colour(n.2))));
            }
        }
        for n in &nodes {
            pins.push(Pin { label: Some(format!("{} {:+.1}", n.0, n.2)), ..Pin::new(n.1 .0, n.1 .1, 5.0, snr_colour(n.2), white) });
        }
        let w = ui.available_width().max(220.0);
        let h = (w * 0.6).clamp(220.0, 420.0);
        let key = format!("neigh-{}", hex(&pk[..6]));
        let tiles_on = self.app.settings.get("map_tiles") == Some("1");
        let mut st = self.map_states.get(&key).copied();
        let out = map::show(ui, &mut self.tiles, tiles_on, &mut st, egui::vec2(w, h), &fit, &pins, &lines, &[], &|_| None);
        self.set_map_state(key, st);
        // Pin 0 is the repeater when it is placed; the rest follow `nodes`.
        if let Some(i) = out.hovered {
            let first = if centre.is_some() { 1 } else { 0 };
            let tip = match i.checked_sub(first) {
                None => format!("{name} (the repeater)"),
                Some(j) => {
                    let n = &nodes[j];
                    let d = centre.map(|c| format!(", {:.0} km away", crate::directory::distance_km(c.0, c.1, n.1 .0, n.1 .1))).unwrap_or_default();
                    format!("{}\nHeard at {:+.1} dB{d}\nLast heard {}", n.0, n.2, n.3)
                }
            };
            egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), egui::Id::new("neigh_tip"), egui::PopupAnchor::Pointer).show(|ui| {
                ui.label(tip);
            });
        }
        let mut note = String::from("Line colour: how well the repeater hears each neighbour (green ≥ +5 dB, yellow, orange, red < −10 dB).");
        if centre.is_none() {
            note += " The repeater's own location isn't known, so no lines are drawn.";
        }
        if unplaced > 0 {
            note += &format!(" {unplaced} neighbour{} without a known location {} not shown.", if unplaced == 1 { "" } else { "s" }, if unplaced == 1 { "is" } else { "are" });
        }
        ui.label(RichText::new(note).small().color(Color32::GRAY));
        self.tiles_checkbox(ui);
    }

    /// Route map: sender (or estimated area), each located hop and us, with the links between.
    fn route_map(&mut self, ui: &mut egui::Ui, rv: &crate::app::RouteView, view_key: (u64, usize)) {
        use map::{Area, Line, Pin};
        let white = egui::Stroke::new(1.5, Color32::WHITE);
        let mut pts: Vec<(String, (f64, f64), Color32)> = Vec::new();
        if let Some(s) = rv.sender {
            let guessed = matches!(rv.sender_source, crate::app::SenderSource::MapSimilarName(_));
            pts.push((if guessed { format!("≈ {}", rv.sender_name) } else { rv.sender_name.clone() }, s, Color32::from_rgb(240, 140, 40)));
        } else if let Some((c, _, _)) = &rv.sender_area {
            pts.push((format!("≈ {}", rv.sender_name), *c, Color32::from_rgb(240, 140, 40)));
        }
        // links[i]: radio links between point i-1 and point i (more where unplaced hops lie between).
        let mut links: Vec<u32> = vec![0; pts.len()];
        let mut since = 0;
        for h in &rv.hops {
            since += 1;
            if let Some(p) = h.chosen.as_ref().and_then(|c| c.pos) {
                pts.push((h.chosen.as_ref().unwrap().name.clone(), p, Color32::from_rgb(40, 120, 230)));
                links.push(since);
                since = 0;
            }
        }
        if let Some(me) = rv.me {
            pts.push(("you".into(), me, Color32::from_rgb(40, 170, 80)));
            links.push(since + 1);
        }
        if pts.len() < 2 {
            return;
        }
        let lines: Vec<Line> = pts
            .windows(2)
            .enumerate()
            .map(|(i, w)| {
                let (a, b) = (w[0].1, w[1].1);
                let per_link = crate::directory::distance_km(a.0, a.1, b.0, b.1) / links[i + 1].max(1) as f64;
                if per_link > crate::route::IMPLAUSIBLE_LINK_KM {
                    // Too far for the radio links between: probably a misidentified hop.
                    Line { dashed: true, ..Line::new(a, b, egui::Stroke::new(2.0, Color32::from_rgb(210, 70, 60))) }
                } else {
                    Line::new(a, b, egui::Stroke::new(2.0, Color32::from_rgb(90, 90, 90)))
                }
            })
            .collect();
        let pins: Vec<Pin> = pts
            .iter()
            .rev()
            .map(|(name, (la, lo), col)| Pin { label: Some(name.clone()), force_label: true, ..Pin::new(*la, *lo, 5.0, *col, white) })
            .collect();
        let areas: Vec<Area> = rv
            .sender_area
            .iter()
            .filter(|_| rv.sender.is_none())
            .map(|(c, r, _)| Area { centre: *c, radius_km: *r, colour: Color32::from_rgb(240, 140, 40) })
            .collect();
        let mut fit: Vec<(f64, f64)> = pts.iter().map(|p| p.1).collect();
        fit.extend(areas.iter().map(|a| a.centre));
        // Grow with the window: full width, about 5:3, but leave room for the hop list above.
        let w = ui.available_width().max(220.0);
        let win_h = ui.ctx().content_rect().height();
        let h = (w * 0.6).clamp(220.0, (win_h * 0.75).max(220.0));
        let key = format!("route-{}-{}", view_key.0, view_key.1);
        let tiles_on = self.app.settings.get("map_tiles") == Some("1");
        let mut st = self.map_states.get(&key).copied();
        map::show(ui, &mut self.tiles, tiles_on, &mut st, egui::vec2(w, h), &fit, &pins, &lines, &areas, &|_| None);
        self.set_map_state(key, st);
    }

    fn set_map_state(&mut self, key: String, st: Option<map::MapState>) {
        match st {
            Some(st) => {
                self.map_states.insert(key, st);
            }
            None => {
                self.map_states.remove(&key);
            }
        }
    }

    fn info_window(&mut self, ctx: &egui::Context) {
        let Some((key, id)) = self.info else { return };
        let Some(m) = self.app.find_message(key, id).cloned() else {
            self.info = None;
            return;
        };
        if self.info_popped {
            // In its own OS window: can be moved anywhere, even outside the app.
            let mut close = false;
            let mut dock = false;
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("message-details"),
                egui::ViewportBuilder::default().with_title("Message details").with_app_id("io.github.sblandford.MeshCoreClient").with_inner_size([540.0, 680.0]),
                |ui, _class| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        if ui.small_button("Back into the main window").clicked() {
                            dock = true;
                        }
                        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.info_contents(ui, key, &m));
                    });
                    if ui.ctx().input(|i| i.viewport().close_requested()) {
                        close = true;
                    }
                },
            );
            if close {
                self.info = None;
                self.info_popped = false;
            }
            if dock {
                self.info_popped = false;
            }
            return;
        }
        let mut open = true;
        let max_h = (ctx.content_rect().height() - 60.0).max(200.0);
        let mut pop = false;
        egui::Window::new("Message details")
            .open(&mut open)
            .collapsible(true)
            .resizable(true)
            .constrain(true)
            .default_height(max_h.min(640.0))
            .max_height(max_h)
            .show(ctx, |ui| {
                if ui.small_button("⧉ Open in its own window").on_hover_text("Show the details in a separate window you can move anywhere and resize").clicked() {
                    pop = true;
                }
                ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| self.info_contents(ui, key, &m));
            });
        if pop {
            self.info_popped = true;
        }
        if !open {
            self.info = None;
        }
    }

    fn info_contents(&mut self, ui: &mut egui::Ui, key: ChatKey, m: &Message) {
        let m = m.clone();
        let conv = self.app.chat_title(&key);
        let mut rows: Vec<(&str, String)> = vec![
            ("Conversation", conv),
            ("Direction", if m.out { "Sent".into() } else { "Received".into() }),
        ];
        if !m.author.is_empty() {
            rows.push(("Author", m.author.clone()));
        }
        rows.push(("Sender timestamp", util::fmt_full(m.ts as u64)));
        rows.push((if m.out { "Sent at" } else { "Reached this app" }, util::fmt_full(m.recv)));
        if !m.out {
            rows.push(("Route", if m.path_len == 0xFF { "direct".into() } else { format!("{} hop(s), flood", m.path_len & 63) }));
            if let Some(snr) = m.snr {
                rows.push(("SNR", format!("{snr:+.2} dB")));
            }
        } else {
            let channel = matches!(key, ChatKey::Channel(_));
            rows.push((
                "Status",
                match m.status {
                    Status::Pending => "sending".into(),
                    Status::Sent if channel => "sent (channel posts have no delivery receipts; see repeats below)".into(),
                    Status::Sent if m.txt_type == proto::TXT_CLI_DATA => "sent (commands are not acknowledged)".into(),
                    Status::Sent => "sent, awaiting acknowledgement".into(),
                    Status::Delivered(rtt) if rtt > 0 => format!("delivered (round trip {:.2} s)", rtt as f32 / 1000.0),
                    Status::Delivered(_) => "delivered".into(),
                    Status::Failed => "failed".into(),
                    Status::Received => String::new(),
                },
            ));
            if m.attempt > 0 {
                rows.push(("Attempts", (m.attempt + 1).to_string()));
            }
        }
        rows.push((
            "Type",
            match m.txt_type {
                proto::TXT_CLI_DATA => "CLI command/reply".into(),
                proto::TXT_SIGNED_PLAIN => "signed (room server)".into(),
                _ => "text".into(),
            },
        ));
        rows.push(("Length", format!("{} bytes", m.text.len())));
        if m.out {
            rows.push((
                "Heard repeated by",
                if m.repeats.is_empty() {
                    "no relays heard yet".into()
                } else {
                    m.repeats.iter().map(|(h, snr)| format!("{} at {snr:+.1} dB", self.app.relay_name(h))).collect::<Vec<_>>().join("\n")
                },
            ));
        }
        egui::Grid::new("msginfo").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            for (k, v) in rows {
                ui.label(RichText::new(k).color(Color32::GRAY));
                ui.label(v);
                ui.end_row();
            }
        });
        ui.separator();
        ui.add(egui::Label::new(&m.text).wrap());
        if ui.button("Copy text").clicked() {
            ui.ctx().copy_text(m.text.clone());
        }
        if !m.out {
            self.route_section(ui, key, &m);
        } else if !m.repeats.is_empty() {
            self.repeats_map(ui, &m);
        }
    }

    /// Map of the relays heard repeating one of our messages: a line from us to each, coloured
    /// by how well we heard it.
    fn repeats_map(&mut self, ui: &mut egui::Ui, m: &Message) {
        use map::{Line, Pin};
        ui.separator();
        ui.strong("Where the repeats came from");
        let me = self.app.me.as_ref().filter(|s| s.lat != 0.0 || s.lon != 0.0).map(|s| (s.lat, s.lon));
        let mut relays: Vec<(String, (f64, f64), f32, bool)> = Vec::new();
        let mut unplaced = 0;
        for (h, snr) in &m.repeats {
            let r = (!h.is_empty()).then(|| self.app.resolve(h, true)).flatten();
            match r.as_ref().and_then(|r| self.app.node_position(&r.pubkey).map(|p| (r, p.0))) {
                Some((r, pos)) => relays.push((r.name.clone(), pos, *snr, r.candidates > 1)),
                None => unplaced += 1,
            }
        }
        if relays.is_empty() {
            ui.label(RichText::new("None of these relays has a known location, so there is nothing to map.").small().color(Color32::GRAY));
            return;
        }
        let white = egui::Stroke::new(1.5, Color32::WHITE);
        let mut pins = Vec::new();
        let mut lines = Vec::new();
        let mut fit: Vec<(f64, f64)> = relays.iter().map(|r| r.1).collect();
        if let Some(me) = me {
            pins.push(Pin { label: Some("you".into()), force_label: true, ..Pin::new(me.0, me.1, 7.0, Color32::from_rgb(255, 210, 40), egui::Stroke::new(2.0, Color32::from_gray(30))) });
            fit.push(me);
            for r in &relays {
                lines.push(Line::new(me, r.1, egui::Stroke::new(2.5, snr_colour(r.2))));
            }
        }
        for r in &relays {
            let q = if r.3 { "?" } else { "" };
            pins.push(Pin { label: Some(format!("{}{q} {:+.1}", r.0, r.2)), ..Pin::new(r.1 .0, r.1 .1, 5.0, snr_colour(r.2), white) });
        }
        let w = ui.available_width().max(220.0);
        let h = (w * 0.6).clamp(220.0, (ui.ctx().content_rect().height() * 0.6).max(220.0));
        let key = format!("repeats-{}", m.id);
        let tiles_on = self.app.settings.get("map_tiles") == Some("1");
        let mut st = self.map_states.get(&key).copied();
        let out = map::show(ui, &mut self.tiles, tiles_on, &mut st, egui::vec2(w, h), &fit, &pins, &lines, &[], &|_| None);
        self.set_map_state(key, st);
        if let Some(i) = out.hovered {
            let first = if me.is_some() { 1 } else { 0 };
            let tip = match i.checked_sub(first) {
                None => "You".to_string(),
                Some(j) => {
                    let r = &relays[j];
                    let d = me.map(|me| format!(", {:.0} km from you", crate::directory::distance_km(me.0, me.1, r.1 .0, r.1 .1))).unwrap_or_default();
                    let unsure = if r.3 { "\nOther nodes share this hash; this is the likeliest (nearest on your radio settings)." } else { "" };
                    format!("{}\nHeard at {:+.1} dB{d}{unsure}", r.0, r.2)
                }
            };
            egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), egui::Id::new("repeat_tip"), egui::PopupAnchor::Pointer).show(|ui| {
                ui.label(tip);
            });
        }
        let mut note = String::from("Line colour: how well you heard each repeat (green ≥ +5 dB, yellow, orange, red < −10 dB).");
        if me.is_none() {
            note += " Set your location (Settings › Node) to see lines from you.";
        }
        if unplaced > 0 {
            note += &format!(" {unplaced} relay{} without a known location {} not shown.", if unplaced == 1 { "" } else { "s" }, if unplaced == 1 { "is" } else { "are" });
        }
        ui.label(RichText::new(note).small().color(Color32::GRAY));
        self.tiles_checkbox(ui);
    }

    fn channel_window(&mut self, ctx: &egui::Context) {
        let Some(mut f) = self.chan.take() else { return };
        let mut open = true;
        let mut done = false;
        let title = if f.edit.is_some() { "Edit channel" } else { "Add channel" };
        egui::Window::new(title).open(&mut open).collapsible(false).show(ctx, |ui| {
            if f.edit.is_none() {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut f.kind, 0, "Hashtag");
                    ui.radio_value(&mut f.kind, 1, "New private");
                    ui.radio_value(&mut f.kind, 2, "Join with key");
                    ui.radio_value(&mut f.kind, 3, "Public");
                });
            }
            let help = match f.kind {
                0 => "Open channel anyone can join by name, e.g. #local. The key is derived from the name (case-sensitive).",
                1 => "A new random key is generated. Share the channel link with the people you want in it.",
                2 => "Paste a channel link, or enter a name and the 32-character hex (or base64) key.",
                _ => "The default public channel every MeshCore node knows.",
            };
            ui.label(RichText::new(help).small().color(Color32::GRAY));
            if f.kind != 3 {
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut f.name).char_limit(31).hint_text(if f.kind == 0 { "#channel" } else { "name" }));
                });
            }
            if f.kind == 2 {
                ui.horizontal(|ui| {
                    ui.label("Key / link");
                    ui.text_edit_singleline(&mut f.secret);
                });
            }
            if ui.button("Save").clicked() {
                let result: Result<(String, [u8; 16]), String> = (|| match f.kind {
                    0 => {
                        let n = f.name.trim();
                        let n = if n.starts_with('#') { n.to_string() } else { format!("#{n}") };
                        if n.len() < 2 {
                            return Err("enter a channel name".into());
                        }
                        let s = util::hashtag_secret(&n);
                        Ok((n, s))
                    }
                    1 => {
                        if f.name.trim().is_empty() {
                            return Err("enter a channel name".into());
                        }
                        Ok((f.name.trim().to_string(), random_key()))
                    }
                    2 => {
                        let s = f.secret.trim();
                        if let Some(q) = s.strip_prefix("meshcore://channel/add?") {
                            let get = |k: &str| q.split('&').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=').map(str::to_string));
                            f.name = get("name").map(|n| n.replace("%20", " ").replace("%23", "#")).unwrap_or_default();
                            f.secret = get("secret").unwrap_or_default();
                        }
                        let s = f.secret.trim();
                        let key = util::unhex(s).filter(|k| k.len() == 16).or_else(|| util::b64_decode(s).filter(|k| k.len() == 16)).ok_or("key must be 16 bytes (32 hex characters)")?;
                        if f.name.trim().is_empty() {
                            return Err("enter a channel name".into());
                        }
                        Ok((f.name.trim().to_string(), key.try_into().unwrap()))
                    }
                    _ => Ok(("Public".into(), util::b64_decode("izOH6cXN6mrJ5e26oRXNcg==").unwrap().try_into().unwrap())),
                })();
                match result {
                    Ok((name, secret)) => {
                        let slot = f.edit.or_else(|| self.app.free_channel_slot());
                        match slot {
                            Some(i) => {
                                self.app.set_channel(i, &name, secret);
                                done = true;
                            }
                            None => self.app.toast("All channel slots are in use".into()),
                        }
                    }
                    Err(e) => self.app.toast(e),
                }
            }
        });
        if open && !done {
            self.chan = Some(f);
        }
    }

    fn import_window(&mut self, ctx: &egui::Context) {
        let Some(mut text) = self.import.take() else { return };
        let mut open = true;
        let mut done = false;
        egui::Window::new("Import contact").open(&mut open).collapsible(false).show(ctx, |ui| {
            ui.label("Paste a meshcore:// contact link:");
            ui.add(egui::TextEdit::multiline(&mut text).desired_rows(3).desired_width(380.0));
            if ui.button("Import").clicked() {
                match self.app.import_contact(&text) {
                    Ok(()) => done = true,
                    Err(e) => self.app.toast(e),
                }
            }
        });
        if open && !done {
            self.import = Some(text);
        }
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_log;
        egui::Window::new("Log").open(&mut open).default_size([640.0, 360.0]).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.show_rx, false, "Events");
                ui.selectable_value(&mut self.show_rx, true, "Received packets");
            });
            ui.separator();
            let lines = if self.show_rx { &self.app.rx_log } else { &self.app.log };
            ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                let mut copy = None;
                for l in lines {
                    let line = format!("{}  {}", util::fmt_clock(l.t), l.text);
                    let r = ui.add(egui::Label::new(RichText::new(&line).monospace().small()).sense(egui::Sense::click()));
                    r.context_menu(|ui| {
                        if ui.button("Copy line").clicked() {
                            copy = Some(line.clone());
                            ui.close();
                        }
                        if ui.button("Copy whole log").clicked() {
                            copy = Some(lines.iter().map(|l| format!("{}  {}\n", util::fmt_clock(l.t), l.text)).collect());
                            ui.close();
                        }
                    });
                }
                if let Some(c) = copy {
                    ui.ctx().copy_text(c);
                }
            });
        });
        self.show_log = open;
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some((text, _)) = &self.confirm else { return };
        let text = text.clone();
        let mut answer = None;
        egui::Window::new("Confirm").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.label(text);
            ui.horizontal(|ui| {
                if ui.button("Yes").clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        if let Some(a) = answer {
            if let Some((_, f)) = self.confirm.take() {
                if a {
                    f(&mut self.app);
                }
            }
        }
    }
}

impl eframe::App for Gui {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.tick();
        if let Some(t) = self.app.clipboard.take() {
            ctx.copy_text(t);
        }
        // Mark the open conversation as read.
        if let Some(k) = self.app.selected {
            if let Some(c) = self.app.chats.get_mut(&k) {
                c.unread = 0;
            }
        }
        if std::mem::take(&mut self.app.attention) && self.app.settings.get("flash") != Some("0") && !ctx.input(|i| i.viewport().focused.unwrap_or(true)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
        }
        self.check_fonts(ctx);
        let unread = self.app.total_unread();
        let name = self.app.me.as_ref().map(|m| m.name.as_str()).unwrap_or("");
        let title = match (name.is_empty(), unread) {
            (true, _) => crate::APP_NAME.to_string(),
            (false, 0) => format!("{name} – {}", crate::APP_NAME),
            (false, n) => format!("{name} ({n} unread) – {}", crate::APP_NAME),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if self.app.conn != Conn::Disconnected || !self.app.toasts.is_empty() || self.app.reconnect_status().is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        if !self.app.toasts.is_empty() {
            egui::Panel::bottom("toasts").show(ui, |ui| {
                for (t, _) in &self.app.toasts {
                    ui.label(RichText::new(t).color(accent(ui, Color32::from_rgb(240, 200, 90))));
                }
            });
        }
        egui::Panel::left("side").resizable(true).default_size(280.0).size_range(200.0..=480.0).show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default().show(ui, |ui| match self.app.selected {
            _ if self.show_map => self.map_page(ui),
            Some(k) => self.chat_view(ui, k),
            None => self.home(ui),
        });
        if self.show_connect {
            self.connect_window(&ctx);
        }
        if self.show_settings {
            self.settings_window(&ctx);
        }
        if self.show_about {
            self.about_window(&ctx);
        }
        if self.show_log {
            self.log_window(&ctx);
        }
        self.channel_window(&ctx);
        self.import_window(&ctx);
        self.info_window(&ctx);
        self.route_window(&ctx);
        self.manage_window(&ctx);
        self.confirm_window(&ctx);
    }
}

fn icon(kind: u8) -> &'static str {
    match kind {
        proto::ADV_CHAT => "👤",
        proto::ADV_REPEATER => "📡",
        proto::ADV_ROOM => "🏠",
        proto::ADV_SENSOR => "🌡",
        _ => "?",
    }
}

/// "5m ago" etc., or "time unknown" when the node's and radio's clocks gave nothing usable.
fn heard_text(t: u64) -> String {
    if t == 0 { "time unknown".into() } else { util::ago(t) }
}

/// Map colour for a link's signal: green ≥ +5 dB, yellow ≥ −5, orange ≥ −10, red below.
fn snr_colour(snr: f32) -> Color32 {
    match snr {
        s if s >= 5.0 => Color32::from_rgb(70, 190, 100),
        s if s >= -5.0 => Color32::from_rgb(220, 190, 60),
        s if s >= -10.0 => Color32::from_rgb(235, 135, 50),
        _ => Color32::from_rgb(215, 70, 60),
    }
}

/// A colour for text on the window background: the bright accents used throughout suit the
/// dark theme; on the light theme they are darkened to stay legible.
pub(super) fn accent(ui: &egui::Ui, c: Color32) -> Color32 {
    if ui.visuals().dark_mode {
        c
    } else {
        let d = |v: u8| (v as f32 * 0.6) as u8;
        Color32::from_rgba_unmultiplied(d(c.r()), d(c.g()), d(c.b()), c.a())
    }
}

/// A steady colour per author name: light on the dark theme, deeper on the light one.
fn name_colour(name: &str, dark: bool) -> Color32 {
    let h = name.bytes().fold(5381u32, |a, b| a.wrapping_mul(33) ^ b as u32);
    let hue = (h % 360) as f32 / 360.0;
    if dark {
        egui::ecolor::Hsva::new(hue, 0.55, 0.85, 1.0).into()
    } else {
        egui::ecolor::Hsva::new(hue, 0.8, 0.5, 1.0).into()
    }
}

/// Draw one message, with its right-click menu.
fn bubble(ui: &mut egui::Ui, m: &Message, mono: bool, show_author: bool, app: &App, key: ChatKey) -> Option<MsgAction> {
    let mut action = None;
    let layout = if m.out { Layout::right_to_left(Align::Min) } else { Layout::left_to_right(Align::Min) };
    let max_w = (ui.available_width() * 0.75).max(200.0);
    ui.with_layout(layout, |ui| {
        // Our own messages: a blue bubble, dark or light to suit the theme (the text colour follows the theme).
        let fill = match (m.out, ui.visuals().dark_mode) {
            (true, true) => Color32::from_rgb(38, 70, 110),
            (true, false) => Color32::from_rgb(208, 226, 248),
            (false, _) => ui.visuals().faint_bg_color,
        };
        let mentioned = !m.out && app.me.as_ref().map(|me| !me.name.is_empty() && m.text.contains(&format!("@[{}]", me.name))).unwrap_or(false);
        let stroke = if mentioned { egui::Stroke::new(1.5, Color32::from_rgb(240, 200, 90)) } else { egui::Stroke::NONE };
        let r = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(8.0).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.set_max_width(max_w);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                if show_author && !m.out && !m.author.is_empty() {
                    // Older room posts stored an unresolved author as its 4-byte key prefix in hex.
                    let shown = match util::unhex(&m.author).filter(|b| b.len() == 4).and_then(|b| app.resolve(&b, false)) {
                        Some(r) if r.candidates == 1 => r.name,
                        _ => m.author.clone(),
                    };
                    ui.label(RichText::new(&shown).strong().color(name_colour(&m.author, ui.visuals().dark_mode)));
                }
                let mut t = RichText::new(&m.text);
                if mono || m.txt_type == proto::TXT_CLI_DATA {
                    t = t.monospace();
                }
                ui.add(egui::Label::new(t).wrap().selectable(true));
                let mut meta = util::fmt_time(m.time());
                if !m.out {
                    if m.path_len == 0xFF {
                        meta += " · direct";
                    } else {
                        let hops = m.path_len & 63;
                        meta += &format!(" · {hops} hop{}", if hops == 1 { "" } else { "s" });
                    }
                    if let Some(s) = m.snr {
                        meta += &format!(" · SNR {s:+.1}");
                    }
                    if !m.paths.is_empty() {
                        meta += " · route";
                    }
                } else {
                    meta += match m.status {
                        Status::Pending => " · sending…",
                        Status::Sent => " · ✓ sent",
                        Status::Delivered(_) => " · ✓✓ delivered",
                        Status::Failed => " · ⚠ failed",
                        Status::Received => "",
                    };
                    if !m.repeats.is_empty() {
                        let n = m.repeats.len();
                        meta += &format!(" · heard {n} repeat{}", if n == 1 { "" } else { "s" });
                    }
                    if let Status::Delivered(rtt) = m.status {
                        if rtt > 0 {
                            meta += &format!(" ({:.1}s)", rtt as f32 / 1000.0);
                        }
                    }
                    if m.attempt > 0 && matches!(m.status, Status::Pending | Status::Sent) {
                        meta += &format!(" · retry {}", m.attempt);
                    }
                }
                let r = ui.label(RichText::new(meta).small().color(Color32::GRAY));
                // Say when a message reached the app well after it was sent (it waited on the radio).
                if !m.out && m.recv > m.time() + 60 {
                    r.on_hover_text(format!(
                        "Sent {} (sender's clock)\nReached this app {} – it waited on your radio until the app fetched it",
                        util::fmt_full(m.time()),
                        util::fmt_full(m.recv)
                    ));
                }
            });
        });
        // Frames only sense hover; make the whole bubble respond to right-clicks.
        r.response.interact(egui::Sense::click()).context_menu(|ui| {
            let mut pick = |a: MsgAction| action = Some(a);
            if ui.button("Copy text").clicked() {
                ui.ctx().copy_text(m.text.clone());
                ui.close();
            }
            let author = (!m.out && show_author && !m.author.is_empty() && m.author != "me").then_some(m.author.as_str());
            if let Some(a) = author {
                if ui.button(format!("Reply to {a}")).clicked() {
                    pick(MsgAction::Reply(a.to_string()));
                    ui.close();
                }
            }
            if m.out && ui.add_enabled(app.connected(), egui::Button::new("Send again")).clicked() {
                pick(MsgAction::Resend(m.text.clone()));
                ui.close();
            }
            if ui.button("Message details…").clicked() {
                pick(MsgAction::Info(m.id));
                ui.close();
            }
            if let Some(a) = author {
                if let Some(c) = app.contact_by_name(a).filter(|c| ChatKey::Contact(c.pubkey) != key) {
                    if ui.button(format!("Message {a} directly")).clicked() {
                        pick(MsgAction::Open(c.pubkey));
                        ui.close();
                    }
                }
            }
            if !m.out {
                ui.separator();
                match (key, author) {
                    (_, Some(a)) if !app.is_name_blocked(a) => {
                        if ui.button(format!("Block sender '{a}'…")).clicked() {
                            pick(MsgAction::BlockName(a.to_string()));
                            ui.close();
                        }
                    }
                    (ChatKey::Contact(pk), None) if !show_author && !app.is_key_blocked(&pk) => {
                        if ui.button(format!("Block {}…", app.name_of(&pk))).clicked() {
                            pick(MsgAction::BlockKey(pk));
                            ui.close();
                        }
                    }
                    _ => {}
                }
            }
            ui.separator();
            if ui.button(RichText::new("Delete message").color(accent(ui, Color32::LIGHT_RED))).clicked() {
                pick(MsgAction::Delete(m.id));
                ui.close();
            }
        });
    });
    ui.add_space(4.0);
    action
}

/// 128-bit channel key from the OS-seeded hasher keys plus the clock.
fn random_key() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 16];
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64);
        h.write_usize(i);
        h.write_u32(util::rand_u32());
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut b = [0u8; 16];
        if f.read_exact(&mut b).is_ok() {
            return b;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text of every label painted in a frame.
    fn painted_text(out: &egui::FullOutput) -> Vec<String> {
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn right_click_on_message_opens_menu() {
        // Keep App::new away from the real settings directory.
        unsafe { std::env::set_var("XDG_DATA_HOME", std::env::temp_dir().join("mc-ui-test")) };
        let app = App::new(Arc::new(|| {}));
        let msg = Message {
            id: 7,
            out: false,
            ts: 1,
            recv: util::now(),
            author: "Dave".into(),
            text: "Anyone on the hill?".into(),
            status: Status::Received,
            txt_type: 0,
            snr: Some(-3.0),
            path_len: 2,
            ack: 0,
            attempt: 0,
            deadline: None,
            repeats: Vec::new(),
            paths: Vec::new(),
        };
        let key = ChatKey::Channel([1; 16]);
        let ctx = egui::Context::default();
        let _fonts = crate::fonts::Fonts::install(&ctx);
        let mut rect = egui::Rect::NOTHING;
        let frame = |events: Vec<egui::Event>, rect: &mut egui::Rect| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let before = ui.cursor().min;
                    bubble(ui, &msg, false, true, &app, key);
                    *rect = egui::Rect::from_min_max(before, egui::pos2(before.x + 120.0, ui.cursor().min.y - 8.0));
                });
            })
        };
        frame(vec![], &mut rect);
        let out = frame(vec![], &mut rect);
        assert!(!painted_text(&out).iter().any(|t| t.contains("Message details")));
        let p = rect.center();
        let click = |pressed| egui::Event::PointerButton { pos: p, button: egui::PointerButton::Secondary, pressed, modifiers: Default::default() };
        frame(vec![egui::Event::PointerMoved(p), click(true)], &mut rect);
        frame(vec![click(false)], &mut rect);
        let out = frame(vec![], &mut rect);
        let texts = painted_text(&out);
        for want in ["Copy text", "Reply to Dave", "Message details…", "Block sender 'Dave'…", "Delete message"] {
            assert!(texts.iter().any(|t| t == want), "menu item {want:?} missing; painted: {texts:?}");
        }
        assert!(!texts.iter().any(|t| t == "Send again"), "incoming message must not offer resend");
    }

    /// Draw the Map page over a directory of `nodes` synthetic nodes; returns the circles
    /// painted and the slowest redraw.
    fn map_page_frames(nodes: usize, zoom_in: bool) -> (usize, std::time::Duration) {
        use crate::directory::{DirNode, Directory};
        unsafe { std::env::set_var("XDG_DATA_HOME", std::env::temp_dir().join("mc-ui-test")) };
        let ctx = egui::Context::default();
        let mut gui = Gui::with_context(&ctx);
        gui.app.me = Some(proto::SelfInfo { lat: 51.5, lon: -0.1, freq_khz: 869_618, bw_hz: 62_500, sf: 8, ..Default::default() });
        // Spread over Europe, heard over the last two years.
        let mut x: u64 = 12345;
        let mut rnd = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (x >> 33) as f64 / (1u64 << 31) as f64
        };
        let now = util::now();
        let mut list: Vec<DirNode> = (0..nodes)
            .map(|i| {
                let mut pubkey = [0u8; 32];
                pubkey[..8].copy_from_slice(&(i as u64).to_be_bytes());
                pubkey[8] = 1;
                DirNode {
                    pubkey,
                    kind: 1 + (i % 4) as u8,
                    name: format!("Node {i}"),
                    lat: (40.0 + rnd() * 20.0) as f32,
                    lon: (-8.0 + rnd() * 30.0) as f32,
                    last_advert: (now - (rnd() * 700.0 * 86_400.0) as u64) as u32,
                    freq_khz: 869_618,
                    bw_hz: 62_500,
                    sf: 8,
                    cr: 5,
                }
            })
            .collect();
        list.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
        gui.app.directory = Some(Directory { nodes: list, fetched: now });
        gui.app.settings.set("map_age", "0");
        gui.show_map = true;
        let zoom = if zoom_in { 10 } else { 4 };
        gui.map_states.insert("page".into(), map::MapState::at(50.0, 7.0, zoom));
        let mut circles = 0;
        let mut slowest = std::time::Duration::ZERO;
        for f in 0..4 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))), ..Default::default() };
            let t = std::time::Instant::now();
            let out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| gui.map_page(ui));
            });
            let _ = ctx.tessellate(out.shapes.clone(), 1.0);
            // The first frame builds the page's node list; later ones show the cost of a redraw.
            if f > 0 {
                slowest = slowest.max(t.elapsed());
            }
            circles = out.shapes.iter().filter(|c| matches!(c.shape, egui::Shape::Circle(_))).count();
        }
        (circles, slowest)
    }

    #[test]
    fn map_page_thins_a_large_directory() {
        let (circles, slowest) = map_page_frames(80_000, false);
        eprintln!("map page, 80k nodes, whole view: {circles} circles, slowest frame {slowest:?}");
        // Thinned to about one pin per 5×5 px cell of the map, far fewer than 80k.
        assert!(circles > 1000 && circles < 40_000, "{circles} circles");
        let (circles, slowest) = map_page_frames(80_000, true);
        eprintln!("map page, 80k nodes, zoomed in: {circles} circles, slowest frame {slowest:?}");
        assert!(circles < 2000, "{circles} circles");
    }

    #[test]
    fn ui_glyphs_lists_every_symbol_the_app_uses() {
        let mut missing = std::collections::BTreeSet::new();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                // (Windows checkouts may have CRLF line endings.)
                let text = std::fs::read_to_string(&p).unwrap().replace("\r\n", "\n");
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
                    missing.extend(line.chars().filter(|c| !c.is_ascii() && !c.is_whitespace() && !UI_GLYPHS.contains(*c)));
                }
            }
        }
        assert!(missing.is_empty(), "add to UI_GLYPHS: {}", missing.into_iter().collect::<String>());
    }
}
