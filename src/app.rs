//! Application state and protocol logic (independent of the GUI).

use crate::link::{Link, LinkEvent, Notify, Target};
use crate::proto::{self, Contact, DeviceInfo, Frame, SelfInfo};
use crate::store::{Passwords, Settings, Store};
use crate::util::{self, hex, now};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ChatKey {
    Channel([u8; 16]),
    Contact([u8; 32]),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Received,
    Pending,
    Sent,
    Delivered(u32),
    Failed,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: u64,
    pub out: bool,
    /// Sender's timestamp (unix seconds).
    pub ts: u32,
    /// Local receive/send time.
    pub recv: u64,
    pub author: String,
    pub text: String,
    pub status: Status,
    pub txt_type: u8,
    pub snr: Option<f32>,
    pub path_len: u8,
    pub ack: u32,
    pub attempt: u8,
    pub deadline: Option<Instant>,
    /// Relays heard re-transmitting this (outgoing) message: (relay hash, SNR).
    /// An empty hash means the relay could not be identified.
    pub repeats: Vec<(Vec<u8>, f32)>,
    /// Routes this (incoming) message was heard by: relay hashes from the sender's side.
    pub paths: Vec<HeardPath>,
}

impl Message {
    /// Most a sender's clock may run ahead of ours and still be believed.
    const CLOCK_AHEAD: u64 = 120;
    /// Longest a message may wait in the radio's queue and still be believed.
    const QUEUE_DELAY: u64 = 7 * 86_400;

    /// When the message was sent, as best known: the sender's timestamp, unless the sender's
    /// clock is clearly wrong; then when it reached us. Messages wait on the radio while the
    /// app isn't connected, so the time they reach the app can be hours late.
    pub fn time(&self) -> u64 {
        let ts = self.ts as u64;
        if ts <= self.recv + Self::CLOCK_AHEAD && ts + Self::QUEUE_DELAY >= self.recv {
            ts
        } else {
            self.recv
        }
    }
}

/// One route an incoming message took, from an overheard flood packet.
#[derive(Clone, Debug, PartialEq)]
pub struct HeardPath {
    /// Relay hashes, sender's side first, `hash_size` bytes each.
    pub hashes: Vec<u8>,
    pub hash_size: u8,
    /// SNR at which our radio heard this copy.
    pub snr: f32,
}

/// A route worked out for display: hops, and where the sender probably is.
#[derive(Clone)]
pub struct RouteView {
    pub hops: Vec<crate::route::Hop>,
    /// Sender's position, if known (see `sender_source`).
    pub sender: Option<(f64, f64)>,
    pub sender_source: SenderSource,
    pub sender_name: String,
    /// Estimated sender area when not advertised: (centre, radius km, relay it was based on).
    pub sender_area: Option<((f64, f64), f64, String)>,
    pub me: Option<(f64, f64)>,
}

/// Where a route's sender position came from.
#[derive(Clone, PartialEq)]
pub enum SenderSource {
    Unknown,
    /// The sender's own advert (a contact).
    Advert,
    /// A node of the same name on the public map.
    MapSameName(String),
    /// A node with nearly the same name on the public map (e.g. "Ann/Town/0" for "Ann/Town/s").
    MapSimilarName(String),
}

#[derive(Default)]
pub struct Chat {
    pub msgs: Vec<Message>,
    pub unread: u32,
}

impl Chat {
    pub fn last_time(&self) -> u64 {
        self.msgs.last().map(|m| m.recv).unwrap_or(0)
    }
}

#[derive(Clone, Debug)]
pub struct Channel {
    pub idx: u8,
    pub name: String,
    pub secret: [u8; 16],
}

/// What sort of channel this is, worked out from its key.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ChannelKind {
    /// The well-known public channel every MeshCore node has.
    Public,
    /// Key derived from the name: anyone who knows the name can join.
    Hashtag,
    /// Any other key: only people given the key can read it.
    Private,
}

/// Key of the default public channel.
pub const PUBLIC_CHANNEL_KEY: [u8; 16] = [0x8b, 0x33, 0x87, 0xe9, 0xc5, 0xcd, 0xea, 0x6a, 0xc9, 0xe5, 0xed, 0xba, 0xa1, 0x15, 0xcd, 0x72];

impl Channel {
    pub fn kind(&self) -> ChannelKind {
        if self.secret == PUBLIC_CHANNEL_KEY {
            return ChannelKind::Public;
        }
        // Accept the name as stored, with or without its '#', and lower-cased.
        let bare = self.name.trim().trim_start_matches('#');
        let derived = [format!("#{bare}"), format!("#{}", bare.to_lowercase())];
        if !bare.is_empty() && derived.iter().any(|n| util::hashtag_secret(n) == self.secret) {
            ChannelKind::Hashtag
        } else {
            ChannelKind::Private
        }
    }
}

impl ChannelKind {
    pub fn icon(self) -> &'static str {
        match self {
            ChannelKind::Public => "🌐",
            ChannelKind::Hashtag => "#",
            ChannelKind::Private => "🔒",
        }
    }
    pub fn describe(self) -> &'static str {
        match self {
            ChannelKind::Public => "Public channel: every MeshCore node can read it",
            ChannelKind::Hashtag => "Hashtag channel: anyone who knows the name can join",
            ChannelKind::Private => "Private channel: only people with the key can read it",
        }
    }
}

/// Per-contact state for repeaters / room servers / sensors.
#[derive(Default)]
pub struct Remote {
    pub logged_in: Option<bool>,
    pub busy: Option<&'static str>,
    /// Which try of the current request (with `busy`), e.g. (2, 3).
    pub attempt: (u32, u32),
    pub status: Vec<(String, String)>,
    pub status_at: u64,
    pub telemetry: Vec<(String, String)>,
    pub telemetry_at: u64,
    pub trace: Option<String>,
    pub discovery: Option<String>,
    /// The last trace or path discovery, hop by hop, for its map.
    pub path_map: Option<PathMap>,
    pub ping: Option<String>,
    pub neighbours: Option<(u16, Vec<proto::Neighbour>, u64)>,
    pub owner: Option<String>,
    pub advert_path: Option<String>,
    /// Remote administration state (settings read over the node's command line, access list…).
    pub admin: Admin,
}

/// What a remote command-line job is for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum CliKind {
    /// Read a value (`get x`, `ver`, `clock`…): the reply is stored under the job's key.
    Get,
    /// Change a value: on success the job's value is stored under its key.
    Set,
    /// Do something: the reply is stored as the key's result.
    Action,
}

#[derive(Clone, Debug)]
pub struct CliJob {
    pub cmd: String,
    pub key: String,
    pub kind: CliKind,
    pub value: Option<String>,
}

struct CliInflight {
    job: CliJob,
    tag: String,
    sent: Instant,
    attempts: u8,
    prefixed: bool,
    timeout: Duration,
}

/// Remote administration state for one repeater / room server / sensor.
#[derive(Default)]
pub struct Admin {
    /// Values read from the node, by key (e.g. "name", "tx", "ver").
    pub values: HashMap<String, String>,
    /// Latest reply to a change or action, or an error from a read, by key.
    pub results: HashMap<String, String>,
    /// Command log: (time, command, reply).
    pub log: VecDeque<(u64, String, String)>,
    /// The node doesn't understand reply tags (older firmware): one command at a time, untagged.
    pub no_prefix: bool,
    /// Access list: (6-byte key prefix, permissions), time read.
    pub acl: Option<(Vec<([u8; 6], u8)>, u64)>,
    /// Sensor settings from `sensor list`.
    pub sensors: Vec<(String, String)>,
}

/// Commands that read a value without the `get` keyword.
const DIRECT_GETS: &[&str] = &["ver", "board", "clock", "power", "powersaving", "gps", "region", "region home", "region default"];

/// Most retries for one remote command (so up to three attempts in all).
const CLI_RETRIES: u8 = 2;

/// How long to wait for a command-line reply, given the radio's round-trip estimate.
/// A request to a remote node (login, status, telemetry, neighbours, trace…). The radio keeps
/// track of only one at a time (each new one makes it forget the last), so they are sent one
/// after another. Nodes may not answer at all (out of reach, or a wrong password), so each
/// waits for the radio's round-trip estimate for its route, then is tried again.
struct RemoteJob {
    pk: [u8; 32],
    frame: Vec<u8>,
    expect: Expect,
    /// Shown while it runs, e.g. "Requesting status…".
    what: &'static str,
    /// 1 for the first try.
    attempt: u32,
    /// When to give up on this try (set once the radio reports it sent).
    deadline: Option<Instant>,
    /// Whether the last try may forget the stored route and flood (not for traces, which
    /// follow an explicit path).
    reroute: bool,
}

/// Tries per remote request unless set otherwise (setting "remote_attempts", 1–10); the last
/// goes by flood in case the stored route is broken.
pub const REMOTE_ATTEMPTS: u32 = 5;

fn cli_timeout(est_ms: u32) -> Duration {
    Duration::from_millis((est_ms as u64 * 3 / 2 + 1500).clamp(3000, 40_000))
}

fn looks_like_error(r: &str) -> bool {
    let l = r.trim_start_matches('(').to_lowercase();
    l.starts_with("err") || l.starts_with("??") || l.starts_with("unknown") || l.starts_with("can't") || l == "null"
}

/// A node identified from a key prefix.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub name: String,
    pub kind: u8,
    pub pubkey: [u8; 32],
    /// How many plausible nodes share the prefix (1 = unambiguous).
    pub candidates: usize,
    /// Found in the online directory rather than the contact list.
    pub from_directory: bool,
    pub last_advert: u32,
    pub lat: f32,
    pub lon: f32,
}

/// A trace or path discovery laid out for a map: points from us, through the relays and the
/// node, and back to us.
#[derive(Clone, Debug)]
pub struct PathMap {
    pub title: &'static str,
    pub points: Vec<PathPoint>,
    /// Index of the node itself in `points`.
    pub target: usize,
}

#[derive(Clone, Debug)]
pub struct PathPoint {
    pub name: String,
    pub hash: Vec<u8>,
    pub pos: Option<(f64, f64)>,
    /// How well this point heard the previous one (traces only).
    pub snr: Option<f32>,
    /// Several nodes share the hash; this is the likeliest.
    pub unsure: bool,
}

/// Kinds of binary request sent to repeaters.
pub const BIN_NEIGHBOURS: u8 = 1;
pub const BIN_OWNER: u8 = 2;
pub const BIN_ACL: u8 = 3;

struct TraceReq {
    pk: [u8; 32],
    ping: bool,
    sent: Instant,
}

#[derive(PartialEq, Clone, Debug)]
pub enum Conn {
    Disconnected,
    Connecting(String),
    Connected,
}

/// What a queued command's reply means to us.
#[derive(Debug, Clone)]
enum Expect {
    Quiet,
    Label(String),
    DeviceInfo,
    SelfInfo,
    Contacts,
    OneContact,
    Channel(u8),
    Sync,
    Batt,
    Dm(ChatKey, u64),
    ChannelMsg(ChatKey, u64),
    Login([u8; 32]),
    Remote([u8; 32]),
    Trace([u8; 32]),
    Export(String),
    Stats(u8),
    Reload(String),
    DeviceRefresh,
    AutoAdd,
    Tuning,
    Scope,
    CustomVars,
    RepeatFreqs,
    DeviceTime,
    PrivateKey,
    SelfTelemetry,
    Cli,
    AdvertPath([u8; 32]),
    Binary([u8; 32], u8),
    /// SELF_INFO right after connecting: also decides how to sync contacts.
    ConnectSelfInfo,
    /// A remote command-line message was queued by the radio (its reply gives a time estimate).
    CliSent([u8; 32]),
}

struct Cmd {
    frame: Vec<u8>,
    expect: Expect,
}

pub struct LogLine {
    pub t: u64,
    pub text: String,
}

const CMD_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_ATTEMPTS: u8 = 3;

pub struct App {
    // link
    link: Option<Link>,
    link_gen: u64,
    events: Receiver<(u64, LinkEvent)>,
    events_tx: std::sync::mpsc::Sender<(u64, LinkEvent)>,
    wake: Arc<dyn Fn() + Send + Sync>,
    pub conn: Conn,
    pub target: Option<Target>,
    queue: VecDeque<Cmd>,
    inflight: Option<(Expect, Instant)>,
    syncing: bool,
    last_poll: Instant,

    // device model
    pub device: Option<DeviceInfo>,
    pub me: Option<SelfInfo>,
    pub batt: Option<(u16, u32, u32)>,
    pub contacts: Vec<Contact>,
    pub channels: Vec<Channel>,
    pub chats: HashMap<ChatKey, Chat>,
    pub remotes: HashMap<[u8; 32], Remote>,
    pub stats: [Vec<(String, String)>; 3],
    store: Option<Store>,
    next_id: u64,
    awaiting_ack: Vec<(ChatKey, u64)>,
    traces: HashMap<u32, TraceReq>,
    binary_pending: HashMap<u32, ([u8; 32], u8)>,
    cli_queue: HashMap<[u8; 32], VecDeque<CliJob>>,
    cli_inflight: HashMap<[u8; 32], CliInflight>,
    cli_counter: u8,
    /// Tags of recently cancelled commands, so late replies don't spill into the chat.
    cli_cancelled: HashMap<[u8; 32], VecDeque<String>>,

    // optional device settings (None = not reported by this firmware)
    pub autoadd: Option<(u8, u8)>,
    pub tuning: Option<(u32, u32)>,
    pub default_scope: Option<Option<(String, [u8; 16])>>,
    pub custom_vars: Vec<(String, String)>,
    pub repeat_freqs: Vec<(u32, u32)>,
    /// (radio clock, local clock) when last read.
    pub device_clock: Option<(u32, u64)>,
    pub self_telemetry: Vec<(String, String)>,
    pub private_key: Option<Vec<u8>>,
    pub cli_log: VecDeque<String>,
    /// Nodes heard advertising that the radio did not add as contacts.
    pub discovered: Vec<Contact>,
    /// Set when a message arrives; the UI clears it after alerting the user.
    pub attention: bool,

    // log + notices
    pub log: VecDeque<LogLine>,
    pub rx_log: VecDeque<LogLine>,
    pub toasts: VecDeque<(String, Instant)>,
    pub settings: Settings,
    pub passwords: Passwords,
    /// Optional online node directory (official MeshCore map), if enabled and loaded.
    pub directory: Option<crate::directory::Directory>,
    /// Directory download in progress / last error.
    pub dir_status: Option<String>,
    dir_job: Option<Arc<std::sync::Mutex<Option<Result<crate::directory::Directory, String>>>>>,
    /// Login attempts awaiting a reply: (password used, remember it on success).
    /// Remote requests waiting their turn, and the one awaiting a reply.
    remote_queue: VecDeque<RemoteJob>,
    remote_inflight: Option<RemoteJob>,
    /// Contacts whose direct messages are dropped.
    pub blocked_keys: Vec<[u8; 32]>,
    /// Sender names whose channel / room-server posts are dropped.
    pub blocked_names: Vec<String>,
    pub selected: Option<ChatKey>,
    /// Text placed here should be copied to the clipboard by the UI.
    pub clipboard: Option<String>,
    /// Automatic reconnection after the link dropped: next attempt time and attempt number.
    reconnect: Option<(Instant, u32)>,
    /// Messages written while reconnecting, sent when the link is back.
    outbox: Vec<(ChatKey, u64)>,
    /// Latest contact `lastmod` received, so reconnects fetch only changed contacts.
    contacts_since: u32,
    /// Software updates (GitHub releases).
    pub update: UpdateState,
    /// Recently overheard packets (time, SNR, raw bytes), to find the routes of incoming messages.
    recent_rx: VecDeque<(u64, f32, Vec<u8>)>,
}

/// Update check / install state, shared with background threads.
#[derive(Default)]
pub struct UpdateState {
    pub checking: bool,
    /// Latest release found by the last check.
    pub latest: Option<crate::update::Release>,
    pub error: Option<String>,
    /// Progress text while downloading/installing.
    pub progress: Option<String>,
    /// Install finished: what to do next.
    pub finished: Option<crate::update::Finish>,
    pub install: Option<crate::update::Install>,
    job_check: Option<Arc<std::sync::Mutex<Option<Result<crate::update::Release, String>>>>>,
    job_install: Option<Arc<std::sync::Mutex<(Option<String>, Option<Result<crate::update::Finish, String>>)>>>,
}

impl UpdateState {
    /// A newer version than this one is available.
    pub fn available(&self) -> Option<&crate::update::Release> {
        self.latest.as_ref().filter(|r| r.version > crate::update::current_version())
    }
}

/// Delays between reconnection attempts.
const RECONNECT_DELAYS: [u64; 5] = [2, 5, 10, 20, 30];

impl App {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> App {
        let mut app = App::build(wake);
        app.blocked_keys = app
            .settings
            .get("blocked_keys")
            .unwrap_or("")
            .split(',')
            .filter_map(|h| util::unhex(h)?.try_into().ok())
            .collect();
        app.blocked_names = app.settings.get("blocked_names").unwrap_or("").split('\n').filter(|n| !n.is_empty()).map(str::to_string).collect();
        // (Unit tests never touch the network.)
        if app.directory_enabled() && !cfg!(test) {
            app.directory = crate::directory::Directory::load();
            app.refresh_directory_if_stale();
        }
        crate::update::clean_up_after_update();
        app.update.install = Some(crate::update::detect());
        let daily = app.settings.get("update_auto") == Some("1");
        let last = app.settings.get("update_last_check").and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
        if daily && now().saturating_sub(last) > 24 * 3600 {
            app.check_for_updates();
        }
        app
    }

    // ------------------------------------------------------------ software updates

