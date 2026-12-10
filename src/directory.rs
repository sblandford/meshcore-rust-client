//! Optional online node directory: the public node list of the official MeshCore map
//! (map.meshcore.io), used to name nodes that aren't in the radio's contact list.
//!
//! The whole list is downloaded (with the system's `curl`, so no TLS library is linked in),
//! parsed as it streams in, and kept as a compact sorted index on disk. Downloading the whole
//! list, rather than asking about individual nodes, reveals nothing about which nodes the user
//! is interested in.

use std::io::{BufReader, Read, Write};
use std::path::PathBuf;

pub const SOURCE_URL: &str = "https://map.meshcore.io/api/v1/nodes";
const CACHE_MAGIC: &[u8; 6] = b"MCND01";

#[derive(Clone, Debug, PartialEq)]
pub struct DirNode {
    pub pubkey: [u8; 32],
    /// Advert type (1 companion, 2 repeater, 3 room server, 4 sensor).
    pub kind: u8,
    pub name: String,
    pub lat: f32,
    pub lon: f32,
    /// When the map last heard from the node (unix seconds, 0 if unknown). This is the map's own
    /// receive time, not the node's advert timestamp, which is wrong when the node's clock is.
    pub last_advert: u32,
    /// Radio settings reported for the node (0 if unknown).
    pub freq_khz: u32,
    pub bw_hz: u32,
    pub sf: u8,
    pub cr: u8,
}

/// The directory, sorted by public key for prefix searches.
pub struct Directory {
    pub nodes: Vec<DirNode>,
    /// When the list was downloaded (unix seconds).
    pub fetched: u64,
}

fn cache_path() -> PathBuf {
    crate::util::data_dir().join("node-directory.bin")
}

impl Directory {
    /// All nodes whose public key starts with `prefix`.
    pub fn matches(&self, prefix: &[u8]) -> &[DirNode] {
        if prefix.is_empty() {
            return &[];
        }
        let start = self.nodes.partition_point(|n| n.pubkey[..prefix.len().min(32)] < *prefix);
        let end = start + self.nodes[start..].partition_point(|n| n.pubkey.starts_with(prefix));
        &self.nodes[start..end]
    }

    pub fn get(&self, pk: &[u8; 32]) -> Option<&DirNode> {
        self.matches(pk).first()
    }

    pub fn load() -> Option<Directory> {
        Self::load_from(&cache_path())
    }

    fn load_from(path: &std::path::Path) -> Option<Directory> {
        let b = std::fs::read(path).ok()?;
        let mut r = &b[..];
        let take = |r: &mut &[u8], n: usize| -> Option<Vec<u8>> {
            let (a, rest) = r.split_at_checked(n)?;
            *r = rest;
            Some(a.to_vec())
        };
        if take(&mut r, 6)? != CACHE_MAGIC {
            return None;
        }
        let u32le = |v: Vec<u8>| u32::from_le_bytes(v.try_into().unwrap());
        let fetched = u64::from_le_bytes(take(&mut r, 8)?.try_into().ok()?);
        let count = u32le(take(&mut r, 4)?) as usize;
        let mut nodes = Vec::with_capacity(count.min(1_000_000));
        for _ in 0..count {
            let pubkey: [u8; 32] = take(&mut r, 32)?.try_into().ok()?;
            let kind = take(&mut r, 1)?[0];
            let lat = f32::from_le_bytes(take(&mut r, 4)?.try_into().ok()?);
            let lon = f32::from_le_bytes(take(&mut r, 4)?.try_into().ok()?);
            let last_advert = u32le(take(&mut r, 4)?);
            let freq_khz = u32le(take(&mut r, 4)?);
            let bw_hz = u32le(take(&mut r, 4)?);
            let sc = take(&mut r, 3)?;
            let name = String::from_utf8_lossy(&take(&mut r, sc[2] as usize)?).into_owned();
            nodes.push(DirNode { pubkey, kind, name, lat, lon, last_advert, freq_khz, bw_hz, sf: sc[0], cr: sc[1] });
        }
        Some(Directory { nodes, fetched })
    }

    fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(16 + self.nodes.len() * 72);
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&self.fetched.to_le_bytes());
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for n in &self.nodes {
            out.extend_from_slice(&n.pubkey);
            out.push(n.kind);
            out.extend_from_slice(&n.lat.to_le_bytes());
            out.extend_from_slice(&n.lon.to_le_bytes());
            out.extend_from_slice(&n.last_advert.to_le_bytes());
            out.extend_from_slice(&n.freq_khz.to_le_bytes());
            out.extend_from_slice(&n.bw_hz.to_le_bytes());
            let name = crate::proto::truncate_utf8(&n.name, 255).as_bytes();
            out.extend_from_slice(&[n.sf, n.cr, name.len() as u8]);
            out.extend_from_slice(name);
        }
        let tmp = path.with_extension("tmp");
        std::fs::File::create(&tmp)?.write_all(&out)?;
        std::fs::rename(tmp, path)
    }
}

/// Download and parse the directory, then save it to the cache. Blocking; run on a thread.
pub fn download() -> Result<Directory, String> {
    let mut child = std::process::Command::new("curl")
        .args(["-sSfL", "--compressed", "--max-time", "300", "-A", "meshcore-rust-client", SOURCE_URL])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run curl ({e}); is it installed?"))?;
    let stdout = child.stdout.take().ok_or("no output from curl")?;
    let parsed = parse_nodes(stdout);
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        return Err(format!("download failed: {}", err.trim().lines().last().unwrap_or("curl error")));
    }
    let mut nodes = parsed?;
    if nodes.is_empty() {
        return Err("the directory was empty".into());
    }
    nodes.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
    nodes.dedup_by(|a, b| a.pubkey == b.pubkey);
    let dir = Directory { nodes, fetched: crate::util::now() };
    dir.save_to(&cache_path()).map_err(|e| format!("could not save the directory: {e}"))?;
    Ok(dir)
}

// ---------------------------------------------------------------- JSON (streaming)

#[derive(Debug, PartialEq)]
enum J {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(v) => v.iter().find(|(a, _)| a == k).map(|(_, b)| b),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    /// Numbers may arrive as JSON numbers or as strings.
    fn as_f64(&self) -> Option<f64> {
        match self {
            J::Num(n) => Some(*n),
            J::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

struct Parser<R: Read> {
    r: BufReader<R>,
    peeked: Option<u8>,
}

impl<R: Read> Parser<R> {
    fn new(r: R) -> Self {
        Parser { r: BufReader::with_capacity(64 * 1024, r), peeked: None }
    }
    fn next(&mut self) -> Option<u8> {
        if let Some(b) = self.peeked.take() {
            return Some(b);
        }
        let mut b = [0u8];
        match self.r.read(&mut b) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }
    fn peek(&mut self) -> Option<u8> {
        if self.peeked.is_none() {
            self.peeked = self.next();
        }
        self.peeked
    }
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.peeked = None;
        }
    }
    fn expect(&mut self, c: u8) -> Result<(), String> {
        self.ws();
        match self.next() {
            Some(b) if b == c => Ok(()),
            Some(b) => Err(format!("expected '{}' but found '{}'", c as char, b as char)),
            None => Err(format!("expected '{}' but the data ended", c as char)),
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..4 {
            let d = self.next().and_then(|c| (c as char).to_digit(16)).ok_or("bad \\u escape")?;
            v = v * 16 + d;
        }
        Ok(v)
    }
    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            match self.next().ok_or("unterminated string")? {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let ch = match self.next().ok_or("bad escape")? {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let mut c = self.hex4()?;
                            if (0xD800..0xDC00).contains(&c) {
                                // surrogate pair (e.g. emoji in node names)
                                if self.next() == Some(b'\\') && self.next() == Some(b'u') {
                                    let lo = self.hex4()?;
                                    c = 0x10000 + ((c - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                                }
                            }
                            char::from_u32(c).unwrap_or('\u{fffd}')
                        }
                        other => other as char, // \" \\ \/
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                b => out.push(b),
            }
        }
    }
    fn value(&mut self) -> Result<J, String> {
        self.ws();
        match self.peek().ok_or("unexpected end of data")? {
            b'"' => self.string().map(J::Str),
            b'{' => {
                self.peeked = None;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.peeked = None;
                    return Ok(J::Obj(v));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.expect(b':')?;
                    v.push((k, self.value()?));
                    self.ws();
                    match self.next() {
                        Some(b',') => continue,
                        Some(b'}') => return Ok(J::Obj(v)),
                        _ => return Err("bad object".into()),
                    }
                }
            }
            b'[' => {
                self.peeked = None;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.peeked = None;
                    return Ok(J::Arr(v));
                }
                loop {
                    v.push(self.value()?);
                    self.ws();
                    match self.next() {
                        Some(b',') => continue,
                        Some(b']') => return Ok(J::Arr(v)),
                        _ => return Err("bad array".into()),
                    }
                }
            }
            b't' | b'f' | b'n' => {
                let mut w = String::new();
                while matches!(self.peek(), Some(b'a'..=b'z')) {
                    w.push(self.next().unwrap() as char);
                }
                match w.as_str() {
                    "true" => Ok(J::Bool(true)),
                    "false" => Ok(J::Bool(false)),
                    "null" => Ok(J::Null),
                    _ => Err(format!("unexpected '{w}'")),
                }
            }
            _ => {
                let mut s = String::new();
                while matches!(self.peek(), Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')) {
                    s.push(self.next().unwrap() as char);
                }
                s.parse().map(J::Num).map_err(|_| format!("bad number '{s}'"))
            }
        }
    }
}

