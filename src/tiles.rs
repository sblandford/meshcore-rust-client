//! OpenStreetMap map tiles for the route map background (optional, off by default).
//!
//! Follows the OSM tile usage policy: identifying User-Agent, attribution shown on the map,
//! tiles cached on disk for 30 days, at most two downloads at a time, no bulk downloading.
//! Downloads use the system `curl`; PNGs are decoded with egui's bundled image support.

use eframe::egui;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const ATTRIBUTION: &str = "© OpenStreetMap contributors";
const URL: &str = "https://tile.openstreetmap.org";
const MAX_AGE_SECS: u64 = 30 * 86_400;
const MAX_PARALLEL: usize = 2;

type Key = (u8, u32, u32);

enum Tile {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

pub struct Tiles {
    mem: HashMap<Key, Tile>,
    done: Arc<Mutex<Vec<(Key, Option<Vec<u8>>)>>>,
    in_flight: usize,
    wake: Arc<dyn Fn() + Send + Sync>,
}

fn cache_path((z, x, y): Key) -> PathBuf {
    crate::util::data_dir().join("tiles").join(z.to_string()).join(x.to_string()).join(format!("{y}.png"))
}

fn fresh(p: &std::path::Path) -> bool {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age.as_secs() < MAX_AGE_SECS)
        .unwrap_or(false)
}

impl Tiles {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Tiles {
        Tiles { mem: HashMap::new(), done: Arc::new(Mutex::new(Vec::new())), in_flight: 0, wake }
    }

    fn texture(ctx: &egui::Context, key: Key, png: &[u8]) -> Option<egui::TextureHandle> {
        let img = eframe::icon_data::from_png_bytes(png).ok()?;
        let ci = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
        Some(ctx.load_texture(format!("tile-{}-{}-{}", key.0, key.1, key.2), ci, egui::TextureOptions::LINEAR))
    }

    /// The tile's texture if available; otherwise start loading it (from disk or the network).
    pub fn get(&mut self, ctx: &egui::Context, key: Key) -> Option<egui::TextureHandle> {
        // Collect finished downloads.
        for (k, bytes) in std::mem::take(&mut *self.done.lock().unwrap()) {
            self.in_flight = self.in_flight.saturating_sub(1);
            let t = bytes.and_then(|b| Self::texture(ctx, k, &b)).map(Tile::Ready).unwrap_or(Tile::Failed);
            self.mem.insert(k, t);
        }
        match self.mem.get(&key) {
            Some(Tile::Ready(t)) => return Some(t.clone()),
            Some(_) => return None,
            None => {}
        }
        let path = cache_path(key);
        if fresh(&path) {
            if let Some(t) = std::fs::read(&path).ok().and_then(|b| Self::texture(ctx, key, &b)) {
                self.mem.insert(key, Tile::Ready(t.clone()));
                return Some(t);
            }
        }
        if self.in_flight >= MAX_PARALLEL {
            return None; // asked again on a later frame
        }
        self.in_flight += 1;
        self.mem.insert(key, Tile::Loading);
        let (done, wake) = (self.done.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let bytes = download(key, &path);
            done.lock().unwrap().push((key, bytes));
            wake();
        });
        None
    }
}

fn download((z, x, y): Key, path: &std::path::Path) -> Option<Vec<u8>> {
    let _ = std::fs::create_dir_all(path.parent()?);
    let tmp = path.with_extension("part");
    let ua = format!("meshcore-rust-client/{}", env!("CARGO_PKG_VERSION"));
    let ok = std::process::Command::new("curl")
        .args(["-sSfL", "--max-time", "20", "-A", &ua, "-o"])
        .arg(&tmp)
        .arg(format!("{URL}/{z}/{x}/{y}.png"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    std::fs::rename(&tmp, path).ok()?;
    std::fs::read(path).ok()
}

/// Web Mercator: (lat, lon) to world pixels at zoom 0 (the world is 256×256).
pub fn project(lat: f64, lon: f64) -> (f64, f64) {
    let lat = lat.clamp(-85.05, 85.05).to_radians();
    let x = (lon + 180.0) / 360.0 * 256.0;
    let y = (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0 * 256.0;
    (x, y)
}

/// Metres per pixel at a latitude and zoom.
pub fn metres_per_pixel(lat: f64, zoom: u8) -> f64 {
    156_543.034 * lat.to_radians().cos() / (1u64 << zoom) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercator_matches_tile_numbers() {
        // London (51.5074, -0.1278) is in tile 8186/5448 at zoom 14.
        let (x, y) = project(51.5074, -0.1278);
        let n = (1u32 << 14) as f64 / 256.0;
        assert_eq!(((x * n) as u32, (y * n) as u32), (8186, 5448));
        assert!((metres_per_pixel(0.0, 0) - 156_543.0).abs() < 1.0);
    }
}