    pub fn check_for_updates(&mut self) {
        if self.update.checking {
            return;
        }
        self.update.checking = true;
        self.update.error = None;
        self.settings.set("update_last_check", &now().to_string());
        let slot = Arc::new(std::sync::Mutex::new(None));
        let (s2, wake) = (slot.clone(), self.wake.clone());
        std::thread::spawn(move || {
            *s2.lock().unwrap() = Some(crate::update::latest());
            wake();
        });
        self.update.job_check = Some(slot);
    }

    pub fn install_update(&mut self) {
        let (Some(rel), Some(inst)) = (self.update.available().cloned(), self.update.install.clone()) else { return };
        if self.update.job_install.is_some() {
            return;
        }
        self.update.error = None;
        self.update.progress = Some("Starting…".into());
        let slot = Arc::new(std::sync::Mutex::new((None, None)));
        let (s2, wake) = (slot.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let s3 = s2.clone();
            let w2 = wake.clone();
            let progress = move |p: &str| {
                s3.lock().unwrap().0 = Some(p.to_string());
                w2();
            };
            let r = crate::update::install(&inst, &rel, &progress);
            s2.lock().unwrap().1 = Some(r);
            wake();
        });
        self.update.job_install = Some(slot);
    }

    fn poll_update(&mut self) {
        let checked = self.update.job_check.as_ref().and_then(|slot| slot.lock().unwrap().take());
        if let Some(r) = checked {
            {
                self.update.job_check = None;
                self.update.checking = false;
                match r {
                    Ok(rel) => {
                        if rel.version > crate::update::current_version() {
                            self.note(format!("Update available: {}", rel.tag));
                        }
                        self.update.latest = Some(rel);
                    }
                    Err(e) => self.update.error = Some(format!("Couldn't check for updates: {e}")),
                }
            }
        }
        if let Some(slot) = &self.update.job_install {
            let mut g = slot.lock().unwrap();
            if let Some(p) = g.0.take() {
                self.update.progress = Some(p);
            }
            if let Some(r) = g.1.take() {
                drop(g);
                self.update.job_install = None;
                self.update.progress = None;
                match r {
                    Ok(f) => self.update.finished = Some(f),
                    Err(e) => self.update.error = Some(format!("Update failed: {e}")),
                }
            }
        }
    }

    // ------------------------------------------------------------ online node directory

    /// On unless the user has switched it off.
    pub fn directory_enabled(&self) -> bool {
        self.settings.get("directory") != Some("0")
    }

    pub fn set_directory_enabled(&mut self, on: bool) {
        self.settings.set("directory", if on { "1" } else { "0" });
        if on {
            if self.directory.is_none() {
                self.directory = crate::directory::Directory::load();
            }
            self.refresh_directory_if_stale();
        } else {
            self.directory = None; // free the memory
            self.dir_status = None;
        }
    }

    fn refresh_directory_if_stale(&mut self) {
        let stale = self.directory.as_ref().map(|d| now().saturating_sub(d.fetched) > 24 * 3600).unwrap_or(true);
        if stale {
            self.update_directory();
        }
    }

    /// Download the directory in the background.
    pub fn update_directory(&mut self) {
        if self.dir_job.is_some() {
            return;
        }
        if self.settings.get("directory_notice").is_none() {
            // First download (the feature is on by default): say what is happening and how to stop it.
            self.settings.set("directory_notice", "1");
            self.toast("Downloading the public MeshCore node list (about 20 MB, from map.meshcore.io) to name unknown nodes. You can switch this off in Settings › Node.".into());
        }
        let slot = Arc::new(std::sync::Mutex::new(None));
        let (s2, wake) = (slot.clone(), self.wake.clone());
        self.dir_status = Some("Downloading the node directory…".into());
        std::thread::Builder::new()
            .name("directory".into())
            .spawn(move || {
                let r = crate::directory::download();
                *s2.lock().unwrap() = Some(r);
                wake();
            })
            .expect("spawn directory thread");
        self.dir_job = Some(slot);
    }

    fn poll_directory(&mut self) {
        let Some(slot) = &self.dir_job else { return };
        let Some(result) = slot.lock().unwrap().take() else { return };
        self.dir_job = None;
        match result {
            Ok(d) => {
                self.note(format!("Node directory updated: {} nodes", d.nodes.len()));
                self.dir_status = None;
                if self.directory_enabled() {
                    self.directory = Some(d);
                }
            }
            Err(e) => {
                self.note(format!("Node directory: {e}"));
                self.dir_status = Some(format!("Update failed: {e}"));
            }
        }
    }

    /// Identify a node from a key prefix: contacts first, then the online directory.
    /// `relay` prefers repeaters (only they forward packets).
    pub fn resolve(&self, prefix: &[u8], relay: bool) -> Option<Resolved> {
        if prefix.is_empty() {
            return None;
        }
        let mut m: Vec<&Contact> = self.contacts.iter().filter(|c| c.pubkey.starts_with(prefix)).collect();
        if relay && m.iter().any(|c| c.kind == proto::ADV_REPEATER) {
            m.retain(|c| c.kind == proto::ADV_REPEATER);
        }
        m.sort_by_key(|c| (c.kind != proto::ADV_REPEATER, std::cmp::Reverse(c.heard())));
        if let Some(c) = m.first() {
            return Some(Resolved { name: c.name.clone(), kind: c.kind, pubkey: c.pubkey, candidates: m.len(), from_directory: false, last_advert: c.heard() as u32, lat: c.lat as f32, lon: c.lon as f32 });
        }
        let dir = self.directory.as_ref()?;
        let mut v: Vec<&crate::directory::DirNode> = dir.matches(prefix).iter().collect();
        if v.is_empty() {
            return None;
        }
        // Narrow down short (ambiguous) prefixes: repeaters, same radio settings as ours, nearby.
        if relay && v.iter().any(|n| n.kind == proto::ADV_REPEATER) {
            v.retain(|n| n.kind == proto::ADV_REPEATER);
        }
        if let Some(me) = &self.me {
            let same = |n: &&crate::directory::DirNode| n.freq_khz != 0 && n.freq_khz.abs_diff(me.freq_khz) <= 25 && n.bw_hz == me.bw_hz && n.sf == me.sf;
            if v.iter().any(same) {
                v.retain(same);
            }
            if me.lat != 0.0 || me.lon != 0.0 {
                let dist = |n: &crate::directory::DirNode| crate::directory::distance_km(me.lat, me.lon, n.lat as f64, n.lon as f64);
                if v.iter().any(|n| dist(n) < 300.0) {
                    v.retain(|n| dist(n) < 300.0);
                }
                v.sort_by(|a, b| dist(a).total_cmp(&dist(b)));
            } else {
                v.sort_by_key(|n| std::cmp::Reverse(n.last_advert));
            }
        }
        let n = v[0];
        Some(Resolved { name: n.name.clone(), kind: n.kind, pubkey: n.pubkey, candidates: v.len(), from_directory: true, last_advert: n.last_advert, lat: n.lat, lon: n.lon })
    }

    /// Where a node is: its own advert (as a contact) if it gave a location, otherwise the
    /// node directory's. The flag is true when the location came from the directory.
    pub fn node_position(&self, pk: &[u8; 32]) -> Option<((f64, f64), bool)> {
        if let Some(c) = self.contact(pk).filter(|c| c.lat != 0.0 || c.lon != 0.0) {
            return Some(((c.lat, c.lon), false));
        }
        let n = self.directory.as_ref()?.get(pk)?;
        (n.lat != 0.0 || n.lon != 0.0).then_some(((n.lat as f64, n.lon as f64), true))
    }

    /// A channel author's likely position from the public map: a located node with the same
    /// name, or failing that, one whose name differs only in a short last part ("Ann/Town/0" and
    /// "Ann/Town/s", often one person's two devices). Only if all such nodes are close together.
    /// Returns (position, the map's name for it, same name?).
    pub fn locate_by_name(&self, name: &str) -> Option<((f64, f64), String, bool)> {
        fn stem(s: &str) -> String {
            let s = s.trim().to_lowercase();
            match s.rfind(['/', '-', '_', ' ', '.']) {
                Some(i) if i > 0 && s.len() - i - 1 <= 2 => s[..i].trim_end().to_string(),
                _ => s,
            }
        }
        let dir = self.directory.as_ref()?;
        let want = name.trim().to_lowercase();
        if want.chars().count() < 4 {
            return None;
        }
        let located = |n: &&crate::directory::DirNode| n.lat != 0.0 || n.lon != 0.0;
        let pick = |m: Vec<&crate::directory::DirNode>| -> Option<((f64, f64), String)> {
            let first = m.first()?;
            let (la, lo) = (first.lat as f64, first.lon as f64);
            // Several matches: only usable if they agree.
            m.iter().all(|n| crate::directory::distance_km(la, lo, n.lat as f64, n.lon as f64) < 30.0).then(|| ((la, lo), first.name.clone()))
        };
        let same: Vec<_> = dir.nodes.iter().filter(located).filter(|n| n.name.trim().to_lowercase() == want).collect();
        if !same.is_empty() {
            return pick(same).map(|(p, n)| (p, n, true));
        }
        let st = stem(name);
        if st.chars().count() < 4 {
            return None;
        }
        let similar: Vec<_> = dir.nodes.iter().filter(located).filter(|n| stem(&n.name) == st).collect();
        pick(similar).map(|(p, n)| (p, n, false))
    }

    /// Add a node found in the directory to the radio's contacts.
    pub fn add_from_directory(&mut self, pk: [u8; 32]) {
        let Some(n) = self.directory.as_ref().and_then(|d| d.get(&pk)).cloned() else { return };
        let c = Contact {
            pubkey: n.pubkey,
            kind: n.kind,
            flags: 0,
            out_path_len: proto::OUT_PATH_UNKNOWN,
            out_path: [0; 64],
            name: n.name.clone(),
            last_advert: n.last_advert,
            lat: n.lat as f64,
            lon: n.lon as f64,
            lastmod: 0,
        };
        self.push(proto::update_contact(&c), Expect::Label(format!("{} added to contacts", n.name)));
        self.push(proto::with_key(proto::CMD_GET_CONTACT_BY_KEY, &pk), Expect::OneContact);
    }

    fn build(wake: Arc<dyn Fn() + Send + Sync>) -> App {
        let (events_tx, events) = channel();
        App {
            link: None,
            link_gen: 0,
            events,
            events_tx,
            wake,
            conn: Conn::Disconnected,
            target: None,
            queue: VecDeque::new(),
            inflight: None,
            syncing: false,
            last_poll: Instant::now(),
            device: None,
            me: None,
            batt: None,
            contacts: Vec::new(),
            channels: Vec::new(),
            chats: HashMap::new(),
            remotes: HashMap::new(),
            stats: Default::default(),
            store: None,
            next_id: 1,
            awaiting_ack: Vec::new(),
            traces: HashMap::new(),
            binary_pending: HashMap::new(),
            cli_queue: HashMap::new(),
            cli_inflight: HashMap::new(),
            cli_counter: 0,
            cli_cancelled: HashMap::new(),
            autoadd: None,
            tuning: None,
            default_scope: None,
            custom_vars: Vec::new(),
            repeat_freqs: Vec::new(),
            device_clock: None,
            self_telemetry: Vec::new(),
            private_key: None,
            cli_log: VecDeque::new(),
            discovered: Vec::new(),
            attention: false,
            log: VecDeque::new(),
            rx_log: VecDeque::new(),
            toasts: VecDeque::new(),
            settings: Settings::load(),
            passwords: Passwords::load(),
            directory: None,
            dir_status: None,
            dir_job: None,
            remote_queue: VecDeque::new(),
            remote_inflight: None,
            blocked_keys: Vec::new(),
            blocked_names: Vec::new(),
            selected: None,
            clipboard: None,
            reconnect: None,
            outbox: Vec::new(),
            contacts_since: 0,
            recent_rx: VecDeque::new(),
            update: UpdateState::default(),
        }
    }

    // ------------------------------------------------------------ connection

    /// Connect at the user's request (stops any automatic reconnection; unsent messages are kept).
    pub fn connect(&mut self, t: Target) {
        self.reconnect = None;
        self.close_link();
        self.open_link(t);
    }

    fn open_link(&mut self, t: Target) {
        self.link = None;
        self.link_gen += 1;
        let gen = self.link_gen;
        let tx = self.events_tx.clone();
        let wake = self.wake.clone();
        let notify: Notify = Arc::new(move |e| {
            let _ = tx.send((gen, e));
            wake();
        });
        self.note(format!("Connecting to {}", t.label()));
        self.conn = Conn::Connecting("Starting…".into());
        self.link = Some(Link::open(t.clone(), notify));
        self.target = Some(t);
    }

    /// Disconnect at the user's request (also stops automatic reconnection).
    pub fn disconnect(&mut self) {
        if self.link.is_some() {
            self.note("Disconnected".into());
        }
        if self.reconnect.take().is_some() {
            self.note("Stopped reconnecting".into());
        }
        self.close_link();
        self.fail_outbox();
    }

    /// Close the link deliberately; its late events are ignored (no automatic reconnection).
    fn close_link(&mut self) {
        self.link = None;
        self.link_gen += 1;
        self.cli_queue.clear();
        self.cli_inflight.clear();
        self.conn = Conn::Disconnected;
        self.queue.clear();
        self.inflight = None;
        self.syncing = false;
    }

    pub fn keep_connected(&self) -> bool {
        self.settings.get("keep_connected") != Some("0")
    }

    /// (attempt number, seconds until the next attempt or None while it is being tried).
    pub fn reconnect_status(&self) -> Option<(u32, Option<u64>)> {
        let (at, n) = self.reconnect?;
        let wait = at.saturating_duration_since(Instant::now());
        Some((n + 1, if self.link.is_some() { None } else { Some(wait.as_secs() + 1) }))
    }

    pub fn reconnect_now(&mut self) {
        if let Some((_, n)) = self.reconnect {
            self.reconnect = Some((Instant::now(), n));
        }
    }

    /// True while a message written now would be sent once the link is (back) up.
    pub fn can_queue_messages(&self) -> bool {
        self.connected() || self.reconnect.is_some() || matches!(self.conn, Conn::Connecting(_))
    }

    fn fail_outbox(&mut self) {
        for (k, id) in std::mem::take(&mut self.outbox) {
            self.set_status(k, id, Status::Failed);
        }
    }

    /// Send messages written while the link was down.
    fn flush_outbox(&mut self) {
        for (key, id) in std::mem::take(&mut self.outbox) {
            let Some(m) = self.msg_ref(key, id).cloned() else { continue };
            match self.frame_for(key, &m.text, m.ts, m.txt_type) {
                Some(f) => {
                    let expect = if matches!(key, ChatKey::Channel(_)) { Expect::ChannelMsg(key, id) } else { Expect::Dm(key, id) };
                    self.push(f, expect);
                }
                None => self.set_status(key, id, Status::Failed),
            }
        }
    }

    pub fn connected(&self) -> bool {
        self.conn == Conn::Connected
    }

    fn on_connected(&mut self) {
        self.conn = Conn::Connected;
        if let Some((_, n)) = self.reconnect.take() {
            self.note(format!("Reconnected (attempt {})", n + 1));
            self.toast("Reconnected to the radio".into());
        } else {
            self.note("Link up, querying device".into());
        }
        self.push(proto::device_query(), Expect::DeviceInfo);
        self.push(proto::app_start(), Expect::ConnectSelfInfo);
        self.push(proto::set_time(now() as u32), Expect::Quiet);
        self.push(proto::simple(proto::CMD_GET_BATT_AND_STORAGE), Expect::Batt);
        // Channels are requested once DEVICE_INFO says how many there are; contacts once
        // SELF_INFO says whether this is the same radio as before.
    }

    // ------------------------------------------------------------ command queue

    fn push(&mut self, frame: Vec<u8>, expect: Expect) {
        if self.link.is_some() {
            self.queue.push_back(Cmd { frame, expect });
        }
    }

    fn pump(&mut self) {
        if !self.connected() {
            return;
        }
        if let Some((e, t)) = &self.inflight {
            if t.elapsed() < CMD_TIMEOUT {
                return;
            }
            let e = format!("{e:?}");
            self.note(format!("No reply to command ({e}), continuing"));
            if e == "Sync" {
                self.syncing = false;
            }
            self.inflight = None;
        }
        if let Some(c) = self.queue.pop_front() {
            if let Some(l) = &self.link {
                l.send(c.frame);
            }
            // Every queued command gets exactly one reply (or a contact stream).
            self.inflight = Some((c.expect, Instant::now()));
        }
    }

    /// Called every UI frame: process link events, timers and the queue.
    pub fn tick(&mut self) {
        while let Ok((gen, ev)) = self.events.try_recv() {
            if gen != self.link_gen {
                continue;
            }
            match ev {
                LinkEvent::Status(s) => {
                    if let Conn::Connecting(_) = self.conn {
                        self.conn = Conn::Connecting(s.clone());
                    }
                    self.note(s);
                }
                LinkEvent::Connected => self.on_connected(),
                LinkEvent::Frame(f) => self.on_frame(&f),
                LinkEvent::Closed(err) => {
                    let was_up = self.conn == Conn::Connected;
                    self.link = None;
                    if self.keep_connected() && self.target.is_some() {
                        let n = self.reconnect.map(|(_, n)| n + 1).unwrap_or(0);
                        let delay = RECONNECT_DELAYS[(n as usize).min(RECONNECT_DELAYS.len() - 1)];
                        self.reconnect = Some((Instant::now() + Duration::from_secs(delay), n));
                        if n > 0 && !was_up {
                            self.note(format!("Reconnect attempt {n} failed: {}", err.as_deref().unwrap_or("closed")));
                        }
                    }
                    self.cli_queue.clear();
                    self.cli_inflight.clear();
                    // Remote requests die with the connection.
                    let pks: Vec<[u8; 32]> = self.remote_queue.drain(..).map(|j| j.pk).chain(self.remote_inflight.take().map(|j| j.pk)).collect();
                    for pk in pks {
                        let r = self.remote(pk);
                        r.busy = None;
                        r.attempt = (0, 0);
                    }
                    self.conn = Conn::Disconnected;
                    self.queue.clear();
                    self.inflight = None;
                    self.syncing = false;
                    if was_up || self.reconnect.map(|(_, n)| n == 0).unwrap_or(true) {
                        let why = err.as_deref().unwrap_or("closed");
                        self.note(format!("Connection closed: {why}"));
                        let more = if self.reconnect.is_some() { " – reconnecting" } else { "" };
                        self.toast(format!("Connection lost: {why}{more}"));
                    }
                }
            }
        }
        if let (Some((at, _)), None, Some(t)) = (self.reconnect, &self.link, self.target.clone()) {
            if Instant::now() >= at {
                self.open_link(t);
            }
        }
        self.check_acks();
        self.pump_remote();
        self.pump_cli();
        self.poll_directory();
        self.poll_update();
        if self.connected() && self.last_poll.elapsed() > Duration::from_secs(60) {
            self.last_poll = Instant::now();
            self.push(proto::simple(proto::CMD_GET_BATT_AND_STORAGE), Expect::Batt);
            if !self.syncing {
                self.syncing = true;
                self.push(proto::simple(proto::CMD_SYNC_NEXT_MESSAGE), Expect::Sync);
            }
        }
        self.pump();
        while self.toasts.front().map(|t| t.1.elapsed() > Duration::from_secs(6)).unwrap_or(false) {
            self.toasts.pop_front();
        }
    }

    // ------------------------------------------------------------ incoming frames

    fn on_frame(&mut self, f: &[u8]) {
        let Some(&code) = f.first() else { return };
        let Some(frame) = proto::parse(f) else {
            self.note(format!("Malformed frame code {code}: {}", hex(f)));
            return;
        };
        if Frame::is_push(code) {
            if let (Frame::Telemetry { prefix, data }, Some((Expect::SelfTelemetry, _))) = (&frame, &self.inflight) {
                if self.me.as_ref().map(|m| m.pubkey.starts_with(prefix)).unwrap_or(false) {
                    self.self_telemetry = proto::decode_lpp(data);
                    self.inflight = None;
                    return;
                }
            }
            self.on_push(frame);
            return;
        }
        // Contact streaming does not complete the in-flight command until END.
        if let (Frame::Contact(c), Some((Expect::Contacts, t))) = (&frame, &mut self.inflight) {
            *t = Instant::now();
            let c = c.clone();
            self.upsert_contact(c);
            return;
        }
        if let (Frame::ContactsStart, Some((Expect::Contacts, _))) = (&frame, &self.inflight) {
            return;
        }
        let expect = self.inflight.take().map(|e| e.0).unwrap_or(Expect::Quiet);
        self.on_reply(expect, frame);
    }

    fn on_reply(&mut self, expect: Expect, frame: Frame) {
        if let Frame::Err(code) = frame {
            self.on_error(expect, code);
            return;
        }
        if let Frame::Disabled = frame {
            self.toast("That feature is disabled in the radio firmware".into());
            return;
        }
        match (expect, frame) {
            (Expect::DeviceInfo, Frame::DeviceInfo(d)) => {
                self.note(format!("Device: {} {} ({}), protocol v{}", d.model, d.version, d.build_date, d.fw_ver));
                for i in 0..d.max_channels.max(1) {
                    self.push(proto::get_channel(i), Expect::Channel(i));
                }
                // Optional settings; older firmware answers "unsupported", which is ignored.
                self.push(proto::simple(proto::CMD_GET_AUTOADD_CONFIG), Expect::AutoAdd);
                self.push(proto::simple(proto::CMD_GET_TUNING_PARAMS), Expect::Tuning);
                self.push(proto::simple(proto::CMD_GET_DEFAULT_FLOOD_SCOPE), Expect::Scope);
                self.push(proto::simple(proto::CMD_GET_CUSTOM_VARS), Expect::CustomVars);
                if d.repeat.is_some() {
                    self.push(proto::simple(proto::CMD_GET_ALLOWED_REPEAT_FREQ), Expect::RepeatFreqs);
                }
                self.push(proto::simple(proto::CMD_GET_DEVICE_TIME), Expect::DeviceTime);
                // Messages are synced after channels are known so they can be attributed.
                self.syncing = true;
                self.push(proto::simple(proto::CMD_SYNC_NEXT_MESSAGE), Expect::Sync);
                self.device = Some(d);
            }
            (Expect::ConnectSelfInfo, Frame::SelfInfo(s)) => {
                let same = self.me.as_ref().map(|m| m.pubkey) == Some(s.pubkey) && !self.contacts.is_empty();
                if !same {
                    // A different radio (or first connection): start from scratch.
                    self.contacts.clear();
                    self.remotes.clear();
                    self.discovered.clear();
                    self.contacts_since = 0;
                    self.fail_outbox();
                }
                let since = if same { self.contacts_since } else { 0 };
                // Contacts go first so that synced messages can be attributed to them.
                self.queue.push_front(Cmd { frame: proto::get_contacts(since), expect: Expect::Contacts });
                self.on_reply(Expect::SelfInfo, Frame::SelfInfo(s));
                if same {
                    self.flush_outbox();
                }
            }
            (Expect::SelfInfo, Frame::SelfInfo(s)) => {
                if self.me.as_ref().map(|m| m.pubkey) != Some(s.pubkey) {
                    let (store, hist, next) = Store::open(&s.pubkey);
                    self.store = Some(store);
                    self.chats = hist.into_iter().map(|(k, msgs)| (k, Chat { msgs, unread: 0 })).collect();
                    self.next_id = next;
                    self.selected = None;
                }
                self.me = Some(s);
            }
            (Expect::Reload(label), Frame::Ok) => {
                self.toast(format!("{label}: saved"));
                self.push(proto::app_start(), Expect::SelfInfo);
            }
            (Expect::Label(l), Frame::Ok) => self.toast(format!("{l}: done")),
            (Expect::Contacts, Frame::EndOfContacts(latest)) => {
                self.contacts_since = self.contacts_since.max(latest);
                self.note(format!("{} contacts", self.contacts.len()));
            }
            (Expect::OneContact, Frame::Contact(c)) => self.upsert_contact(c),
            (Expect::Channel(i), Frame::ChannelInfo { idx, name, secret }) => {
                let _ = i;
                self.channels.retain(|c| c.idx != idx);
                if !name.is_empty() || secret != [0; 16] {
                    self.channels.push(Channel { idx, name, secret });
                    self.channels.sort_by_key(|c| c.idx);
                }
            }
            (Expect::Sync, Frame::Msg(m)) => {
                self.on_message(m);
                self.push(proto::simple(proto::CMD_SYNC_NEXT_MESSAGE), Expect::Sync);
            }
            (Expect::Sync, Frame::ChannelData) => {
                self.push(proto::simple(proto::CMD_SYNC_NEXT_MESSAGE), Expect::Sync);
            }
            (Expect::Sync, Frame::NoMoreMessages) => self.syncing = false,
            (Expect::Batt, Frame::Batt { mv, used_kb, total_kb }) => self.batt = Some((mv, used_kb, total_kb)),
            (Expect::Dm(key, id), Frame::Sent { flood, tag, timeout_ms }) => {
                let wait = Duration::from_millis((timeout_ms as u64).max(4000) * 3 / 2);
                let mut track = false;
                if let Some(m) = self.msg_mut(key, id) {
                    m.ack = tag;
                    m.status = Status::Sent;
                    if tag != 0 {
                        m.deadline = Some(Instant::now() + wait);
                        track = true;
                    }
                }
                if track && !self.awaiting_ack.contains(&(key, id)) {
                    self.awaiting_ack.push((key, id));
                }
                if flood {
                    self.note("Message sent by flood routing".into());
                }
            }
            (Expect::ChannelMsg(key, id), Frame::Ok) => self.set_status(key, id, Status::Sent),
            (Expect::Login(pk), Frame::Sent { timeout_ms, flood, .. }) | (Expect::Remote(pk), Frame::Sent { timeout_ms, flood, .. }) => {
                self.remote_sent(pk, timeout_ms, flood);
            }
            (Expect::Trace(pk), Frame::Sent { tag, timeout_ms, flood }) => {
                self.remote_sent(pk, timeout_ms, flood);
                let ping = self.traces.get(&tag).map(|t| t.ping).unwrap_or(false);
                if let Some(t) = self.traces.get_mut(&tag) {
                    t.sent = Instant::now(); // round-trip time is measured from here
                }
                self.remote(pk).busy = Some(if ping { "Pinging…" } else { "Tracing…" });
            }
            (Expect::DeviceRefresh, Frame::DeviceInfo(d)) => self.device = Some(d),
            (Expect::AutoAdd, Frame::AutoAdd { config, max_hops }) => self.autoadd = Some((config, max_hops)),
            (Expect::Tuning, Frame::Tuning { rx_delay, airtime }) => self.tuning = Some((rx_delay, airtime)),
            (Expect::Scope, Frame::DefaultScope(sc)) => self.default_scope = Some(sc),
            (Expect::CustomVars, Frame::CustomVars(text)) => {
                self.custom_vars = text
                    .split(',')
                    .filter_map(|kv| kv.split_once(':'))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .filter(|(k, _)| !k.is_empty())
                    .collect();
            }
            (Expect::RepeatFreqs, Frame::RepeatFreqs(v)) => self.repeat_freqs = v,
            (Expect::DeviceTime, Frame::CurrTime(t)) => self.device_clock = Some((t, now())),
            (Expect::PrivateKey, Frame::PrivateKey(k)) => self.private_key = Some(k),
            (Expect::Cli, Frame::CliReply(t)) => {
                for line in t.lines() {
                    self.cli_log.push_back(line.to_string());
                }
                while self.cli_log.len() > 500 {
                    self.cli_log.pop_front();
                }
            }
            (Expect::AdvertPath(pk), Frame::AdvertPath { ts, path, hash_size }) => {
                let route = if path.is_empty() { "direct (no relays)".to_string() } else { self.describe_route(&path, hash_size) };
                self.remote(pk).advert_path = Some(format!("{route}, heard {}", util::ago(ts as u64)));
            }
            (Expect::CliSent(pk), Frame::Sent { timeout_ms, .. }) => {
                // The radio estimates the round trip for this route; the node waits ~0.6 s before replying.
                if let Some(f) = self.cli_inflight.get_mut(&pk) {
                    f.sent = Instant::now();
                    f.timeout = cli_timeout(timeout_ms);
                }
            }
            (Expect::Binary(pk, kind), Frame::Sent { tag, timeout_ms, flood }) => {
                self.remote_sent(pk, timeout_ms, flood);
                self.binary_pending.insert(tag, (pk, kind));
                self.remote(pk).busy = Some(match kind {
                    BIN_NEIGHBOURS => "Requesting neighbours…",
                    BIN_ACL => "Requesting access list…",
                    _ => "Requesting owner info…",
                });
            }
            (Expect::Export(label), Frame::ExportContact(b)) => {
                self.clipboard = Some(format!("meshcore://{}", hex(&b)));
                self.toast(format!("{label} copied to clipboard"));
            }
            (Expect::Stats(k), Frame::Stats(kind, d)) if (kind as usize) < 3 => {
                let _ = k;
                self.stats[kind as usize] = proto::decode_local_stats(kind, &d);
            }
            (Expect::Quiet, _) => {}
            (e, f) => self.note(format!("Unexpected reply {f:?} for {e:?}")),
        }
    }

    fn on_error(&mut self, expect: Expect, code: u8) {
        let why = proto::err_text(code);
        match expect {
            Expect::Quiet => {}
            Expect::Sync => self.syncing = false,
            Expect::Channel(_) => {}
            Expect::Dm(key, id) | Expect::ChannelMsg(key, id) => {
                self.set_status(key, id, Status::Failed);
                self.toast(format!("Send failed: {why}"));
            }
            // Optional settings and look-ups: older firmware simply doesn't support them.
            Expect::AutoAdd | Expect::Tuning | Expect::Scope | Expect::CustomVars | Expect::RepeatFreqs | Expect::DeviceTime | Expect::OneContact | Expect::DeviceRefresh => {}
            Expect::AdvertPath(pk) => self.remote(pk).advert_path = None,
            Expect::CliSent(pk) => {
                // The radio couldn't send it (e.g. busy): retry straight away.
                if let Some(f) = self.cli_inflight.get_mut(&pk) {
                    f.timeout = Duration::ZERO;
                }
            }
            Expect::Cli => self.toast(format!("Command failed: {why} (the local console needs firmware v1.18 or later)")),
            Expect::Login(pk) | Expect::Remote(pk) | Expect::Trace(pk) | Expect::Binary(pk, _) => {
                if self.remote_inflight.as_ref().is_some_and(|j| j.pk == pk) {
                    self.remote_inflight = None;
                }
                self.remote(pk).busy = None;
                self.toast(format!("Request failed: {why}"));
            }
            e => {
                let label = match e {
                    Expect::Label(l) | Expect::Reload(l) | Expect::Export(l) => l,
                    e => format!("{e:?}"),
                };
                self.toast(format!("{label}: {why}"));
            }
        }
    }

    fn on_push(&mut self, f: Frame) {
        // A reply from a remote node ends the request waiting for it.
        let answered = match &f {
            Frame::BinaryResponse { tag, .. } => self.binary_pending.get(tag).map(|p| p.0),
            Frame::Trace { tag, .. } => self.traces.get(tag).map(|t| t.pk),
            Frame::LoginSuccess { prefix, .. } | Frame::LoginFail { prefix } | Frame::StatusResponse { prefix, .. } | Frame::Telemetry { prefix, .. } | Frame::PathDiscovery { prefix, .. } => {
                self.contact_by_prefix(prefix).map(|c| c.pubkey)
            }
            _ => None,
        };
        self.handle_push(f);
        if let Some(pk) = answered {
            if self.remote_inflight.as_ref().is_some_and(|j| j.pk == pk) {
                self.remote_inflight = None;
                self.remote(pk).attempt = (0, 0);
            }
        }
    }

    fn handle_push(&mut self, f: Frame) {
        match f {
            Frame::MsgWaiting => {
                if !self.syncing {
                    self.syncing = true;
                    self.push(proto::simple(proto::CMD_SYNC_NEXT_MESSAGE), Expect::Sync);
                }
            }
            Frame::SendConfirmed { ack, rtt_ms } => {
                if let Some(pos) = self.awaiting_ack.iter().position(|(k, id)| self.msg_ref(*k, *id).map(|m| m.ack == ack).unwrap_or(false)) {
                    let (k, id) = self.awaiting_ack.remove(pos);
                    self.set_status(k, id, Status::Delivered(rtt_ms));
                }
            }
            // Heard an advert from a node the radio did NOT add (manual mode, hop limit or full list).
            Frame::NewAdvert(c) => {
                if self.contact(&c.pubkey).is_none() {
                    self.note(format!("Discovered {} ({}), not added", c.name, proto::type_name(c.kind)));
                    self.discovered.retain(|d| d.pubkey != c.pubkey);
                    self.discovered.insert(0, c);
                    self.discovered.truncate(100);
                }
            }
            // A contact was added or updated on the radio: fetch its current details.
            Frame::Advert(pk) | Frame::PathUpdated(pk) => {
                self.discovered.retain(|d| d.pubkey != pk);
                self.push(proto::with_key(proto::CMD_GET_CONTACT_BY_KEY, &pk), Expect::OneContact);
            }
            Frame::BinaryResponse { tag, data } => {
                if let Some((pk, kind)) = self.binary_pending.remove(&tag) {
                    let r = self.remote(pk);
                    r.busy = None;
                    if kind == BIN_ACL {
                        let list = data.chunks_exact(7).map(|e| (e[..6].try_into().unwrap(), e[6])).collect();
                        r.admin.acl = Some((list, now()));
                    } else if kind == BIN_NEIGHBOURS {
                        match proto::decode_neighbours(&data, 4) {
                            Some((total, list)) => r.neighbours = Some((total, list, now())),
                            None => self.toast("Could not decode the neighbour list".into()),
                        }
                    } else {
                        r.owner = Some(String::from_utf8_lossy(&data).trim_end_matches('\0').to_string());
                    }
                }
            }
            Frame::ContactDeleted(pk) => self.contacts.retain(|c| c.pubkey != pk),
            Frame::ContactsFull => self.toast("The radio's contact list is full".into()),
            Frame::LoginSuccess { admin, prefix } => {
                if let Some(pk) = self.contact_by_prefix(&prefix).map(|c| c.pubkey) {
                    let r = self.remote(pk);
                    r.logged_in = Some(admin);
                    r.busy = None;
                    let name = self.name_of(&pk);
                    self.toast(format!("Logged in to {name}{}", if admin { " (admin)" } else { "" }));
                }
            }
            Frame::LoginFail { prefix } => {
                if let Some(pk) = self.contact_by_prefix(&prefix).map(|c| c.pubkey) {
                    let r = self.remote(pk);
                    r.logged_in = None;
                    r.busy = None;
                    // An explicit refusal (rare: nodes normally ignore a wrong password). The saved
                    // password is kept; the user can forget it if it really has changed.
                    let name = self.name_of(&pk);
                    self.toast(format!("{name} refused the login"));
                }
            }
            Frame::StatusResponse { prefix, data } => {
                if let Some(pk) = self.contact_by_prefix(&prefix).map(|c| c.pubkey) {
                    let r = self.remote(pk);
                    r.status = proto::decode_status(&data);
                    r.status_at = now();
                    r.busy = None;
                }
            }
            Frame::Telemetry { prefix, data } => {
                if let Some(pk) = self.contact_by_prefix(&prefix).map(|c| c.pubkey) {
                    let r = self.remote(pk);
                    r.telemetry = proto::decode_lpp(&data);
                    r.telemetry_at = now();
                    r.busy = None;
                }
            }
            Frame::PathDiscovery { prefix, out_path, out_size, in_path, in_size } => {
                if let Some(pk) = self.contact_by_prefix(&prefix).map(|c| c.pubkey) {
                    let fmt = |p: &[u8], sz: usize| if p.is_empty() { "direct".to_string() } else { p.chunks(sz.max(1)).map(hex).collect::<Vec<_>>().join(" → ") };
                    let text = format!("Outbound: {}\nReturn: {}", fmt(&out_path, out_size), fmt(&in_path, in_size));
                    let chunks = |p: &[u8], sz: usize| p.chunks(sz.max(1)).map(|h| h.to_vec()).collect::<Vec<_>>();
                    let map = self.path_map("Path discovery", pk, chunks(&out_path, out_size), chunks(&in_path, in_size), &[], None);
                    let r = self.remote(pk);
                    r.discovery = Some(text);
                    r.path_map = Some(map);
                    r.busy = None;
                    self.push(proto::with_key(30, &pk), Expect::OneContact);
                }
            }
            Frame::Trace { tag, flags, hashes, snrs, final_snr } => {
                if let Some(t) = self.traces.remove(&tag) {
                    let pk = t.pk;
                    if t.ping {
                        let rtt = t.sent.elapsed().as_millis();
                        let sz = 1usize << (flags & 3);
                        // The repeater's own hop: first occurrence of its hash in the trace path.
                        let idx = hashes.chunks(sz).position(|h| pk.starts_with(h)).unwrap_or(0);
                        let there = snrs.get(idx).map(|v| format!("{:+.1} dB", *v as f32 / 4.0)).unwrap_or_else(|| "?".into());
                        let s = format!("{rtt} ms round trip · heard there at {there} · reply heard here at {final_snr:+.1} dB");
                        self.note(format!("Ping {}: {s}", self.name_of(&pk)));
                        let r = self.remote(pk);
                        r.ping = Some(format!("{s} ({})", util::fmt_clock(now())));
                        r.busy = None;
                        return;
                    }
                    let sz = 1usize << (flags & 3);
                    let mut s = String::from("me");
                    for (i, h) in hashes.chunks(sz).enumerate() {
                        let snr = snrs.get(i).map(|v| *v as f32 / 4.0).unwrap_or(0.0);
                        s += &format!(" → {} ({snr:+.1} dB)", hex(h));
                    }
                    s += &format!(" → me ({final_snr:+.1} dB)");
                    self.note(format!("Trace to {}: {s}", self.name_of(&pk)));
                    // The trace path is the route out, the node, then the route back reversed.
                    let all: Vec<Vec<u8>> = hashes.chunks(sz).map(|h| h.to_vec()).collect();
                    let half = all.len() / 2;
                    let out: Vec<Vec<u8>> = all[..half].to_vec();
                    let back: Vec<Vec<u8>> = all[half + 1..].to_vec();
                    let snr: Vec<f32> = snrs.iter().map(|v| *v as f32 / 4.0).collect();
                    let map = self.path_map("Trace", pk, out, back, &snr, Some(final_snr));
                    let r = self.remote(pk);
                    r.trace = Some(s);
                    r.path_map = Some(map);
                    r.busy = None;
                }
            }
            Frame::LogRx { snr, rssi, raw } => {
                self.match_repeat(&raw, snr);
                self.match_incoming(&raw, snr);
                self.recent_rx.push_back((now(), snr, raw.clone()));
                while self.recent_rx.len() > 400 || self.recent_rx.front().map(|r| now().saturating_sub(r.0) > 600).unwrap_or(false) {
                    self.recent_rx.pop_front();
                }
                let text = format!("SNR {snr:+.1} dB  RSSI {rssi} dBm  {}  {}", describe_packet(&raw), hex(&raw));
                if self.rx_log.len() >= 500 {
                    self.rx_log.pop_front();
                }
                self.rx_log.push_back(LogLine { t: now(), text });
            }
            Frame::Other(c) => self.note(format!("Unhandled push 0x{c:02x}")),
            _ => {}
        }
    }

    fn on_message(&mut self, m: proto::RxMsg) {
        let (key, author) = if let Some(idx) = m.channel {
            let Some(ch) = self.channels.iter().find(|c| c.idx == idx) else {
                self.note(format!("Message on unknown channel {idx}: {}", m.text));
                return;
            };
            (ChatKey::Channel(ch.secret), String::new())
        } else {
            let pk = match self.contact_by_prefix(&m.prefix) {
                Some(c) => c.pubkey,
                None => {
                    let mut pk = [0u8; 32];
                    pk[..6].copy_from_slice(&m.prefix);
                    pk
                }
            };
            let author = match m.author {
                Some(a) if self.me.as_ref().map(|me| me.pubkey[..4] == a).unwrap_or(false) => "me".to_string(),
                // Room posts name their author by a 4-byte key prefix: contacts, then the node directory.
                Some(a) => match self.resolve(&a, false) {
                    Some(r) if r.candidates == 1 => r.name,
                    Some(r) => format!("{}?", r.name),
                    None => hex(&a),
                },
                None => String::new(),
            };
            (ChatKey::Contact(pk), author)
        };
        if let ChatKey::Contact(pk) = key {
            if self.take_cli_reply(pk, m.txt_type, &m.text) {
                return; // a reply to the admin panel, not a chat message
            }
        }
        let (author, text) = if m.channel.is_some() {
            match m.text.split_once(": ") {
                Some((a, t)) if a.len() <= 32 => (a.to_string(), t.to_string()),
                _ => (String::new(), m.text.clone()),
            }
        } else {
            (author, m.text.clone())
        };
        if let ChatKey::Contact(pk) = key {
            if self.blocked_keys.contains(&pk) {
                self.note(format!("Dropped message from blocked contact {}", self.name_of(&pk)));
                return;
            }
        }
        if !author.is_empty() && self.blocked_names.contains(&author) {
            self.note(format!("Dropped message from blocked sender {author}"));
            return;
        }
        // Duplicate suppression (the same message can arrive via several paths).
        if let Some(chat) = self.chats.get(&key) {
            if chat.msgs.iter().rev().take(50).any(|x| !x.out && x.ts == m.timestamp && x.text == text && x.author == author) {
                return;
            }
        }
        let msg = Message {
            id: self.next_id,
            out: false,
            ts: m.timestamp,
            recv: now(),
            author,
            text,
            status: Status::Received,
            txt_type: m.txt_type,
            snr: m.snr,
            path_len: m.path_len,
            ack: 0,
            attempt: 0,
            deadline: None,
            repeats: Vec::new(),
            paths: Vec::new(),
        };
        self.next_id += 1;
        if let Some(s) = &mut self.store {
            s.add(&key, &msg);
        }
        let chat = self.chats.entry(key).or_default();
        chat.msgs.push(msg);
        if self.selected != Some(key) {
            chat.unread += 1;
        }
        self.attention = true;
        // Copies overheard before the message was fetched from the radio.
        let heard: Vec<(f32, Vec<u8>)> = self.recent_rx.iter().map(|(_, s, r)| (*s, r.clone())).collect();
        for (snr, raw) in heard {
            self.match_incoming(&raw, snr);
        }
    }

    /// Attach the route of an overheard flood packet to the incoming message it carried.
    fn match_incoming(&mut self, raw: &[u8], snr: f32) {
        let Some(p) = proto::parse_raw(raw) else { return };
        if !matches!(raw[0] & 3, 0 | 1) {
            return; // only flood packets record the route they took
        }
        let path = HeardPath { hashes: p.path.to_vec(), hash_size: p.hash_size as u8, snr };
        let t = now();
        let Some(my_hash) = self.me.as_ref().map(|m| m.pubkey[0]) else { return };
        let target = match p.payload_type {
            proto::PAYLOAD_GRP_TXT => {
                let found = self.channels.iter().find_map(|ch| proto::decrypt_group_text(p.payload, &ch.secret).map(|r| (ch.secret, r)));
                let Some((secret, (ts, text))) = found else { return };
                let key = ChatKey::Channel(secret);
                let id = self.chats.get(&key).and_then(|c| {
                    c.msgs.iter().rev().take(200).find(|m| {
                        let full = if m.author.is_empty() { m.text.clone() } else { format!("{}: {}", m.author, m.text) };
                        !m.out && m.ts == ts && full == text
                    })
                });
                id.map(|m| (key, m.id))
            }
            proto::PAYLOAD_TXT_MSG if p.payload.len() >= 2 && p.payload[0] == my_hash => {
                // Can't be decrypted: attribute to the latest message from a sender with this hash.
                let src = p.payload[1];
                self.chats
                    .iter()
                    .filter(|(k, _)| matches!(k, ChatKey::Contact(pk) if pk[0] == src))
                    .filter_map(|(k, c)| c.msgs.iter().rev().find(|m| !m.out && t.saturating_sub(m.recv) < 120).map(|m| (*k, m.id, m.recv)))
                    .max_by_key(|x| x.2)
                    .map(|(k, id, _)| (k, id))
            }
            _ => None,
        };
        let Some((key, id)) = target else { return };
        let Some(m) = self.msg_mut(key, id) else { return };
        if m.paths.iter().any(|q| q.hashes == path.hashes) {
            return;
        }
        m.paths.push(path.clone());
        if let Some(st) = &mut self.store {
            st.add_path(id, &path);
        }
    }

    /// Nodes that could own a relay hash: contacts and directory entries, preferring repeaters on
    /// our radio settings.
    /// Nodes that might own a hop's hash. `radius_km`: how far from us the hop could plausibly be.
    fn hop_candidates(&self, hash: &[u8], radius_km: f64) -> Vec<crate::route::Candidate> {
        use crate::route::Candidate;
        struct Raw {
            kind: u8,
            cand: Candidate,
            /// Last heard (unix seconds).
            heard: u64,
            /// Radio settings, if known (None for contacts: heard by our own radio, so on ours).
            radio: Option<(u32, u32, u8)>,
        }
        let pos = |la: f64, lo: f64| if la != 0.0 || lo != 0.0 { Some((la, lo)) } else { None };
        let mut v: Vec<Raw> = self
            .contacts
            .iter()
            .filter(|c| c.pubkey.starts_with(hash))
            .map(|c| Raw {
                kind: c.kind,
                cand: Candidate { name: c.name.clone(), pubkey: c.pubkey, pos: pos(c.lat, c.lon), from_directory: false },
                // The radio's own timestamp of the last advert is the more trustworthy of the two.
                heard: c.heard(),
                radio: None,
            })
            .collect();
        if let Some(dir) = &self.directory {
            for n in dir.matches(hash) {
                if !v.iter().any(|r| r.cand.pubkey == n.pubkey) {
                    v.push(Raw {
                        kind: n.kind,
                        cand: Candidate { name: n.name.clone(), pubkey: n.pubkey, pos: pos(n.lat as f64, n.lon as f64), from_directory: true },
                        heard: n.last_advert as u64,
                        radio: (n.freq_khz != 0).then_some((n.freq_khz, n.bw_hz, n.sf)),
                    });
                }
            }
        }
        // Narrow down to plausible relays, each step only if something survives it.
        fn narrow(v: &mut Vec<Raw>, keep: impl Fn(&Raw) -> bool) {
            if v.iter().any(&keep) {
                v.retain(keep);
            }
        }
        if let Some(me) = &self.me {
            narrow(&mut v, |r| r.radio.is_none_or(|(f, bw, sf)| f.abs_diff(me.freq_khz) <= 25 && bw == me.bw_hz && sf == me.sf));
        }
        // Near us, if we know where we are. Contacts with no location can't be ruled out by
        // distance; map entries with none are too vague to be worth offering.
        if let Some(me) = self.me.as_ref().filter(|m| m.lat != 0.0 || m.lon != 0.0) {
            narrow(&mut v, |r| match r.cand.pos {
                Some((la, lo)) => crate::directory::distance_km(me.lat, me.lon, la, lo) < radius_km,
                None => !r.cand.from_directory,
            });
        }
        let t = now();
        narrow(&mut v, |r| t.saturating_sub(r.heard) < 30 * 86_400);
        narrow(&mut v, |r| r.kind == proto::ADV_REPEATER);
        v.into_iter().map(|r| r.cand).collect()
    }

    /// Changes whenever something a route's solution depends on does: contacts, the node
    /// directory or our own position and radio settings.
    pub fn route_stamp(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| h = (h ^ v).wrapping_mul(0x100_0000_01b3);
        for c in &self.contacts {
            mix(u64::from_le_bytes(c.pubkey[..8].try_into().unwrap()) ^ c.lat.to_bits() ^ c.lon.to_bits().rotate_left(7) ^ c.lastmod as u64);
        }
        if let Some(d) = &self.directory {
            mix(d.fetched ^ d.nodes.len() as u64);
        }
        if let Some(me) = &self.me {
            mix(me.lat.to_bits() ^ me.lon.to_bits().rotate_left(3) ^ (me.freq_khz as u64) << 1 ^ me.sf as u64);
        }
        // Candidates depend on how recently nodes were heard: refresh hourly.
        mix(now() / 3600);
        h
    }

    /// Lay out a trace or path discovery: `out` relays from us to node `pk`, `back` relays from
    /// it to us. Shared hashes are resolved like received routes; a trace goes back the way it
    /// came, so its return is the outward route reversed when the hashes match.
    fn path_map(&self, title: &'static str, pk: [u8; 32], out: Vec<Vec<u8>>, back: Vec<Vec<u8>>, snrs: &[f32], final_snr: Option<f32>) -> PathMap {
        let me = self.me.as_ref().filter(|s| s.lat != 0.0 || s.lon != 0.0).map(|s| (s.lat, s.lon));
        let target = self.node_position(&pk).map(|p| p.0);
        // Hop i of a path from us is i + 1 links away; of a path to us, n − i.
        let solve = |hashes: &[Vec<u8>], from, to, outward: bool| {
            let n = hashes.len();
            let cands = hashes
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let links = if outward { i + 1 } else { n - i };
                    self.hop_candidates(h, (links as f64 * 60.0).clamp(100.0, 600.0))
                })
                .collect();
            crate::route::solve(hashes, cands, from, to)
        };
        let out_hops = solve(&out, me, target, true);
        let mirrored: Vec<Vec<u8>> = out.iter().rev().cloned().collect();
        let back_hops = if back == mirrored { out_hops.iter().rev().cloned().collect() } else { solve(&back, target, me, false) };
        let point = |h: &crate::route::Hop| PathPoint {
            name: h.chosen.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| hex(&h.hash)),
            hash: h.hash.clone(),
            pos: h.chosen.as_ref().and_then(|c| c.pos),
            snr: None,
            unsure: matches!(h.confidence, crate::route::Confidence::Guess(_) | crate::route::Confidence::BestFit(_)),
        };
        let mut points = vec![PathPoint { name: "you".into(), hash: Vec::new(), pos: me, snr: None, unsure: false }];
        points.extend(out_hops.iter().map(point));
        let target_idx = points.len();
        points.push(PathPoint { name: self.name_of(&pk), hash: pk[..1].to_vec(), pos: target, snr: None, unsure: false });
        points.extend(back_hops.iter().map(point));
        points.push(PathPoint { name: "you".into(), hash: Vec::new(), pos: me, snr: None, unsure: false });
        // Trace SNRs: each relay (and the node) as it heard the previous one; we heard the last.
        for (i, s) in snrs.iter().enumerate() {
            if let Some(p) = points.get_mut(i + 1) {
                p.snr = Some(*s);
            }
        }
        if let Some(p) = points.last_mut() {
            p.snr = final_snr;
        }
        PathMap { title, points, target: target_idx }
    }

    /// Name the hops of a route, resolving shared hashes geographically.
    pub fn route_hops(&self, p: &HeardPath, sender: Option<(f64, f64)>) -> Vec<crate::route::Hop> {
        let me = self.me.as_ref().filter(|s| s.lat != 0.0 || s.lon != 0.0).map(|s| (s.lat, s.lon));
        let sz = (p.hash_size as usize).max(1);
        let hashes: Vec<Vec<u8>> = p.hashes.chunks(sz).map(|h| h.to_vec()).collect();
        // A hop k links from us is at most k long links away (and at least near enough for the
        // last one to reach us): early hops of long routes may be far off, late ones can't be.
        let n = hashes.len();
        let cands = hashes.iter().enumerate().map(|(i, h)| self.hop_candidates(h, ((n - i) as f64 * 60.0).clamp(100.0, 600.0))).collect();
        crate::route::solve(&hashes, cands, sender, me)
    }

    /// Work out a route: named hops (conflicts resolved geographically) and the sender's area.
    pub fn route_view(&self, key: ChatKey, m: &Message, p: &HeardPath) -> RouteView {
        let pos = |la: f64, lo: f64| if la != 0.0 || lo != 0.0 { Some((la, lo)) } else { None };
        // The packet's sender: the contact (room posts are re-sent by the room server itself),
        // or for channels, a contact with the author's name.
        let sender_contact = match key {
            ChatKey::Contact(pk) => self.contact(&pk),
            ChatKey::Channel(_) => self.contact_by_name(&m.author),
        };
        let sender_name = match key {
            ChatKey::Contact(pk) => self.name_of(&pk),
            ChatKey::Channel(_) => if m.author.is_empty() { "sender".into() } else { m.author.clone() },
        };
        let mut sender_source = SenderSource::Unknown;
        let mut sender = sender_contact.and_then(|c| pos(c.lat, c.lon));
        if sender.is_some() {
            sender_source = SenderSource::Advert;
        } else if let (ChatKey::Channel(_), Some((p, name, exact))) = (key, self.locate_by_name(&m.author)) {
            sender = Some(p);
            sender_source = if exact { SenderSource::MapSameName(name) } else { SenderSource::MapSimilarName(name) };
        }
        let me = self.me.as_ref().and_then(|s| pos(s.lat, s.lon));
        let hops = self.route_hops(p, sender);
        let sender_area = if sender.is_some() {
            None
        } else {
            hops.first().and_then(|h| h.chosen.as_ref()).and_then(|c| c.pos.map(|pp| (pp, crate::route::SENDER_RANGE_KM, c.name.clone())))
        };
        RouteView { hops, sender, sender_source, sender_name, sender_area, me }
    }

    // ------------------------------------------------------------ delivery tracking

    fn check_acks(&mut self) {
        let nowi = Instant::now();
        let mut i = 0;
        while i < self.awaiting_ack.len() {
            let (key, id) = self.awaiting_ack[i];
            let Some(m) = self.msg_ref(key, id) else {
                self.awaiting_ack.remove(i);
                continue;
            };
            if m.status != Status::Sent || m.deadline.map(|d| d > nowi).unwrap_or(true) {
                if m.status != Status::Sent {
                    self.awaiting_ack.remove(i);
                } else {
                    i += 1;
                }
                continue;
            }
            let (attempt, ts, text) = (m.attempt + 1, m.ts, m.text.clone());
            self.awaiting_ack.remove(i);
            let ChatKey::Contact(pk) = key else { continue };
            if attempt >= MAX_ATTEMPTS || !self.connected() {
                self.set_status(key, id, Status::Failed);
                continue;
            }
            if let Some(m) = self.msg_mut(key, id) {
                m.attempt = attempt;
                m.status = Status::Pending;
                m.deadline = None;
            }
            if attempt == MAX_ATTEMPTS - 1 {
                // Final attempt: forget the (apparently broken) route so the radio floods.
                self.push(proto::with_key(proto::CMD_RESET_PATH, &pk), Expect::Quiet);
            }
            self.push(proto::send_txt(proto::TXT_PLAIN, attempt, ts, &pk, &text), Expect::Dm(key, id));
        }
    }

    // ------------------------------------------------------------ user actions

    /// The radio command that sends `text` to a chat.
    fn frame_for(&self, key: ChatKey, text: &str, ts: u32, txt_type: u8) -> Option<Vec<u8>> {
        match key {
            ChatKey::Channel(secret) => self.channels.iter().find(|c| c.secret == secret).map(|ch| proto::send_channel_txt(ch.idx, ts, text)),
            ChatKey::Contact(pk) => Some(proto::send_txt(txt_type, 0, ts, &pk, text)),
        }
    }

    pub fn send_text(&mut self, key: ChatKey, text: &str) {
        let text = text.trim();
        if text.is_empty() || !self.can_queue_messages() {
            return;
        }
        let ts = now() as u32;
        let txt_type = match key {
            ChatKey::Contact(pk) if self.contact(&pk).map(|c| c.kind == proto::ADV_REPEATER).unwrap_or(false) => proto::TXT_CLI_DATA,
            _ => proto::TXT_PLAIN,
        };
        let frame = if self.connected() {
            match self.frame_for(key, text, ts, txt_type) {
                Some(f) => Some(f),
                None => return,
            }
        } else {
            None // reconnecting: held in the outbox
        };
        let author = self.me.as_ref().map(|m| m.name.clone()).unwrap_or_default();
        let msg = Message {
            id: self.next_id,
            out: true,
            ts,
            recv: now(),
            author,
            text: text.to_string(),
            status: Status::Pending,
            txt_type,
            snr: None,
            path_len: 0xFF,
            ack: 0,
            attempt: 0,
            deadline: None,
            repeats: Vec::new(),
            paths: Vec::new(),
        };
        let id = msg.id;
        self.next_id += 1;
        if let Some(s) = &mut self.store {
            s.add(&key, &msg);
        }
        self.chats.entry(key).or_default().msgs.push(msg);
        let expect = if matches!(key, ChatKey::Channel(_)) { Expect::ChannelMsg(key, id) } else { Expect::Dm(key, id) };
        match frame {
            Some(f) => self.push(f, expect),
            None => self.outbox.push((key, id)),
        }
    }

    pub fn advert(&mut self, flood: bool) {
        let l = if flood { "Flood advert" } else { "Zero-hop advert" };
        self.push(proto::self_advert(flood), Expect::Label(l.into()));
    }

    pub fn reset_path(&mut self, pk: [u8; 32]) {
        self.push(proto::with_key(proto::CMD_RESET_PATH, &pk), Expect::Label("Path reset".into()));
        self.push(proto::with_key(30, &pk), Expect::OneContact);
    }

    pub fn share_contact(&mut self, pk: [u8; 32]) {
        self.push(proto::with_key(proto::CMD_SHARE_CONTACT, &pk), Expect::Label("Contact shared (zero-hop)".into()));
    }

    pub fn export_contact(&mut self, pk: Option<[u8; 32]>) {
        match pk {
            Some(pk) => self.push(proto::with_key(proto::CMD_EXPORT_CONTACT, &pk), Expect::Export("Contact link".into())),
            None => self.push(proto::export_self(), Expect::Export("Your contact link".into())),
        }
    }

    pub fn remove_contact(&mut self, pk: [u8; 32]) {
        self.push(proto::with_key(proto::CMD_REMOVE_CONTACT, &pk), Expect::Label("Contact removed".into()));
        self.contacts.retain(|c| c.pubkey != pk);
        if self.selected == Some(ChatKey::Contact(pk)) {
            self.selected = None;
        }
    }

    pub fn toggle_favourite(&mut self, pk: [u8; 32]) {
        if let Some(c) = self.contacts.iter_mut().find(|c| c.pubkey == pk) {
            c.flags ^= 1;
            let f = proto::update_contact(c);
            self.push(f, Expect::Quiet);
        }
    }

    /// Accepts `meshcore://<hex advert>` or `meshcore://contact/add?name=..&public_key=..&type=..`.
    pub fn import_contact(&mut self, s: &str) -> Result<(), String> {
        let s = s.trim();
        let body = s.strip_prefix("meshcore://").unwrap_or(s);
        if let Some(q) = body.strip_prefix("contact/add?") {
            let get = |k: &str| q.split('&').find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('='))).map(url_decode);
            let pk: [u8; 32] = get("public_key").and_then(|h| util::unhex(&h)).and_then(|v| v.try_into().ok()).ok_or("missing or bad public_key")?;
            let c = Contact {
                pubkey: pk,
                kind: get("type").and_then(|t| t.parse().ok()).unwrap_or(proto::ADV_CHAT),
                flags: 0,
                out_path_len: proto::OUT_PATH_UNKNOWN,
                out_path: [0; 64],
                name: get("name").unwrap_or_else(|| hex(&pk[..4])),
                last_advert: 0,
                lat: 0.0,
                lon: 0.0,
                lastmod: 0,
            };
            self.push(proto::update_contact(&c), Expect::Label("Contact added".into()));
            self.push(proto::with_key(30, &pk), Expect::OneContact);
            return Ok(());
        }
        let bytes = util::unhex(body).ok_or("not a meshcore:// contact link")?;
        if bytes.len() < 100 {
            return Err("contact data too short".into());
        }
        self.push(proto::import_contact(&bytes), Expect::Label("Contact imported".into()));
        self.push(proto::get_contacts(0), Expect::Contacts);
        Ok(())
    }

    /// Log in to a repeater or room server, retrying if no reply comes. With `remember`, the
    /// password is saved straight away: a node that doesn't answer is usually just out of reach
    /// (it doesn't answer a wrong password either, so the two can't be told apart).
    pub fn login(&mut self, pk: [u8; 32], password: &str, remember: bool) {
        if remember && !password.is_empty() {
            self.passwords.set(pk, password);
        }
        self.remote_request(pk, proto::login(&pk, password), Expect::Login(pk), "Logging in…", true);
    }

    /// How many times a request to a remote node is tried (Settings › Node).
    pub fn remote_attempts(&self) -> u32 {
        self.settings.get("remote_attempts").and_then(|v| v.parse().ok()).unwrap_or(REMOTE_ATTEMPTS).clamp(1, 10)
    }

    /// Queue a request to a remote node (see [`RemoteJob`]).
    fn remote_request(&mut self, pk: [u8; 32], frame: Vec<u8>, expect: Expect, what: &'static str, reroute: bool) {
        // Asking again for the same thing replaces a request still waiting its turn.
        self.remote_queue.retain(|j| !(j.pk == pk && j.what == what));
        self.remote_queue.push_back(RemoteJob { pk, frame, expect, what, attempt: 1, deadline: None, reroute });
        let attempts = self.remote_attempts();
        let r = self.remote(pk);
        if r.busy.is_none() {
            r.busy = Some(what);
            r.attempt = (1, attempts);
        }
        self.pump_remote();
    }

    /// The radio has sent the request in flight: wait for its round-trip estimate (which
    /// allows for the route's hops), with room for the node to answer.
    fn remote_sent(&mut self, pk: [u8; 32], timeout_ms: u32, flood: bool) {
        let wait = cli_timeout(timeout_ms);
        let Some(job) = self.remote_inflight.as_mut().filter(|j| j.pk == pk) else { return };
        job.deadline = Some(Instant::now() + wait);
        let (what, attempt) = (job.what, job.attempt);
        let how = if flood { "by flood" } else { "direct" };
        self.note(format!("{} {}: sent {how} (try {attempt} of {}); waiting up to {:.1} s", self.name_of(&pk), what.trim_end_matches('…'), self.remote_attempts(), wait.as_secs_f32()));
    }

    /// Start the next remote request if none is waiting for a reply; retry or give up on
    /// one whose reply is overdue.
    fn pump_remote(&mut self) {
        let attempts = self.remote_attempts();
        if let Some(job) = self.remote_inflight.as_mut() {
            if job.deadline.is_none_or(|d| d > Instant::now()) {
                return;
            }
            let pk = job.pk;
            if job.attempt >= attempts || self.conn != Conn::Connected {
                let (what, tries) = (job.what, job.attempt);
                self.remote_inflight = None;
                let r = self.remote(pk);
                r.busy = None;
                r.attempt = (0, 0);
                let name = self.name_of(&pk);
                let hint = if what == "Logging in…" { " (or the password may be wrong: nodes don't answer a wrong password)" } else { "" };
                self.toast(format!("No reply from {name} to \"{}\" after {tries} tries – it may be out of reach{hint}", what.trim_end_matches('…')));
            } else {
                job.attempt += 1;
                job.deadline = None;
                let (attempt, frame, expect, reroute) = (job.attempt, job.frame.clone(), job.expect.clone(), job.reroute);
                self.note(format!("No reply from {}; trying again ({attempt} of {attempts})", self.name_of(&pk)));
                if attempt == attempts && reroute {
                    // Last try: forget the stored route so the radio floods.
                    self.push(proto::with_key(proto::CMD_RESET_PATH, &pk), Expect::Quiet);
                }
                self.remote(pk).attempt = (attempt, attempts);
                self.push(frame, expect);
                return;
            }
        }
        if self.conn != Conn::Connected {
            return;
        }
        if let Some(job) = self.remote_queue.pop_front() {
            let r = self.remote(job.pk);
            r.busy = Some(job.what);
            r.attempt = (1, attempts);
            self.push(job.frame.clone(), job.expect.clone());
            self.remote_inflight = Some(job);
        }
    }

    /// Stop waiting for (and retrying) requests to a node.
    pub fn cancel_remote(&mut self, pk: [u8; 32]) {
        self.remote_queue.retain(|j| j.pk != pk);
        if self.remote_inflight.as_ref().is_some_and(|j| j.pk == pk) {
            self.remote_inflight = None;
        }
        let r = self.remote(pk);
        r.busy = None;
        r.attempt = (0, 0);
    }

    pub fn forget_password(&mut self, pk: [u8; 32]) {
        self.passwords.remove(&pk);
        let name = self.name_of(&pk);
        self.toast(format!("Saved password for {name} forgotten"));
    }

    pub fn logout(&mut self, pk: [u8; 32]) {
        self.remote(pk).logged_in = None;
        self.push(proto::with_key(proto::CMD_LOGOUT, &pk), Expect::Quiet);
    }

    pub fn request_status(&mut self, pk: [u8; 32]) {
        self.remote_request(pk, proto::with_key(proto::CMD_SEND_STATUS_REQ, &pk), Expect::Remote(pk), "Requesting status…", true);
    }

    pub fn request_telemetry(&mut self, pk: [u8; 32]) {
        self.remote_request(pk, proto::telemetry_req(&pk), Expect::Remote(pk), "Requesting telemetry…", true);
    }

    pub fn path_discovery(&mut self, pk: [u8; 32]) {
        // Path discovery floods anyway.
        self.remote_request(pk, proto::path_discovery(&pk), Expect::Remote(pk), "Discovering path…", false);
    }

    /// Trace the known route to a repeater and back again.
    pub fn trace(&mut self, pk: [u8; 32]) -> Result<(), String> {
        self.send_trace(pk, false)
    }

    /// Ping a repeater: a trace out and back, timed. Uses the known route, or assumes the
    /// repeater is a direct neighbour if no route is known.
    pub fn ping(&mut self, pk: [u8; 32]) -> Result<(), String> {
        self.send_trace(pk, true)
    }

    fn send_trace(&mut self, pk: [u8; 32], ping: bool) -> Result<(), String> {
        let c = self.contact(&pk).ok_or("unknown contact")?;
        let (hops, mut sz): (Vec<Vec<u8>>, usize) = if c.out_path_len == proto::OUT_PATH_UNKNOWN {
            if !ping {
                return Err("no known route – run path discovery, or use Ping if the repeater is in direct range".into());
            }
            (Vec::new(), 1)
        } else {
            let (_, sz) = proto::path_dims(c.out_path_len);
            (c.path_bytes().chunks(sz).map(|h| h.to_vec()).collect(), sz)
        };
        if sz == 3 {
            sz = 1; // not representable in trace flags; fall back to 1-byte hashes
        }
        let mut path = Vec::new();
        for h in &hops {
            path.extend_from_slice(&h[..sz]);
        }
        path.extend_from_slice(&c.pubkey[..sz]);
        for h in hops.iter().rev() {
            path.extend_from_slice(&h[..sz]);
        }
        let flags = match sz {
            2 => 1,
            4 => 2,
            _ => 0,
        };
        let tag = util::rand_u32();
        self.traces.insert(tag, TraceReq { pk, ping, sent: Instant::now() });
        let r = self.remote(pk);
        if ping {
            r.ping = None;
        } else {
            r.trace = None;
        }
        self.remote_request(pk, proto::trace(tag, flags, &path), Expect::Trace(pk), if ping { "Pinging…" } else { "Tracing…" }, false);
        Ok(())
    }

    // ------------------------------------------------------------ remote administration

    /// Queue a command for a node's command line (requires an admin login).
    pub fn admin_send(&mut self, pk: [u8; 32], kind: CliKind, key: &str, cmd: &str, value: Option<String>) {
        self.cli_queue.entry(pk).or_default().push_back(CliJob { cmd: cmd.to_string(), key: key.to_string(), kind, value });
    }

    /// Read a setting (`get <key>`, or the bare command for e.g. `ver`, `clock`).
    pub fn admin_get(&mut self, pk: [u8; 32], key: &str) {
        let cmd = if DIRECT_GETS.contains(&key) || key.starts_with("sensor ") { key.to_string() } else { format!("get {key}") };
        self.admin_send(pk, CliKind::Get, key, &cmd, None);
    }

    /// Change a setting (`set <key> <value>`; `password <value>` for the admin password).
    pub fn admin_set(&mut self, pk: [u8; 32], key: &str, value: &str) {
        let cmd = match key {
            "password" => format!("password {value}"),
            k if k.starts_with("sensor ") => format!("sensor set {} {value}", &k[7..]),
            _ => format!("set {key} {value}"),
        };
        self.admin_send(pk, CliKind::Set, key, &cmd, Some(value.to_string()));
    }

    pub fn admin_action(&mut self, pk: [u8; 32], key: &str, cmd: &str) {
        self.admin_send(pk, CliKind::Action, key, cmd, None);
    }

    /// Commands queued or awaiting a reply for this node.
    pub fn admin_pending(&self, pk: &[u8; 32]) -> usize {
        self.cli_queue.get(pk).map(|q| q.len()).unwrap_or(0) + self.cli_inflight.contains_key(pk) as usize
    }

    /// The command currently awaiting a reply, if any, and which retry it is (0 = first try).
    pub fn admin_current(&self, pk: &[u8; 32]) -> Option<(&str, u8)> {
        self.cli_inflight.get(pk).map(|f| (f.job.cmd.as_str(), f.attempts))
    }

    /// Cancel every queued and in-flight command for this node, immediately.
    pub fn admin_cancel(&mut self, pk: [u8; 32]) {
        self.cli_queue.remove(&pk);
        if let Some(f) = self.cli_inflight.remove(&pk) {
            let tags = self.cli_cancelled.entry(pk).or_default();
            tags.push_back(f.tag);
            while tags.len() > 8 {
                tags.pop_front();
            }
            self.remote(pk).admin.log.push_back((now(), f.job.cmd, "(cancelled)".into()));
        }
    }

    pub fn request_acl(&mut self, pk: [u8; 32]) {
        let r = util::rand_u32().to_le_bytes();
        self.remote_request(pk, proto::binary_req(&pk, &[0x05, 0, 0, r[0], r[1], r[2], r[3]]), Expect::Binary(pk, BIN_ACL), "Requesting access list…", true);
    }

    fn pump_cli(&mut self) {
        if !self.connected() {
            return;
        }
        let expired: Vec<[u8; 32]> = self.cli_inflight.iter().filter(|(_, f)| f.sent.elapsed() > f.timeout).map(|(pk, _)| *pk).collect();
        for pk in expired {
            let f = self.cli_inflight.remove(&pk).unwrap();
            if f.attempts < CLI_RETRIES {
                self.send_cli(pk, f.job, f.attempts + 1);
            } else {
                let a = &mut self.remote(pk).admin;
                a.results.insert(f.job.key.clone(), "no reply (timed out)".into());
                a.log.push_back((now(), f.job.cmd, "no reply (timed out)".into()));
            }
        }
        let ready: Vec<[u8; 32]> = self.cli_queue.iter().filter(|(pk, q)| !q.is_empty() && !self.cli_inflight.contains_key(*pk)).map(|(pk, _)| *pk).collect();
        for pk in ready {
            if let Some(job) = self.cli_queue.get_mut(&pk).and_then(|q| q.pop_front()) {
                self.send_cli(pk, job, 0);
            }
        }
    }

    fn send_cli(&mut self, pk: [u8; 32], job: CliJob, attempts: u8) {
        self.cli_counter = self.cli_counter.wrapping_add(1);
        let tag = format!("{:02x}", self.cli_counter);
        let prefixed = !self.remote(pk).admin.no_prefix;
        let text = if prefixed { format!("{tag}|{}", job.cmd) } else { job.cmd.clone() };
        // Until the radio reports its round-trip estimate (RESP_SENT), allow for it being busy.
        let timeout = Duration::from_secs(20);
        self.push(proto::send_txt(proto::TXT_CLI_DATA, attempts, now() as u32, &pk, &text), Expect::CliSent(pk));
        self.cli_inflight.insert(pk, CliInflight { job, tag, sent: Instant::now(), attempts, prefixed, timeout });
    }

    /// If `text` answers the admin command in flight for `pk`, handle it and return true.
    fn take_cli_reply(&mut self, pk: [u8; 32], txt_type: u8, text: &str) -> bool {
        // A late reply to a cancelled command: file it in the log, not the chat.
        if let Some((tag, rest)) = text.split_once('|').filter(|(t, _)| t.len() == 2) {
            let late = self.cli_cancelled.get(&pk).map(|v| v.iter().any(|t| t == tag)).unwrap_or(false);
            if late && self.cli_inflight.get(&pk).map(|f| f.tag != tag).unwrap_or(true) {
                self.cli_cancelled.get_mut(&pk).unwrap().retain(|t| t != tag);
                self.remote(pk).admin.log.push_back((now(), "(late reply to a cancelled command)".into(), rest.trim().to_string()));
                return true;
            }
        }
        let Some(f) = self.cli_inflight.get(&pk) else { return false };
        let reply = if f.prefixed {
            match text.strip_prefix(&format!("{}|", f.tag)) {
                Some(rest) => rest.to_string(),
                None if txt_type == proto::TXT_CLI_DATA && text.as_bytes().get(2) != Some(&b'|') && text.starts_with("Unknown command") => {
                    // Older firmware: it didn't understand the tag. Resend untagged from now on.
                    let f = self.cli_inflight.remove(&pk).unwrap();
                    self.remote(pk).admin.no_prefix = true;
                    self.cli_queue.entry(pk).or_default().push_front(f.job);
                    return true;
                }
                None => return false, // e.g. a reply to a command typed in the chat console
            }
        } else if txt_type == proto::TXT_CLI_DATA {
            text.to_string()
        } else {
            return false;
        };
        let f = self.cli_inflight.remove(&pk).unwrap();
        self.apply_cli_reply(pk, f.job, reply.trim().to_string());
        true
    }

    fn apply_cli_reply(&mut self, pk: [u8; 32], job: CliJob, reply: String) {
        let mut next_page = None;
        let a = &mut self.remote(pk).admin;
        a.log.push_back((now(), job.cmd.clone(), reply.clone()));
        while a.log.len() > 300 {
            a.log.pop_front();
        }
        let err = looks_like_error(&reply);
        match job.kind {
            CliKind::Get if err => {
                a.results.insert(job.key, reply);
            }
            CliKind::Get if job.key == "sensor list" => {
                if job.cmd == "sensor list" {
                    a.sensors.clear();
                }
                for line in reply.lines().skip(1) {
                    if let Some(n) = line.strip_prefix("... next:") {
                        next_page = n.trim().parse::<u32>().ok();
                    } else if let Some((k, v)) = line.split_once('=') {
                        a.sensors.push((k.trim().to_string(), v.trim().to_string()));
                    }
                }
                a.results.remove(&job.key);
            }
            CliKind::Get => {
                let mut v = reply.strip_prefix('>').map(str::trim).unwrap_or(&reply).to_string();
                // "home is gb-brent", "default scope is <null>"
                for p in ["home is ", "default scope is "] {
                    if let Some(rest) = v.trim().strip_prefix(p) {
                        v = if matches!(rest.trim(), "<null>" | "*") { "none".into() } else { rest.trim().to_string() };
                    }
                }
                a.values.insert(job.key.clone(), v);
                a.results.remove(&job.key);
            }
            CliKind::Set => {
                if !err {
                    if let Some(v) = job.value {
                        a.values.insert(job.key.clone(), v);
                    }
                }
                a.results.insert(job.key, reply);
            }
            CliKind::Action => {
                a.results.insert(job.key, reply);
            }
        }
        if let Some(n) = next_page {
            self.admin_send(pk, CliKind::Get, "sensor list", &format!("sensor list {n}"), None);
        }
    }

    pub fn request_neighbours(&mut self, pk: [u8; 32]) {
        self.remote_request(pk, proto::neighbours_req(&pk, 20), Expect::Binary(pk, BIN_NEIGHBOURS), "Requesting neighbours…", true);
    }

    pub fn request_owner(&mut self, pk: [u8; 32]) {
        self.remote_request(pk, proto::owner_req(&pk), Expect::Binary(pk, BIN_OWNER), "Requesting owner info…", true);
    }

    pub fn request_advert_path(&mut self, pk: [u8; 32]) {
        self.push(proto::get_advert_path(&pk), Expect::AdvertPath(pk));
    }

    /// Set a contact's route manually (hash bytes, `sz` bytes per hop), or `None` for flood.
    pub fn set_contact_path(&mut self, pk: [u8; 32], path: Option<(Vec<u8>, usize)>) {
        let Some(c) = self.contact(&pk).cloned() else { return };
        let f = proto::set_contact_path(&c, path.as_ref().map(|(p, sz)| (p.as_slice(), *sz)));
        self.push(f, Expect::Label("Route updated".into()));
        self.push(proto::with_key(proto::CMD_GET_CONTACT_BY_KEY, &pk), Expect::OneContact);
    }

    /// Add a node from the "discovered" list to the radio's contacts.
    pub fn add_discovered(&mut self, pk: [u8; 32]) {
        if let Some(pos) = self.discovered.iter().position(|d| d.pubkey == pk) {
            let c = self.discovered.remove(pos);
            self.push(proto::update_contact(&c), Expect::Label(format!("{} added to contacts", c.name)));
            self.push(proto::with_key(proto::CMD_GET_CONTACT_BY_KEY, &pk), Expect::OneContact);
        }
    }

    pub fn dismiss_discovered(&mut self, pk: [u8; 32]) {
        self.discovered.retain(|d| d.pubkey != pk);
    }

    /// Names (or hex) for a list of relay hashes.
    pub fn describe_route(&self, path: &[u8], sz: usize) -> String {
        path.chunks(sz.max(1)).map(|h| self.relay_name(h)).collect::<Vec<_>>().join(" → ")
    }

    /// Best guess at which node a path hash refers to (repeaters preferred).
    pub fn relay_name(&self, hash: &[u8]) -> String {
        if hash.is_empty() {
            return "unknown relay".into();
        }
        match self.resolve(hash, true) {
            Some(r) if r.candidates == 1 => format!("{} ({})", r.name, hex(hash)),
            Some(r) => format!("{}? ({})", r.name, hex(hash)),
            None => hex(hash),
        }
    }

    /// Recognise our own outgoing messages being re-transmitted by relays.
    fn match_repeat(&mut self, raw: &[u8], snr: f32) {
        let Some(p) = proto::parse_raw(raw) else { return };
        let flood = matches!(raw[0] & 3, 0 | 1);
        let Some(me) = self.me.as_ref() else { return };
        let my_name = format!("{}: ", me.name);
        let my_hash = me.pubkey[0];
        match p.payload_type {
            proto::PAYLOAD_GRP_TXT if flood && !p.path.is_empty() => {
                let relay = p.path[p.path.len() - p.hash_size..].to_vec();
                let found = self.channels.iter().find_map(|ch| proto::decrypt_group_text(p.payload, &ch.secret).map(|r| (ch.secret, r)));
                if let Some((secret, (ts, text))) = found {
                    let Some(body) = text.strip_prefix(&my_name) else { return };
                    let key = ChatKey::Channel(secret);
                    let id = self.chats.get(&key).and_then(|c| c.msgs.iter().rev().find(|m| m.out && m.ts == ts && m.text == body).map(|m| m.id));
                    if let Some(id) = id {
                        self.add_repeat(key, id, relay, snr);
                    }
                }
            }
            proto::PAYLOAD_TXT_MSG if p.payload.len() >= 2 && p.payload[1] == my_hash => {
                // Direct message from us (src hash) to a contact (dest hash): attribute it to our latest
                // outgoing message to that contact sent within the last minute.
                let dest = p.payload[0];
                let t = now();
                let target = self
                    .chats
                    .iter()
                    .filter(|(k, _)| matches!(k, ChatKey::Contact(pk) if pk[0] == dest))
                    .filter_map(|(k, c)| c.msgs.iter().rev().find(|m| m.out && m.txt_type == proto::TXT_PLAIN && t.saturating_sub(m.recv) < 60).map(|m| (*k, m.id, m.recv)))
                    .max_by_key(|x| x.2);
                let Some((key, id, _)) = target else { return };
                let relay = if flood {
                    if p.path.is_empty() {
                        return;
                    }
                    p.path[p.path.len() - p.hash_size..].to_vec()
                } else {
                    // Direct routing: each relay removes itself, so the relay we heard is the hop
                    // just before the remaining path in the contact's route.
                    let ChatKey::Contact(pk) = key else { return };
                    match self.contact(&pk) {
                        Some(c) if c.out_path_len != proto::OUT_PATH_UNKNOWN => {
                            let (n, sz) = proto::path_dims(c.out_path_len);
                            let remaining = p.path.len() / p.hash_size.max(1);
                            match n.checked_sub(remaining + 1) {
                                Some(i) => c.path_bytes()[i * sz..(i + 1) * sz].to_vec(),
                                None => return,
                            }
                        }
                        _ => Vec::new(),
                    }
                };
                self.add_repeat(key, id, relay, snr);
            }
            _ => {}
        }
    }

    fn add_repeat(&mut self, key: ChatKey, id: u64, relay: Vec<u8>, snr: f32) {
        let Some(m) = self.msg_mut(key, id) else { return };
        if !relay.is_empty() && m.repeats.iter().any(|(h, _)| *h == relay) {
            return;
        }
        m.repeats.push((relay.clone(), snr));
        if let Some(st) = &mut self.store {
            st.add_repeat(id, &relay, snr);
        }
    }

    // ------------------------------------------------------------ device settings

    pub fn save_autoadd(&mut self, config: u8, max_hops: u8) {
        self.push(proto::set_autoadd(config, max_hops), Expect::Label("Contact auto-add settings saved".into()));
        self.push(proto::simple(proto::CMD_GET_AUTOADD_CONFIG), Expect::AutoAdd);
    }
    pub fn save_tuning(&mut self, rx_delay_x1000: u32, airtime_x1000: u32) {
        self.push(proto::set_tuning(rx_delay_x1000, airtime_x1000), Expect::Label("Tuning saved".into()));
        self.push(proto::simple(proto::CMD_GET_TUNING_PARAMS), Expect::Tuning);
    }
    pub fn save_scope(&mut self, name: Option<&str>) {
        let f = match name {
            Some(n) => {
                let n = n.trim().trim_start_matches('#');
                proto::set_default_scope(Some((n, &util::hashtag_secret(&format!("#{n}")))))
            }
            None => proto::set_default_scope(None),
        };
        self.push(f, Expect::Label("Region saved".into()));
        self.push(proto::simple(proto::CMD_GET_DEFAULT_FLOOD_SCOPE), Expect::Scope);
    }
    pub fn save_custom_var(&mut self, name: &str, value: &str) {
        self.push(proto::set_custom_var(name, value), Expect::Label(format!("{name} saved")));
        self.push(proto::simple(proto::CMD_GET_CUSTOM_VARS), Expect::CustomVars);
    }
    pub fn save_path_hash_mode(&mut self, mode: u8) {
        self.push(proto::set_path_hash_mode(mode), Expect::Label("Path hash size saved".into()));
        self.push(proto::device_query(), Expect::DeviceRefresh);
    }
    pub fn read_device_clock(&mut self) {
        self.push(proto::simple(proto::CMD_GET_DEVICE_TIME), Expect::DeviceTime);
    }
    pub fn request_self_telemetry(&mut self) {
        self.push(proto::self_telemetry_req(), Expect::SelfTelemetry);
    }
    pub fn export_private_key(&mut self) {
        self.push(proto::simple(proto::CMD_EXPORT_PRIVATE_KEY), Expect::PrivateKey);
    }
    pub fn import_private_key(&mut self, key: [u8; 64]) {
        self.push(proto::import_private_key(&key), Expect::Reload("Private key".into()));
        self.push(proto::get_contacts(0), Expect::Contacts);
    }
    pub fn factory_reset(&mut self) {
        if let Some(l) = &self.link {
            l.send(proto::factory_reset());
        }
        self.toast("Factory reset requested – the radio will erase its settings and restart".into());
    }
    pub fn run_cli(&mut self, cmd: &str) {
        self.cli_log.push_back(format!("> {cmd}"));
        self.push(proto::run_cli(cmd), Expect::Cli);
    }

    pub fn set_channel(&mut self, idx: u8, name: &str, secret: [u8; 16]) {
        self.push(proto::set_channel(idx, name, &secret), Expect::Label(if name.is_empty() { "Channel removed".into() } else { format!("Channel '{name}' saved") }));
        self.push(proto::get_channel(idx), Expect::Channel(idx));
    }

    pub fn free_channel_slot(&self) -> Option<u8> {
        let max = self.device.as_ref().map(|d| d.max_channels).unwrap_or(8);
        (0..max).find(|i| !self.channels.iter().any(|c| c.idx == *i))
    }

    pub fn save_name(&mut self, name: &str) {
        self.push(proto::set_name(name), Expect::Reload("Name".into()));
    }
    pub fn save_location(&mut self, lat: f64, lon: f64) {
        self.push(proto::set_latlon(lat, lon), Expect::Reload("Location".into()));
    }
    pub fn save_radio(&mut self, freq_khz: u32, bw_hz: u32, sf: u8, cr: u8, repeat: Option<bool>) {
        let f = match repeat {
            Some(rep) => proto::set_radio_repeat(freq_khz, bw_hz, sf, cr, rep),
            None => proto::set_radio(freq_khz, bw_hz, sf, cr),
        };
        self.push(f, Expect::Reload("Radio parameters".into()));
        if repeat.is_some() {
            self.push(proto::device_query(), Expect::DeviceRefresh);
        }
    }
    pub fn save_tx_power(&mut self, dbm: i8) {
        self.push(proto::set_tx_power(dbm), Expect::Reload("Transmit power".into()));
    }
    pub fn save_other(&mut self, manual_add: u8, telemetry: u8, loc_policy: u8, multi_acks: u8) {
        self.push(proto::set_other(manual_add, telemetry, loc_policy, multi_acks), Expect::Reload("Preferences".into()));
    }
    pub fn save_pin(&mut self, pin: u32) {
        self.push(proto::set_pin(pin), Expect::Label("BLE PIN (takes effect after reboot)".into()));
    }
    pub fn reboot(&mut self) {
        if let Some(l) = &self.link {
            l.send(proto::reboot());
        }
        self.toast("Reboot requested".into());
    }
    pub fn sync_clock(&mut self) {
        self.push(proto::set_time(now() as u32), Expect::Label("Clock sync".into()));
    }
    pub fn refresh_stats(&mut self) {
        for k in 0..3 {
            self.push(proto::get_stats(k), Expect::Stats(k));
        }
        self.push(proto::simple(proto::CMD_GET_BATT_AND_STORAGE), Expect::Batt);
    }
    /// Reload the whole contact list (also drops contacts deleted while disconnected).
    pub fn refresh_contacts(&mut self) {
        if self.connected() {
            self.contacts.clear();
            self.contacts_since = 0;
        }
        self.push(proto::get_contacts(0), Expect::Contacts);
    }

    pub fn clear_history(&mut self, key: ChatKey) {
        if let Some(c) = self.chats.get_mut(&key) {
            c.msgs.clear();
            c.unread = 0;
        }
        self.awaiting_ack.retain(|(k, _)| *k != key);
        if let Some(s) = &mut self.store {
            s.clear(&key);
        }
    }

    pub fn delete_message(&mut self, key: ChatKey, id: u64) {
        if let Some(c) = self.chats.get_mut(&key) {
            c.msgs.retain(|m| m.id != id);
        }
        self.awaiting_ack.retain(|e| *e != (key, id));
        if let Some(s) = &mut self.store {
            s.delete(id);
        }
    }

    pub fn find_message(&self, key: ChatKey, id: u64) -> Option<&Message> {
        self.msg_ref(key, id)
    }

    pub fn mark_unread(&mut self, key: ChatKey) {
        if self.selected == Some(key) {
            self.selected = None;
        }
        if let Some(c) = self.chats.get_mut(&key) {
            c.unread = c.unread.max(1);
        }
    }

    // ------------------------------------------------------------ blocking

    fn save_blocks(&mut self) {
        let keys: Vec<String> = self.blocked_keys.iter().map(|k| hex(k)).collect();
        self.settings.set("blocked_keys", &keys.join(","));
        let names = self.blocked_names.join("\n");
        self.settings.set("blocked_names", &names);
    }

    pub fn is_key_blocked(&self, pk: &[u8; 32]) -> bool {
        self.blocked_keys.contains(pk)
    }

    pub fn is_name_blocked(&self, name: &str) -> bool {
        !name.is_empty() && self.blocked_names.iter().any(|n| n == name)
    }

    pub fn set_key_blocked(&mut self, pk: [u8; 32], block: bool) {
        self.blocked_keys.retain(|k| *k != pk);
        if block {
            self.blocked_keys.push(pk);
        }
        self.save_blocks();
        let name = self.name_of(&pk);
        self.toast(format!("{name} {}", if block { "blocked" } else { "unblocked" }));
    }

    pub fn set_name_blocked(&mut self, name: &str, block: bool) {
        self.blocked_names.retain(|n| n != name);
        if block {
            self.blocked_names.push(name.to_string());
        }
        self.save_blocks();
        self.toast(format!("Sender '{name}' {}", if block { "blocked" } else { "unblocked" }));
    }

    /// Find a contact by its advertised name (for channel/room authors).
    pub fn contact_by_name(&self, name: &str) -> Option<&Contact> {
        if name.is_empty() {
            return None;
        }
        self.contacts.iter().find(|c| c.name == name)
    }

    // ------------------------------------------------------------ helpers

    pub fn note(&mut self, text: String) {
        if std::env::var_os("MC_DEBUG_LOG").is_some() {
            eprintln!("{}  {text}", util::fmt_clock(now()));
        }
        if self.log.len() >= 300 {
            self.log.pop_front();
        }
        self.log.push_back(LogLine { t: now(), text });
    }

    pub fn toast(&mut self, text: String) {
        self.note(text.clone());
        self.toasts.push_back((text, Instant::now()));
        if self.toasts.len() > 4 {
            self.toasts.pop_front();
        }
    }

    pub fn contact(&self, pk: &[u8; 32]) -> Option<&Contact> {
        self.contacts.iter().find(|c| &c.pubkey == pk)
    }

    pub fn contact_by_prefix(&self, p: &[u8]) -> Option<&Contact> {
        self.contacts.iter().find(|c| c.pubkey.starts_with(p))
    }

    pub fn name_of(&self, pk: &[u8; 32]) -> String {
        if let Some(c) = self.contact(pk) {
            return c.name.clone();
        }
        // Unknown senders are only known by a 6-byte prefix; the directory may know them.
        match self.resolve(&pk[..6], false) {
            Some(r) if r.candidates == 1 => format!("{} (not a contact)", r.name),
            _ => format!("Unknown {}", hex(&pk[..6])),
        }
    }

    pub fn chat_title(&self, key: &ChatKey) -> String {
        match key {
            ChatKey::Channel(s) => self.channels.iter().find(|c| &c.secret == s).map(|c| c.name.clone()).unwrap_or_else(|| "Old channel".into()),
            ChatKey::Contact(pk) => self.name_of(pk),
        }
    }

    pub fn remote(&mut self, pk: [u8; 32]) -> &mut Remote {
        self.remotes.entry(pk).or_default()
    }

    fn upsert_contact(&mut self, c: Contact) {
        match self.contacts.iter_mut().find(|x| x.pubkey == c.pubkey) {
            Some(x) => *x = c,
            None => self.contacts.push(c),
        }
    }

    fn msg_ref(&self, key: ChatKey, id: u64) -> Option<&Message> {
        self.chats.get(&key)?.msgs.iter().rev().find(|m| m.id == id)
    }

    fn msg_mut(&mut self, key: ChatKey, id: u64) -> Option<&mut Message> {
        self.chats.get_mut(&key)?.msgs.iter_mut().rev().find(|m| m.id == id)
    }

    fn set_status(&mut self, key: ChatKey, id: u64, s: Status) {
        if let Some(m) = self.msg_mut(key, id) {
            m.status = s;
            m.deadline = None;
            if let Some(st) = &mut self.store {
                st.set_status(id, s);
            }
        }
    }

    pub fn total_unread(&self) -> u32 {
        self.chats.values().map(|c| c.unread).sum()
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hexv = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => match (b.get(i + 1).and_then(|&c| hexv(c)), b.get(i + 2).and_then(|&c| hexv(c))) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|c| if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) { (c as char).to_string() } else { format!("%{c:02X}") })
        .collect()
}