/// Parse the map's node array one object at a time (the full list is ~60 MB of JSON).
fn parse_nodes(r: impl Read) -> Result<Vec<DirNode>, String> {
    let mut p = Parser::new(r);
    p.expect(b'[')?;
    let mut nodes = Vec::new();
    p.ws();
    if p.peek() == Some(b']') {
        return Ok(nodes);
    }
    loop {
        let v = p.value()?;
        if let Some(n) = to_node(&v) {
            nodes.push(n);
        }
        p.ws();
        match p.next() {
            Some(b',') => continue,
            Some(b']') => return Ok(nodes),
            _ => return Err("the node list was cut short or malformed".into()),
        }
    }
}

fn to_node(v: &J) -> Option<DirNode> {
    let pubkey: [u8; 32] = crate::util::unhex(v.get("public_key")?.as_str()?)?.try_into().ok()?;
    let kind = v.get("type").and_then(J::as_f64).unwrap_or(0.0) as u8;
    let name = v.get("adv_name").and_then(J::as_str).unwrap_or("").trim().to_string();
    let lat = v.get("adv_lat").and_then(J::as_f64).unwrap_or(0.0) as f32;
    let lon = v.get("adv_lon").and_then(J::as_f64).unwrap_or(0.0) as f32;
    let last_advert = ["updated_date", "last_advert"].iter().find_map(|k| v.get(k).and_then(J::as_str).and_then(parse_iso)).unwrap_or(0);
    let (freq, bw, sf, cr) = v.get("params").map(params).unwrap_or_default();
    Some(DirNode {
        pubkey,
        kind,
        name,
        lat,
        lon,
        last_advert,
        freq_khz: (freq * 1000.0).round() as u32,
        bw_hz: (bw * 1000.0).round() as u32,
        sf: sf as u8,
        cr: cr as u8,
    })
}