/// One-line summary of a raw over-the-air packet header.
pub fn describe_packet(raw: &[u8]) -> String {
    let Some(&h) = raw.first() else { return String::new() };
    let route = ["T-flood", "flood", "direct", "T-direct"][(h & 3) as usize];
    let kind = match (h >> 2) & 15 {
        0 => "REQ",
        1 => "RESPONSE",
        2 => "TXT",
        3 => "ACK",
        4 => "ADVERT",
        5 => "GRP_TXT",
        6 => "GRP_DATA",
        7 => "ANON_REQ",
        8 => "PATH",
        9 => "TRACE",
        10 => "MULTIPART",
        11 => "CONTROL",
        15 => "RAW",
        _ => "?",
    };
    let off = if h & 3 == 0 || h & 3 == 3 { 5 } else { 1 };
    let hops = raw.get(off).map(|&p| p & 63).unwrap_or(0);
    format!("{kind:<9} {route:<8} {hops} hop(s)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        unsafe { std::env::set_var("XDG_DATA_HOME", std::env::temp_dir().join("mc-app-test")) };
        let mut app = App::new(Arc::new(|| {}));
        app.me = Some(SelfInfo { name: "Desk Node".into(), pubkey: [0xD1; 32], ..Default::default() });
        app
    }

    fn outgoing(app: &mut App, key: ChatKey, ts: u32, text: &str) -> u64 {
        let id = app.next_id;
        app.next_id += 1;
        let m = Message {
            id,
            out: true,
            ts,
            recv: now(),
            author: "Desk Node".into(),
            text: text.into(),
            status: Status::Sent,
            txt_type: proto::TXT_PLAIN,
            snr: None,
            path_len: 0xFF,
            ack: 0,
            attempt: 0,
            deadline: None,
            repeats: Vec::new(),
            paths: Vec::new(),
        };
        app.chats.entry(key).or_default().msgs.push(m);
        id
    }

    fn log_rx(app: &mut App, raw: Vec<u8>) {
        let mut f = vec![proto::PUSH_LOG_RX_DATA, 24, (-80i8) as u8];
        f.extend(raw);
        app.on_frame(&f);
    }

    fn repeater(app: &mut App, pk: [u8; 32]) {
        app.contacts.push(Contact {
            pubkey: pk,
            kind: proto::ADV_REPEATER,
            flags: 0,
            out_path_len: 0,
            out_path: [0; 64],
            name: "Hilltop".into(),
            last_advert: 0,
            lat: 0.0,
            lon: 0.0,
            lastmod: 0,
        });
    }

    /// Deliver a message from `pk` as the radio would (contact message, v3 format).
    fn incoming(app: &mut App, pk: [u8; 32], txt_type: u8, text: &str) {
        let mut f = vec![proto::RESP_CONTACT_MSG_V3, 20, 0, 0];
        f.extend_from_slice(&pk[..6]);
        f.extend_from_slice(&[0xFF, txt_type]);
        f.extend_from_slice(&(now() as u32).to_le_bytes());
        f.extend_from_slice(text.as_bytes());
        // Messages arrive in reply to a sync command.
        app.inflight = Some((Expect::Sync, Instant::now()));
        app.on_frame(&f);
        app.inflight = None;
    }

    #[test]
    fn admin_commands_are_tagged_and_matched() {
        let mut app = test_app();
        app.conn = Conn::Connected;
        let pk = [0x7a; 32];
        repeater(&mut app, pk);
        app.admin_get(pk, "name");
        app.admin_set(pk, "tx", "20");
        app.pump_cli();
        assert_eq!(app.admin_pending(&pk), 2);
        let tag = app.cli_inflight[&pk].tag.clone();
        assert!(app.cli_inflight[&pk].prefixed);
        // A reply to something typed in the chat console is not taken by the panel.
        incoming(&mut app, pk, proto::TXT_CLI_DATA, "> v1.18.0 (Build: x)");
        assert_eq!(app.chats[&ChatKey::Contact(pk)].msgs.len(), 1);
        assert_eq!(app.admin_pending(&pk), 2);
        // The tagged reply fills in the value and stays out of the chat.
        incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|> Hilltop Repeater"));
        assert_eq!(app.remotes[&pk].admin.values["name"], "Hilltop Repeater");
        assert_eq!(app.chats[&ChatKey::Contact(pk)].msgs.len(), 1);
        app.pump_cli();
        let tag = app.cli_inflight[&pk].tag.clone();
        assert_eq!(app.cli_inflight[&pk].job.cmd, "set tx 20");
        incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|OK"));
        assert_eq!(app.remotes[&pk].admin.values["tx"], "20");
        assert_eq!(app.remotes[&pk].admin.results["tx"], "OK");
        assert_eq!(app.admin_pending(&pk), 0);
        assert_eq!(app.remotes[&pk].admin.log.len(), 2);
        // Region replies are reduced to the region name ("none" when unset).
        for (key, reply, want) in [("region home", " home is gb-brent", "gb-brent"), ("region default", " default scope is <null>", "none")] {
            app.admin_get(pk, key);
            app.pump_cli();
            let tag = app.cli_inflight[&pk].tag.clone();
            incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|{reply}"));
            assert_eq!(app.remotes[&pk].admin.values[key], want);
        }
    }

    #[test]
    fn reconnects_after_a_drop_but_not_after_disconnect() {
        let mut app = test_app();
        app.target = Some(Target::Serial("/nonexistent/test-port".into()));
        app.conn = Conn::Connected;
        let gen = app.link_gen;
        app.events_tx.send((gen, LinkEvent::Closed(Some("device disconnected".into())))).unwrap();
        app.tick();
        let (attempt, wait) = app.reconnect_status().expect("reconnection scheduled");
        assert_eq!(attempt, 1);
        assert!(wait.unwrap() <= 2);
        // A message written while reconnecting is held, not lost.
        let key = ChatKey::Contact([0x42; 32]);
        assert!(app.can_queue_messages());
        app.send_text(key, "sent later");
        assert_eq!(app.outbox.len(), 1);
        assert_eq!(app.chats[&key].msgs[0].status, Status::Pending);
        // The user stops: no more attempts, and the held message is marked failed.
        app.disconnect();
        assert!(app.reconnect_status().is_none());
        assert_eq!(app.chats[&key].msgs[0].status, Status::Failed);
        // A late "closed" event from the old link doesn't restart reconnection.
        app.events_tx.send((gen, LinkEvent::Closed(None))).unwrap();
        app.tick();
        assert!(app.reconnect_status().is_none());
    }

    #[test]
    fn reconnecting_to_the_same_radio_fetches_only_changed_contacts() {
        let mut app = test_app();
        repeater(&mut app, [0x31; 32]);
        app.on_reply(Expect::Contacts, Frame::EndOfContacts(1234));
        assert_eq!(app.contacts_since, 1234);
        let me = app.me.clone().unwrap();
        app.on_reply(Expect::ConnectSelfInfo, Frame::SelfInfo(me.clone()));
        assert_eq!(app.queue.front().unwrap().frame, proto::get_contacts(1234));
        assert_eq!(app.contacts.len(), 1, "known contacts are kept");
        // A different radio starts from scratch.
        app.queue.clear();
        let other = SelfInfo { pubkey: [0xE2; 32], ..me };
        app.on_reply(Expect::ConnectSelfInfo, Frame::SelfInfo(other));
        assert_eq!(app.queue.front().unwrap().frame, proto::get_contacts(0));
        assert!(app.contacts.is_empty());
    }

    #[test]
    fn cancelling_drops_queue_and_swallows_late_replies() {
        let mut app = test_app();
        app.conn = Conn::Connected;
        let pk = [0x7e; 32];
        repeater(&mut app, pk);
        for k in ["ver", "board", "clock"] {
            app.admin_get(pk, k);
        }
        app.pump_cli();
        let tag = app.cli_inflight[&pk].tag.clone();
        app.admin_cancel(pk);
        assert_eq!(app.admin_pending(&pk), 0);
        app.pump_cli();
        assert_eq!(app.admin_pending(&pk), 0, "nothing is resent after cancelling");
        // The reply to the command already on the air arrives later: not shown in the chat.
        incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|> v1.18.0"));
        assert!(app.chats.get(&ChatKey::Contact(pk)).map(|c| c.msgs.is_empty()).unwrap_or(true));
        assert!(!app.remotes[&pk].admin.values.contains_key("ver"));
        assert!(app.remotes[&pk].admin.log.iter().any(|(_, c, r)| c.contains("cancelled") && r == "> v1.18.0"));
    }

    #[test]
    fn admin_falls_back_for_firmware_without_tags() {
        let mut app = test_app();
        app.conn = Conn::Connected;
        let pk = [0x7b; 32];
        repeater(&mut app, pk);
        app.admin_get(pk, "radio");
        app.pump_cli();
        // Old firmware treats "xx|get radio" as an unknown command, untagged.
        incoming(&mut app, pk, proto::TXT_CLI_DATA, "Unknown command");
        assert!(app.remotes[&pk].admin.no_prefix);
        app.pump_cli();
        assert!(!app.cli_inflight[&pk].prefixed);
        incoming(&mut app, pk, proto::TXT_CLI_DATA, "> 869.525,250.0,11,5");
        assert_eq!(app.remotes[&pk].admin.values["radio"], "869.525,250.0,11,5");
        // Errors from reads are kept as results, not values.
        app.admin_get(pk, "bridge.type");
        app.pump_cli();
        incoming(&mut app, pk, proto::TXT_CLI_DATA, "??: bridge.type");
        assert!(!app.remotes[&pk].admin.values.contains_key("bridge.type"));
        assert_eq!(app.remotes[&pk].admin.results["bridge.type"], "??: bridge.type");
    }

    #[test]
    fn admin_timeout_retries_once_then_gives_up() {
        let mut app = test_app();
        app.conn = Conn::Connected;
        let pk = [0x7c; 32];
        repeater(&mut app, pk);
        app.admin_action(pk, "reboot", "reboot");
        app.pump_cli();
        // The radio's estimate sets the wait: 1.5 × 2 s + 1.5 s = 4.5 s; short estimates get at least 3 s.
        app.on_reply(Expect::CliSent(pk), Frame::Sent { flood: false, tag: 0, timeout_ms: 2000 });
        assert_eq!(app.cli_inflight[&pk].timeout, Duration::from_millis(4500));
        assert_eq!(cli_timeout(100), Duration::from_secs(3));
        assert_eq!(cli_timeout(60_000), Duration::from_secs(40));
        for attempt in 0..=CLI_RETRIES {
            assert_eq!(app.cli_inflight[&pk].attempts, attempt);
            app.cli_inflight.get_mut(&pk).unwrap().sent -= Duration::from_secs(120);
            app.pump_cli();
        }
        assert_eq!(app.admin_pending(&pk), 0);
        assert_eq!(app.remotes[&pk].admin.results["reboot"], "no reply (timed out)");
    }

    #[test]
    fn sensor_list_is_paged_and_acl_decoded() {
        let mut app = test_app();
        app.conn = Conn::Connected;
        let pk = [0x7d; 32];
        repeater(&mut app, pk);
        app.admin_get(pk, "sensor list");
        app.pump_cli();
        let tag = app.cli_inflight[&pk].tag.clone();
        incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|3 vars\ngps=1\ngps_interval=900\n... next:2"));
        app.pump_cli();
        assert_eq!(app.cli_inflight[&pk].job.cmd, "sensor list 2");
        let tag = app.cli_inflight[&pk].tag.clone();
        incoming(&mut app, pk, proto::TXT_CLI_DATA, &format!("{tag}|3 vars\ntemp_offset=0.5"));
        let names: Vec<&str> = app.remotes[&pk].admin.sensors.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["gps", "gps_interval", "temp_offset"]);
        // Access list reply: (6-byte prefix, permissions) entries after the tag.
        app.binary_pending.insert(99, (pk, BIN_ACL));
        let mut f = vec![proto::PUSH_BINARY_RESPONSE, 0];
        f.extend_from_slice(&99u32.to_le_bytes());
        f.extend_from_slice(&[1, 2, 3, 4, 5, 6, 3, 9, 9, 9, 9, 9, 9, 1]);
        app.on_frame(&f);
        let (acl, _) = app.remotes[&pk].admin.acl.clone().unwrap();
        assert_eq!(acl, vec![([1, 2, 3, 4, 5, 6], 3), ([9; 6], 1)]);
    }

    #[test]
    fn directory_names_unknown_nodes_and_ranks_short_prefixes() {
        use crate::directory::{DirNode, Directory};
        let mut app = test_app();
        if let Some(me) = app.me.as_mut() {
            (me.lat, me.lon, me.freq_khz, me.bw_hz, me.sf) = (51.51, -0.13, 869_618, 62_500, 8);
        }
        let node = |first: u8, n: u8, kind: u8, name: &str, lat: f32, lon: f32, freq: u32| {
            let mut pubkey = [n; 32];
            pubkey[0] = first;
            DirNode { pubkey, kind, name: name.into(), lat, lon, last_advert: 1, freq_khz: freq, bw_hz: 62_500, sf: 8, cr: 8 }
        };
        let mut nodes = vec![
            node(0x5a, 1, 2, "Munich repeater", 48.1, 11.6, 869_525),
            node(0x5a, 2, 2, "Acton repeater", 51.50, -0.27, 869_618),
            node(0x5a, 3, 1, "Nearby companion", 51.52, -0.12, 869_618),
            node(0x77, 9, 2, "Unique repeater", 53.0, -2.0, 869_618),
        ];
        nodes.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
        app.directory = Some(Directory { nodes, fetched: 0 });
        // 1-byte relay hash: repeaters only, same radio settings, nearby -> Acton.
        let r = app.resolve(&[0x5a], true).unwrap();
        assert_eq!((r.name.as_str(), r.candidates, r.from_directory), ("Acton repeater", 1, true));
        assert_eq!(app.relay_name(&[0x5a]), "Acton repeater (5a)");
        // A 4-byte neighbour prefix is exact.
        assert_eq!(app.resolve(&[0x77, 9, 9, 9], false).unwrap().name, "Unique repeater");
        assert!(app.resolve(&[0x78], false).is_none());
        // Unknown direct-message senders (6-byte prefix) get a name too.
        let mut pk = [0u8; 32];
        pk[..6].copy_from_slice(&[0x77, 9, 9, 9, 9, 9]);
        assert_eq!(app.name_of(&pk), "Unique repeater (not a contact)");
        // Contacts always win over the directory.
        repeater(&mut app, { let mut k = [0x5a; 32]; k[1] = 0xEE; k });
        assert_eq!(app.resolve(&[0x5a], true).unwrap().name, "Hilltop");
    }

    #[test]
    fn login_remembers_passwords_and_retries() {
        let mut app = test_app();
        let pk = [0x6b; 32];
        app.contacts.push(Contact {
            pubkey: pk,
            kind: proto::ADV_REPEATER,
            flags: 0,
            out_path_len: proto::OUT_PATH_UNKNOWN,
            out_path: [0; 64],
            name: "Hilltop".into(),
            last_advert: 0,
            lat: 0.0,
            lon: 0.0,
            lastmod: 0,
        });
        app.passwords.remove(&pk);
        let success = |app: &mut App| {
            let mut f = vec![proto::PUSH_LOGIN_SUCCESS, 1];
            f.extend_from_slice(&pk[..6]);
            app.on_frame(&f);
        };
        // Not remembered when the box is unticked.
        app.login(pk, "first", false);
        success(&mut app);
        assert_eq!(app.passwords.get(&pk), None);
        // Remembered as soon as it is tried: no reply usually just means out of reach.
        app.login(pk, "secret", true);
        assert_eq!(app.passwords.get(&pk), Some("secret"));
        // An explicit refusal doesn't forget it either.
        let mut f = vec![proto::PUSH_LOGIN_FAIL, 0];
        f.extend_from_slice(&pk[..6]);
        app.on_frame(&f);
        assert_eq!(app.passwords.get(&pk), Some("secret"));

        // (Not connected, so those logins were only queued.)
        assert!(app.remote_inflight.is_none());
        app.remote_queue.clear();

        // Requests go one at a time; with no reply, each is tried again after the radio's
        // estimate, then given up.
        app.conn = Conn::Connected;
        app.request_status(pk);
        app.request_neighbours(pk);
        assert_eq!(app.remote_inflight.as_ref().map(|j| j.what), Some("Requesting status…"));
        assert_eq!(app.remote_queue.len(), 1);
        app.on_reply(Expect::Remote(pk), Frame::Sent { flood: false, tag: 0, timeout_ms: 1000 });
        let wait = app.remote_inflight.as_ref().unwrap().deadline.unwrap() - Instant::now();
        assert!(wait > Duration::from_millis(2500) && wait <= Duration::from_secs(3), "{wait:?}");
        app.remote_inflight.as_mut().unwrap().deadline = Some(Instant::now());
        app.pump_remote();
        assert_eq!(app.remote_inflight.as_ref().unwrap().attempt, 2);
        assert_eq!(app.remotes[&pk].attempt, (2, app.remote_attempts()));
        // A reply ends it, and the next request starts.
        let mut f = vec![proto::PUSH_STATUS_RESPONSE, 0];
        f.extend_from_slice(&pk[..6]);
        f.extend_from_slice(&[0; 52]);
        app.on_frame(&f);
        assert_eq!(app.remote_inflight.as_ref().map(|j| j.what), None);
        app.pump_remote();
        assert_eq!(app.remote_inflight.as_ref().map(|j| j.what), Some("Requesting neighbours…"));
        // After the last try it gives up.
        let job = app.remote_inflight.as_mut().unwrap();
        (job.attempt, job.deadline) = (REMOTE_ATTEMPTS, Some(Instant::now())); // the default
        app.pump_remote();
        assert!(app.remote_inflight.is_none());
        assert_eq!(app.remotes[&pk].busy, None);
    }

    #[test]
    fn channel_kinds_from_keys() {
        let ch = |name: &str, secret: [u8; 16]| Channel { idx: 0, name: name.into(), secret };
        assert_eq!(ch("Public", PUBLIC_CHANNEL_KEY).kind(), ChannelKind::Public);
        assert_eq!(PUBLIC_CHANNEL_KEY.to_vec(), util::b64_decode("izOH6cXN6mrJ5e26oRXNcg==").unwrap());
        assert_eq!(ch("#test", util::hashtag_secret("#test")).kind(), ChannelKind::Hashtag);
        assert_eq!(ch("test", util::hashtag_secret("#test")).kind(), ChannelKind::Hashtag);
        assert_eq!(ch("#London", util::hashtag_secret("#london")).kind(), ChannelKind::Hashtag);
        // A '#' in the name doesn't make it a hashtag channel if the key is random.
        assert_eq!(ch("#random", [7; 16]).kind(), ChannelKind::Private);
        assert_eq!(ch("GCH", [9; 16]).kind(), ChannelKind::Private);
    }

    #[test]
    fn channel_post_repeats_are_matched() {
        let mut app = test_app();
        let secret = util::hashtag_secret("#test");
        app.channels.push(Channel { idx: 1, name: "#test".into(), secret });
        let key = ChatKey::Channel(secret);
        let id = outgoing(&mut app, key, 5000, "hello mesh");
        let other = outgoing(&mut app, key, 5001, "another");
        let payload = proto::tests::make_group_payload(&secret, 5000, "Desk Node: hello mesh");
        // flood GRP_TXT relayed by 5a then 7c (we hear 7c's retransmission)
        let mut raw = vec![(proto::PAYLOAD_GRP_TXT << 2) | 1, 2, 0x5a, 0x7c];
        raw.extend(&payload);
        log_rx(&mut app, raw.clone());
        log_rx(&mut app, raw); // the same relay again is not double-counted
        let mut raw2 = vec![(proto::PAYLOAD_GRP_TXT << 2) | 1, 1, 0x5a];
        raw2.extend(&payload);
        log_rx(&mut app, raw2);
        // someone else's post on the same channel must not count
        let mut raw3 = vec![(proto::PAYLOAD_GRP_TXT << 2) | 1, 1, 0x33];
        raw3.extend(proto::tests::make_group_payload(&secret, 5000, "Bob: hello mesh"));
        log_rx(&mut app, raw3);
        let m = app.find_message(key, id).unwrap();
        assert_eq!(m.repeats.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), vec![vec![0x7c], vec![0x5a]]);
        assert_eq!(m.repeats[0].1, 6.0);
        assert!(app.find_message(key, other).unwrap().repeats.is_empty());
    }

    #[test]
    fn incoming_routes_are_captured_and_resolved() {
        use crate::directory::{DirNode, Directory};
        let mut app = test_app();
        if let Some(me) = app.me.as_mut() {
            (me.lat, me.lon, me.freq_khz, me.bw_hz, me.sf) = (51.52, -0.25, 869_618, 62_500, 8);
        }
        let node = |first: u8, n: u8, name: &str, lat: f32, lon: f32| {
            let mut pubkey = [n; 32];
            pubkey[0] = first;
            DirNode { pubkey, kind: 2, name: name.into(), lat, lon, last_advert: 1, freq_khz: 869_618, bw_hz: 62_500, sf: 8, cr: 8 }
        };
        // Munich is beyond 300 km and dropped; Brighton is a plausible decoy the route rules out.
        let mut nodes = vec![
            node(0x5a, 1, "Munich 5a", 48.1, 11.6),
            node(0x5a, 4, "Brighton 5a", 50.82, -0.14),
            node(0x5a, 2, "Acton 5a", 51.50, -0.27),
            node(0x7c, 3, "Ealing 7c", 51.51, -0.30),
        ];
        nodes.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
        app.directory = Some(Directory { nodes, fetched: 0 });
        let secret = util::hashtag_secret("#test");
        app.channels.push(Channel { idx: 1, name: "#test".into(), secret });
        let payload = proto::tests::make_group_payload(&secret, 777, "Dave: hello");
        let flood = |path: &[u8]| {
            let mut raw = vec![(proto::PAYLOAD_GRP_TXT << 2) | 1, path.len() as u8];
            raw.extend_from_slice(path);
            raw.extend_from_slice(&payload);
            raw
        };
        // One copy is overheard before the message is fetched from the radio…
        let mut f = vec![proto::PUSH_LOG_RX_DATA, 20, (-90i8) as u8];
        f.extend(flood(&[0x5a, 0x7c]));
        app.on_frame(&f);
        let mut m = vec![proto::RESP_CHANNEL_MSG_V3, 20, 0, 0, 1, 2, 0];
        m.extend_from_slice(&777u32.to_le_bytes());
        m.extend_from_slice(b"Dave: hello");
        app.inflight = Some((Expect::Sync, Instant::now()));
        app.on_frame(&m);
        // …and another, by a different route, afterwards (plus a duplicate, ignored).
        for path in [&[0x7c][..], &[0x7c][..]] {
            let mut f = vec![proto::PUSH_LOG_RX_DATA, 12, (-95i8) as u8];
            f.extend(flood(path));
            app.on_frame(&f);
        }
        let key = ChatKey::Channel(secret);
        let msg = app.chats[&key].msgs[0].clone();
        assert_eq!(msg.paths.iter().map(|p| p.hashes.clone()).collect::<Vec<_>>(), vec![vec![0x5a, 0x7c], vec![0x7c]]);
        let rv = app.route_view(key, &msg, &msg.paths[0]);
        let names: Vec<String> = rv.hops.iter().map(|h| h.chosen.as_ref().unwrap().name.clone()).collect();
        assert_eq!(names, ["Acton 5a", "Ealing 7c"]);
        // Brighton is close enough to be a real (if poorer) alternative, so with a 1-byte hash
        // this is only a guess.
        assert_eq!(rv.hops[0].confidence, crate::route::Confidence::Guess(2));
        let alt = &rv.hops[0].alternatives[0];
        assert_eq!(alt.cand.name, "Brighton 5a");
        assert!((50.0..100.0).contains(&alt.extra_km.unwrap()));
        let (centre, _, via) = rv.sender_area.unwrap();
        assert_eq!(via, "Acton 5a");
        assert!((centre.0 - 51.50).abs() < 0.01);
        // Direct messages: matched by sender/recipient hash and time.
        let pk = [0x42; 32];
        repeater(&mut app, pk);
        let mut f = vec![proto::PUSH_LOG_RX_DATA, 20, (-90i8) as u8];
        f.extend_from_slice(&[(proto::PAYLOAD_TXT_MSG << 2) | 1, 1, 0x7c, 0xD1, 0x42, 0, 0, 1, 2]);
        app.on_frame(&f);
        incoming(&mut app, pk, proto::TXT_PLAIN, "hi there");
        assert_eq!(app.chats[&ChatKey::Contact(pk)].msgs[0].paths[0].hashes, vec![0x7c]);
    }

    #[test]
    fn direct_message_repeats_are_matched() {
        let mut app = test_app();
        let pk = [0x42; 32];
        let key = ChatKey::Contact(pk);
        let id = outgoing(&mut app, key, 7000, "hi");
        // flood TXT_MSG: payload starts dest hash, src hash
        let raw = vec![(proto::PAYLOAD_TXT_MSG << 2) | 1, 1, 0x5a, 0x42, 0xD1, 0, 0, 1, 2, 3];
        log_rx(&mut app, raw);
        // a message from someone else to the same contact is ignored
        log_rx(&mut app, vec![(proto::PAYLOAD_TXT_MSG << 2) | 1, 1, 0x5a, 0x42, 0x99, 0, 0]);
        let m = app.find_message(key, id).unwrap();
        assert_eq!(m.repeats.len(), 1);
        assert_eq!(m.repeats[0].0, vec![0x5a]);
    }
    #[test]
    fn urls() {
        assert_eq!(url_decode("a%20b+c%2Fd"), "a b c/d");
        assert_eq!(url_decode(&url_encode("Hello #mesh/1")), "Hello #mesh/1");
        assert_eq!(url_decode("100%"), "100%");
    }

    #[test]
    fn trace_map_goes_out_and_back() {
        use crate::directory::{DirNode, Directory};
        let mut app = test_app();
        if let Some(me) = app.me.as_mut() {
            (me.lat, me.lon, me.freq_khz, me.bw_hz, me.sf) = (51.50, -0.10, 869_618, 62_500, 8);
        }
        let now = util::now() as u32;
        let node = |first: u8, name: &str, lat: f32, lon: f32| {
            let mut pubkey = [first; 32];
            pubkey[1] = 0x77;
            DirNode { pubkey, kind: 2, name: name.into(), lat, lon, last_advert: now, freq_khz: 869_618, bw_hz: 62_500, sf: 8, cr: 8 }
        };
        let mut nodes = vec![node(0x11, "Relay A", 51.55, -0.12), node(0x22, "Relay B", 51.62, -0.15), node(0x33, "Hilltop", 51.70, -0.20)];
        nodes.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
        let target = nodes.iter().find(|n| n.name == "Hilltop").unwrap().pubkey;
        app.directory = Some(Directory { nodes, fetched: 0 });
        // The traced node is a contact (with no location of its own: the map's is used).
        app.contacts.push(Contact { pubkey: target, kind: proto::ADV_REPEATER, flags: 0, out_path_len: 2, out_path: [0; 64], name: "Hilltop".into(), last_advert: now, lat: 0.0, lon: 0.0, lastmod: now });
        // Trace path 11 22 [33] 22 11, each hop's SNR, and ours at the end.
        let pm = app.path_map("Trace", target, vec![vec![0x11], vec![0x22]], vec![vec![0x22], vec![0x11]], &[6.0, 2.0, -3.0, 1.0, 4.0], Some(-1.5));
        let names: Vec<&str> = pm.points.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["you", "Relay A", "Relay B", "Hilltop", "Relay B", "Relay A", "you"]);
        assert_eq!(pm.target, 3);
        assert_eq!(pm.points[1].snr, Some(6.0));
        assert_eq!(pm.points[3].snr, Some(-3.0));
        assert_eq!(pm.points[6].snr, Some(-1.5));
        assert!(pm.points.iter().all(|p| p.pos.is_some()));
    }

    #[test]
    fn message_time_trusts_the_sender_unless_its_clock_is_off() {
        let m = |ts: u32, recv: u64| Message {
            id: 1,
            out: false,
            ts,
            recv,
            author: String::new(),
            text: String::new(),
            status: Status::Received,
            txt_type: 0,
            snr: None,
            path_len: 0,
            ack: 0,
            attempt: 0,
            deadline: None,
            repeats: Vec::new(),
            paths: Vec::new(),
        };
        let recv = 1_800_000_000;
        // Waited ten minutes on the radio before the app fetched it: show when it was sent.
        assert_eq!(m(recv as u32 - 600, recv).time(), recv - 600);
        // Sender's clock years behind, or well ahead: show when it arrived.
        assert_eq!(m(1_000_000, recv).time(), recv);
        assert_eq!(m(recv as u32 + 3600, recv).time(), recv);
    }

    /// Replays a real 22-hop, 1-byte route (a "Good morning from Blackpool" post heard in
    /// London) against the real node directory plus approximations of the receiver's London
    /// contacts that aren't on the public map. Needs a downloaded directory, so not run by
    /// default: `MC_TEST_DIR=<data dir> cargo test --release real_blackpool -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_blackpool_route() {
        let mut app = test_app();
        let dir = std::env::var("MC_TEST_DIR").expect("MC_TEST_DIR");
        unsafe { std::env::set_var("XDG_DATA_HOME", std::path::Path::new(&dir).parent().unwrap()) };
        app.directory = crate::directory::Directory::load();
        assert!(app.directory.is_some(), "no directory in {dir}");
        if let Some(me) = app.me.as_mut() {
            (me.lat, me.lon, me.freq_khz, me.bw_hz, me.sf) = (51.546, -0.238, 869_618, 62_500, 8);
        }
        let now = util::now() as u32;
        for (first, name, lat, lon) in [(0xd0u8, "LDN_SE18_Rep", 51.48, 0.07), (0xc1, "LoRa-Loft", 51.46, -0.12), (0x98, "LON-SW12 Balham RP", 51.445, -0.15), (0x72, "Bolverk Repeater", 0.0, 0.0)] {
            let mut pk = [0x5Au8; 32];
            pk[0] = first;
            app.contacts.push(Contact { pubkey: pk, kind: proto::ADV_REPEATER, flags: 0, out_path_len: 0, out_path: [0; 64], name: name.into(), last_advert: now, lat, lon, lastmod: now });
        }
        let hashes = util::unhex("18e3d0aa6b70c198724157e40682a68d7bbb8b34e514").unwrap();
        let found = app.locate_by_name("LiBi/Blackpool/0");
        eprintln!("sender by name: {found:?}");
        let t = std::time::Instant::now();
        let hops = app.route_hops(&HeardPath { hashes, hash_size: 1, snr: 0.0 }, found.map(|f| f.0));
        eprintln!("solved in {:?}", t.elapsed());
        for h in &hops {
            let c = h.chosen.as_ref();
            eprintln!("{} {:<28} {:?} {:?}", util::hex(&h.hash), c.map(|c| c.name.as_str()).unwrap_or("?"), c.and_then(|c| c.pos), h.confidence);
        }
    }
}