/// Radio parameters: an object, or a string such as "{'freq': 869.618, 'bw': 62.5, 'sf': 8, 'cr': 8}".
fn params(v: &J) -> (f64, f64, f64, f64) {
    let from_text = |t: &str, key: &str| -> f64 {
        t.find(&format!("'{key}'"))
            .or_else(|| t.find(&format!("\"{key}\"")))
            .and_then(|i| {
                let rest = &t[i + key.len() + 2..];
                let rest = rest.trim_start_matches([':', ' ']);
                let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')).unwrap_or(rest.len());
                rest[..end].parse().ok()
            })
            .unwrap_or(0.0)
    };
    match v {
        J::Str(t) => (from_text(t, "freq"), from_text(t, "bw"), from_text(t, "sf"), from_text(t, "cr")),
        J::Obj(_) => {
            let g = |k: &str| v.get(k).and_then(J::as_f64).unwrap_or(0.0);
            (g("freq"), g("bw"), g("sf"), g("cr"))
        }
        _ => (0.0, 0.0, 0.0, 0.0),
    }
}

/// "2026-11-03T23:25:35.000Z" -> unix seconds.
fn parse_iso(s: &str) -> Option<u32> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, sec) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?, n(17, 19)?);
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u32::try_from(days * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

/// Great-circle distance in km.
pub fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().asin()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[
      {"public_key":"9b1aa98400000000000000000000000000000000000000000000000000000001","type":"2","adv_name":"West Ealing Repeater",
       "last_advert":"2024-05-01T00:00:00.000Z","updated_date":"2026-11-03T23:25:35.000Z","adv_lat":"51.5132","adv_lon":"-0.3046",
       "params":"{'freq': 869.618, 'bw': 62.5, 'cr': 8, 'sf': 8}","link":"meshcore://x","source":"app","extra":[1,2.5e1,true,null,{}]},
      {"public_key":"2359b21100000000000000000000000000000000000000000000000000000002","type":2,"adv_name":"Badger 🦡 \"Hill\"",
       "last_advert":null,"adv_lat":48.1,"adv_lon":11.5,"params":{"freq":869.525,"bw":250,"sf":11,"cr":5}},
      {"public_key":"tooshort","type":"1","adv_name":"broken"}
    ]"#;

    #[test]
    fn parses_map_json() {
        let nodes = parse_nodes(SAMPLE.as_bytes()).unwrap();
        assert_eq!(nodes.len(), 2, "the record with a bad key is skipped");
        let a = &nodes[0];
        assert_eq!((a.kind, a.name.as_str(), a.freq_khz, a.bw_hz, a.sf, a.cr), (2, "West Ealing Repeater", 869_618, 62_500, 8, 8));
        assert!((a.lat - 51.5132).abs() < 1e-4 && (a.lon + 0.3046).abs() < 1e-4);
        assert_eq!(a.last_advert, 1_793_748_335);
        let b = &nodes[1];
        assert_eq!(b.name, "Badger 🦡 \"Hill\"");
        assert_eq!((b.freq_khz, b.bw_hz, b.sf, b.cr, b.last_advert), (869_525, 250_000, 11, 5, 0));
        assert!(parse_nodes("[1,2".as_bytes()).is_err());
    }

    #[test]
    fn prefix_search_and_cache_round_trip() {
        let mut nodes = parse_nodes(SAMPLE.as_bytes()).unwrap();
        nodes.sort_by(|a, b| a.pubkey.cmp(&b.pubkey));
        let d = Directory { nodes, fetched: 1234 };
        assert_eq!(d.matches(&[0x9b, 0x1a, 0xa9, 0x84])[0].name, "West Ealing Repeater");
        assert_eq!(d.matches(&[0x23]).len(), 1);
        assert!(d.matches(&[0x24]).is_empty());
        let path = std::env::temp_dir().join(format!("mc-dir-test-{}.bin", std::process::id()));
        d.save_to(&path).unwrap();
        let e = Directory::load_from(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((e.fetched, e.nodes.clone()), (1234, d.nodes.clone()));
    }

    #[test]
    fn distances() {
        // London to Munich is about 920 km
        let d = distance_km(51.5074, -0.1278, 48.1351, 11.5820);
        assert!((900.0..940.0).contains(&d), "{d}");
    }
}
